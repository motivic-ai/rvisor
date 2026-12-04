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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Token, Waker};
use rvisor_ring::{
    DEFAULT_SPIN_ITERS, FRAME_ALIGN, MIN_NIC_FRAME_META_VERSION, NIC_DEFAULT_CAPACITY,
    NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS, NIC_FLAG_GSO,
    NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NIC_FRAME_META_LEN, NIC_FRAME_META_VERSION,
    NIC_MAX_GSO_PAYLOAD_LEN, NicFrameMeta, PeerCred, RingConfig, RingConsumer, RingEndpoint,
    RingError, RingPair, RingPairConfig, RingProducer, SpinPolicy, StandbyRingConsumer,
    StandbyRingProducer, peer_cred, recv_all_fds, send_all_fds,
};

use crate::nic::{
    MAX_NIC_PAYLOAD_LEN, NIC_FRAME_MAGIC, NicError, NicFrame, NicFrameFlags, NicPort, TxWake,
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

/// Fixed byte length of the standby warden handover handshake payload.
const SHM_NIC_HANDOVER_LEN: usize = 24;

/// Magic bytes for the blue-green standby switch handover control message (`"RVSW"`).
pub const SWITCH_SHM_HANDOVER_MAGIC: [u8; 4] = *b"RVSW";

/// Wire version of the blue-green standby switch handover control message.
pub const SWITCH_SHM_HANDOVER_VERSION: u16 = 1;

/// Exact file descriptor count transferred in a standby handover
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
    producer: Option<RingProducer>,
    scratch: Vec<u8>,
    next_seq: u64,
    drained_up_to: u64,
}

