//! Virtual NIC packet-ring wire protocol (Package T5), `NicPort` / `PacketRing`
//! abstraction with publishable atomic `rx_consumer_idx`, fast in-memory bounded
//! ring implementation, and Unix-socket framed transport.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Wire magic bytes for a [`VirtNicFrameHeader`] (`"RVNC"`).
pub const NIC_FRAME_MAGIC: [u8; 4] = *b"RVNC";

/// Wire magic bytes for a [`NicHello`] version-negotiation message (`"RVNH"`).
pub const NIC_HELLO_MAGIC: [u8; 4] = *b"RVNH";

/// Current virtual NIC protocol version (`v2`).
pub const NIC_PROTOCOL_VERSION: u16 = 2;

/// Maximum payload length in a single virtual NIC frame (64 KiB TCP GSO payload
/// plus IPv6/TCP/options header headroom).
pub const MAX_NIC_PAYLOAD_LEN: usize = 65_536 + 256;

/// Default bounded ring capacity (in frames) per direction.
pub const DEFAULT_RING_CAPACITY: usize = 1024;

/// Bitflags carried in [`VirtNicFrameHeader::flags`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct NicFrameFlags(pub u16);

impl NicFrameFlags {
    /// Normal guest sandbox-to-sandbox or egress traffic.
    pub const NORMAL: Self = Self(0);
    /// Traffic arriving on or replying to a sandbox's dedicated ingress IP.
    pub const DEDICATED_INGRESS: Self = Self(1 << 0);
    /// Authenticated edge control-endpoint traffic (exec/PTY streams).
    pub const CONTROL_ENDPOINT: Self = Self(1 << 1);
    /// TX partial checksum offload requested (`csum_start`, `csum_offset`).
    pub const CSUM_TX_PARTIAL: Self = Self(1 << 2);
    /// RX checksum verified by the switch or offload path.
    pub const CSUM_RX_VERIFIED: Self = Self(1 << 3);
    /// Frame carries an unsegmented IPv4 TCP GSO super-packet (`gso_mss > 0`).
    pub const GSO_TCP_V4: Self = Self(1 << 4);
    /// Frame carries an unsegmented IPv6 TCP GSO super-packet (`gso_mss > 0`).
    pub const GSO_TCP_V6: Self = Self(1 << 5);
    /// Frame was coalesced from multiple segments on tunnel RX (GRO).
    pub const GRO_COALESCED: Self = Self(1 << 6);
    /// Control-plane ring message updating the warden's published `rx_consumer_idx`
    /// over a stream transport (payload is 8-byte little-endian `u64`).
    pub const CONSUMER_IDX_UPDATE: Self = Self(1 << 15);

    /// Combine flag sets.
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Return `true` if all bits in `other` are set in `self`.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Return `true` if either IPv4 or IPv6 TCP GSO flag is set.
    #[inline]
    pub const fn is_gso(self) -> bool {
        self.contains(Self::GSO_TCP_V4) || self.contains(Self::GSO_TCP_V6)
    }
}

/// Errors produced while encoding, decoding, or operating on virtual NIC rings.
#[derive(Debug)]
pub enum NicError {
    BufferTooShort { expected: usize, actual: usize },
    InvalidMagic([u8; 4]),
    UnsupportedVersion(u16),
    PayloadTooLarge(usize),
    NonZeroReserved,
    RingFull,
    VersionMismatch { local: (u16, u16), peer: (u16, u16) },
    Io(io::Error),
}

impl core::fmt::Display for NicError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BufferTooShort { expected, actual } => {
                write!(f, "NIC buffer too short: expected {expected}, got {actual}")
            }
            Self::InvalidMagic(m) => write!(f, "invalid NIC frame magic: {m:?}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported NIC protocol version: {v}"),
            Self::PayloadTooLarge(len) => {
                write!(f, "NIC payload {len} exceeds maximum {MAX_NIC_PAYLOAD_LEN}")
            }
            Self::NonZeroReserved => write!(f, "non-zero reserved bytes in NIC header"),
            Self::RingFull => write!(f, "NIC packet ring is full"),
            Self::VersionMismatch { local, peer } => {
                write!(
                    f,
                    "NIC protocol version negotiation failed: local={local:?}, peer={peer:?}"
                )
            }
            Self::Io(e) => write!(f, "NIC transport I/O error: {e}"),
        }
    }
}

impl std::error::Error for NicError {}

impl From<io::Error> for NicError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Check whether `version` is the supported virtual NIC protocol version (`v2`).
#[inline]
pub const fn is_supported_nic_version(version: u16) -> bool {
    version == NIC_PROTOCOL_VERSION
}

/// Fixed 20-byte handshake message exchanged when opening a stream NIC transport.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct NicHello {
    pub min_version: u16,
    pub max_version: u16,
    pub max_frame_len: u32,
    pub capabilities: u32,
}

impl NicHello {
    pub const WIRE_LEN: usize = 20;

