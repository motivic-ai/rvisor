//! Production shared-memory virtual NIC port backed by `rvisor-ring` (Wave 3A / Package T5).
//!
//! Connects a host worker switch ([`SharedMemNicPort`], implementing [`NicPort`]) to a sandbox
//! warden ([`WardenShmNicHandle`]) over lock-free shared-memory framed SPSC rings with adaptive
//! busy-spin + `eventfd` wakeup, `SCM_RIGHTS` + `SO_PEERCRED` cross-process attachment, exact
//! byte-cursor live-migration drain (`RingProducer::drain_unconsumed_from`), and zero-downtime
//! blue-green warden standby handover ([`StandbyWardenShmNic`], Hazard S:D11.1).
//!
//! # Cursor Domain (`rx_consumer_idx` / `rx_producer_idx`)
//!
//! Unlike [`crate::nic::InMemoryNicPort`] and [`crate::nic::UnixNicPort`] (whose RX indices are
//! per-frame sequence numbers `0, 1, 2, ...`), [`SharedMemNicPort`] and [`WardenShmNicHandle`]
//! expose `rvisor-ring`'s exact 8-byte-aligned monotonic ring byte offsets:
//! - [`WardenShmNicHandle::rx_consumer_idx`] returns [`RingConsumer::consumer_idx`] (`tail`).
//! - [`SharedMemNicPort::rx_producer_idx`] returns [`RingProducer::producer_idx`] (`head`).
//! - [`SharedMemNicPort::drain_rx_from`] passes the frozen warden's published `rx_consumer_idx`
//!   directly to [`RingProducer::drain_unconsumed_from`], extracting every unconsumed RX frame in
//!   exact order with zero drops and zero double delivery during [`crate::Switch::begin_move_out`].
//!
//! # 64 KiB GSO / GRO Framing & `NicFrameMeta` Interoperability
//!
//! Full 64 KiB TCP GSO super-packets carry up to `65_536` bytes of TCP payload plus IPv6/TCP/options
//! headers ([`MAX_NIC_PAYLOAD_LEN`] = `65_536 + 256 = 65_792` bytes). Together with the 32-byte
//! [`VirtNicFrameHeader`], a single ring message can reach [`SHM_NIC_MAX_MSG_LEN`] (`65_824` bytes),
//! slightly above `rvisor_ring::NIC_DEFAULT_MAX_MSG_LEN` (`16 + 65_536 = 65_552`).
//! [`default_shm_nic_ring_config`] starts from [`RingConfig::nic_default`] (512 KiB ring) and sets
//! `max_msg_len = SHM_NIC_MAX_MSG_LEN` so full 64 KiB TCP GSO payloads + IPv6/TCP headers traverse
//! cleanly without truncation.
//!
//! On decode, [`decode_shm_frame`] accepts both canonical [`VirtNicFrameHeader`] (`"RVNC"`) wire
//! frames and [`NicFrameMeta`] (16-byte `rvisor-ring` metadata) wire frames, and explicit
//! conversion helpers ([`nic_frame_meta_from_header`], [`nic_frame_to_meta`],
//! [`nic_frame_from_meta`]) provide clean bidirectional interoperability.

use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_ring::{
    DEFAULT_SPIN_ITERS, FRAME_ALIGN, MIN_NIC_FRAME_META_VERSION, NIC_DEFAULT_CAPACITY,
    NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS, NIC_FLAG_GSO,
    NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NIC_FRAME_META_LEN, NIC_FRAME_META_VERSION, NicFrameMeta,
    PeerCred, RingConfig, RingConsumer, RingEndpoint, RingError, RingPair, RingPairConfig,
    RingProducer, StandbyRingConsumer, StandbyRingProducer, peer_cred, recv_all_fds, send_all_fds,
};

use crate::nic::{
    MAX_NIC_PAYLOAD_LEN, NIC_FRAME_MAGIC, NicError, NicFrame, NicFrameFlags, NicPort,
    VirtNicFrameHeader, is_supported_nic_version,
};

/// Default shared-memory ring capacity per direction (512 KiB, matching
/// [`rvisor_ring::NIC_DEFAULT_CAPACITY`]).
pub const SHM_NIC_DEFAULT_CAPACITY: u32 = NIC_DEFAULT_CAPACITY;

/// Maximum wire message length of a framed [`NicFrame`] in a shared-memory NIC ring:
/// 32-byte [`VirtNicFrameHeader`] + [`MAX_NIC_PAYLOAD_LEN`] (`65_536 + 256` bytes), ensuring
/// full 64 KiB TCP GSO payloads plus IPv6/TCP/options headers traverse without truncation.
pub const SHM_NIC_MAX_MSG_LEN: u32 = (VirtNicFrameHeader::WIRE_LEN + MAX_NIC_PAYLOAD_LEN) as u32;

/// Magic bytes for the blue-green standby warden handover control message (`"RVSH"`).
const SHM_NIC_HANDOVER_MAGIC: [u8; 4] = *b"RVSH";

/// Wire version of the blue-green standby warden handover control message.
const SHM_NIC_HANDOVER_VERSION: u16 = 1;

/// Fixed byte length of the standby handover handshake payload.
const SHM_NIC_HANDOVER_LEN: usize = 24;

/// Exact file descriptor count transferred in a standby warden handover
/// (3 TX ring fds + 3 RX ring fds + 1 companion socket fd).
const SHM_NIC_HANDOVER_FD_COUNT: usize = 7;

/// Default single-direction [`RingConfig`] for a virtual NIC ring: starts from
/// [`RingConfig::nic_default`] (512 KiB capacity, default adaptive spin) and sizes `max_msg_len`
/// to [`SHM_NIC_MAX_MSG_LEN`] (`65_824` bytes) for full 64 KiB TCP GSO + IPv6/TCP headers.
pub const fn default_shm_nic_ring_config() -> RingConfig {
    let mut cfg = RingConfig::nic_default();
    cfg.max_msg_len = SHM_NIC_MAX_MSG_LEN;
    cfg
}

/// Default symmetric [`RingPairConfig`] for a shared-memory virtual NIC pair.
pub const fn default_shm_nic_pair_config() -> RingPairConfig {
    RingPairConfig::symmetric(default_shm_nic_ring_config())
}

/// Errors returned by shared-memory virtual NIC operations.
#[derive(Debug)]
pub enum ShmNicError {
    /// Underlying `rvisor-ring` shared-memory, wakeup, or `SCM_RIGHTS` error.
    Ring(RingError),
    /// Virtual NIC frame header or payload validation error.
    InvalidFrame(NicError),
    /// Invalid configuration or standby handover protocol violation.
    InvalidConfig(&'static str),
}

impl ShmNicError {
    /// Returns `true` if a non-blocking operation encountered `Full` or `Empty`.
    pub const fn is_would_block(&self) -> bool {
        matches!(self, Self::Ring(err) if err.is_would_block())
    }

    /// Returns `true` if the underlying ring or peer is closed.
    pub const fn is_closed(&self) -> bool {
        matches!(self, Self::Ring(err) if err.is_closed())
    }

    /// Returns `true` if a blocking push or pop timed out.
    pub const fn is_timed_out(&self) -> bool {
        matches!(self, Self::Ring(RingError::TimedOut))
    }

    /// Returns `true` if peer-induced shared-memory corruption was detected.
    pub const fn is_corrupted(&self) -> bool {
        matches!(self, Self::Ring(err) if err.is_corrupted())
    }
}

impl fmt::Display for ShmNicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ring(err) => write!(f, "shared-memory NIC ring error: {err}"),
            Self::InvalidFrame(err) => write!(f, "shared-memory NIC frame error: {err}"),
            Self::InvalidConfig(msg) => write!(f, "invalid shared-memory NIC config: {msg}"),
        }
    }
}

impl std::error::Error for ShmNicError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Ring(err) => Some(err),
            Self::InvalidFrame(err) => Some(err),
            Self::InvalidConfig(_) => None,
        }
    }
}

impl From<RingError> for ShmNicError {
    fn from(err: RingError) -> Self {
        Self::Ring(err)
    }
}

impl From<NicError> for ShmNicError {
    fn from(err: NicError) -> Self {
        Self::InvalidFrame(err)
    }
}

impl From<io::Error> for ShmNicError {
    fn from(err: io::Error) -> Self {
        Self::Ring(RingError::Io(err))
    }
}

// ============================================================================
// Wire Framing & `rvisor_ring::NicFrameMeta` Interoperability
// ============================================================================