struct TxConsumerState {
    consumer: Option<RingConsumer>,
    scratch: Vec<u8>,
    /// Set once `try_pop` reports the ring closed or corrupted, or after `detach_for_handover`:
    /// it never yields again.
    dead: bool,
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
        Self::from_parts(to_warden, from_warden, fd_sock, 0, 0)
    }

    fn from_parts(
        to_warden: RingProducer,
        from_warden: RingConsumer,
        fd_sock: OwnedFd,
        next_seq: u64,
        drained_up_to: u64,
    ) -> Self {
        let rx_wake_raw_fd = to_warden.wake_raw_fd();
        let tx_wake_raw_fd = from_warden.wake_raw_fd();
        let rx_capacity = to_warden.capacity();
        let rx_max_msg_len = to_warden.max_msg_len();
        let tx_capacity = from_warden.capacity();
        let tx_max_msg_len = from_warden.max_msg_len();

        Self {
            to_warden: Mutex::new(RxProducerState {
                producer: Some(to_warden),
                scratch: Vec::new(),
                next_seq,
                drained_up_to,
            }),
            from_warden: Mutex::new(TxConsumerState {
                consumer: Some(from_warden),
                scratch: Vec::new(),
                dead: false,
            }),
            fd_sock,
            rx_wake_raw_fd,
            tx_wake_raw_fd,
            rx_capacity,
            rx_max_msg_len,
            tx_capacity,
            tx_max_msg_len,
            published_rx_consumer_idx: AtomicU64::new(drained_up_to),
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
        let Some(consumer) = state.consumer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        Ok(consumer.arm_wakeup()?)
    }

    /// Disarm TX wakeup notifications and drain any pending wakeup event.
    pub fn disarm_tx_wakeup(&self) -> Result<(), ShmNicError> {
        let state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(consumer) = state.consumer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        Ok(consumer.disarm_wakeup()?)
    }

    /// Arm external `poll`/`epoll` wakeup notifications for RX backpressure relief on
    /// [`Self::rx_wake_raw_fd`].
    pub fn arm_rx_wakeup(&self, min_free_bytes: usize) -> Result<bool, ShmNicError> {
        let state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(producer) = state.producer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        Ok(producer.arm_wakeup(min_free_bytes)?)
    }

    /// Disarm RX backpressure wakeup notifications and drain any pending wakeup event.
    pub fn disarm_rx_wakeup(&self) -> Result<(), ShmNicError> {
        let state = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(producer) = state.producer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        Ok(producer.disarm_wakeup()?)
    }

    /// Configure adaptive busy-spin iterations before sleeping in `poll(2)` on blocking calls.
    pub fn set_spin_iters(&self, spin_iters: u32) {
        {
            let mut rx = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(producer) = rx.producer.as_mut() {
                producer.set_spin_iters(spin_iters);
            }
        }
        {
            let mut tx = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(consumer) = tx.consumer.as_mut() {
                consumer.set_spin_iters(spin_iters);
            }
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

        let Some(producer) = producer.as_mut() else {
            self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
            return Err(ShmNicError::Ring(RingError::Closed));
        };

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

        let Some(producer) = producer.as_mut() else {
            self.rx_dropped_frames.fetch_add(1, Ordering::Relaxed);
            return Err(ShmNicError::Ring(RingError::Closed));
        };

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
        let TxConsumerState {
            consumer, scratch, ..
        } = &mut *state;
        let Some(consumer) = consumer.as_mut() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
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
        let TxConsumerState {
            consumer, scratch, ..
        } = &mut *state;
        let Some(consumer) = consumer.as_mut() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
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
        let TxConsumerState {
            consumer, scratch, ..
        } = &mut *state;
        let Some(consumer) = consumer.as_mut() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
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
        let TxConsumerState {
            consumer, scratch, ..
        } = &mut *state;
        let Some(consumer) = consumer.as_mut() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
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
        let Some(producer) = state.producer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        let prod = producer.producer_idx();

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
        let raw_frames = match producer.drain_unconsumed_from(effective_start) {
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
        let Some(producer) = state.producer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        let raw_frames = producer.drain_unconsumed_from(consumer_idx)?;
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
            if let Some(producer) = rx.producer.as_ref() {
                producer.close();
            }
        }
        {
            let tx = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(consumer) = tx.consumer.as_ref() {
                consumer.close();
            }
        }
    }

    /// Returns `true` if either direction of the ring pair is closed or detached for handover.
    pub fn is_closed(&self) -> bool {
        let rx_closed = self
            .to_warden
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .producer
            .as_ref()
            .is_none_or(|p| p.is_closed());
        let tx_closed = self
            .from_warden
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .consumer
            .as_ref()
            .is_none_or(|c| c.is_closed());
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

    // ------------------------------------------------------------------------
    // Blue-Green Switch Self-Upgrade Standby Seam (M8)
    // ------------------------------------------------------------------------

    /// Clone all 7 switch-side descriptors (`to_warden` RX producer's 3 fds + `from_warden` TX
    /// consumer's 3 fds + companion `fd_sock`) and snapshot ring metadata WITHOUT modifying
    /// shared-memory `head`, `tail`, or peer state flags.
    pub fn try_clone_handover_fds(
        &self,
    ) -> Result<(SwitchShmHandoverFds, SwitchShmHandoverMeta), ShmNicError> {
        let rx = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let tx = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let Some(producer) = rx.producer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        let Some(consumer) = tx.consumer.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        let (rx_shm_fd, rx_wake_rx_fd, rx_wake_tx_fd) = producer.try_clone_handover_fds()?;
        let (tx_shm_fd, tx_wake_rx_fd, tx_wake_tx_fd) = consumer.try_clone_handover_fds()?;
        let fd_sock = self.fd_sock.try_clone()?;

        let fds = SwitchShmHandoverFds {
            rx_shm_fd,
            rx_wake_rx_fd,
            rx_wake_tx_fd,
            tx_shm_fd,
            tx_wake_rx_fd,
            tx_wake_tx_fd,
            fd_sock,
        };
        let meta = SwitchShmHandoverMeta {
            rx_capacity: self.rx_capacity,
            rx_max_msg_len: self.rx_max_msg_len,
            tx_capacity: self.tx_capacity,
            tx_max_msg_len: self.tx_max_msg_len,
            next_seq: rx.next_seq,
            drained_up_to: rx.drained_up_to,
        };
        Ok((fds, meta))
    }

    /// Send a blue-green switch standby handover bundle (40-byte `"RVSW"` metadata + 7 fds)
    /// over Unix domain socket `sock` (`SCM_RIGHTS`) without disturbing the live ring pair.
    ///
    /// Pair on the standby switch process with [`Self::attach_standby_from_peer`].
    pub fn send_handover_to_standby(&self, sock: impl AsFd) -> Result<(), ShmNicError> {
        let (fds, meta) = self.try_clone_handover_fds()?;
        let payload = meta.encode();
        let borrowed = [
            fds.rx_shm_fd.as_fd(),
            fds.rx_wake_rx_fd.as_fd(),
            fds.rx_wake_tx_fd.as_fd(),
            fds.tx_shm_fd.as_fd(),
            fds.tx_wake_rx_fd.as_fd(),
            fds.tx_wake_tx_fd.as_fd(),
            fds.fd_sock.as_fd(),
        ];
        send_all_fds(sock, &payload, &borrowed)?;
        Ok(())
    }

    /// Attach a standby switch port to a live ring pair WITHOUT mutating `head`, `tail`, or peer
    /// state bits.
    ///
    /// Dropping the returned [`StandbySwitchShmNicPort`] before
    /// [`StandbySwitchShmNicPort::commit`] leaves the active switch's rings completely untouched.
    pub fn attach_standby(
        handover: SwitchShmHandoverFds,
        meta: SwitchShmHandoverMeta,
        spin_iters: u32,
    ) -> Result<StandbySwitchShmNicPort, ShmNicError> {
        let to_warden = RingProducer::attach_standby(
            handover.rx_shm_fd,
            handover.rx_wake_rx_fd,
            handover.rx_wake_tx_fd,
            SpinPolicy::Iters(spin_iters),
        )?;
        let from_warden = RingConsumer::attach_standby(
            handover.tx_shm_fd,
            handover.tx_wake_rx_fd,
            handover.tx_wake_tx_fd,
            SpinPolicy::Iters(spin_iters),
        )?;
        if to_warden.capacity() != meta.rx_capacity
            || to_warden.max_msg_len() != meta.rx_max_msg_len
        {
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "standby switch RX ring header does not match handover metadata",
            )));
        }
        if from_warden.capacity() != meta.tx_capacity
            || from_warden.max_msg_len() != meta.tx_max_msg_len
        {
            return Err(ShmNicError::Ring(RingError::Corrupted(
                "standby switch TX ring header does not match handover metadata",
            )));
        }
        if (to_warden.max_msg_len() as usize) < VirtNicFrameHeader::WIRE_LEN
            || (from_warden.max_msg_len() as usize) < VirtNicFrameHeader::WIRE_LEN
        {
            return Err(ShmNicError::InvalidConfig(
                "standby switch NIC ring max_msg_len is smaller than VirtNicFrameHeader::WIRE_LEN",
            ));
        }
        Ok(StandbySwitchShmNicPort {
            to_warden,
            from_warden,
            fd_sock: handover.fd_sock,
            meta,
        })
    }

    /// Receive a blue-green switch standby handover bundle over Unix domain socket `sock`
    /// (`SCM_RIGHTS`) and attach in read-only standby mode without mutating `head`, `tail`, or
    /// peer state bits.
    pub fn attach_standby_from_peer(
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<StandbySwitchShmNicPort, ShmNicError> {
        let (payload, fds) = recv_all_fds(
            sock,
            SwitchShmHandoverMeta::WIRE_LEN,
            SHM_NIC_HANDOVER_FD_COUNT,
        )?;
        if fds.len() != SHM_NIC_HANDOVER_FD_COUNT {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "unexpected switch standby handover fd count",
            )));
        }
        let meta = SwitchShmHandoverMeta::decode(&payload)?;

        let mut iter = fds.into_iter();
        let handover = SwitchShmHandoverFds {
            rx_shm_fd: iter.next().unwrap(),
            rx_wake_rx_fd: iter.next().unwrap(),
            rx_wake_tx_fd: iter.next().unwrap(),
            tx_shm_fd: iter.next().unwrap(),
            tx_wake_rx_fd: iter.next().unwrap(),
            tx_wake_tx_fd: iter.next().unwrap(),
            fd_sock: iter.next().unwrap(),
        };
        Self::attach_standby(handover, meta, spin_iters)
    }

    /// Retire this active switch port during a planned blue-green switch self-upgrade WITHOUT
    /// setting `STATE_CLOSED` on either ring, returning the final `(next_seq, drained_up_to)`.
    ///
    /// Subsequent operations on this port cleanly report closed/disconnected without touching
    /// shared memory. Calling twice returns `Err(ShmNicError::Ring(RingError::Closed))`.
    pub fn detach_for_handover(&self) -> Result<(u64, u64), ShmNicError> {
        let mut rx = self.to_warden.lock().unwrap_or_else(|e| e.into_inner());
        let mut tx = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let producer = rx.producer.take();
        let consumer = tx.consumer.take();
        tx.dead = true;
        match (producer, consumer) {
            (Some(p), Some(c)) => {
                p.detach_for_handover();
                c.detach_for_handover();
                Ok((rx.next_seq, rx.drained_up_to))
            }
            (Some(p), None) => {
                p.detach_for_handover();
                Err(ShmNicError::Ring(RingError::Closed))
            }
            (None, Some(c)) => {
                c.detach_for_handover();
                Err(ShmNicError::Ring(RingError::Closed))
            }
            (None, None) => Err(ShmNicError::Ring(RingError::Closed)),
        }
    }
}

/// Cloned switch-side file descriptors for zero-downtime blue-green switch self-upgrade (M8).
///
/// Created by [`SharedMemNicPort::try_clone_handover_fds`] without mutating `head`, `tail`, or
/// peer state bits.
#[derive(Debug)]
pub struct SwitchShmHandoverFds {
    /// Shared-memory backing fd for the RX (switch -> warden) ring.
    pub rx_shm_fd: OwnedFd,
    /// Producer wakeup-receive fd for the RX (switch -> warden) ring.
    pub rx_wake_rx_fd: OwnedFd,
    /// Consumer wakeup-send fd for the RX (switch -> warden) ring.
    pub rx_wake_tx_fd: OwnedFd,
    /// Shared-memory backing fd for the TX (warden -> switch) ring.
    pub tx_shm_fd: OwnedFd,
    /// Consumer wakeup-receive fd for the TX (warden -> switch) ring.
    pub tx_wake_rx_fd: OwnedFd,
    /// Producer wakeup-send fd for the TX (warden -> switch) ring.
    pub tx_wake_tx_fd: OwnedFd,
    /// Cloned companion Unix domain socket connected to the warden.
    pub fd_sock: OwnedFd,
}