    /// Default hello advertising this build's supported protocol version (`v2`).
    pub const fn local_default() -> Self {
        Self {
            min_version: NIC_PROTOCOL_VERSION,
            max_version: NIC_PROTOCOL_VERSION,
            max_frame_len: MAX_NIC_PAYLOAD_LEN as u32,
            capabilities: (NicFrameFlags::GSO_TCP_V4.0
                | NicFrameFlags::GSO_TCP_V6.0
                | NicFrameFlags::CSUM_TX_PARTIAL.0
                | NicFrameFlags::CSUM_RX_VERIFIED.0
                | NicFrameFlags::GRO_COALESCED.0) as u32,
        }
    }

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&NIC_HELLO_MAGIC);
        out[4..6].copy_from_slice(&self.min_version.to_le_bytes());
        out[6..8].copy_from_slice(&self.max_version.to_le_bytes());
        out[8..12].copy_from_slice(&self.max_frame_len.to_le_bytes());
        out[12..16].copy_from_slice(&self.capabilities.to_le_bytes());
        // 16..20 reserved zero
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, NicError> {
        if buf.len() < Self::WIRE_LEN {
            return Err(NicError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: buf.len(),
            });
        }
        let magic: [u8; 4] = buf[0..4].try_into().unwrap();
        if magic != NIC_HELLO_MAGIC {
            return Err(NicError::InvalidMagic(magic));
        }
        let min_version = u16::from_le_bytes([buf[4], buf[5]]);
        let max_version = u16::from_le_bytes([buf[6], buf[7]]);
        let max_frame_len = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let capabilities = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        if buf[16..20] != [0, 0, 0, 0] {
            return Err(NicError::NonZeroReserved);
        }
        Ok(Self {
            min_version,
            max_version,
            max_frame_len,
            capabilities,
        })
    }
}

/// Fixed 32-byte little-endian virtual NIC frame header (zero implicit padding).
///
/// Wire layout:
/// - `0..4`: `magic` (`"RVNC"`)
/// - `4..6`: `version: u16` (`2` only)
/// - `6..8`: `flags: u16` ([`NicFrameFlags`])
/// - `8..12`: `payload_len: u32` (up to [`MAX_NIC_PAYLOAD_LEN`])
/// - `12..14`: `gso_mss: u16` (`0` for non-GSO single packet)
/// - `14..16`: `csum_start: u16`
/// - `16..18`: `csum_offset: u16`
/// - `18..20`: `reserved: u16` (must be `0`)
/// - `20..28`: `seq: u64` (monotonic frame index for consumer-index tracking)
/// - `28..32`: `reserved2: u32` (must be `0`)
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct VirtNicFrameHeader {
    pub version: u16,
    pub flags: NicFrameFlags,
    pub payload_len: u32,
    pub gso_mss: u16,
    pub csum_start: u16,
    pub csum_offset: u16,
    pub seq: u64,
}

impl VirtNicFrameHeader {
    /// Fixed binary size in bytes (half a 64-byte cache line).
    pub const WIRE_LEN: usize = 32;

    /// Construct a new header with the current protocol version.
    pub const fn new(flags: NicFrameFlags, payload_len: u32, gso_mss: u16) -> Self {
        Self {
            version: NIC_PROTOCOL_VERSION,
            flags,
            payload_len,
            gso_mss,
            csum_start: 0,
            csum_offset: 0,
            seq: 0,
        }
    }

    /// Encode this header to its fixed 32-byte little-endian layout.
    pub fn encode(&self) -> Result<[u8; Self::WIRE_LEN], NicError> {
        if !is_supported_nic_version(self.version) {
            return Err(NicError::UnsupportedVersion(self.version));
        }
        if (self.payload_len as usize) > MAX_NIC_PAYLOAD_LEN {
            return Err(NicError::PayloadTooLarge(self.payload_len as usize));
        }
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&NIC_FRAME_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.flags.0.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..14].copy_from_slice(&self.gso_mss.to_le_bytes());
        out[14..16].copy_from_slice(&self.csum_start.to_le_bytes());
        out[16..18].copy_from_slice(&self.csum_offset.to_le_bytes());
        // 18..20 reserved = 0
        out[20..28].copy_from_slice(&self.seq.to_le_bytes());
        // 28..32 reserved2 = 0
        Ok(out)
    }

    /// Decode a header from its fixed 32-byte little-endian layout.
    pub fn decode(buf: &[u8]) -> Result<Self, NicError> {
        if buf.len() < Self::WIRE_LEN {
            return Err(NicError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: buf.len(),
            });
        }
        let magic: [u8; 4] = buf[0..4].try_into().unwrap();
        if magic != NIC_FRAME_MAGIC {
            return Err(NicError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes([buf[4], buf[5]]);
        if !is_supported_nic_version(version) {
            return Err(NicError::UnsupportedVersion(version));
        }
        let flags = NicFrameFlags(u16::from_le_bytes([buf[6], buf[7]]));
        let payload_len = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        if (payload_len as usize) > MAX_NIC_PAYLOAD_LEN {
            return Err(NicError::PayloadTooLarge(payload_len as usize));
        }
        let gso_mss = u16::from_le_bytes([buf[12], buf[13]]);
        let csum_start = u16::from_le_bytes([buf[14], buf[15]]);
        let csum_offset = u16::from_le_bytes([buf[16], buf[17]]);
        if buf[18..20] != [0, 0] || buf[28..32] != [0, 0, 0, 0] {
            return Err(NicError::NonZeroReserved);
        }
        let seq = u64::from_le_bytes(buf[20..28].try_into().unwrap());
        Ok(Self {
            version,
            flags,
            payload_len,
            gso_mss,
            csum_start,
            csum_offset,
            seq,
        })
    }
}

