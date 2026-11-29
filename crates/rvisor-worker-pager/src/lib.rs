#![forbid(unsafe_code)]

//! Per-machine blob cache daemon, private-copy uploader, working-set prefetch engine,
//! external bucket range cache, live-migration peer relay, and shared-volume call relay.

pub mod cache;
pub mod error;
pub mod presence;
pub mod proto;

pub use cache::{
    CacheConfig, CacheStats, LazyVerifyFailureHook, PagerBlobStore, PagerCache, PlainBlobStore,
    ResolvedBlobRange, VerifyMode,
};
pub use error::{ErrorCode, PagerError};
pub use presence::{
    PRESENCE_CHECKSUM_LEN, PRESENCE_HEADER_LEN, PRESENCE_MAGIC, PRESENCE_VERSION, PresenceRecord,
    check_or_reset_boot_marker, format_blob_filename, parse_blob_filename, read_host_boot_id,
};
pub use proto::{
    DEFAULT_PAGER_MAX_MSG_LEN, DEFAULT_PAGER_RING_CAPACITY, MIN_PAGER_PROTO_VERSION,
    PAGER_FRAME_HEADER_LEN, PAGER_PROTO_MAGIC, PAGER_PROTO_VERSION, PagerRequest, PagerResponse,
    PrefetchRange, RequestFrame, ResponseFrame, decode_request, decode_response, encode_request,
    encode_response, is_supported_proto_version, negotiate_version, negotiate_version_range,
};