/// Wire-serialized 40-byte metadata accompanying [`SwitchShmHandoverFds`] (`"RVSW"` v1).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SwitchShmHandoverMeta {
    pub rx_capacity: u32,
    pub rx_max_msg_len: u32,
    pub tx_capacity: u32,
    pub tx_max_msg_len: u32,
    pub next_seq: u64,
    pub drained_up_to: u64,
}

impl SwitchShmHandoverMeta {
    /// Fixed wire length in bytes (`4 + 2 + 2 + 4*4 + 8*2 = 40`).
    pub const WIRE_LEN: usize = 40;

    /// Encode metadata into its fixed 40-byte little-endian `"RVSW"` wire payload.
    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&SWITCH_SHM_HANDOVER_MAGIC);
        out[4..6].copy_from_slice(&SWITCH_SHM_HANDOVER_VERSION.to_le_bytes());
        // 6..8 reserved = 0
        out[8..12].copy_from_slice(&self.rx_capacity.to_le_bytes());
        out[12..16].copy_from_slice(&self.rx_max_msg_len.to_le_bytes());
        out[16..20].copy_from_slice(&self.tx_capacity.to_le_bytes());
        out[20..24].copy_from_slice(&self.tx_max_msg_len.to_le_bytes());
        out[24..32].copy_from_slice(&self.next_seq.to_le_bytes());
        out[32..40].copy_from_slice(&self.drained_up_to.to_le_bytes());
        out
    }

    /// Decode and strictly validate a 40-byte `"RVSW"` handover metadata payload.
    pub fn decode(buf: &[u8]) -> Result<Self, ShmNicError> {
        if buf.len() != Self::WIRE_LEN {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "unexpected switch standby handover payload length",
            )));
        }
        if buf[0..4] != SWITCH_SHM_HANDOVER_MAGIC {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "invalid switch standby handover magic",
            )));
        }
        let version = u16::from_le_bytes([buf[4], buf[5]]);
        if version != SWITCH_SHM_HANDOVER_VERSION {
            return Err(ShmNicError::Ring(RingError::UnsupportedVersion {
                found: version,
                min: SWITCH_SHM_HANDOVER_VERSION,
                max: SWITCH_SHM_HANDOVER_VERSION,
            }));
        }
        let reserved = u16::from_le_bytes([buf[6], buf[7]]);
        if reserved != 0 {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "non-zero reserved switch standby handover flags",
            )));
        }
        Ok(Self {
            rx_capacity: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            rx_max_msg_len: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
            tx_capacity: u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]),
            tx_max_msg_len: u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]),
            next_seq: u64::from_le_bytes(buf[24..32].try_into().unwrap()),
            drained_up_to: u64::from_le_bytes(buf[32..40].try_into().unwrap()),
        })
    }
}

/// Read-only standby switch NIC port attached to a live shared-memory ring pair (M8).
///
/// Dropping before [`Self::commit`] performs ZERO writes to shared memory and does NOT set
/// `STATE_CLOSED`, leaving the active switch's rings completely untouched on upgrade rollback.
#[derive(Debug)]
pub struct StandbySwitchShmNicPort {
    to_warden: StandbyRingProducer,
    from_warden: StandbyRingConsumer,
    fd_sock: OwnedFd,
    meta: SwitchShmHandoverMeta,
}

impl StandbySwitchShmNicPort {
    /// Activate this standby switch port after the previous switch retired via
    /// [`SharedMemNicPort::detach_for_handover`], re-reading and validating live `head`/`tail`
    /// cursors from shared memory and continuing `next_seq` and `drained_up_to` monotonically.
    pub fn commit(
        self,
        committed_next_seq: Option<u64>,
        committed_drained_up_to: Option<u64>,
    ) -> Result<SharedMemNicPort, ShmNicError> {
        let to_warden = self.to_warden.commit()?;
        let from_warden = match self.from_warden.commit() {
            Ok(consumer) => consumer,
            Err(err) => {
                to_warden.detach_for_handover();
                return Err(err.into());
            }
        };
        let next_seq = committed_next_seq
            .unwrap_or(self.meta.next_seq)
            .max(self.meta.next_seq);
        let drained_up_to = committed_drained_up_to
            .unwrap_or(self.meta.drained_up_to)
            .max(self.meta.drained_up_to);
        Ok(SharedMemNicPort::from_parts(
            to_warden,
            from_warden,
            self.fd_sock,
            next_seq,
            drained_up_to,
        ))
    }

    /// Snapshot metadata captured during Phase 1 handover.
    pub const fn meta(&self) -> SwitchShmHandoverMeta {
        self.meta
    }

    /// RX (switch -> warden) ring capacity in bytes.
    pub const fn rx_capacity(&self) -> u32 {
        self.to_warden.capacity()
    }

    /// RX (switch -> warden) ring maximum wire message length in bytes.
    pub const fn rx_max_msg_len(&self) -> u32 {
        self.to_warden.max_msg_len()
    }

    /// TX (warden -> switch) ring capacity in bytes.
    pub const fn tx_capacity(&self) -> u32 {
        self.from_warden.capacity()
    }

    /// TX (warden -> switch) ring maximum wire message length in bytes.
    pub const fn tx_max_msg_len(&self) -> u32 {
        self.from_warden.max_msg_len()
    }

    /// Query kernel-authenticated peer credentials (`SO_PEERCRED` on Linux) on the companion Unix
    /// domain socket.
    pub fn peer_cred(&self) -> Result<PeerCred, ShmNicError> {
        Ok(peer_cred(self.fd_sock.as_fd())?)
    }
}