/// Complete virtual NIC frame: fixed header plus raw IP packet payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NicFrame {
    pub header: VirtNicFrameHeader,
    pub payload: Vec<u8>,
}

impl NicFrame {
    /// Construct a normal single-packet IP frame.
    pub fn new_ip(payload: Vec<u8>) -> Self {
        let header = VirtNicFrameHeader::new(NicFrameFlags::NORMAL, payload.len() as u32, 0);
        Self { header, payload }
    }

    /// Construct a TCP GSO super-packet frame (up to 64 KiB payload).
    pub fn new_gso_tcp(payload: Vec<u8>, gso_mss: u16, is_v6: bool) -> Self {
        let flag = if is_v6 {
            NicFrameFlags::GSO_TCP_V6
        } else {
            NicFrameFlags::GSO_TCP_V4
        }
        .union(NicFrameFlags::CSUM_TX_PARTIAL);
        let header = VirtNicFrameHeader::new(flag, payload.len() as u32, gso_mss);
        Self { header, payload }
    }

    /// Construct a control-endpoint (exec/PTY) frame.
    pub fn new_control(payload: Vec<u8>) -> Self {
        let header =
            VirtNicFrameHeader::new(NicFrameFlags::CONTROL_ENDPOINT, payload.len() as u32, 0);
        Self { header, payload }
    }

    /// Construct a dedicated-ingress frame.
    pub fn new_dedicated_ingress(payload: Vec<u8>) -> Self {
        let header =
            VirtNicFrameHeader::new(NicFrameFlags::DEDICATED_INGRESS, payload.len() as u32, 0);
        Self { header, payload }
    }

    /// Encode header + payload into a contiguous wire buffer.
    pub fn encode(&self) -> Result<Vec<u8>, NicError> {
        let mut hdr = self.header;
        hdr.payload_len = self.payload.len() as u32;
        let hdr_bytes = hdr.encode()?;
        let mut out = Vec::with_capacity(VirtNicFrameHeader::WIRE_LEN + self.payload.len());
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    /// Decode a complete frame from a wire buffer.
    pub fn decode(buf: &[u8]) -> Result<Self, NicError> {
        let header = VirtNicFrameHeader::decode(buf)?;
        let need = VirtNicFrameHeader::WIRE_LEN + header.payload_len as usize;
        if buf.len() < need {
            return Err(NicError::BufferTooShort {
                expected: need,
                actual: buf.len(),
            });
        }
        let payload = buf[VirtNicFrameHeader::WIRE_LEN..need].to_vec();
        Ok(Self { header, payload })
    }
}

/// Abstract virtual NIC packet-ring port between a warden and the worker switch.
///
/// The RX ring tracks exact monotonic cursors across implementations:
/// - **Frame-sequence domain** ([`InMemoryNicPort`], [`UnixNicPort`]): indices are
///   per-frame sequence numbers (`0, 1, 2, ...`). The switch stamps
///   `frame.header.seq = rx_producer_idx` on enqueue, and the warden publishes its
///   processed frame index.
/// - **Byte-offset domain** ([`crate::SharedMemNicPort`] backed by `rvisor-ring`):
///   indices are 8-byte-aligned monotonic shared-memory ring byte offsets (`head`/`tail`).
///   The warden reads [`crate::WardenShmNicHandle::rx_consumer_idx`] (delegating to
///   `rvisor_ring::RingConsumer::consumer_idx`) at freeze time, and [`drain_rx_from`](Self::drain_rx_from)
///   delegates to `rvisor_ring::RingProducer::drain_unconsumed_from`.
///
/// During live migration cutover (`L4`), the source switch calls [`drain_rx_from`](Self::drain_rx_from)
/// with the frozen warden's published `rx_consumer_idx` so already-consumed frames are never
/// re-sent and all unconsumed frames are forwarded in exact order (zero double delivery).
pub trait NicPort: Send + Sync {
    /// Dequeue up to `max` outbound TX frames sent by the warden.
    fn tx_dequeue_batch(&self, out: &mut Vec<NicFrame>, max: usize) -> usize;

    /// Enqueue an inbound RX frame batch from the switch to the warden.
    /// Returns the number of frames accepted.
    fn rx_enqueue_batch(&self, frames: &[NicFrame]) -> usize;

    /// Enqueue a single inbound RX frame from the switch to the warden.
    fn rx_enqueue(&self, frame: NicFrame) -> Result<u64, NicError> {
        let before = self.rx_producer_idx();
        let accepted = self.rx_enqueue_batch(&[frame]);
        if accepted == 1 {
            Ok(before)
        } else {
            Err(NicError::RingFull)
        }
    }

    /// Current published RX consumer index (frames with `seq < idx` have been consumed).
    fn rx_consumer_idx(&self) -> u64;

    /// Current RX producer index (next sequence number to be assigned on RX enqueue).
    fn rx_producer_idx(&self) -> u64;

