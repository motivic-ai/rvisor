//! Canonical wire constants for the `RVVM` shared-volume metadata protocol.

pub use crate::magic::VOLUME_FRAME_MAGIC;

/// Current `RVVM` wire protocol version.
pub const VOLUME_PROTO_VERSION: u16 = 6;
/// Oldest `RVVM` wire protocol version accepted.
pub const MIN_VOLUME_PROTO_VERSION: u16 = 6;
/// Fixed 20-byte `VolumeFrameHeader` size (`magic(4) + version(2) + msg_type(2) + len(4) + corr(8)`).
pub const VOLUME_FRAME_HEADER_LEN: usize = 20;
/// Maximum permitted `RVVM` frame payload length (16 MiB).
pub const MAX_VOLUME_FRAME_LEN: u32 = 16 * 1024 * 1024;
/// Required extent alignment granularity in bytes (4 KiB).
pub const EXTENT_ALIGN: u64 = 4096;
/// Fixed root directory inode identifier in every volume.
pub const ROOT_INODE: u64 = 1;

// ── Top-level frame message types ────────────────────────────────────────────────────────────────

pub const MSG_HELLO: u16 = 1;
pub const MSG_HELLO_ACK: u16 = 2;
pub const MSG_REQUEST: u16 = 3;
pub const MSG_RESPONSE: u16 = 4;

// ── Request discriminants ────────────────────────────────────────────────────────────────────────

pub const REQ_OPEN_SESSION: u16 = 3;
pub const REQ_LOOKUP: u16 = 4;
pub const REQ_REPORT_RECALL_PROGRESS: u16 = 21;
pub const REQ_ANNOUNCE_PAUSE: u16 = 22;
pub const REQ_POLL_RECALLS: u16 = 28;
pub const REQ_CHECK_WRITABLE_SHARED_MMAP: u16 = 29;
pub const REQ_SYMLINK: u16 = 31;
pub const REQ_GET_EXTENTS: u16 = 32;

// ── Response discriminants & error codes ─────────────────────────────────────────────────────────

pub const RESP_SESSION_OPENED: u16 = 4;
pub const WIRE_CODE_NOT_LEADER: u16 = 27;
