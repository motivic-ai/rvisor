#![forbid(unsafe_code)]

//! Per-machine blob cache daemon, private-copy uploader, working-set prefetch engine,
//! external bucket range cache, live-migration peer relay, and shared-volume call relay.

pub mod error;
pub mod proto;

pub use error::{ErrorCode, PagerError};
pub use proto::{
    DEFAULT_PAGER_MAX_MSG_LEN, DEFAULT_PAGER_RING_CAPACITY, MIN_PAGER_PROTO_VERSION,
    PAGER_FRAME_HEADER_LEN, PAGER_PROTO_MAGIC, PAGER_PROTO_VERSION, PagerRequest, PagerResponse,
    PrefetchRange, RequestFrame, ResponseFrame, decode_request, decode_response, encode_request,
    encode_response, is_supported_proto_version, negotiate_version, negotiate_version_range,
};