    /// Advance the published RX consumer index monotonically (warden side) and
    /// release all retained RX frames with `seq < consumer_idx`.
    fn publish_rx_consumer_idx(&self, consumer_idx: u64);

    /// Drain all unconsumed RX frames with `seq >= consumer_idx` during move-out,
    /// returning them in exact sequence order and advancing the ring so none remain.
    fn drain_rx_from(&self, consumer_idx: u64) -> Vec<NicFrame>;

    /// Pollable fd that becomes readable when TX frames arrive while armed
    /// ([`arm_tx_wakeup`](Self::arm_tx_wakeup)). `None`: the switch loop polls this port.
    fn tx_wake_fd(&self) -> Option<RawFd> {
        None
    }

    /// Ask to be signalled on [`tx_wake_fd`](Self::tx_wake_fd) once more TX frames arrive.
    fn arm_tx_wakeup(&self) -> TxWake {
        TxWake::Pending
    }

    /// Stop signalling and clear any pending signal on [`tx_wake_fd`](Self::tx_wake_fd).
    fn disarm_tx_wakeup(&self) {}

    /// Downcast to [`crate::shm_nic::SharedMemNicPort`] when this port is backed by shared-memory
    /// rings (used by switch live self-upgrade to clone/detach ring descriptors).
    fn as_shm_nic(&self) -> Option<&crate::shm_nic::SharedMemNicPort> {
        None
    }
}

/// Result of [`NicPort::arm_tx_wakeup`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TxWake {
    /// TX is empty and open; the port signals its wake fd on the next frame.
    Armed,
    /// TX frames may be waiting; dequeue before arming again.
    Pending,
    /// TX is closed or corrupted and will never yield another frame.
    Dead,
}

/// Type alias matching the packet-ring terminology in T5.
pub type PacketRing = dyn NicPort;

// ============================================================================
// Fast In-Memory Bounded Ring Implementation
// ============================================================================

/// Paired in-memory virtual NIC port (switch-side handle implementing [`NicPort`]).
#[derive(Clone)]
pub struct InMemoryNicPort {
    inner: Arc<InMemoryRingState>,
}

/// Warden-side handle paired with an [`InMemoryNicPort`].
#[derive(Clone)]
pub struct WardenNicHandle {
    inner: Arc<InMemoryRingState>,
}

struct InMemoryRingState {
    capacity: usize,
    tx_queue: Mutex<VecDeque<NicFrame>>,
    rx_queue: Mutex<VecDeque<NicFrame>>,
    tx_producer_idx: AtomicU64,
    tx_consumer_idx: AtomicU64,
    rx_producer_idx: AtomicU64,
    rx_consumer_idx: AtomicU64,
}

impl InMemoryNicPort {
    /// Create a connected `(switch_port, warden_handle)` pair with the given per-direction ring capacity.
    pub fn pair(capacity: usize) -> (Self, WardenNicHandle) {
        let cap = capacity.max(1);
        let state = Arc::new(InMemoryRingState {
            capacity: cap,
            tx_queue: Mutex::new(VecDeque::with_capacity(cap.min(256))),
            rx_queue: Mutex::new(VecDeque::with_capacity(cap.min(256))),
            tx_producer_idx: AtomicU64::new(0),
            tx_consumer_idx: AtomicU64::new(0),
            rx_producer_idx: AtomicU64::new(0),
            rx_consumer_idx: AtomicU64::new(0),
        });
        (
            Self {
                inner: Arc::clone(&state),
            },
            WardenNicHandle { inner: state },
        )
    }

    /// Create a pair using [`DEFAULT_RING_CAPACITY`].
    pub fn pair_default() -> (Self, WardenNicHandle) {
        Self::pair(DEFAULT_RING_CAPACITY)
    }

    /// Return the current TX producer index.
    pub fn tx_producer_idx(&self) -> u64 {
        self.inner.tx_producer_idx.load(Ordering::Acquire)
    }

    /// Return the current TX consumer index.
    pub fn tx_consumer_idx(&self) -> u64 {
        self.inner.tx_consumer_idx.load(Ordering::Acquire)
    }
}

impl NicPort for InMemoryNicPort {
    fn tx_dequeue_batch(&self, out: &mut Vec<NicFrame>, max: usize) -> usize {
        if max == 0 {
            return 0;
        }
        let mut q = self.inner.tx_queue.lock().unwrap();
        let take = q.len().min(max);
        for _ in 0..take {
            if let Some(frame) = q.pop_front() {
                out.push(frame);
            }
        }
        if take > 0 {
            self.inner
                .tx_consumer_idx
                .fetch_add(take as u64, Ordering::Release);
        }
        take
    }

    fn rx_enqueue_batch(&self, frames: &[NicFrame]) -> usize {
        if frames.is_empty() {
            return 0;
        }
        let mut q = self.inner.rx_queue.lock().unwrap();
        let avail = self.inner.capacity.saturating_sub(q.len());
        let accept = frames.len().min(avail);
        let base_seq = self.inner.rx_producer_idx.load(Ordering::Relaxed);
        for (i, frame) in frames.iter().take(accept).enumerate() {
            let mut stamped = frame.clone();
            stamped.header.seq = base_seq + i as u64;
            stamped.header.payload_len = stamped.payload.len() as u32;
            q.push_back(stamped);
        }
        if accept > 0 {
            self.inner
                .rx_producer_idx
                .store(base_seq + accept as u64, Ordering::Release);
        }
        accept
    }