impl NicPort for SharedMemNicPort {
    fn tx_dequeue_batch(&self, out: &mut Vec<NicFrame>, max: usize) -> usize {
        if max == 0 {
            return 0;
        }
        let mut state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        let TxConsumerState {
            consumer,
            scratch,
            dead,
        } = &mut *state;
        let Some(consumer) = consumer.as_mut() else {
            *dead = true;
            return 0;
        };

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
                Err(RingError::Empty) => break,
                Err(RingError::Closed) => {
                    *dead = true;
                    break;
                }
                Err(_) => {
                    self.ring_errors.fetch_add(1, Ordering::Relaxed);
                    *dead = true;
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
        let Some(producer) = producer.as_mut() else {
            self.rx_dropped_frames
                .fetch_add(frames.len() as u64, Ordering::Relaxed);
            return 0;
        };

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
            .as_ref()
            .map_or(0, |p| p.producer_idx())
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

    fn tx_wake_fd(&self) -> Option<RawFd> {
        Some(self.tx_wake_raw_fd)
    }

    fn arm_tx_wakeup(&self) -> TxWake {
        let state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        if state.dead {
            return TxWake::Dead;
        }
        let Some(consumer) = state.consumer.as_ref() else {
            return TxWake::Dead;
        };
        match consumer.arm_wakeup() {
            Ok(true) => TxWake::Armed,
            Ok(false) => TxWake::Pending,
            Err(_) => TxWake::Dead,
        }
    }

    fn disarm_tx_wakeup(&self) {
        let state = self.from_warden.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(consumer) = state.consumer.as_ref() {
            let _ = consumer.disarm_wakeup();
        }
    }

    fn as_shm_nic(&self) -> Option<&SharedMemNicPort> {
        Some(self)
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

    /// Blocking send of a raw packet framed with [`rvisor_ring::NicFrameMeta`] using adaptive
    /// spin + `eventfd` wakeup up to `timeout`.
    pub fn send_meta_blocking(
        &mut self,
        meta: NicFrameMeta,
        packet: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), ShmNicError> {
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
        self.tx.push_blocking(&self.scratch, timeout)?;
        Ok(())
    }

    /// Internal pump TX helper: sends `<= NIC_MAX_GSO_PAYLOAD_LEN` frames using 16-byte
    /// `NicFrameMeta` framing and `65_537..=MAX_NIC_PAYLOAD_LEN` GSO super-packets using 32-byte
    /// `VirtNicFrameHeader` framing (zero steady-state heap allocation), backing off cleanly via
    /// `push_blocking` when `RingError::Full` is encountered and `backpressure_timeout` is `Some`.
    fn send_meta_or_wait(
        &mut self,
        meta: NicFrameMeta,
        packet: &[u8],
        backpressure_timeout: Option<Duration>,
    ) -> Result<(), ShmNicError> {
        if packet.len() != meta.payload_len as usize {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "NicFrameMeta payload_len does not match packet length",
            )));
        }

        let used_virt_header = if packet.len() <= NIC_MAX_GSO_PAYLOAD_LEN as usize {
            let hdr = meta.encode()?;
            self.scratch.clear();
            self.scratch.reserve(NIC_FRAME_META_LEN + packet.len());
            self.scratch.extend_from_slice(&hdr);
            self.scratch.extend_from_slice(packet);
            false
        } else if packet.len() <= MAX_NIC_PAYLOAD_LEN {
            // Validate version, known flags, and GSO invariants via `NicFrameMeta::validate`.
            NicFrameMeta {
                payload_len: 0,
                ..meta
            }
            .validate()?;
            let mut hdr = virt_header_from_meta(meta, packet);
            hdr.seq = self.next_seq;
            let hdr_bytes = hdr.encode()?;
            self.scratch.clear();
            self.scratch
                .reserve(VirtNicFrameHeader::WIRE_LEN + packet.len());
            self.scratch.extend_from_slice(&hdr_bytes);
            self.scratch.extend_from_slice(packet);
            true
        } else {
            return Err(ShmNicError::InvalidFrame(NicError::PayloadTooLarge(
                packet.len(),
            )));
        };

        let push_res = match self.tx.try_push(&self.scratch) {
            Ok(()) => Ok(()),
            Err(RingError::Full) => {
                if let Some(timeout) = backpressure_timeout {
                    self.tx.push_blocking(&self.scratch, Some(timeout))
                } else {
                    Err(RingError::Full)
                }
            }
            Err(err) => Err(err),
        };
        push_res?;
        if used_virt_header {
            self.next_seq = self.next_seq.wrapping_add(1);
        }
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
        let ep = RingPair::attach_from_peer(sock, SpinPolicy::Iters(spin_iters))?;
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

    /// Blocking send of a packet framed with [`rvisor_ring::NicFrameMeta`] using adaptive spin +
    /// `eventfd` wakeup.
    pub fn send_meta_blocking(
        &mut self,
        meta: NicFrameMeta,
        packet: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), ShmNicError> {
        self.tx.send_meta_blocking(meta, packet, timeout)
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
            SpinPolicy::Iters(spin_iters),
        )?;
        let rx = RingConsumer::attach_standby(
            fds.rx_shm_fd,
            fds.rx_wake_rx_fd,
            fds.rx_wake_tx_fd,
            SpinPolicy::Iters(spin_iters),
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
        let rx = match self.rx.commit() {
            Ok(consumer) => consumer,
            Err(err) => {
                tx.detach_for_handover();
                return Err(err.into());
            }
        };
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

// ============================================================================
// Warden-Side Event-Driven Shared-Memory NIC Pump (`WardenShmNicPump`)
// ============================================================================

/// Default RX batch size drained per wakeup in [`WardenShmNicPump`].
const DEFAULT_PUMP_RX_BATCH_SIZE: usize = 64;

/// Default upper bound on one idle RX block. Stop and pause wake the RX thread directly, so this
/// only bounds recovery from a missed wakeup; each expiry costs an idle pump one thread wakeup.
const DEFAULT_PUMP_RX_POLL_TIMEOUT: Duration = Duration::from_secs(1);

const RX_RING_TOKEN: Token = Token(0);
const RX_STOP_TOKEN: Token = Token(1);

/// Maximum per-frame blocking wait on TX `RingError::Full` backpressure before yielding back to
/// the pump loop to re-check shutdown state.
const TX_BACKPRESSURE_WAIT: Duration = Duration::from_millis(5);

/// Short interruptible condvar wait between backpressure retries when the host switch is stalled.
const TX_BACKPRESSURE_RETRY: Duration = Duration::from_millis(2);

/// Stack-allocated batch descriptor capacity avoiding heap allocation on the steady-state RX path.
const RX_STACK_BATCH: usize = 64;

const EMPTY_NIC_META: NicFrameMeta = NicFrameMeta::new(0, 0, 0);
const EMPTY_SLICE: &[u8] = &[];

/// Object-safe warden-side network stack driver bridged by [`WardenShmNicPump`].
///
/// Decouples [`WardenShmNicPump`] from `rvisor-kernel-net` so `rvisor-worker-switch` stays free
/// of kernel-tier dependencies while `rvisor-warden` can wire `rvisor-kernel-net::NetSubsystem`
/// directly onto shared-memory `rvisor-ring` virtual NICs.
///
/// # Threading
///
/// Methods run on the pump's RX thread, its TX/timer thread, and (with
/// [`WardenNicPumpConfig::inline_tx`]) synchronously inside every [`WardenShmNicPump::tx_waker`]
/// call. That includes re-entrant calls: a waker invoked from inside `process_rx_batch` or
/// `poll_timers` runs `drain_tx_batch` and `next_timer_wait` on that thread before returning.
/// `drain_tx_batch` never runs concurrently with itself, but may run concurrently with
/// `process_rx_batch` and `poll_timers`; `next_timer_wait` may run concurrently with anything.
pub trait WardenNicDriver: Send + Sync {
    /// Deliver a batch of decoded RX frames from the host switch into the guest network stack.
    fn process_rx_batch(&self, frames: &[(NicFrameMeta, &[u8])]);

    /// Drain outbound TX frames from the guest network stack, invoking `emit` for each frame.
    ///
    /// Returns the number of frames accepted by `emit`. When `emit` returns `Err(err)` (for
    /// example [`ShmNicError::is_would_block`] on ring backpressure or [`ShmNicError::is_closed`]),
    /// the driver should stop draining and retain unsent frames for the next wakeup.
    #[allow(clippy::type_complexity)]
    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize;

    /// Advance network stack timers (TCP RTO, delayed ACK, keepalive, TIME_WAIT, reassembly).
    fn poll_timers(&self);

    /// Return the remaining duration until the next armed timer expires, or `None` when no timers
    /// are pending so the TX/timer thread parks indefinitely with zero idle CPU burn.
    ///
    /// A timer armed on some thread must be visible to this call on any thread once that thread
    /// has then invoked the TX waker: arm first, then wake. Any atomic ordering or a lock is
    /// enough (the pump fences on both sides), but a timer armed after the waker returns, or on a
    /// thread that never wakes, may not be seen until the TX thread's current deadline.
    fn next_timer_wait(&self) -> Option<Duration>;
}

/// Configuration for [`WardenShmNicPump`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardenNicPumpConfig {
    /// Maximum number of RX frames batched into a single [`WardenNicDriver::process_rx_batch`]
    /// call. Values of `0` are clamped to `1`. Defaults to `64`.
    pub rx_batch_size: usize,
    /// Upper bound on one idle RX block. RX frames wake the thread through `rvisor-ring`'s
    /// `eventfd`, and stop/pause through a dedicated waker, so this only bounds recovery from a
    /// missed wakeup.
    ///
    /// Values of [`Duration::ZERO`] fall back to `1 s`. Defaults to `1 s`.
    pub rx_poll_timeout: Duration,
    /// Optional fallback timer poll interval used only when [`WardenNicDriver::next_timer_wait`]
    /// returns `None`.
    ///
    /// Defaults to `None` (zero idle CPU wakeups when no timers are armed).
    pub default_timer_interval: Option<Duration>,
    /// Busy-poll window after the last RX batch before the RX thread blocks on `eventfd`, so a
    /// reply arriving shortly after traffic skips the kernel wakeup. An idle NIC never spins.
    /// [`Duration::ZERO`] blocks immediately. Defaults to `ZERO`: `l2_wakeup_bench` found no RTT
    /// win beyond run-to-run spread, at 2-3x the CPU of 100 pumps under trickle traffic.
    pub rx_spin: Duration,
    /// Push queued TX frames into the ring on the thread that queued them (the
    /// [`WardenShmNicPump::tx_waker`] caller, or the RX thread after
    /// [`WardenNicDriver::process_rx_batch`]) instead of handing them to the TX thread first.
    /// The TX thread still owns timers and backpressure. Defaults to `true`.
    pub inline_tx: bool,
}

impl Default for WardenNicPumpConfig {
    fn default() -> Self {
        Self {
            rx_batch_size: DEFAULT_PUMP_RX_BATCH_SIZE,
            rx_poll_timeout: DEFAULT_PUMP_RX_POLL_TIMEOUT,
            default_timer_interval: None,
            rx_spin: Duration::ZERO,
            inline_tx: true,
        }
    }
}

/// Runtime counter snapshot maintained by [`WardenShmNicPump`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct WardenNicPumpStats {
    /// Total valid RX frames delivered to [`WardenNicDriver::process_rx_batch`].
    pub rx_frames: u64,
    /// Total RX packet payload bytes delivered to [`WardenNicDriver::process_rx_batch`].
    pub rx_bytes: u64,
    /// Total TX frames successfully pushed into the shared-memory TX ring.
    pub tx_frames: u64,
    /// Total TX packet payload bytes successfully pushed into the shared-memory TX ring.
    pub tx_bytes: u64,
    /// Total [`WardenNicDriver::poll_timers`] invocations performed by the TX/timer thread.
    pub timer_polls: u64,
    /// Total TX wakeup notifications triggered via [`WardenShmNicPump::wake_tx`],
    /// [`WardenShmNicPump::tx_waker`], or post-RX wakeups.
    pub tx_wakeups: u64,
}

#[derive(Copy, Clone, Debug)]
struct TxLoopControl {
    tx_pending: bool,
    stop: bool,
}

struct TxWakeState {
    control: Mutex<TxLoopControl>,
    cvar: Condvar,
    tx_wakeups: AtomicU64,
}

impl TxWakeState {
    fn new() -> Self {
        Self {
            control: Mutex::new(TxLoopControl {
                tx_pending: false,
                stop: false,
            }),
            cvar: Condvar::new(),
            tx_wakeups: AtomicU64::new(0),
        }
    }