/// Convert a [`VirtNicFrameHeader`] to an interoperable [`rvisor_ring::NicFrameMeta`].
///
/// Validates all `NicFrameMeta` invariants, including `payload_len <= NIC_MAX_GSO_PAYLOAD_LEN`
/// (`65_536`) and `NIC_FLAG_GSO <-> gso_mss != 0`.
pub fn nic_frame_meta_from_header(
    header: &VirtNicFrameHeader,
    is_egress: bool,
) -> Result<NicFrameMeta, ShmNicError> {
    let mut flags: u16 = 0;
    if header.flags.contains(NicFrameFlags::CSUM_TX_PARTIAL) {
        flags |= NIC_FLAG_TX_CSUM;
    }
    if header.flags.contains(NicFrameFlags::CSUM_RX_VERIFIED) {
        flags |= NIC_FLAG_RX_CSUM;
    }
    if header.flags.is_gso() || header.gso_mss > 0 {
        flags |= NIC_FLAG_GSO;
    }
    if header.flags.contains(NicFrameFlags::DEDICATED_INGRESS) {
        flags |= NIC_FLAG_DEDICATED_INGRESS;
    }
    if header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
        flags |= NIC_FLAG_CONTROL_ENDPOINT;
    }
    if is_egress {
        flags |= NIC_FLAG_EGRESS;
    }

    let meta = NicFrameMeta::new(flags, header.gso_mss, header.payload_len);
    meta.validate()?;
    Ok(meta)
}

/// Convert a [`NicFrame`] to an interoperable [`rvisor_ring::NicFrameMeta`].
pub fn nic_frame_to_meta(frame: &NicFrame, is_egress: bool) -> Result<NicFrameMeta, ShmNicError> {
    let mut hdr = frame.header;
    hdr.payload_len = u32::try_from(frame.payload.len())
        .map_err(|_| ShmNicError::InvalidFrame(NicError::PayloadTooLarge(frame.payload.len())))?;
    nic_frame_meta_from_header(&hdr, is_egress)
}

/// Construct a [`NicFrame`] from a validated [`rvisor_ring::NicFrameMeta`] and raw IP packet bytes.
///
/// When `NIC_FLAG_GSO` is set, inspects the packet's IP version nibble (`6` -> `GSO_TCP_V6`,
/// otherwise `GSO_TCP_V4`) so downstream GSO segmentation handles IPv4 and IPv6 seamlessly.
pub fn nic_frame_from_meta(meta: NicFrameMeta, payload: Vec<u8>) -> Result<NicFrame, ShmNicError> {
    meta.validate()?;
    if payload.len() != meta.payload_len as usize {
        return Err(ShmNicError::Ring(RingError::Protocol(
            "NicFrameMeta payload_len does not match payload bytes",
        )));
    }
    let header = virt_header_from_meta(meta, &payload);
    Ok(NicFrame { header, payload })
}

#[inline]
fn virt_header_from_meta(meta: NicFrameMeta, payload: &[u8]) -> VirtNicFrameHeader {
    let mut flags = NicFrameFlags::NORMAL;
    if (meta.flags & NIC_FLAG_TX_CSUM) != 0 {
        flags = flags.union(NicFrameFlags::CSUM_TX_PARTIAL);
    }
    if (meta.flags & NIC_FLAG_RX_CSUM) != 0 {
        flags = flags.union(NicFrameFlags::CSUM_RX_VERIFIED);
    }
    if (meta.flags & NIC_FLAG_GSO) != 0 {
        let is_v6 = payload.first().is_some_and(|b| (b >> 4) == 6);
        flags = flags.union(if is_v6 {
            NicFrameFlags::GSO_TCP_V6
        } else {
            NicFrameFlags::GSO_TCP_V4
        });
    }
    if (meta.flags & NIC_FLAG_DEDICATED_INGRESS) != 0 {
        flags = flags.union(NicFrameFlags::DEDICATED_INGRESS);
    }
    if (meta.flags & NIC_FLAG_CONTROL_ENDPOINT) != 0 {
        flags = flags.union(NicFrameFlags::CONTROL_ENDPOINT);
    }
    VirtNicFrameHeader::new(flags, meta.payload_len, meta.gso_mss)
}

/// Encode `frame` (stamping `seq` and `payload_len`) into reusable buffer `dst` using the canonical
/// 32-byte [`VirtNicFrameHeader`] wire layout.
pub fn encode_shm_frame_into(
    frame: &NicFrame,
    seq: u64,
    dst: &mut Vec<u8>,
) -> Result<(), ShmNicError> {
    if !is_supported_nic_version(frame.header.version) {
        return Err(ShmNicError::InvalidFrame(NicError::UnsupportedVersion(
            frame.header.version,
        )));
    }
    if frame.payload.len() > MAX_NIC_PAYLOAD_LEN {
        return Err(ShmNicError::InvalidFrame(NicError::PayloadTooLarge(
            frame.payload.len(),
        )));
    }
    let mut hdr = frame.header;
    hdr.payload_len = frame.payload.len() as u32;
    hdr.seq = seq;
    let hdr_bytes = hdr.encode()?;

    dst.clear();
    let total = VirtNicFrameHeader::WIRE_LEN + frame.payload.len();
    dst.reserve(total);
    dst.extend_from_slice(&hdr_bytes);
    dst.extend_from_slice(&frame.payload);
    Ok(())
}

/// Encode `frame` (stamping `seq` and `payload_len`) into a newly allocated wire buffer.
pub fn encode_shm_frame(frame: &NicFrame, seq: u64) -> Result<Vec<u8>, ShmNicError> {
    let mut out = Vec::with_capacity(VirtNicFrameHeader::WIRE_LEN + frame.payload.len());
    encode_shm_frame_into(frame, seq, &mut out)?;
    Ok(out)
}

/// Decode a single shared-memory ring message into `(VirtNicFrameHeader, payload_slice)` without
/// allocating.
///
/// Accepts both canonical [`VirtNicFrameHeader`] (`"RVNC"`) frames and [`NicFrameMeta`] frames,
/// enforcing exact message length and rejecting any malformed, truncated, trailing-garbage, or
/// oversized payload cleanly.
pub fn decode_shm_frame_ref(raw: &[u8]) -> Result<(VirtNicFrameHeader, &[u8]), ShmNicError> {
    if raw.len() >= 4 && raw[0..4] == NIC_FRAME_MAGIC {
        let header = VirtNicFrameHeader::decode(raw)?;
        let expected = VirtNicFrameHeader::WIRE_LEN + (header.payload_len as usize);
        if raw.len() < expected {
            return Err(ShmNicError::InvalidFrame(NicError::BufferTooShort {
                expected,
                actual: raw.len(),
            }));
        }
        if raw.len() > expected {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "VirtNicFrameHeader frame contains trailing bytes beyond payload_len",
            )));
        }
        return Ok((header, &raw[VirtNicFrameHeader::WIRE_LEN..expected]));
    }

    if raw.len() >= NIC_FRAME_META_LEN {
        let ver = u16::from_le_bytes([raw[0], raw[1]]);
        if (MIN_NIC_FRAME_META_VERSION..=NIC_FRAME_META_VERSION).contains(&ver) {
            let (meta, payload) = NicFrameMeta::decode_frame(raw)?;
            let header = virt_header_from_meta(meta, payload);
            return Ok((header, payload));
        }
    }

    if raw.len() < 4 {
        return Err(ShmNicError::InvalidFrame(NicError::BufferTooShort {
            expected: NIC_FRAME_META_LEN,
            actual: raw.len(),
        }));
    }
    let magic: [u8; 4] = [raw[0], raw[1], raw[2], raw[3]];
    Err(ShmNicError::InvalidFrame(NicError::InvalidMagic(magic)))
}

/// Decode a single shared-memory ring message into an owned [`NicFrame`].
pub fn decode_shm_frame(raw: &[u8]) -> Result<NicFrame, ShmNicError> {
    let (header, payload) = decode_shm_frame_ref(raw)?;
    Ok(NicFrame {
        header,
        payload: payload.to_vec(),
    })
}

fn validate_nic_ring_config(cfg: &RingConfig) -> Result<(), ShmNicError> {
    cfg.validate()?;
    if (cfg.max_msg_len as usize) < VirtNicFrameHeader::WIRE_LEN {
        return Err(ShmNicError::InvalidConfig(
            "NIC ring max_msg_len must be at least VirtNicFrameHeader::WIRE_LEN (32 bytes)",
        ));
    }
    Ok(())
}