    fn rx_consumer_idx(&self) -> u64 {
        self.inner.rx_consumer_idx.load(Ordering::Acquire)
    }

    fn rx_producer_idx(&self) -> u64 {
        self.inner.rx_producer_idx.load(Ordering::Acquire)
    }

    fn publish_rx_consumer_idx(&self, consumer_idx: u64) {
        let mut q = self.inner.rx_queue.lock().unwrap();
        let prod = self.inner.rx_producer_idx.load(Ordering::Acquire);
        let clamped = consumer_idx.min(prod);
        let prev = self
            .inner
            .rx_consumer_idx
            .fetch_max(clamped, Ordering::AcqRel);
        let effective = prev.max(clamped);
        while let Some(front) = q.front() {
            if front.header.seq < effective {
                q.pop_front();
            } else {
                break;
            }
        }
    }

    fn drain_rx_from(&self, consumer_idx: u64) -> Vec<NicFrame> {
        let mut q = self.inner.rx_queue.lock().unwrap();
        let prod = self.inner.rx_producer_idx.load(Ordering::Acquire);
        let mut drained = Vec::new();
        while let Some(frame) = q.pop_front() {
            if frame.header.seq >= consumer_idx {
                drained.push(frame);
            }
        }
        self.inner.rx_consumer_idx.fetch_max(prod, Ordering::AcqRel);
        drained
    }
}

impl WardenNicHandle {
    /// Enqueue a single TX frame from the warden to the switch.
    pub fn tx_send(&self, mut frame: NicFrame) -> Result<u64, NicError> {
        if frame.payload.len() > MAX_NIC_PAYLOAD_LEN {
            return Err(NicError::PayloadTooLarge(frame.payload.len()));
        }
        let mut q = self.inner.tx_queue.lock().unwrap();
        if q.len() >= self.inner.capacity {
            return Err(NicError::RingFull);
        }
        let seq = self.inner.tx_producer_idx.load(Ordering::Relaxed);
        frame.header.seq = seq;
        frame.header.payload_len = frame.payload.len() as u32;
        q.push_back(frame);
        self.inner.tx_producer_idx.store(seq + 1, Ordering::Release);
        Ok(seq)
    }

    /// Enqueue a batch of TX frames from the warden to the switch.
    pub fn tx_send_batch(&self, frames: &[NicFrame]) -> usize {
        let mut q = self.inner.tx_queue.lock().unwrap();
        let avail = self.inner.capacity.saturating_sub(q.len());
        let accept = frames.len().min(avail);
        let base_seq = self.inner.tx_producer_idx.load(Ordering::Relaxed);
        let mut pushed = 0usize;
        for frame in frames.iter().take(accept) {
            if frame.payload.len() > MAX_NIC_PAYLOAD_LEN {
                break;
            }
            let mut stamped = frame.clone();
            stamped.header.seq = base_seq + pushed as u64;
            stamped.header.payload_len = stamped.payload.len() as u32;
            q.push_back(stamped);
            pushed += 1;
        }
        if pushed > 0 {
            self.inner
                .tx_producer_idx
                .store(base_seq + pushed as u64, Ordering::Release);
        }
        pushed
    }

    /// Peek up to `max` unconsumed RX frames starting at `from_seq` WITHOUT
    /// advancing the published `rx_consumer_idx`.
    ///
    /// Call [`publish_rx_consumer_idx`](Self::publish_rx_consumer_idx) once the
    /// warden has finished processing a batch so the consumer index advances at
    /// an exact batch boundary.
    pub fn rx_peek_batch(&self, from_seq: u64, out: &mut Vec<NicFrame>, max: usize) -> usize {
        if max == 0 {
            return 0;
        }
        let q = self.inner.rx_queue.lock().unwrap();
        let mut count = 0usize;
        for frame in q.iter() {
            if frame.header.seq >= from_seq {
                out.push(frame.clone());
                count += 1;
                if count == max {
                    break;
                }
            }
        }
        count
    }

    /// Publish the warden's exact RX consumer index after processing a batch,
    /// reclaiming all frames with `seq < consumer_idx`.
    pub fn publish_rx_consumer_idx(&self, consumer_idx: u64) {
        let port = InMemoryNicPort {
            inner: Arc::clone(&self.inner),
        };
        port.publish_rx_consumer_idx(consumer_idx);
    }

    /// Convenience receive: reads up to `max` frames from the current
    /// `rx_consumer_idx` and immediately publishes the advanced index at the
    /// batch boundary.
    pub fn rx_recv_batch(&self, out: &mut Vec<NicFrame>, max: usize) -> usize {
        if max == 0 {
            return 0;
        }
        let mut q = self.inner.rx_queue.lock().unwrap();
        let start_idx = self.inner.rx_consumer_idx.load(Ordering::Acquire);
        // Drop anything already below start_idx
        while let Some(front) = q.front() {
            if front.header.seq < start_idx {
                q.pop_front();
            } else {
                break;
            }
        }
        let take = q.len().min(max);
        let mut next_idx = start_idx;
        for _ in 0..take {
            if let Some(frame) = q.pop_front() {
                next_idx = frame.header.seq + 1;
                out.push(frame);
            }
        }
        if take > 0 {
            self.inner
                .rx_consumer_idx
                .fetch_max(next_idx, Ordering::AcqRel);
        }
        take
    }