    fn wake(&self) {
        self.tx_wakeups.fetch_add(1, Ordering::Release);
        let mut ctrl = self.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.tx_pending = true;
        self.cvar.notify_one();
    }

    fn stop(&self) {
        let mut ctrl = self.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.stop = true;
        self.cvar.notify_all();
    }

    fn is_stopping(&self) -> bool {
        self.control.lock().unwrap_or_else(|e| e.into_inner()).stop
    }

    /// Waits up to `timeout` for either stop or a TX wakeup, returning `true` if stopping.
    fn wait_for_retry(&self, timeout: Duration) -> bool {
        let mut ctrl = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if ctrl.stop {
            return true;
        }
        if !timeout.is_zero() {
            let (new_ctrl, _) = self
                .cvar
                .wait_timeout(ctrl, timeout)
                .unwrap_or_else(|e| e.into_inner());
            ctrl = new_ctrl;
        }
        if ctrl.tx_pending {
            ctrl.tx_pending = false;
        }
        ctrl.stop
    }
}

struct PumpShared {
    tx: Mutex<Option<WardenShmTx>>,
    inline_tx: bool,
    epoch: Instant,
    /// Timer deadline the parked TX thread will wake at, in nanoseconds since `epoch`;
    /// `u64::MAX` while it is running or parked without a deadline.
    tx_deadline_ns: AtomicU64,
    rx_stop: AtomicBool,
    rx_waker: Waker,
    rx_consumer_idx: AtomicU64,
    rx_frames: AtomicU64,
    rx_bytes: AtomicU64,
    tx_frames: AtomicU64,
    tx_bytes: AtomicU64,
    timer_polls: AtomicU64,
    tx_wake: Arc<TxWakeState>,
}

impl PumpShared {
    fn stop_rx(&self) {
        self.rx_stop.store(true, Ordering::Release);
        let _ = self.rx_waker.wake();
    }

    fn nanos_since_epoch(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.epoch).as_nanos() as u64
    }

    /// `true` when the driver's next timer is due before the parked TX thread would wake.
    ///
    /// Pairs with the fence after the TX thread clears `tx_deadline_ns`: either this load sees
    /// the clear (and wakes), or the TX thread's next `next_timer_wait` sees the timer armed
    /// before this call.
    fn timer_due_before_tx_wakes(&self, driver: &dyn WardenNicDriver) -> bool {
        let Some(wait) = driver.next_timer_wait() else {
            return false;
        };
        let due = self
            .nanos_since_epoch(Instant::now())
            .saturating_add(wait.as_nanos() as u64);
        fence(Ordering::SeqCst);
        due < self.tx_deadline_ns.load(Ordering::SeqCst)
    }
}

/// Reusable warden-side event-driven shared-memory NIC pump bridging [`WardenShmNicHandle`] to
/// any [`WardenNicDriver`]: `eventfd` RX wakeup, TX pushed inline on the thread that queued it,
/// a condvar-parked TX/timer thread woken only for timers and backpressure, and exact
/// live-migration cursor handoff.
pub struct WardenShmNicPump {
    driver: Arc<dyn WardenNicDriver>,
    shared: Arc<PumpShared>,
    rx_thread: Option<JoinHandle<WardenShmRx>>,
    tx_thread: Option<JoinHandle<()>>,
    /// Retained after [`Self::pause_for_snapshot`] so the switch's [`SharedMemNicPort`] stays open
    /// (without `STATE_CLOSED`) while the switch flushes GRO buckets and drains unconsumed RX
    /// frames via [`SharedMemNicPort::drain_rx_from_checked`]. Dropped on [`Self::shutdown`] or
    /// [`Drop`].
    paused_halves: Option<(WardenShmTx, WardenShmRx)>,
    /// Companion Unix domain socket retained for the pump's lifetime (`SO_PEERCRED` / peer state).
    fd_sock: Option<OwnedFd>,
}

