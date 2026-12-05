//! Versioned binary wire protocol types and codec for `rvisor-warden-volume`.
//!
//! Wire-compatible with `rvisor-infra-volume` (`"RVVM"` frame magic, protocol
//! version negotiation across `[MIN_VOLUME_PROTO_VERSION, VOLUME_PROTO_VERSION]`).

mod codec_req;
mod codec_resp;
mod frame;
#[cfg(test)]
mod tests;
mod types;

pub use rvisor_protocol::wire::rvvm::{
    EXTENT_ALIGN, MAX_VOLUME_FRAME_LEN, MIN_VOLUME_PROTO_VERSION, ROOT_INODE, VOLUME_FRAME_MAGIC,
    VOLUME_PROTO_VERSION,
};

#[allow(unused_imports)]
pub(crate) use frame::{
    BLOB_EXTENT_DELTA_WIRE_LEN, BinReader, BinWriter, create_file_extent_capacity,
    decode_byte_range_lock, decode_dir_batch_op, decode_extent_delta, decode_inode_attr,
    decode_ownership_map, dir_batch_prefix, encode_byte_range_lock, encode_dir_batch_op,
    encode_extent_delta, encode_inode_attr, encode_ownership_map, publish_request_frame_len,
};
pub use frame::{VolumeFrameHeader, VolumeMessage};
pub use types::*;

/// Maximum server-honored timeout for [`VolumeRequest::WaitRecalls`] in milliseconds (5 s).
pub const MAX_WAIT_RECALLS_TIMEOUT_MS: u32 = 5_000;

/// Maximum single string length in wire messages (64 KiB).
pub(crate) const MAX_WIRE_STRING_LEN: usize = 64 * 1024;

/// Maximum list item count per decoded vector (guards against unbounded allocation).
pub(crate) const MAX_WIRE_VEC_LEN: usize = 1_000_000;

/// Unique volume identifier.
pub type VolumeId = u64;

/// Active metadata session identifier.
pub type SessionId = u64;

/// Volume-local inode identifier.
pub type InodeId = u64;

/// Monotonic file lease epoch.
pub type LeaseEpoch = u64;

/// Monotonic directory lease epoch.
pub type DirLeaseEpoch = u64;

/// Per-extent monotonic version counter.
pub type ExtentVersion = u64;

/// Monotonic volume snapshot identifier.
pub type SnapshotId = u64;

/// Client-local open file handle returned by `SharedVolumeMount::open`.
pub type OpenHandle = u64;

/// Opaque lock owner identifier supplied by warden VFS (supports POSIX process-owned
/// locks and OFD/flock locks).
pub type LockOwner = u64;

/// Returns `true` if `version` is within `[MIN_VOLUME_PROTO_VERSION, VOLUME_PROTO_VERSION]`.
pub const fn is_supported_volume_version(version: u16) -> bool {
    version >= MIN_VOLUME_PROTO_VERSION && version <= VOLUME_PROTO_VERSION
}

/// Negotiate the highest mutually supported volume protocol version with a peer advertising
/// `[peer_min, peer_max]`.
pub const fn negotiate_volume_version(peer_min: u16, peer_max: u16) -> Option<u16> {
    if peer_min > peer_max {
        return None;
    }
    let low = if peer_min > MIN_VOLUME_PROTO_VERSION {
        peer_min
    } else {
        MIN_VOLUME_PROTO_VERSION
    };
    let high = if peer_max < VOLUME_PROTO_VERSION {
        peer_max
    } else {
        VOLUME_PROTO_VERSION
    };
    if low <= high { Some(high) } else { None }
}
