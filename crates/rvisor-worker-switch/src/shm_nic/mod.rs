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
//! slightly above `rvisor_kernel_net::wire::NIC_DEFAULT_MAX_MSG_LEN` (`16 + 65_536 = 65_552`).
//! [`default_shm_nic_ring_config`] uses [`NIC_DEFAULT_CAPACITY`] (512 KiB ring) and sets
//! `max_msg_len = SHM_NIC_MAX_MSG_LEN` so full 64 KiB TCP GSO payloads + IPv6/TCP headers traverse
//! cleanly without truncation.
//!
//! On decode, [`decode_shm_frame`] accepts both canonical [`VirtNicFrameHeader`] (`"RVNC"`) wire
//! frames and [`rvisor_kernel_net::wire::NicFrameMeta`] (16-byte metadata) wire frames, and
//! explicit conversion helpers ([`nic_frame_meta_from_header`], [`nic_frame_to_meta`],
//! [`nic_frame_from_meta`]) provide clean bidirectional interoperability.

use std::fmt;
use std::io;

use rvisor_kernel_net::wire::NIC_DEFAULT_CAPACITY;
use rvisor_ring::{DEFAULT_SPIN_ITERS, RingConfig, RingError, RingPairConfig, SpinPolicy};

use crate::nic::{MAX_NIC_PAYLOAD_LEN, NicError, VirtNicFrameHeader};

mod port;
mod pump;
mod warden;
mod wire;

pub use port::{
    SharedMemNicPort, SharedMemNicStats, StandbySwitchShmNicPort, SwitchShmHandoverFds,
    SwitchShmHandoverMeta,
};
pub use pump::{WardenNicDriver, WardenNicPumpConfig, WardenNicPumpStats, WardenShmNicPump};
pub use warden::{
    StandbyWardenShmNic, WardenShmHandoverFds, WardenShmNicHandle, WardenShmRx, WardenShmTx,
};
pub use wire::{
    decode_shm_frame, decode_shm_frame_ref, encode_shm_frame, encode_shm_frame_into,
    nic_frame_from_meta, nic_frame_meta_from_header, nic_frame_to_meta,
};

/// Default shared-memory ring capacity per direction (512 KiB, matching
/// [`rvisor_kernel_net::wire::NIC_DEFAULT_CAPACITY`]).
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

/// Default single-direction [`RingConfig`] for a virtual NIC ring: 512 KiB capacity
/// ([`NIC_DEFAULT_CAPACITY`]), default adaptive spin, and `max_msg_len` sized to
/// [`SHM_NIC_MAX_MSG_LEN`] (`65_824` bytes) for full 64 KiB TCP GSO + IPv6/TCP headers.
pub const fn default_shm_nic_ring_config() -> RingConfig {
    RingConfig {
        capacity: NIC_DEFAULT_CAPACITY,
        max_msg_len: SHM_NIC_MAX_MSG_LEN,
        spin: SpinPolicy::Iters(DEFAULT_SPIN_ITERS),
    }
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