impl fmt::Debug for WardenShmNicPump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WardenShmNicPump")
            .field("running", &self.is_running())
            .field("rx_consumer_idx", &self.rx_consumer_idx())
            .field("stats", &self.stats())
            .finish()
    }
}

impl WardenShmNicPump {
    /// Split `handle` into independent TX and RX rings and spawn the event-driven
    /// `rvisor-warden-nic-rx` and `rvisor-warden-nic-tx` pump threads.
    pub fn spawn(
        handle: WardenShmNicHandle,
        driver: Arc<dyn WardenNicDriver>,
        config: WardenNicPumpConfig,
    ) -> Result<Self, ShmNicError> {
        let rx_batch_size = config.rx_batch_size.max(1);
        let rx_poll_timeout = if config.rx_poll_timeout.is_zero() {
            DEFAULT_PUMP_RX_POLL_TIMEOUT
        } else {
            config.rx_poll_timeout
        };
        let default_timer_interval = config.default_timer_interval.map(|d| {
            if d.is_zero() {
                Duration::from_millis(1)
            } else {
                d
            }
        });

        let (tx, rx, fd_sock) = handle.split();
        let rx_spin = config.rx_spin;
        let initial_rx_idx = rx.rx_consumer_idx();

        let rx_poll = Poll::new()?;
        rx_poll.registry().register(
            &mut SourceFd(&rx.wake_raw_fd()),
            RX_RING_TOKEN,
            Interest::READABLE,
        )?;
        let rx_waker = Waker::new(rx_poll.registry(), RX_STOP_TOKEN)?;

        let shared = Arc::new(PumpShared {
            tx: Mutex::new(Some(tx)),
            inline_tx: config.inline_tx,
            epoch: Instant::now(),
            tx_deadline_ns: AtomicU64::new(u64::MAX),
            rx_stop: AtomicBool::new(false),
            rx_waker,
            rx_consumer_idx: AtomicU64::new(initial_rx_idx),
            rx_frames: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
            tx_frames: AtomicU64::new(0),
            tx_bytes: AtomicU64::new(0),
            timer_polls: AtomicU64::new(0),
            tx_wake: Arc::new(TxWakeState::new()),
        });

        let rx_driver = Arc::clone(&driver);
        let rx_shared = Arc::clone(&shared);
        let rx_thread = thread::Builder::new()
            .name("rvisor-warden-nic-rx".to_owned())
            .spawn(move || {
                run_rx_loop(
                    rx,
                    rx_poll,
                    rx_driver,
                    rx_shared,
                    rx_batch_size,
                    rx_poll_timeout,
                    rx_spin,
                )
            })?;

        let tx_driver = Arc::clone(&driver);
        let tx_shared = Arc::clone(&shared);
        let tx_thread = match thread::Builder::new()
            .name("rvisor-warden-nic-tx".to_owned())
            .spawn(move || run_tx_loop(tx_driver, tx_shared, default_timer_interval))
        {
            Ok(handle) => handle,
            Err(err) => {
                shared.stop_rx();
                let _ = rx_thread.join();
                return Err(ShmNicError::from(err));
            }
        };

        Ok(Self {
            driver,
            shared,
            rx_thread: Some(rx_thread),
            tx_thread: Some(tx_thread),
            paused_halves: None,
            fd_sock: Some(fd_sock),
        })
    }

    /// Convenience constructor using [`WardenNicPumpConfig::default`].
    pub fn spawn_default(
        handle: WardenShmNicHandle,
        driver: Arc<dyn WardenNicDriver>,
    ) -> Result<Self, ShmNicError> {
        Self::spawn(handle, driver, WardenNicPumpConfig::default())
    }

    /// Return a cloneable TX wakeup closure suitable for passing straight into
    /// `rvisor-kernel-net::NetSubsystem::set_tx_waker(...)`.
    ///
    /// With [`WardenNicPumpConfig::inline_tx`] the closure pushes queued frames into the ring on
    /// the calling thread: it calls [`WardenNicDriver::drain_tx_batch`] and
    /// [`WardenNicDriver::next_timer_wait`] before returning, so it must be invoked with none of
    /// the driver's locks held (see the trait's threading notes). It never blocks on the ring.
    /// It holds the driver weakly, so a driver that owns the waker's installer (`NetSubsystem`)
    /// forms no reference cycle.
    pub fn tx_waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let shared = Arc::clone(&self.shared);
        let driver = Arc::downgrade(&self.driver);
        Arc::new(move || kick_tx(&shared, &driver))
    }

    /// Immediately flush outbound frames (inline when configured) and wake the TX/timer thread.
    pub fn wake_tx(&self) {
        kick_tx(&self.shared, &Arc::downgrade(&self.driver));
    }

    /// Return the latest published exact monotonic RX ring byte cursor (`WardenShmRx::rx_consumer_idx`).
    pub fn rx_consumer_idx(&self) -> u64 {
        self.shared.rx_consumer_idx.load(Ordering::Acquire)
    }

    /// Return a snapshot of runtime RX/TX/timer/wakeup counters.
    pub fn stats(&self) -> WardenNicPumpStats {
        WardenNicPumpStats {
            rx_frames: self.shared.rx_frames.load(Ordering::Acquire),
            rx_bytes: self.shared.rx_bytes.load(Ordering::Acquire),
            tx_frames: self.shared.tx_frames.load(Ordering::Acquire),
            tx_bytes: self.shared.tx_bytes.load(Ordering::Acquire),
            timer_polls: self.shared.timer_polls.load(Ordering::Acquire),
            tx_wakeups: self.shared.tx_wake.tx_wakeups.load(Ordering::Acquire),
        }
    }

    /// Returns `true` while either pump thread is still running.
    pub fn is_running(&self) -> bool {
        self.rx_thread.is_some() || self.tx_thread.is_some()
    }

    /// Query kernel-authenticated peer credentials (`SO_PEERCRED` on Linux) on the retained
    /// companion Unix domain socket.
    pub fn peer_cred(&self) -> Result<PeerCred, ShmNicError> {
        let Some(fd_sock) = self.fd_sock.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        Ok(peer_cred(fd_sock.as_fd())?)
    }

    /// Pause this pump without closing the shared rings and reclaim the underlying
    /// [`WardenShmNicHandle`] for blue-green warden handover (`detach_for_handover` /
    /// `send_handover_to_standby`).
    pub fn into_handle_for_handover(mut self) -> Option<WardenShmNicHandle> {
        self.pause_for_snapshot();
        let (tx, rx) = self.paused_halves.take()?;
        let fd_sock = self.fd_sock.take()?;
        Some(WardenShmNicHandle::from_split(tx, rx, fd_sock))
    }

    /// Cleanly pause both pump threads for snapshot or M3/L4 live-migration cutover without
    /// setting `STATE_CLOSED` on the shared rings, drain any remaining outbound TX frames, and
    /// return the exact frozen `rx_consumer_idx` byte cursor suitable for
    /// [`SharedMemNicPort::drain_rx_from_checked`].
    ///
    /// Stopping the RX thread first guarantees every frame popped from the RX ring has already
    /// been delivered to [`WardenNicDriver::process_rx_batch`] (and any generated reply frames
    /// flushed on TX before the TX thread exits), leaving all subsequent in-flight RX frames
    /// untouched in the shared ring at offsets `>= cursor`.
    ///
    /// Idempotent: calling again returns the same frozen cursor.
    pub fn pause_for_snapshot(&mut self) -> u64 {
        if self.rx_thread.is_some() || self.tx_thread.is_some() {
            // Stop RX first so no further RX frames can be popped or produce new TX replies.
            self.shared.stop_rx();
            let rx = self.rx_thread.take().and_then(|h| h.join().ok());
            if let Some(ref rx_half) = rx {
                self.shared
                    .rx_consumer_idx
                    .store(rx_half.rx_consumer_idx(), Ordering::Release);
            }

            // Now wake and stop TX; `run_tx_loop` runs a final non-blocking TX drain before exit.
            self.shared.tx_wake.stop();
            if let Some(h) = self.tx_thread.take() {
                let _ = h.join();
            }
            let tx = lock_tx(&self.shared.tx).take();

            if let (Some(tx_half), Some(rx_half)) = (tx, rx) {
                self.paused_halves = Some((tx_half, rx_half));
            }
        } else if let Some((tx_half, _)) = self.paused_halves.as_mut() {
            // Drain any additional outbound TX frames queued after an earlier pause.
            let _ = drain_tx_into_ring(tx_half, self.driver.as_ref(), &self.shared, None);
        }

        self.shared.rx_consumer_idx.load(Ordering::Acquire)
    }

    /// Cleanly stop both pump threads, drop the underlying shared-memory ring halves (closing
    /// both rings and waking the switch), and wait for both threads to exit.
    ///
    /// Idempotent and automatically invoked on [`Drop`].
    pub fn shutdown(&mut self) {
        self.shared.stop_rx();
        let rx = self.rx_thread.take().and_then(|h| h.join().ok());
        if let Some(ref rx_half) = rx {
            self.shared
                .rx_consumer_idx
                .store(rx_half.rx_consumer_idx(), Ordering::Release);
        }

        self.shared.tx_wake.stop();
        if let Some(h) = self.tx_thread.take() {
            let _ = h.join();
        }
        let tx = lock_tx(&self.shared.tx).take();

        // Dropping both ring halves sets `STATE_CLOSED` and wakes the switch cleanly.
        drop(rx);
        drop(tx);
        self.paused_halves = None;
    }
}