    /// Read the current published RX consumer index.
    pub fn rx_consumer_idx(&self) -> u64 {
        self.inner.rx_consumer_idx.load(Ordering::Acquire)
    }

    /// Read the current RX producer index.
    pub fn rx_producer_idx(&self) -> u64 {
        self.inner.rx_producer_idx.load(Ordering::Acquire)
    }
}

// ============================================================================
// Unix-Socket Framed Virtual NIC Transport (ready for shared-memory swap-in)
// ============================================================================

/// Listener accepting framed virtual NIC connections over a Unix domain socket.
pub struct UnixNicListener {
    listener: UnixListener,
    local_hello: NicHello,
}

impl UnixNicListener {
    /// Bind a new Unix domain socket listener at `path`.
    pub fn bind(path: &Path) -> Result<Self, NicError> {
        let listener = UnixListener::bind(path)?;
        Ok(Self {
            listener,
            local_hello: NicHello::local_default(),
        })
    }

    /// Override the advertised protocol version window (useful for N / N-1 testing).
    pub fn with_hello(mut self, hello: NicHello) -> Self {
        self.local_hello = hello;
        self
    }

    /// Accept one incoming connection and complete version negotiation.
    pub fn accept(&self) -> Result<UnixNicConnection, NicError> {
        let (stream, _) = self.listener.accept()?;
        UnixNicConnection::handshake(stream, self.local_hello)
    }
}

/// Framed virtual NIC connection over a Unix domain socket supporting N / N-1
/// version negotiation and explicit consumer-index updates.
pub struct UnixNicConnection {
    stream: UnixStream,
    negotiated_version: u16,
}

impl UnixNicConnection {
    /// Connect to a listener at `path` and negotiate protocol version.
    pub fn connect(path: &Path) -> Result<Self, NicError> {
        Self::connect_with_hello(path, NicHello::local_default())
    }

    /// Connect with a custom [`NicHello`] (e.g. advertising version `N - 1`).
    pub fn connect_with_hello(path: &Path, local_hello: NicHello) -> Result<Self, NicError> {
        let stream = UnixStream::connect(path)?;
        Self::handshake(stream, local_hello)
    }

    fn handshake(mut stream: UnixStream, local: NicHello) -> Result<Self, NicError> {
        let encoded = local.encode();
        stream.write_all(&encoded)?;
        stream.flush()?;

        let mut peer_buf = [0u8; NicHello::WIRE_LEN];
        stream.read_exact(&mut peer_buf)?;
        let peer = NicHello::decode(&peer_buf)?;

        let local_ok =
            local.min_version <= NIC_PROTOCOL_VERSION && NIC_PROTOCOL_VERSION <= local.max_version;
        let peer_ok =
            peer.min_version <= NIC_PROTOCOL_VERSION && NIC_PROTOCOL_VERSION <= peer.max_version;
        if !(local_ok && peer_ok) {
            return Err(NicError::VersionMismatch {
                local: (local.min_version, local.max_version),
                peer: (peer.min_version, peer.max_version),
            });
        }

        Ok(Self {
            stream,
            negotiated_version: NIC_PROTOCOL_VERSION,
        })
    }

    /// Return the mutually negotiated protocol version (`N` or `N - 1`).
    pub const fn negotiated_version(&self) -> u16 {
        self.negotiated_version
    }

    /// Send a single framed [`NicFrame`] using the negotiated protocol version.
    pub fn send_frame(&mut self, frame: &NicFrame) -> Result<(), NicError> {
        let mut hdr = frame.header;
        hdr.version = self.negotiated_version;
        hdr.payload_len = frame.payload.len() as u32;
        let hdr_bytes = hdr.encode()?;
        self.stream.write_all(&hdr_bytes)?;
        self.stream.write_all(&frame.payload)?;
        Ok(())
    }

    /// Send an explicit RX consumer-index publication frame over the socket.
    pub fn send_consumer_idx_update(&mut self, consumer_idx: u64) -> Result<(), NicError> {
        let payload = consumer_idx.to_le_bytes().to_vec();
        let frame = NicFrame {
            header: VirtNicFrameHeader {
                version: self.negotiated_version,
                flags: NicFrameFlags::CONSUMER_IDX_UPDATE,
                payload_len: payload.len() as u32,
                gso_mss: 0,
                csum_start: 0,
                csum_offset: 0,
                seq: consumer_idx,
            },
            payload,
        };
        self.send_frame(&frame)
    }

