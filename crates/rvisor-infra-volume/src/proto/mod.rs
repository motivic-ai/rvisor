//! Versioned binary wire protocol types and codec for `rvisor-infra-volume`.
//!
//! Shared contract consumed by `rvisor-warden-volume` and the worker-side pager relay.
//! Supports version negotiation across `[MIN_VOLUME_PROTO_VERSION, VOLUME_PROTO_VERSION]`
//! (protocol versions `N` and `N - 1`).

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
pub(crate) use codec_req::{
    decode_request, decode_request_envelope, encode_request, encode_request_envelope,
};
#[allow(unused_imports)]
pub(crate) use codec_resp::{decode_response, encode_response, validate_response_wire_limits};
#[allow(unused_imports)]
pub(crate) use frame::{
    BinReader, BinWriter, decode_byte_range_lock, decode_compact_swap, decode_dir_batch_op,
    decode_extent, decode_extent_backing, decode_extent_delta, decode_external_pin,
    decode_external_ref, decode_held_lease, decode_imported_object, decode_inode_attr,
    decode_ownership_map, decode_recall_notice, decode_volume_config, encode_byte_range_lock,
    encode_compact_swap, encode_dir_batch_op, encode_extent, encode_extent_backing,
    encode_extent_delta, encode_external_pin, encode_external_ref, encode_held_lease,
    encode_imported_object, encode_inode_attr, encode_ownership_map, encode_recall_notice,
    encode_volume_config, validate_extent_wire_limits, validate_wire_len, validate_wire_str,
};
pub use frame::{VolumeFrameHeader, VolumeMessage, extent_wire_len, pack_extent_page};
pub use types::*;

/// Default and maximum byte budget for inline extent lists returned in [`VolumeResponse::Getattr`],
/// [`VolumeResponse::LeaseGranted`], and [`VolumeResponse::Extents`] (112 KiB).
///
/// Leaves 8 KiB of headroom below the 120 KiB pager relay frame ceiling for frame headers and
/// inode metadata (~1,737 blob-backed extents per page).
pub const DEFAULT_EXTENT_PAGE_BYTES: usize = 112 * 1024;

/// Maximum server-honored byte budget per [`VolumeRequest::GetExtents`] page.
pub const MAX_EXTENT_PAGE_BYTES: usize = DEFAULT_EXTENT_PAGE_BYTES;

/// Maximum number of `(file_offset, version)` entries returned inline in [`VolumeResponse::Lock`]
/// (16 bytes each = 112 KiB) before setting `extent_versions_truncated = true`.
pub const MAX_LOCK_EXTENT_VERSIONS: usize = DEFAULT_EXTENT_PAGE_BYTES / 16;

/// Maximum number of [`BlobId`]s returned by a single [`VolumeRequest::QueryAllGcRoots`] page
/// (33 bytes each, ~2.16 MiB per frame).
pub const MAX_GC_ROOTS_PAGE: u32 = 65_536;

/// Default total [`BlobId`] cap enforced by [`crate::VolumeClient::query_all_gc_roots`] across a
/// paginated walk (~550 MiB of IDs).
pub const DEFAULT_MAX_VOLUME_GC_ROOTS: usize = 1 << 24;

/// Maximum server-honored timeout for [`VolumeRequest::WaitRecalls`] in milliseconds (5 s).
///
/// Stays safely below `rvisor-worker-pager`'s 10 s `RELAY_IO_TIMEOUT` so a clean long-poll
/// timeout never trips relay I/O timeout handling.
pub const MAX_WAIT_RECALLS_TIMEOUT_MS: u32 = 5_000;

/// Maximum single string length in wire messages (64 KiB).
pub(crate) const MAX_WIRE_STRING_LEN: usize = 64 * 1024;

/// Maximum list item count per decoded vector (guards against malicious allocations).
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