impl Drop for WardenShmNicPump {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[inline]
fn rx_meta_from_header(header: &VirtNicFrameHeader, payload_len: usize) -> NicFrameMeta {
    let mut flags: u16 = 0;
    if header.flags.contains(NicFrameFlags::CSUM_TX_PARTIAL) {
        flags |= NIC_FLAG_TX_CSUM;
    }
    if header.flags.contains(NicFrameFlags::CSUM_RX_VERIFIED) {
        flags |= NIC_FLAG_RX_CSUM;
    }
    let gso_mss = if (header.flags.is_gso() || header.gso_mss > 0) && header.gso_mss > 0 {
        flags |= NIC_FLAG_GSO;
        header.gso_mss
    } else {
        0
    };
    if header.flags.contains(NicFrameFlags::DEDICATED_INGRESS) {
        flags |= NIC_FLAG_DEDICATED_INGRESS;
    }
    if header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
        flags |= NIC_FLAG_CONTROL_ENDPOINT;
    }
    NicFrameMeta::new(flags, gso_mss, payload_len as u32)
}

fn run_rx_loop(
    mut rx: WardenShmRx,
    mut poll: Poll,
    driver: Arc<dyn WardenNicDriver>,
    shared: Arc<PumpShared>,
    batch_cap: usize,
    rx_poll_timeout: Duration,
    rx_spin: Duration,
) -> WardenShmRx {
    let mut scratch_bufs: Vec<Vec<u8>> = (0..batch_cap).map(|_| Vec::new()).collect();
    let mut metas: Vec<NicFrameMeta> = Vec::with_capacity(batch_cap);
    let mut spin_until: Option<Instant> = None;
    let mut events = Events::with_capacity(2);

    while !shared.rx_stop.load(Ordering::Acquire) {
        metas.clear();
        let mut batch_bytes = 0u64;
        let mut exit_after_batch = false;

        let first = match rx.try_recv_into(&mut scratch_bufs[0]) {
            Err(err) if err.is_would_block() => {
                if spin_until.is_some_and(|t| Instant::now() < t) {
                    core::hint::spin_loop();
                    continue;
                }
                spin_until = None;
                // Dekker handshake: arm, re-check the ring, then block until the switch signals.
                match rx.arm_wakeup() {
                    Ok(true) => {
                        let _ = poll.poll(&mut events, Some(rx_poll_timeout));
                        let _ = rx.disarm_wakeup();
                        continue;
                    }
                    Ok(false) => continue,
                    Err(_) => break,
                }
            }
            other => other,
        };
        let mut count = match first {
            Ok(header) => {
                let len = scratch_bufs[0].len();
                metas.push(rx_meta_from_header(&header, len));
                batch_bytes += len as u64;
                1
            }
            Err(err) if err.is_timed_out() || err.is_would_block() => {
                continue;
            }
            Err(err) if err.is_closed() || err.is_corrupted() => {
                break;
            }
            Err(_) => {
                // Single malformed frame already popped from ring; publish updated cursor.
                shared
                    .rx_consumer_idx
                    .store(rx.rx_consumer_idx(), Ordering::Release);
                continue;
            }
        };

        // Opportunistically drain additional immediately-available frames without blocking.
        while count < batch_cap && !shared.rx_stop.load(Ordering::Acquire) {
            match rx.try_recv_into(&mut scratch_bufs[count]) {
                Ok(header) => {
                    let len = scratch_bufs[count].len();
                    metas.push(rx_meta_from_header(&header, len));
                    batch_bytes += len as u64;
                    count += 1;
                }
                Err(err) if err.is_would_block() => break,
                Err(err) if err.is_closed() || err.is_corrupted() => {
                    exit_after_batch = true;
                    break;
                }
                Err(_) => {
                    // Malformed frame skipped without aborting the valid batch.
                }
            }
        }

        // Publish RX stats and the updated ring consumer cursor before invoking
        // `process_rx_batch`, so any observer woken by the driver sees consistent
        // RX counters and cursor even on weakly-ordered architectures (arm64).
        shared.rx_frames.fetch_add(count as u64, Ordering::Release);
        shared.rx_bytes.fetch_add(batch_bytes, Ordering::Release);
        shared
            .rx_consumer_idx
            .store(rx.rx_consumer_idx(), Ordering::Release);

        if count <= RX_STACK_BATCH {
            let mut stack_batch = [(EMPTY_NIC_META, EMPTY_SLICE); RX_STACK_BATCH];
            for ((dst, &meta), buf) in stack_batch
                .iter_mut()
                .zip(metas.iter())
                .zip(scratch_bufs.iter())
                .take(count)
            {
                *dst = (meta, buf.as_slice());
            }
            driver.process_rx_batch(&stack_batch[..count]);
        } else {
            let heap_batch: Vec<(NicFrameMeta, &[u8])> = metas
                .iter()
                .copied()
                .zip(scratch_bufs.iter().map(Vec::as_slice))
                .take(count)
                .collect();
            driver.process_rx_batch(&heap_batch);
        }

        // Flush ACKs/replies generated by `process_rx_batch` and let the TX/timer thread
        // re-evaluate any newly armed delayed-ACK/retransmit timers.
        flush_tx(&shared, driver.as_ref());

        if !rx_spin.is_zero() {
            spin_until = Some(Instant::now() + rx_spin);
        }

        if exit_after_batch {
            break;
        }
    }

    shared
        .rx_consumer_idx
        .store(rx.rx_consumer_idx(), Ordering::Release);
    rx
}