    /// Receive a single framed [`NicFrame`] from the socket (blocking unless non-blocking mode set).
    pub fn recv_frame(&mut self) -> Result<NicFrame, NicError> {
        let mut hdr_buf = [0u8; VirtNicFrameHeader::WIRE_LEN];
        self.stream.read_exact(&mut hdr_buf)?;
        let header = VirtNicFrameHeader::decode(&hdr_buf)?;
        let mut payload = vec![0u8; header.payload_len as usize];
        if !payload.is_empty() {
            self.stream.read_exact(&mut payload)?;
        }
        Ok(NicFrame { header, payload })
    }

    /// Convert this connection into a switch-side [`UnixNicPort`] implementing [`NicPort`].
    pub fn into_nic_port(self, capacity: usize) -> Result<UnixNicPort, NicError> {
        self.stream.set_nonblocking(true)?;
        Ok(UnixNicPort {
            stream: Mutex::new(self.stream),
            negotiated_version: self.negotiated_version,
            ring: InMemoryNicPort::pair(capacity).0,
            read_buf: Mutex::new(Vec::new()),
        })
    }
}

/// Switch-side [`NicPort`] backed by a non-blocking framed [`UnixStream`].
///
/// Retains unconsumed RX frames in its internal bounded ring until the peer
/// warden publishes a `CONSUMER_IDX_UPDATE`, enabling lossless `drain_rx_from`
/// cutover over Unix sockets too.
pub struct UnixNicPort {
    stream: Mutex<UnixStream>,
    negotiated_version: u16,
    ring: InMemoryNicPort,
    read_buf: Mutex<Vec<u8>>,
}

impl UnixNicPort {
    /// Negotiated protocol version on this Unix transport.
    pub const fn negotiated_version(&self) -> u16 {
        self.negotiated_version
    }

    /// Non-blocking pump reading available frames from the Unix socket into the TX ring
    /// (and applying any `CONSUMER_IDX_UPDATE` messages).
    pub fn pump_from_socket(&self) -> Result<usize, NicError> {
        const MAX_READ_BUF: usize = 256 * 1024;
        let mut stream = self.stream.lock().unwrap();
        let mut buf = self.read_buf.lock().unwrap();
        let mut tmp = [0u8; 16_384];
        while buf.len() < MAX_READ_BUF {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(NicError::Io(e)),
            }
        }

        let mut parsed = 0usize;
        let mut consumed = 0usize;
        let warden_side = WardenNicHandle {
            inner: Arc::clone(&self.ring.inner),
        };
        while buf.len() - consumed >= VirtNicFrameHeader::WIRE_LEN {
            let hdr = VirtNicFrameHeader::decode(
                &buf[consumed..consumed + VirtNicFrameHeader::WIRE_LEN],
            )?;
            let total = VirtNicFrameHeader::WIRE_LEN + hdr.payload_len as usize;
            if buf.len() - consumed < total {
                break;
            }
            let payload = buf[consumed + VirtNicFrameHeader::WIRE_LEN..consumed + total].to_vec();

            if hdr.flags.contains(NicFrameFlags::CONSUMER_IDX_UPDATE) {
                consumed += total;
                if payload.len() == 8 {
                    let idx = u64::from_le_bytes(payload.try_into().unwrap());
                    self.ring.publish_rx_consumer_idx(idx);
                }
            } else {
                let frame = NicFrame {
                    header: hdr,
                    payload,
                };
                match warden_side.tx_send(frame) {
                    Ok(_) => {
                        consumed += total;
                        parsed += 1;
                    }
                    Err(NicError::RingFull) => break,
                    Err(err) => return Err(err),
                }
            }
        }
        if consumed > 0 {
            buf.drain(..consumed);
        }
        Ok(parsed)
    }
}

impl NicPort for UnixNicPort {
    fn tx_dequeue_batch(&self, out: &mut Vec<NicFrame>, max: usize) -> usize {
        let _ = self.pump_from_socket();
        self.ring.tx_dequeue_batch(out, max)
    }

    fn rx_enqueue_batch(&self, frames: &[NicFrame]) -> usize {
        let base_seq = self.ring.rx_producer_idx();
        let accepted = self.ring.rx_enqueue_batch(frames);
        if accepted > 0 {
            let mut stream = self.stream.lock().unwrap();
            for (i, frame) in frames.iter().take(accepted).enumerate() {
                let mut stamped = frame.clone();
                stamped.header.version = self.negotiated_version;
                stamped.header.seq = base_seq + i as u64;
                stamped.header.payload_len = stamped.payload.len() as u32;
                if let Ok(encoded) = stamped.encode() {
                    let _ = stream.write_all(&encoded);
                }
            }
        }
        accepted
    }

    fn rx_consumer_idx(&self) -> u64 {
        let _ = self.pump_from_socket();
        self.ring.rx_consumer_idx()
    }

    fn rx_producer_idx(&self) -> u64 {
        self.ring.rx_producer_idx()
    }

    fn publish_rx_consumer_idx(&self, consumer_idx: u64) {
        self.ring.publish_rx_consumer_idx(consumer_idx);
    }