fn validate_nic_pair_config(cfg: &RingPairConfig) -> Result<(), ShmNicError> {
    validate_nic_ring_config(&cfg.req)?;
    validate_nic_ring_config(&cfg.resp)?;
    Ok(())
}

fn map_shm_err_to_nic_err(err: ShmNicError) -> NicError {
    match err {
        ShmNicError::InvalidFrame(e) => e,
        ShmNicError::Ring(RingError::Full) => NicError::RingFull,
        ShmNicError::Ring(RingError::MessageTooLarge { len, .. }) => {
            NicError::PayloadTooLarge(len.saturating_sub(VirtNicFrameHeader::WIRE_LEN))
        }
        ShmNicError::Ring(RingError::Io(e)) => NicError::Io(e),
        ShmNicError::Ring(other) => NicError::Io(io::Error::other(other.to_string())),
        ShmNicError::InvalidConfig(msg) => {
            NicError::Io(io::Error::new(io::ErrorKind::InvalidInput, msg))
        }
    }
}

// ============================================================================
// Switch-Side `SharedMemNicPort` (implements `NicPort`)
// ============================================================================

/// Snapshot of counters maintained by [`SharedMemNicPort`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SharedMemNicStats {
    /// Total RX frames successfully pushed to the warden ring.
    pub rx_enqueued_frames: u64,
    /// Total RX frames rejected/dropped (ring full, oversized, invalid, or closed).
    pub rx_dropped_frames: u64,
    /// Total valid TX frames dequeued from the warden ring.
    pub tx_dequeued_frames: u64,
    /// Total malformed TX frames safely dropped without panicking.
    pub malformed_tx_frames: u64,
    /// Total underlying ring corruption/protocol errors observed.
    pub ring_errors: u64,
}

struct RxProducerState {
    producer: RingProducer,
    scratch: Vec<u8>,
    next_seq: u64,
    drained_up_to: u64,
}

struct TxConsumerState {
    consumer: RingConsumer,
    scratch: Vec<u8>,
}

/// Switch-side shared-memory virtual NIC port implementing [`NicPort`].
///
/// Direction mapping:
/// - **RX** (Switch -> Warden): backed by `rvisor_ring::RingProducer` (`to_warden`).
///   - [`NicPort::rx_producer_idx`] returns the exact monotonic ring byte offset (`head`).
///   - [`NicPort::drain_rx_from`] uses [`RingProducer::drain_unconsumed_from`] to extract every
///     unconsumed frame after the frozen warden's published `rx_consumer_idx` byte offset.
/// - **TX** (Warden -> Switch): backed by `rvisor_ring::RingConsumer` (`from_warden`).
///
/// Separate per-direction locks keep TX dequeue and RX enqueue free of cross-direction contention
/// while satisfying `NicPort: Send + Sync`.
pub struct SharedMemNicPort {
    to_warden: Mutex<RxProducerState>,
    from_warden: Mutex<TxConsumerState>,
    fd_sock: OwnedFd,
    rx_wake_raw_fd: RawFd,
    tx_wake_raw_fd: RawFd,
    rx_capacity: u32,
    rx_max_msg_len: u32,
    tx_capacity: u32,
    tx_max_msg_len: u32,
    published_rx_consumer_idx: AtomicU64,
    rx_enqueued_frames: AtomicU64,
    rx_dropped_frames: AtomicU64,
    tx_dequeued_frames: AtomicU64,
    malformed_tx_frames: AtomicU64,
    ring_errors: AtomicU64,
}

impl fmt::Debug for SharedMemNicPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedMemNicPort")
            .field("rx_capacity", &self.rx_capacity)
            .field("rx_max_msg_len", &self.rx_max_msg_len)
            .field("tx_capacity", &self.tx_capacity)
            .field("tx_max_msg_len", &self.tx_max_msg_len)
            .field("rx_wake_raw_fd", &self.rx_wake_raw_fd)
            .field("tx_wake_raw_fd", &self.tx_wake_raw_fd)
            .finish()
    }
}

impl SharedMemNicPort {
    /// Create a locally paired `(SharedMemNicPort, WardenShmNicHandle)` using
    /// [`default_shm_nic_pair_config`] (512 KiB per direction, full 64 KiB TCP GSO + IPv6/TCP
    /// header headroom).
    pub fn pair() -> Result<(Self, WardenShmNicHandle), ShmNicError> {
        Self::pair_with_config(default_shm_nic_pair_config())
    }

    /// Create a locally paired `(SharedMemNicPort, WardenShmNicHandle)` using symmetric
    /// [`RingConfig`] for both RX and TX directions.
    pub fn pair_with_ring_config(
        cfg: RingConfig,
    ) -> Result<(Self, WardenShmNicHandle), ShmNicError> {
        Self::pair_with_config(RingPairConfig::symmetric(cfg))
    }

    /// Create a locally paired `(SharedMemNicPort, WardenShmNicHandle)` with custom directional
    /// ring configuration (`req` = switch -> warden RX, `resp` = warden -> switch TX).
    pub fn pair_with_config(
        cfg: RingPairConfig,
    ) -> Result<(Self, WardenShmNicHandle), ShmNicError> {
        validate_nic_pair_config(&cfg)?;
        let (switch_ep, warden_ep) = RingPair::create(cfg)?;
        Ok((
            Self::from_endpoint(switch_ep),
            WardenShmNicHandle::from_endpoint(warden_ep),
        ))
    }

    /// Create the shared-memory NIC ring pair and send the warden's 6 file descriptors over a
    /// connected Unix domain socket (`SCM_RIGHTS`) using [`default_shm_nic_pair_config`].
    ///
    /// Pair on the warden process with [`WardenShmNicHandle::attach_from_peer_default`] or
    /// [`WardenShmNicHandle::attach_from_peer`].
    pub fn send_to_peer_default(sock: impl AsFd) -> Result<Self, ShmNicError> {
        Self::send_to_peer(sock, default_shm_nic_pair_config())
    }

    /// Create the shared-memory NIC ring pair with custom `cfg` and transfer the warden's
    /// descriptors over `sock` via [`RingPair::send_to_peer`].
    pub fn send_to_peer(sock: impl AsFd, cfg: RingPairConfig) -> Result<Self, ShmNicError> {
        validate_nic_pair_config(&cfg)?;
        let switch_ep = RingPair::send_to_peer(sock, cfg)?;
        Ok(Self::from_endpoint(switch_ep))
    }

    /// Wrap an already-established switch-side [`RingEndpoint`] (`tx` = switch -> warden RX,
    /// `rx` = warden -> switch TX).
    pub fn from_endpoint(endpoint: RingEndpoint) -> Self {
        let (to_warden, from_warden, fd_sock) = endpoint.split();
        let rx_wake_raw_fd = to_warden.wake_raw_fd();
        let tx_wake_raw_fd = from_warden.wake_raw_fd();
        let rx_capacity = to_warden.capacity();
        let rx_max_msg_len = to_warden.max_msg_len();
        let tx_capacity = from_warden.capacity();
        let tx_max_msg_len = from_warden.max_msg_len();

        Self {
            to_warden: Mutex::new(RxProducerState {
                producer: to_warden,
                scratch: Vec::new(),
                next_seq: 0,
                drained_up_to: 0,
            }),
            from_warden: Mutex::new(TxConsumerState {
                consumer: from_warden,
                scratch: Vec::new(),
            }),
            fd_sock,
            rx_wake_raw_fd,
            tx_wake_raw_fd,
            rx_capacity,
            rx_max_msg_len,
            tx_capacity,
            tx_max_msg_len,
            published_rx_consumer_idx: AtomicU64::new(0),
            rx_enqueued_frames: AtomicU64::new(0),
            rx_dropped_frames: AtomicU64::new(0),
            tx_dequeued_frames: AtomicU64::new(0),
            malformed_tx_frames: AtomicU64::new(0),
            ring_errors: AtomicU64::new(0),
        }
    }

    /// Query kernel-authenticated peer credentials (`SO_PEERCRED` on Linux) on the companion Unix
    /// domain socket.
    pub fn peer_cred(&self) -> Result<PeerCred, ShmNicError> {
        Ok(peer_cred(self.fd_sock.as_fd())?)
    }