fn lock_tx(tx: &Mutex<Option<WardenShmTx>>) -> MutexGuard<'_, Option<WardenShmTx>> {
    tx.lock().unwrap_or_else(|e| e.into_inner())
}

/// Drains on the TX/timer thread, blocking for the ring lock. A missing TX half (taken by pause
/// or shutdown) reads as a closed ring.
fn drain_locked(
    shared: &PumpShared,
    driver: &dyn WardenNicDriver,
    backpressure_timeout: Option<Duration>,
) -> (bool, bool) {
    match lock_tx(&shared.tx).as_mut() {
        Some(tx) => drain_tx_into_ring(tx, driver, shared, backpressure_timeout),
        None => (false, true),
    }
}

/// Pushes queued TX frames on the calling thread when `inline_tx` is set and the ring is free.
/// The TX/timer thread is only woken when it has work left: the inline path was off or
/// contended (another thread is draining and may have missed these frames), the ring hit
/// backpressure or closed, or a timer is now due before the TX thread's parked deadline.
fn flush_tx(shared: &PumpShared, driver: &dyn WardenNicDriver) {
    if shared.inline_tx {
        let guard = match shared.tx.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(mut guard) = guard
            && let Some(tx) = guard.as_mut()
        {
            let (backpressure, closed) = drain_tx_into_ring(tx, driver, shared, None);
            drop(guard);
            if !backpressure && !closed && !shared.timer_due_before_tx_wakes(driver) {
                return;
            }
        }
    }
    shared.tx_wake.wake();
}

fn kick_tx(shared: &PumpShared, driver: &Weak<dyn WardenNicDriver>) {
    match driver.upgrade() {
        Some(driver) => flush_tx(shared, driver.as_ref()),
        None => shared.tx_wake.wake(),
    }
}

fn drain_tx_into_ring(
    tx: &mut WardenShmTx,
    driver: &dyn WardenNicDriver,
    shared: &PumpShared,
    backpressure_timeout: Option<Duration>,
) -> (bool, bool) {
    let mut hit_backpressure = false;
    let mut ring_closed = false;

    let _ = driver.drain_tx_batch(&mut |meta, packet| match tx.send_meta_or_wait(
        meta,
        packet,
        backpressure_timeout,
    ) {
        Ok(()) => {
            shared.tx_frames.fetch_add(1, Ordering::Release);
            shared
                .tx_bytes
                .fetch_add(packet.len() as u64, Ordering::Release);
            Ok(())
        }
        Err(err) if err.is_timed_out() || err.is_would_block() => {
            hit_backpressure = true;
            Err(ShmNicError::Ring(RingError::Full))
        }
        Err(err) if err.is_closed() => {
            ring_closed = true;
            Err(err)
        }
        Err(err) => Err(err),
    });

    (hit_backpressure, ring_closed)
}

fn run_tx_loop(
    driver: Arc<dyn WardenNicDriver>,
    shared: Arc<PumpShared>,
    default_timer_interval: Option<Duration>,
) {
    enum WakeReason {
        Stop,
        TxPending,
        TimerElapsed,
    }

    let mut next_deadline: Option<Instant> = None;

    loop {
        let (hit_backpressure, ring_closed) =
            drain_locked(&shared, driver.as_ref(), Some(TX_BACKPRESSURE_WAIT));
        if ring_closed || shared.tx_wake.is_stopping() {
            break;
        }

        let mut timer_due_now = false;
        let desired_deadline = match driver.next_timer_wait() {
            Some(wait) if wait.is_zero() => {
                timer_due_now = true;
                None
            }
            Some(wait) => {
                let now = Instant::now();
                let target = now + wait;
                let dl = match next_deadline {
                    Some(prev) => prev.min(target),
                    None => target,
                };
                if now >= dl {
                    timer_due_now = true;
                    None
                } else {
                    Some(dl)
                }
            }
            None => match default_timer_interval {
                Some(interval) => {
                    let now = Instant::now();
                    let dl = next_deadline.unwrap_or(now + interval);
                    if now >= dl {
                        timer_due_now = true;
                        None
                    } else {
                        Some(dl)
                    }
                }
                None => None,
            },
        };

        if timer_due_now {
            next_deadline = None;
            shared.timer_polls.fetch_add(1, Ordering::Release);
            driver.poll_timers();
            let (bp, closed) = drain_locked(&shared, driver.as_ref(), Some(TX_BACKPRESSURE_WAIT));
            if closed || shared.tx_wake.is_stopping() {
                break;
            }
            if bp {
                if shared.tx_wake.wait_for_retry(TX_BACKPRESSURE_RETRY) {
                    break;
                }
                continue;
            }
            if driver.next_timer_wait() == Some(Duration::ZERO) {
                thread::yield_now();
            }
            continue;
        }

        next_deadline = desired_deadline;

        if hit_backpressure {
            let now = Instant::now();
            let wait_until = match next_deadline {
                Some(dl) => dl.min(now + TX_BACKPRESSURE_RETRY),
                None => now + TX_BACKPRESSURE_RETRY,
            };
            let wait_dur = wait_until.saturating_duration_since(now);
            if shared.tx_wake.wait_for_retry(wait_dur) {
                break;
            }
            continue;
        }

        let reason = {
            let mut ctrl = shared
                .tx_wake
                .control
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(dl) = next_deadline {
                shared
                    .tx_deadline_ns
                    .store(shared.nanos_since_epoch(dl), Ordering::SeqCst);
            }
            let reason = loop {
                if ctrl.stop {
                    break WakeReason::Stop;
                }
                if ctrl.tx_pending {
                    ctrl.tx_pending = false;
                    break WakeReason::TxPending;
                }
                match next_deadline {
                    None => {
                        ctrl = shared
                            .tx_wake
                            .cvar
                            .wait(ctrl)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    Some(dl) => {
                        let now = Instant::now();
                        if now >= dl {
                            break WakeReason::TimerElapsed;
                        }
                        let rem = dl.duration_since(now);
                        let (new_ctrl, wait_res) = shared
                            .tx_wake
                            .cvar
                            .wait_timeout(ctrl, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        ctrl = new_ctrl;
                        if ctrl.stop {
                            break WakeReason::Stop;
                        }
                        if ctrl.tx_pending {
                            ctrl.tx_pending = false;
                            break WakeReason::TxPending;
                        }
                        if wait_res.timed_out() || Instant::now() >= dl {
                            break WakeReason::TimerElapsed;
                        }
                    }
                }
            };
            shared.tx_deadline_ns.store(u64::MAX, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            reason
        };

        match reason {
            WakeReason::Stop => break,
            WakeReason::TxPending => {}
            WakeReason::TimerElapsed => {
                next_deadline = None;
                shared.timer_polls.fetch_add(1, Ordering::Release);
                driver.poll_timers();
            }
        }
    }

    // Final non-blocking TX flush so any replies generated before pause/shutdown are delivered
    // without ever blocking shutdown on a stalled switch.
    let _ = drain_locked(&shared, driver.as_ref(), None);
}