    fn drain_rx_from(&self, consumer_idx: u64) -> Vec<NicFrame> {
        let _ = self.pump_from_socket();
        self.ring.drain_rx_from(consumer_idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static TEMP_CTR: AtomicUsize = AtomicUsize::new(0);

    struct TempDirGuard(std::path::PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let id = TEMP_CTR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rvisor-nic-test-{prefix}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn frame_header_requires_v2_and_supports_64k_gso() {
        assert!(!is_supported_nic_version(0));
        assert!(!is_supported_nic_version(1));
        assert!(is_supported_nic_version(NIC_PROTOCOL_VERSION));
        assert!(!is_supported_nic_version(3));

        let payload = vec![0xABu8; 65_536];
        let mut frame = NicFrame::new_gso_tcp(payload.clone(), 1460, true);
        frame.header.seq = 42;
        let wire = frame.encode().unwrap();
        let decoded = NicFrame::decode(&wire).unwrap();
        assert_eq!(decoded.header.version, NIC_PROTOCOL_VERSION);
        assert_eq!(decoded.header.gso_mss, 1460);
        assert_eq!(decoded.header.seq, 42);
        assert!(decoded.header.flags.contains(NicFrameFlags::GSO_TCP_V6));
        assert_eq!(decoded.payload.len(), 65_536);

        // Non-v2 versions (including v1) must be rejected on both encode and decode.
        for bad_ver in [0u16, 1, 3] {
            let mut bad = frame.clone();
            bad.header.version = bad_ver;
            assert!(matches!(
                bad.encode(),
                Err(NicError::UnsupportedVersion(v)) if v == bad_ver
            ));
            let mut bad_wire = wire.clone();
            bad_wire[4..6].copy_from_slice(&bad_ver.to_le_bytes());
            assert!(matches!(
                NicFrame::decode(&bad_wire),
                Err(NicError::UnsupportedVersion(v)) if v == bad_ver
            ));
        }
    }

    #[test]
    fn consumer_index_drain_prevents_double_delivery() {
        let (switch_port, warden) = InMemoryNicPort::pair(64);
        let frames: Vec<NicFrame> = (0u8..10).map(|i| NicFrame::new_ip(vec![i; 64])).collect();
        assert_eq!(switch_port.rx_enqueue_batch(&frames), 10);
        assert_eq!(switch_port.rx_producer_idx(), 10);

        // Warden peeks 6 frames, processes 4, publishes consumer_idx = 4, and freezes.
        let mut peeked = Vec::new();
        assert_eq!(warden.rx_peek_batch(0, &mut peeked, 6), 6);
        assert_eq!(peeked[0].header.seq, 0);
        assert_eq!(peeked[5].header.seq, 5);

        warden.publish_rx_consumer_idx(4);
        assert_eq!(switch_port.rx_consumer_idx(), 4);

        // Switch drains from published consumer_idx = 4 -> must get exact frames 4..10.
        let drained = switch_port.drain_rx_from(switch_port.rx_consumer_idx());
        let seqs: Vec<u64> = drained.iter().map(|f| f.header.seq).collect();
        assert_eq!(seqs, vec![4, 5, 6, 7, 8, 9]);
        assert!(switch_port.drain_rx_from(4).is_empty());
    }

    #[test]
    fn unix_socket_nic_transport_requires_v2_and_transfers_frames() {
        let dir = TempDirGuard::new("unix");
        let sock_path = dir.0.join("nic.sock");

        let listener = UnixNicListener::bind(&sock_path).unwrap();

        // v1-only peer must be rejected with VersionMismatch.
        let sock_path_v1 = sock_path.clone();
        let v1_client = std::thread::spawn(move || {
            let mut client_hello = NicHello::local_default();
            client_hello.min_version = 1;
            client_hello.max_version = 1;
            UnixNicConnection::connect_with_hello(&sock_path_v1, client_hello)
        });
        assert!(matches!(
            listener.accept(),
            Err(NicError::VersionMismatch {
                local: (2, 2),
                peer: (1, 1)
            })
        ));
        assert!(matches!(
            v1_client.join().unwrap(),
            Err(NicError::VersionMismatch {
                local: (1, 1),
                peer: (2, 2)
            })
        ));

        // v2 peer succeeds and exchanges frames + consumer-index updates.
        let sock_path_clone = sock_path.clone();
        let client_handle = std::thread::spawn(move || {
            let mut conn = UnixNicConnection::connect(&sock_path_clone).unwrap();
            assert_eq!(conn.negotiated_version(), NIC_PROTOCOL_VERSION);
            conn.send_frame(&NicFrame::new_ip(b"from-warden".to_vec()))
                .unwrap();
            let reply = conn.recv_frame().unwrap();
            assert_eq!(reply.payload, b"from-switch");
            conn.send_consumer_idx_update(reply.header.seq + 1).unwrap();
        });

        let server_conn = listener.accept().unwrap();
        assert_eq!(server_conn.negotiated_version(), NIC_PROTOCOL_VERSION);
        let port = server_conn.into_nic_port(64).unwrap();

        let mut tx = Vec::new();
        for _ in 0..50 {
            if port.tx_dequeue_batch(&mut tx, 8) > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(tx.len(), 1);
        assert_eq!(tx[0].payload, b"from-warden");

        port.rx_enqueue(NicFrame::new_ip(b"from-switch".to_vec()))
            .unwrap();
        client_handle.join().unwrap();

        for _ in 0..50 {
            if port.rx_consumer_idx() == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(port.rx_consumer_idx(), 1);
    }
}