    /// Return a borrowed view of the companion Unix domain socket.
    pub fn fd_sock(&self) -> BorrowedFd<'_> {
        self.fd_sock.as_fd()
    }

    /// Return the raw file descriptor of the companion Unix domain socket.
    pub fn fd_sock_raw_fd(&self) -> RawFd {
        self.fd_sock.as_raw_fd()
    }

    /// Return the pollable `eventfd` / wakeup raw fd for the **sandbox RX** ring (signaled by the
    /// warden when RX ring space frees up or the warden closes).
    pub const fn rx_wake_raw_fd(&self) -> RawFd {
        self.rx_wake_raw_fd
    }

    /// Return the pollable `eventfd` / wakeup raw fd for the **sandbox TX** ring (signaled by the
    /// warden when outbound TX frames arrive or the warden closes).
    pub const fn tx_wake_raw_fd(&self) -> RawFd {
        self.tx_wake_raw_fd
    }

    /// Arm external `poll`/`epoll` wakeup notifications for incoming TX frames on
    /// [`Self::tx_wake_raw_fd`].
    pub fn arm_tx_wakeup(&self) -> Result<bool, ShmNicError> {
        let state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        Ok(state.consumer.arm_wakeup()?)
    }

    /// Disarm TX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_tx_wakeup(&self) -> Result<(), ShmNicError> {
        let state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        Ok(state.consumer.disarm_wakeup()?)
    }

    /// Arm external `poll`/`epoll` wakeup notifications for RX backpressure relief on
    /// [`Self::rx_wake_raw_fd`].
    pub fn arm_rx_wakeup(&self, min_free_bytes: usize) -> Result<bool, ShmNicError> {
        let state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        Ok(state.producer.arm_wakeup(min_free_bytes)?)
    }

    /// Disarm RX backpressure wakeup notifications and drain any pending wakeup event.
    pub fn disarm_rx_wakeup(&self) -> Result<(), ShmNicError> {
        let state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        Ok(state.producer.disarm_wakeup()?)
    }

    /// Configure adaptive busy-spin iterations before sleeping in `poll(2)` on blocking calls.
    pub fn set_spin_iters(&self, spin_iters: u32) {
        {
            let mut rx = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
            rx.producer.set_spin_iters(spin_iters);
        }
        {
            let mut tx = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
            tx.consumer.set_spin_iters(spin_iters);
        }
    }

    /// Capacity (bytes) of the RX (switch -> warden) ring.
    pub const fn rx_capacity(&self) -> u32 {
        self.rx_capacity
    }

    /// Maximum wire message length (bytes) of the RX (switch -> warden) ring.
    pub const fn rx_max_msg_len(&self) -> u32 {
        self.rx_max_msg_len
    }

    /// Capacity (bytes) of the TX (warden -> switch) ring.
    pub const fn tx_capacity(&self) -> u32 {
        self.tx_capacity
    }

    /// Maximum wire message length (bytes) of the TX (warden -> switch) ring.
    pub const fn tx_max_msg_len(&self) -> u32 {
        self.tx_max_msg_len
    }

    /// Non-blocking single-frame push on the RX (switch -> warden) ring.
    ///
    /// Returns the RX ring byte cursor immediately BEFORE pushing this frame.
    pub fn try_send(&self, frame: &NicFrame) -> Result<u64, ShmNicError> {
        let mut state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let RxProducerState {
            producer,
            scratch,
            next_seq,
            ..
        } = &mut *state;

        let before = producer.producer_idx();
        let seq = *next_seq;
        if let Err(err) = encode_shm_frame_into(frame, seq, scratch) {
            self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
        match producer.try_push(scratch) {
            Ok(()) => {
                *next_seq = seq.wrapping_add(1);
                self.rx_enqueued_frames.fetch_add(1, Ordering::Relaxed);
                Ok(before)
            }
            Err(err) => {
                self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Blocking single-frame push on the RX (switch -> warden) ring using adaptive spin + `eventfd`
    /// wakeup up to `timeout`.
    ///
    /// Returns the RX ring byte cursor immediately BEFORE pushing this frame.
    pub fn send_blocking(
        &self,
        frame: &NicFrame,
        timeout: Option<Duration>,
    ) -> Result<u64, ShmNicError> {
        let mut state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let RxProducerState {
            producer,
            scratch,
            next_seq,
            ..
        } = &mut *state;

        let before = producer.producer_idx();
        let seq = *next_seq;
        if let Err(err) = encode_shm_frame_into(frame, seq, scratch) {
            self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
        match producer.push_blocking(scratch, timeout) {
            Ok(()) => {
                *next_seq = seq.wrapping_add(1);
                self.rx_enqueued_frames.fetch_add(1, Ordering::Relaxed);
                Ok(before)
            }
            Err(err) => {
                self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Non-blocking single-frame pop from the TX (warden -> switch) ring.
    pub fn try_recv(&self) -> Result<NicFrame, ShmNicError> {
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState { consumer, scratch } = &mut *state;
        match consumer.try_pop(scratch) {
            Ok(_) => match decode_shm_frame(scratch) {
                Ok(frame) => {
                    self.tx_dequeued_frames.fetch_add(1, Ordering::Relaxed);
                    Ok(frame)
                }
                Err(err) => {
                    self.malformed_tx_frames.fetch_add(1, Ordering::Relaxed);
                    Err(err)
                }
            },
            Err(err) => {
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Blocking single-frame pop from the TX (warden -> switch) ring using adaptive spin +
    /// `eventfd` wakeup up to `timeout`.
    pub fn recv_blocking(&self, timeout: Option<Duration>) -> Result<NicFrame, ShmNicError> {
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState { consumer, scratch } = &mut *state;
        match consumer.pop_blocking(scratch, timeout) {
            Ok(_) => match decode_shm_frame(scratch) {
                Ok(frame) => {
                    self.tx_dequeued_frames.fetch_add(1, Ordering::Relaxed);
                    Ok(frame)
                }
                Err(err) => {
                    self.malformed_tx_frames.fetch_add(1, Ordering::Relaxed);
                    Err(err)
                }
            },
            Err(err) => {
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Zero-allocation non-blocking pop from the TX (warden -> switch) ring copying packet payload
    /// bytes into caller-provided `payload_out` and returning the decoded [`VirtNicFrameHeader`].
    pub fn try_recv_into(
        &self,
        payload_out: &mut Vec<u8>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState { consumer, scratch } = &mut *state;
        match consumer.try_pop(scratch) {
            Ok(_) => match decode_shm_frame_ref(scratch) {
                Ok((header, payload)) => {
                    payload_out.clear();
                    payload_out.extend_from_slice(payload);
                    self.tx_dequeued_frames.fetch_add(1, Ordering::Relaxed);
                    Ok(header)
                }
                Err(err) => {
                    self.malformed_tx_frames.fetch_add(1, Ordering::Relaxed);
                    Err(err)
                }
            },
            Err(err) => {
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Zero-allocation blocking pop from the TX (warden -> switch) ring using adaptive spin +
    /// `eventfd` wakeup up to `timeout`, copying payload bytes into `payload_out`.
    pub fn recv_blocking_into(
        &self,
        payload_out: &mut Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState { consumer, scratch } = &mut *state;
        match consumer.pop_blocking(scratch, timeout) {
            Ok(_) => match decode_shm_frame_ref(scratch) {
                Ok((header, payload)) => {
                    payload_out.clear();
                    payload_out.extend_from_slice(payload);
                    self.tx_dequeued_frames.fetch_add(1, Ordering::Relaxed);
                    Ok(header)
                }
                Err(err) => {
                    self.malformed_tx_frames.fetch_add(1, Ordering::Relaxed);
                    Err(err)
                }
            },
            Err(err) => {
                if err.is_corrupted() {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                }
                Err(ShmNicError::Ring(err))
            }
        }
    }

    /// Drain all unconsumed RX frames starting from the frozen warden's exact byte cursor
    /// `consumer_idx` (`WardenShmNicHandle::rx_consumer_idx()`), returning them in exact order and
    /// advancing the switch's drain watermark so repeated calls never double-deliver.
    ///
    /// Returns an error if `consumer_idx` is unaligned, exceeds `rx_producer_idx()`, is behind the
    /// last observed consumer tail, or if any frame fails integrity validation.
    pub fn drain_rx_from_checked(&self, consumer_idx: u64) -> Result<Vec<NicFrame>, ShmNicError> {
        let mut state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let prod = state.producer.producer_idx();

        if !consumer_idx.is_multiple_of(FRAME_ALIGN as u64) {
            self.ring_errors.fetch_add(1, Ordering::Relaxed);
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "consumer_idx is not frame-aligned",
            )));
        }
        if consumer_idx > prod {
            self.ring_errors.fetch_add(1, Ordering::Relaxed);
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "consumer_idx exceeds producer_idx",
            )));
        }

        let effective_start = consumer_idx.max(state.drained_up_to);
        let raw_frames = match state.producer.drain_unconsumed_from(effective_start) {
            Ok(frames) => frames,
            Err(err) => {
                self.ring_errors.fetch_add(1, Ordering::Relaxed);
                return Err(ShmNicError::Ring(err));
            }
        };

        let mut decoded = Vec::with_capacity(raw_frames.len());
        for raw in raw_frames {
            decoded.push(decode_shm_frame(&raw)?);
        }

        state.drained_up_to = prod;
        self.published_rx_consumer_idx
            .fetch_max(prod, Ordering::AcqRel);
        Ok(decoded)
    }

    /// Read-only inspection of unconsumed RX frames in `[consumer_idx, rx_producer_idx())` via
    /// [`RingProducer::drain_unconsumed_from`] without advancing the switch's drain watermark.
    pub fn peek_unconsumed_rx_from(&self, consumer_idx: u64) -> Result<Vec<NicFrame>, ShmNicError> {
        let state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let raw_frames = state.producer.drain_unconsumed_from(consumer_idx)?;
        let mut decoded = Vec::with_capacity(raw_frames.len());
        for raw in raw_frames {
            decoded.push(decode_shm_frame(&raw)?);
        }
        Ok(decoded)
    }

    /// Close both underlying shared-memory rings, waking any peer blocked on either direction.
    pub fn close(&self) {
        {
            let rx = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
            rx.producer.close();
        }
        {
            let tx = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
            tx.consumer.close();
        }
    }

    /// Returns `true` if either direction of the ring pair is closed.
    pub fn is_closed(&self) -> bool {
        let rx_closed = self
            .to_warden
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .producer
            .is_closed();
        let tx_closed = self
            .from_warden
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .consumer
            .is_closed();
        rx_closed || tx_closed
    }

    /// Snapshot of switch-side ring counters.
    pub fn stats(&self) -> SharedMemNicStats {
        SharedMemNicStats {
            rx_enqueued_frames: self.rx_enqueued_frames.load(Ordering::Relaxed),
            rx_dropped_frames: self.rx_dropped_frames.load(Ordering::Relaxed),
            tx_dequeued_frames: self.tx_dequeued_frames.load(Ordering::Relaxed),
            malformed_tx_frames: self.malformed_tx_frames.load(Ordering::Relaxed),
            ring_errors: self.ring_errors.load(Ordering::Relaxed),
        }
    }
}

impl NicPort for SharedMemNicPort {
    fn tx_dequeue_batch(&self, out: &mut Vec<NicFrame>, max: usize) -> usize {
        if max == 0 {
            return 0;
        }
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState { consumer, scratch } = &mut *state;

        let mut popped = 0usize;
        let mut malformed = 0u64;
        // Cap total pops to `max` so a hostile peer flooding malformed frames cannot spin forever.
        for _ in 0..max {
            match consumer.try_pop(scratch) {
                Ok(_) => match decode_shm_frame(scratch) {
                    Ok(frame) => {
                        out.push(frame);
                        popped += 1;
                    }
                    Err(_) => {
                        malformed += 1;
                    }
                },
                Err(RingError::Empty | RingError::Closed) => break,
                Err(_) => {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
        if popped > 0 {
            self.tx_dequeued_frames
                .fetch_add(popped as u64, Ordering::Relaxed);
        }
        if malformed > 0 {
            self.malformed_tx_frames
                .fetch_add(malformed, Ordering::Relaxed);
        }
        popped
    }

    fn rx_enqueue_batch(&self, frames: &[NicFrame]) -> usize {
        if frames.is_empty() {
            return 0;
        }
        let mut state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let RxProducerState {
            producer,
            scratch,
            next_seq,
            ..
        } = &mut *state;

        let mut accepted = 0usize;
        for frame in frames {
            let seq = *next_seq;
            if encode_shm_frame_into(frame, seq, scratch).is_err() {
                break;
            }
            match producer.try_push(scratch) {
                Ok(()) => {
                    *next_seq = seq.wrapping_add(1);
                    accepted += 1;
                }
                Err(err) => {
                    if err.is_corrupted() {
                        self.ring_errors.fetch_add(1, Ordering::Relaxed);
                    }
                    break;
                }
            }
        }
        if accepted > 0 {
            self.rx_enqueued_frames
                .fetch_add(accepted as u64, Ordering::Relaxed);
        }
        let dropped = frames.len() - accepted;
        if dropped > 0 {
            self.rx_dropped_frames
                .fetch_add(dropped as u64, Ordering::Relaxed);
        }
        accepted
    }

    fn rx_enqueue(&self, frame: NicFrame) -> Result<u64, NicError> {
        self.try_send(&frame).map_err(map_shm_err_to_nic_err)
    }

    fn rx_consumer_idx(&self) -> u64 {
        self.published_rx_consumer_idx.load(Ordering::Acquire)
    }

    fn rx_producer_idx(&self) -> u64 {
        self.to_warden
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .producer
            .producer_idx()
    }

    fn publish_rx_consumer_idx(&self, consumer_idx: u64) {
        let prod = self.rx_producer_idx();
        let clamped = consumer_idx.min(prod);
        self.published_rx_consumer_idx
            .fetch_max(clamped, Ordering::AcqRel);
    }

    fn drain_rx_from(&self, consumer_idx: u64) -> Vec<NicFrame> {
        self.drain_rx_from_checked(consumer_idx).unwrap_or_default()
    }
}

// ============================================================================
// Warden-Side `WardenShmNicHandle` + Split Halves + Blue-Green Standby Seam
// ============================================================================

/// Cloned file descriptors for zero-downtime blue-green warden standby attachment (Hazard S:D11.1).
///
/// Created by [`WardenShmNicHandle::try_clone_handover_fds`] without mutating `head`, `tail`, or
/// peer state bits. Pass to [`WardenShmNicHandle::attach_standby`] to create a read-only
/// [`StandbyWardenShmNic`].
#[derive(Debug)]
pub struct WardenShmHandoverFds {
    /// Shared-memory backing fd for the warden TX (warden -> switch) ring.
    pub tx_shm_fd: OwnedFd,
    /// Producer wakeup-receive fd for the warden TX ring.
    pub tx_wake_rx_fd: OwnedFd,
    /// Consumer wakeup-send fd for the warden TX ring.
    pub tx_wake_tx_fd: OwnedFd,
    /// Shared-memory backing fd for the warden RX (switch -> warden) ring.
    pub rx_shm_fd: OwnedFd,
    /// Consumer wakeup-receive fd for the warden RX ring.
    pub rx_wake_rx_fd: OwnedFd,
    /// Producer wakeup-send fd for the warden RX ring.
    pub rx_wake_tx_fd: OwnedFd,
    /// Cloned companion Unix domain socket connected to the worker switch.
    pub fd_sock: OwnedFd,
}

/// Exclusive TX half of a split [`WardenShmNicHandle`] (`Send`, zero locks).
#[derive(Debug)]
pub struct WardenShmTx {
    tx: RingProducer,
    scratch: Vec<u8>,
    next_seq: u64,
}

impl WardenShmTx {
    /// Non-blocking send of one [`NicFrame`] from the warden to the switch.
    ///
    /// Returns the monotonic TX frame sequence stamped into `header.seq`.
    pub fn tx_send(&mut self, frame: &NicFrame) -> Result<u64, ShmNicError> {
        let seq = self.next_seq;
        encode_shm_frame_into(frame, seq, &mut self.scratch)?;
        self.tx.try_push(&self.scratch)?;
        self.next_seq = seq.wrapping_add(1);
        Ok(seq)
    }

    /// Non-blocking send of a raw packet framed with [`rvisor_ring::NicFrameMeta`].
    pub fn tx_send_meta(&mut self, meta: NicFrameMeta, packet: &[u8]) -> Result<(), ShmNicError> {
        if packet.len() != meta.payload_len as usize {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "NicFrameMeta payload_len does not match packet length",
            )));
        }
        let hdr = meta.encode()?;
        self.scratch.clear();
        self.scratch.reserve(NIC_FRAME_META_LEN + packet.len());
        self.scratch.extend_from_slice(&hdr);
        self.scratch.extend_from_slice(packet);
        self.tx.try_push(&self.scratch)?;
        Ok(())
    }

    /// Non-blocking batch send from the warden to the switch.
    ///
    /// Returns `Ok(n)` (`n >= 1`) when at least one frame was pushed, `Ok(0)` for an empty slice,
    /// or `Err(_)` if the very first frame could not be pushed.
    pub fn tx_send_batch(&mut self, frames: &[NicFrame]) -> Result<usize, ShmNicError> {
        if frames.is_empty() {
            return Ok(0);
        }
        let mut pushed = 0usize;
        for frame in frames {
            match self.tx_send(frame) {
                Ok(_) => pushed += 1,
                Err(err) if pushed > 0 && err.is_would_block() => break,
                Err(err) => {
                    if pushed > 0 {
                        return Ok(pushed);
                    }
                    return Err(err);
                }
            }
        }
        Ok(pushed)
    }

    /// Blocking send of one [`NicFrame`] using adaptive spin + `eventfd` wakeup up to `timeout`.
    pub fn send_blocking(
        &mut self,
        frame: &NicFrame,
        timeout: Option<Duration>,
    ) -> Result<u64, ShmNicError> {
        let seq = self.next_seq;
        encode_shm_frame_into(frame, seq, &mut self.scratch)?;
        self.tx.push_blocking(&self.scratch, timeout)?;
        self.next_seq = seq.wrapping_add(1);
        Ok(seq)
    }

    /// Monotonic TX ring byte offset (`head`).
    pub const fn tx_producer_idx(&self) -> u64 {
        self.tx.producer_idx()
    }

    /// Pollable `eventfd` / wakeup raw fd signaled when switch frees space in the TX ring.
    pub fn wake_raw_fd(&self) -> RawFd {
        self.tx.wake_raw_fd()
    }

    /// Borrowed view of the TX wakeup fd.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.tx.wake_fd()
    }

    /// Arm external `poll`/`epoll` backpressure wakeup notifications on [`Self::wake_raw_fd`].
    pub fn arm_wakeup(&self, min_free_bytes: usize) -> Result<bool, ShmNicError> {
        Ok(self.tx.arm_wakeup(min_free_bytes)?)
    }

    /// Disarm TX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_wakeup(&self) -> Result<(), ShmNicError> {
        Ok(self.tx.disarm_wakeup()?)
    }

    /// Configure adaptive busy-spin iterations for [`Self::send_blocking`].
    pub fn set_spin_iters(&mut self, spin_iters: u32) {
        self.tx.set_spin_iters(spin_iters);
    }

    /// TX ring capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.tx.capacity()
    }

    /// TX ring maximum wire message length in bytes.
    pub const fn max_msg_len(&self) -> u32 {
        self.tx.max_msg_len()
    }

    /// Close the TX ring and wake the switch.
    pub fn close(&self) {
        self.tx.close();
    }

    /// Returns `true` if either side closed the TX ring.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Exclusive RX half of a split [`WardenShmNicHandle`] (`Send`, zero locks).
#[derive(Debug)]
pub struct WardenShmRx {
    rx: RingConsumer,
    scratch: Vec<u8>,
}

impl WardenShmRx {
    /// Non-blocking pop of one [`NicFrame`] from the switch into an owned frame.
    pub fn try_recv(&mut self) -> Result<NicFrame, ShmNicError> {
        self.rx.try_pop(&mut self.scratch)?;
        decode_shm_frame(&self.scratch)
    }

    /// Zero-allocation non-blocking pop copying packet payload bytes into caller-provided
    /// `payload_out` and returning the decoded [`VirtNicFrameHeader`].
    pub fn try_recv_into(
        &mut self,
        payload_out: &mut Vec<u8>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        self.rx.try_pop(&mut self.scratch)?;
        let (header, payload) = decode_shm_frame_ref(&self.scratch)?;
        payload_out.clear();
        payload_out.extend_from_slice(payload);
        Ok(header)
    }

    /// Non-blocking batch receive of up to `max` frames from the switch.
    ///
    /// Returns `Ok(0)` when the ring is currently empty and still open. Returns
    /// `Err(ShmNicError::Ring(RingError::Closed))` only once all queued frames have been drained
    /// and the switch has closed.
    pub fn rx_recv_batch(
        &mut self,
        out: &mut Vec<NicFrame>,
        max: usize,
    ) -> Result<usize, ShmNicError> {
        if max == 0 {
            return Ok(0);
        }
        let mut popped = 0usize;
        while popped < max {
            match self.rx.try_pop(&mut self.scratch) {
                Ok(_) => {
                    let frame = decode_shm_frame(&self.scratch)?;
                    out.push(frame);
                    popped += 1;
                }
                Err(RingError::Empty) => break,
                Err(RingError::Closed) if popped > 0 => break,
                Err(err) => return Err(ShmNicError::Ring(err)),
            }
        }
        Ok(popped)
    }

    /// Blocking pop of one [`NicFrame`] using adaptive spin + `eventfd` wakeup up to `timeout`.
    pub fn recv_blocking(&mut self, timeout: Option<Duration>) -> Result<NicFrame, ShmNicError> {
        self.rx.pop_blocking(&mut self.scratch, timeout)?;
        decode_shm_frame(&self.scratch)
    }

    /// Zero-allocation blocking pop copying packet payload bytes into `payload_out`.
    pub fn recv_blocking_into(
        &mut self,
        payload_out: &mut Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        self.rx.pop_blocking(&mut self.scratch, timeout)?;
        let (header, payload) = decode_shm_frame_ref(&self.scratch)?;
        payload_out.clear();
        payload_out.extend_from_slice(payload);
        Ok(header)
    }

    /// Exact monotonic RX ring byte offset (`tail`) backed by [`RingConsumer::consumer_idx`].
    ///
    /// Publish this value when freezing the warden for live migration and pass it directly to
    /// [`crate::Switch::begin_move_out`] / [`SharedMemNicPort::drain_rx_from`].
    pub const fn rx_consumer_idx(&self) -> u64 {
        self.rx.consumer_idx()
    }

    /// Pollable `eventfd` / wakeup raw fd signaled when the switch enqueues RX frames.
    pub fn wake_raw_fd(&self) -> RawFd {
        self.rx.wake_raw_fd()
    }

    /// Borrowed view of the RX wakeup fd.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.rx.wake_fd()
    }

    /// Arm external `poll`/`epoll` wakeup notifications for incoming RX frames.
    pub fn arm_wakeup(&self) -> Result<bool, ShmNicError> {
        Ok(self.rx.arm_wakeup()?)
    }

    /// Disarm RX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_wakeup(&self) -> Result<(), ShmNicError> {
        Ok(self.rx.disarm_wakeup()?)
    }

    /// Configure adaptive busy-spin iterations for [`Self::recv_blocking`].
    pub fn set_spin_iters(&mut self, spin_iters: u32) {
        self.rx.set_spin_iters(spin_iters);
    }

    /// RX ring capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.rx.capacity()
    }

    /// RX ring maximum wire message length in bytes.
    pub const fn max_msg_len(&self) -> u32 {
        self.rx.max_msg_len()
    }

    /// Close the RX ring and wake the switch.
    pub fn close(&self) {
        self.rx.close();
    }

    /// Returns `true` if either side closed the RX ring.
    pub fn is_closed(&self) -> bool {
        self.rx.is_closed()
    }
}

/// Warden-side shared-memory virtual NIC handle paired with a [`SharedMemNicPort`].
///
/// Owns lock-free SPSC `tx: RingProducer` (warden -> switch) and `rx: RingConsumer`
/// (switch -> warden) endpoints plus the companion Unix domain socket for `SO_PEERCRED` and
/// `SCM_RIGHTS`. Use [`Self::split`] to drive TX and RX concurrently on separate threads.
#[derive(Debug)]
pub struct WardenShmNicHandle {
    tx: WardenShmTx,
    rx: WardenShmRx,
    fd_sock: OwnedFd,
}

impl WardenShmNicHandle {
    /// Attach to a switch-created shared-memory NIC ring pair over Unix domain socket `sock`
    /// (`SCM_RIGHTS` handshake via [`RingPair::attach_from_peer`]) with default adaptive spin.
    pub fn attach_from_peer_default(sock: impl AsFd) -> Result<Self, ShmNicError> {
        Self::attach_from_peer(sock, DEFAULT_SPIN_ITERS)
    }

    /// Attach to a switch-created shared-memory NIC ring pair over Unix domain socket `sock` with
    /// custom adaptive `spin_iters`.
    pub fn attach_from_peer(sock: impl AsFd, spin_iters: u32) -> Result<Self, ShmNicError> {
        let ep = RingPair::attach_from_peer(sock, spin_iters)?;
        if (ep.tx().max_msg_len() as usize) < VirtNicFrameHeader::WIRE_LEN
            || (ep.rx().max_msg_len() as usize) < VirtNicFrameHeader::WIRE_LEN
        {
            return Err(ShmNicError::InvalidConfig(
                "attached NIC ring max_msg_len is smaller than VirtNicFrameHeader::WIRE_LEN",
            ));
        }
        Ok(Self::from_endpoint(ep))
    }

    /// Wrap an already-attached warden-side [`RingEndpoint`] (`tx` = warden -> switch,
    /// `rx` = switch -> warden).
    pub fn from_endpoint(endpoint: RingEndpoint) -> Self {
        let (tx, rx, fd_sock) = endpoint.split();
        Self::from_parts(tx, rx, fd_sock)
    }

    /// Construct from raw `rvisor-ring` endpoints and companion socket.
    pub fn from_parts(tx: RingProducer, rx: RingConsumer, fd_sock: OwnedFd) -> Self {
        Self {
            tx: WardenShmTx {
                tx,
                scratch: Vec::new(),
                next_seq: 0,
            },
            rx: WardenShmRx {
                rx,
                scratch: Vec::new(),
            },
            fd_sock,
        }
    }

    /// Split into independent `(WardenShmTx, WardenShmRx, OwnedFd)` halves for concurrent
    /// multi-threaded TX and RX processing without locking.
    pub fn split(self) -> (WardenShmTx, WardenShmRx, OwnedFd) {
        (self.tx, self.rx, self.fd_sock)
    }

    /// Recombine previously split halves into a [`WardenShmNicHandle`].
    pub fn from_split(tx: WardenShmTx, rx: WardenShmRx, fd_sock: OwnedFd) -> Self {
        Self { tx, rx, fd_sock }
    }

    /// Query kernel-authenticated peer credentials (`SO_PEERCRED` on Linux) on the companion Unix
    /// domain socket.
    pub fn peer_cred(&self) -> Result<PeerCred, ShmNicError> {
        Ok(peer_cred(self.fd_sock.as_fd())?)
    }

    /// Return a borrowed view of the companion Unix domain socket.
    pub fn fd_sock(&self) -> BorrowedFd<'_> {
        self.fd_sock.as_fd()
    }

    /// Return the raw file descriptor of the companion Unix domain socket.
    pub fn fd_sock_raw_fd(&self) -> RawFd {
        self.fd_sock.as_raw_fd()
    }

    /// Return the pollable `eventfd` / wakeup raw fd for incoming RX frames (switch -> warden).
    pub fn rx_wake_raw_fd(&self) -> RawFd {
        self.rx.wake_raw_fd()
    }

    /// Return the pollable `eventfd` / wakeup raw fd for outgoing TX backpressure relief.
    pub fn tx_wake_raw_fd(&self) -> RawFd {
        self.tx.wake_raw_fd()
    }

    /// Borrowed view of the RX wakeup fd.
    pub fn rx_wake_fd(&self) -> BorrowedFd<'_> {
        self.rx.wake_fd()
    }

    /// Borrowed view of the TX wakeup fd.
    pub fn tx_wake_fd(&self) -> BorrowedFd<'_> {
        self.tx.wake_fd()
    }

    /// Arm external `poll`/`epoll` wakeup notifications for incoming RX frames.
    pub fn arm_rx_wakeup(&self) -> Result<bool, ShmNicError> {
        self.rx.arm_wakeup()
    }

    /// Disarm RX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_rx_wakeup(&self) -> Result<(), ShmNicError> {
        self.rx.disarm_wakeup()
    }

    /// Arm external `poll`/`epoll` wakeup notifications for TX backpressure relief.
    pub fn arm_tx_wakeup(&self, min_free_bytes: usize) -> Result<bool, ShmNicError> {
        self.tx.arm_wakeup(min_free_bytes)
    }

    /// Disarm TX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_tx_wakeup(&self) -> Result<(), ShmNicError> {
        self.tx.disarm_wakeup()
    }

    /// Configure adaptive busy-spin iterations on both TX and RX rings.
    pub fn set_spin_iters(&mut self, spin_iters: u32) {
        self.tx.set_spin_iters(spin_iters);
        self.rx.set_spin_iters(spin_iters);
    }

    /// Non-blocking send of one [`NicFrame`] to the switch.
    pub fn tx_send(&mut self, frame: &NicFrame) -> Result<u64, ShmNicError> {
        self.tx.tx_send(frame)
    }

    /// Non-blocking send of a packet framed with [`rvisor_ring::NicFrameMeta`].
    pub fn tx_send_meta(&mut self, meta: NicFrameMeta, packet: &[u8]) -> Result<(), ShmNicError> {
        self.tx.tx_send_meta(meta, packet)
    }

    /// Non-blocking batch send of frames to the switch.
    pub fn tx_send_batch(&mut self, frames: &[NicFrame]) -> Result<usize, ShmNicError> {
        self.tx.tx_send_batch(frames)
    }

    /// Blocking send of one [`NicFrame`] to the switch with adaptive spin + `eventfd` wakeup.
    pub fn send_blocking(
        &mut self,
        frame: &NicFrame,
        timeout: Option<Duration>,
    ) -> Result<u64, ShmNicError> {
        self.tx.send_blocking(frame, timeout)
    }

    /// Non-blocking receive of one [`NicFrame`] from the switch.
    pub fn try_recv(&mut self) -> Result<NicFrame, ShmNicError> {
        self.rx.try_recv()
    }

    /// Zero-allocation non-blocking receive copying payload into `payload_out`.
    pub fn try_recv_into(
        &mut self,
        payload_out: &mut Vec<u8>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        self.rx.try_recv_into(payload_out)
    }

    /// Non-blocking batch receive of up to `max` frames from the switch.
    pub fn rx_recv_batch(
        &mut self,
        out: &mut Vec<NicFrame>,
        max: usize,
    ) -> Result<usize, ShmNicError> {
        self.rx.rx_recv_batch(out, max)
    }

    /// Blocking receive of one [`NicFrame`] from the switch with adaptive spin + `eventfd` wakeup.
    pub fn recv_blocking(&mut self, timeout: Option<Duration>) -> Result<NicFrame, ShmNicError> {
        self.rx.recv_blocking(timeout)
    }

    /// Zero-allocation blocking receive copying payload into `payload_out`.
    pub fn recv_blocking_into(
        &mut self,
        payload_out: &mut Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<VirtNicFrameHeader, ShmNicError> {
        self.rx.recv_blocking_into(payload_out, timeout)
    }

    /// Exact monotonic RX ring byte offset (`tail`) backed by [`RingConsumer::consumer_idx`].
    ///
    /// Pass this exact value to [`crate::Switch::begin_move_out`] /
    /// [`SharedMemNicPort::drain_rx_from`] when freezing the warden during live migration so zero
    /// frames are dropped or double-delivered.
    pub const fn rx_consumer_idx(&self) -> u64 {
        self.rx.rx_consumer_idx()
    }

    /// Monotonic TX ring byte offset (`head`) backed by [`RingProducer::producer_idx`].
    pub const fn tx_producer_idx(&self) -> u64 {
        self.tx.tx_producer_idx()
    }

    /// TX ring capacity in bytes.
    pub const fn tx_capacity(&self) -> u32 {
        self.tx.capacity()
    }

    /// TX ring maximum wire message length in bytes.
    pub const fn tx_max_msg_len(&self) -> u32 {
        self.tx.max_msg_len()
    }

    /// RX ring capacity in bytes.
    pub const fn rx_capacity(&self) -> u32 {
        self.rx.capacity()
    }

    /// RX ring maximum wire message length in bytes.
    pub const fn rx_max_msg_len(&self) -> u32 {
        self.rx.max_msg_len()
    }

    /// Close both TX and RX rings, waking any blocked switch operations.
    pub fn close(&self) {
        self.tx.close();
        self.rx.close();
    }

    /// Returns `true` if either direction of the ring pair is closed.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed() || self.rx.is_closed()
    }

    // ------------------------------------------------------------------------
    // Blue-Green Warden Upgrade Standby Seam (Hazard S:D11.1)
    // ------------------------------------------------------------------------

    /// Clone all 7 descriptors (TX ring, RX ring, companion socket) for standby attachment
    /// WITHOUT modifying shared-memory `head`, `tail`, or peer state flags.
    pub fn try_clone_handover_fds(&self) -> Result<WardenShmHandoverFds, ShmNicError> {
        let (tx_shm_fd, tx_wake_rx_fd, tx_wake_tx_fd) = self.tx.tx.try_clone_handover_fds()?;
        let (rx_shm_fd, rx_wake_rx_fd, rx_wake_tx_fd) = self.rx.rx.try_clone_handover_fds()?;
        let fd_sock = self.fd_sock.try_clone()?;
        Ok(WardenShmHandoverFds {
            tx_shm_fd,
            tx_wake_rx_fd,
            tx_wake_tx_fd,
            rx_shm_fd,
            rx_wake_rx_fd,
            rx_wake_tx_fd,
            fd_sock,
        })
    }

    /// Send a blue-green standby handover bundle over Unix domain socket `sock` (`SCM_RIGHTS`)
    /// without disturbing the live ring pair.
    ///
    /// Pair on the standby warden process with [`Self::attach_standby_from_peer`].
    pub fn send_handover_to_standby(&self, sock: impl AsFd) -> Result<(), ShmNicError> {
        let fds = self.try_clone_handover_fds()?;
        let mut payload = [0u8; SHM_NIC_HANDOVER_LEN];
        payload[0..4].copy_from_slice(&SHM_NIC_HANDOVER_MAGIC);
        payload[4..6].copy_from_slice(&SHM_NIC_HANDOVER_VERSION.to_le_bytes());
        payload[6..8].copy_from_slice(&0u16.to_le_bytes());
        payload[8..12].copy_from_slice(&self.tx.capacity().to_le_bytes());
        payload[12..16].copy_from_slice(&self.tx.max_msg_len().to_le_bytes());
        payload[16..20].copy_from_slice(&self.rx.capacity().to_le_bytes());
        payload[20..24].copy_from_slice(&self.rx.max_msg_len().to_le_bytes());

        let borrowed = [
            fds.tx_shm_fd.as_fd(),
            fds.tx_wake_rx_fd.as_fd(),
            fds.tx_wake_tx_fd.as_fd(),
            fds.rx_shm_fd.as_fd(),
            fds.rx_wake_rx_fd.as_fd(),
            fds.rx_wake_tx_fd.as_fd(),
            fds.fd_sock.as_fd(),
        ];
        send_all_fds(sock, &payload, &borrowed)?;
        Ok(())
    }

    /// Attach a standby warden handle to a live ring pair WITHOUT mutating `head`, `tail`, or peer
    /// state bits (Hazard S:D11.1).
    ///
    /// Dropping the returned [`StandbyWardenShmNic`] before [`StandbyWardenShmNic::commit`] leaves
    /// the active warden's rings completely untouched.
    pub fn attach_standby(
        fds: WardenShmHandoverFds,
        spin_iters: u32,
    ) -> Result<StandbyWardenShmNic, ShmNicError> {
        let tx = RingProducer::attach_standby(
            fds.tx_shm_fd,
            fds.tx_wake_rx_fd,
            fds.tx_wake_tx_fd,
            spin_iters,
        )?;
        let rx = RingConsumer::attach_standby(
            fds.rx_shm_fd,
            fds.rx_wake_rx_fd,
            fds.rx_wake_tx_fd,
            spin_iters,
        )?;
        Ok(StandbyWardenShmNic {
            tx,
            rx,
            fd_sock: fds.fd_sock,
        })
    }

    /// Receive a blue-green standby handover bundle over Unix domain socket `sock` (`SCM_RIGHTS`)
    /// and attach in read-only standby mode without mutating `head`, `tail`, or peer state bits.
    pub fn attach_standby_from_peer(
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<StandbyWardenShmNic, ShmNicError> {
        let (payload, fds) = recv_all_fds(sock, SHM_NIC_HANDOVER_LEN, SHM_NIC_HANDOVER_FD_COUNT)?;
        if payload.len() != SHM_NIC_HANDOVER_LEN {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "unexpected standby handover payload length",
            )));
        }
        if fds.len() != SHM_NIC_HANDOVER_FD_COUNT {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "unexpected standby handover fd count",
            )));
        }
        if payload[0..4] != SHM_NIC_HANDOVER_MAGIC {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "invalid standby handover magic",
            )));
        }
        let version = u16::from_le_bytes([payload[4], payload[5]]);
        if version != SHM_NIC_HANDOVER_VERSION {
            return Err(ShmNicError::Ring(RingError::UnsupportedVersion {
                found: version,
                min: SHM_NIC_HANDOVER_VERSION,
                max: SHM_NIC_HANDOVER_VERSION,
            }));
        }
        let flags = u16::from_le_bytes([payload[6], payload[7]]);
        if flags != 0 {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "non-zero reserved standby handover flags",
            )));
        }
        let tx_cap = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
        let tx_max = u32::from_le_bytes([payload[12], payload[13], payload[14], payload[15]]);
        let rx_cap = u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
        let rx_max = u32::from_le_bytes([payload[20], payload[21], payload[22], payload[23]]);

        let mut iter = fds.into_iter();
        let handover = WardenShmHandoverFds {
            tx_shm_fd: iter.next().unwrap(),
            tx_wake_rx_fd: iter.next().unwrap(),
            tx_wake_tx_fd: iter.next().unwrap(),
            rx_shm_fd: iter.next().unwrap(),
            rx_wake_rx_fd: iter.next().unwrap(),
            rx_wake_tx_fd: iter.next().unwrap(),
            fd_sock: iter.next().unwrap(),
        };

        let standby = Self::attach_standby(handover, spin_iters)?;
        if standby.tx_capacity() != tx_cap || standby.tx_max_msg_len() != tx_max {
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "standby TX ring header does not match handover metadata",
            )));
        }
        if standby.rx_capacity() != rx_cap || standby.rx_max_msg_len() != rx_max {
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "standby RX ring header does not match handover metadata",
            )));
        }
        Ok(standby)
    }

    /// Retire this active warden handle during a planned blue-green upgrade WITHOUT setting the
    /// shared `CLOSED` flags on either ring, so a committed [`StandbyWardenShmNic`] can take over
    /// seamlessly with zero dropped or duplicated packets.
    pub fn detach_for_handover(self) {
        self.tx.tx.detach_for_handover();
        self.rx.rx.detach_for_handover();
    }
}

/// Read-only standby warden NIC handle attached to a live shared-memory ring pair (Hazard S:D11.1).
///
/// Dropping before [`Self::commit`] performs ZERO writes to shared memory and does NOT set
/// `STATE_CLOSED`, leaving the active warden's rings completely untouched on upgrade rollback.
#[derive(Debug)]
pub struct StandbyWardenShmNic {
    tx: StandbyRingProducer,
    rx: StandbyRingConsumer,
    fd_sock: OwnedFd,
}

impl StandbyWardenShmNic {
    /// Activate this standby warden after the previous warden has retired via
    /// [`WardenShmNicHandle::detach_for_handover`], re-reading and validating the latest live
    /// `head`/`tail` cursors from shared memory.
    pub fn commit(self) -> Result<WardenShmNicHandle, ShmNicError> {
        let tx = self.tx.commit()?;
        let rx = self.rx.commit()?;
        Ok(WardenShmNicHandle::from_parts(tx, rx, self.fd_sock))
    }

    /// TX ring capacity in bytes.
    pub const fn tx_capacity(&self) -> u32 {
        self.tx.capacity()
    }

    /// TX ring maximum wire message length in bytes.
    pub const fn tx_max_msg_len(&self) -> u32 {
        self.tx.max_msg_len()
    }

    /// RX ring capacity in bytes.
    pub const fn rx_capacity(&self) -> u32 {
        self.rx.capacity()
    }

    /// RX ring maximum wire message length in bytes.
    pub const fn rx_max_msg_len(&self) -> u32 {
        self.rx.max_msg_len()
    }

    /// Query kernel-authenticated peer credentials (`SO_PEERCRED` on Linux) on the companion Unix
    /// domain socket.
    pub fn peer_cred(&self) -> Result<PeerCred, ShmNicError> {
        Ok(peer_cred(self.fd_sock.as_fd())?)
    }
}
