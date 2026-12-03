//! Provisional streaming context upload route (`POST /v1/image-builds/contexts`).
//!
//! Kept in its own module so the context transport can be replaced cleanly if a per-file
//! alternative is chosen.
//!
//! Streams a plain or gzip tar request body (`Content-Length` or `Transfer-Encoding: chunked`)
//! directly into [`rvisor_image::ingest_rootfs_tar`] against the API's blob store without
//! buffering the raw request body in memory, enforcing wire, uncompressed byte, and entry
//! budgets while streaming.
//!
//! # In-flight memory and concurrency bound
//!
//! While [`rvisor_image::ingest_rootfs_tar`] runs, regular files with declared size up to
//! 64 MiB (`STREAM_SPILL_THRESHOLD`) are held in `TreeState` memory until `finalize()` packs
//! or splits them into the blob store; regular files larger than 64 MiB stream directly into
//! the blob store in `blob_cap` (8 MiB) chunks. One upload can therefore retain up to
//! `max_uncompressed_bytes` (default [`DEFAULT_MAX_CONTEXT_BYTES`], 512 MiB) of file payloads
//! in memory, plus tree metadata for up to `max_entries` (default
//! [`DEFAULT_MAX_CONTEXT_ENTRIES`], 100,000) entries and one `blob_cap` packing buffer.
//! Capping concurrent uploads at [`MAX_CONCURRENT_CONTEXT_UPLOADS`] (default 8) bounds total
//! in-flight file payload memory to `8 * 512 MiB = 4 GiB` at default limits and keeps uploads
//! from exhausting the HTTP connection pool.

use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rvisor_image::{ImageConfig, ImageError, IngestOptions, ingest_rootfs_tar};

use crate::http::{
    BodyFraming, HttpRequest, HttpResponse, StreamBodyError, StreamDisposition, StreamFinishError,
    StreamingBody,
};
use crate::image_builds::{ImageBuildStoreError, blob_store_unavailable};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{ApiState, DEFAULT_TENANT_ID, authenticate_request};
use crate::spec::format_blob_id_hex;
use crate::tenancy::AuthIdentity;

/// Default uncompressed byte budget for a single context upload (512 MiB).
pub const DEFAULT_MAX_CONTEXT_BYTES: u64 = 512 * 1024 * 1024;
/// Default entry count budget for a single context upload (100,000 entries).
pub const DEFAULT_MAX_CONTEXT_ENTRIES: usize = 100_000;
/// Default overall deadline for a single streaming context upload (10 minutes).
pub const CONTEXT_UPLOAD_DEADLINE: Duration = Duration::from_secs(10 * 60);
/// Default maximum number of concurrently streaming context uploads.
pub const MAX_CONCURRENT_CONTEXT_UPLOADS: usize = 8;

/// Bounded concurrent upload counter for `POST /v1/image-builds/contexts`,
/// bounding in-flight `TreeState` memory and preventing uploads from exhausting connections.
#[derive(Debug)]
pub(crate) struct ContextUploadSlots {
    used: Arc<AtomicUsize>,
    max: usize,
}

impl ContextUploadSlots {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            used: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    pub(crate) fn active(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    fn try_acquire(&self) -> Option<ContextUploadGuard> {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max).then_some(n + 1)
            })
            .ok()?;
        Some(ContextUploadGuard(Arc::clone(&self.used)))
    }
}

struct ContextUploadGuard(Arc<AtomicUsize>);

impl Drop for ContextUploadGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Streaming budgets enforced on `POST /v1/image-builds/contexts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextUploadLimits {
    /// Maximum uncompressed archive bytes accepted while streaming.
    pub max_uncompressed_bytes: u64,
    /// Maximum archive entries accepted while streaming.
    pub max_entries: usize,
}

impl Default for ContextUploadLimits {
    fn default() -> Self {
        Self {
            max_uncompressed_bytes: DEFAULT_MAX_CONTEXT_BYTES,
            max_entries: DEFAULT_MAX_CONTEXT_ENTRIES,
        }
    }
}

pub(crate) fn is_context_upload_route(req: &HttpRequest) -> bool {
    req.method == "POST" && req.path == "/v1/image-builds/contexts"
}

pub(crate) fn handle_upload_context(
    req: &HttpRequest,
    body: &mut StreamingBody<'_>,
    state: &ApiState,
) -> Option<(HttpResponse, StreamDisposition)> {
    let auth = match authenticate_request(req, state, true) {
        Ok(a) => a,
        Err(resp) => return Some((resp, StreamDisposition::Close)),
    };

    let Some(specs) = state.spec_store.as_ref() else {
        return Some((
            HttpResponse::error(
                true,
                501,
                "Not Implemented",
                "blob_store_unavailable",
                "this API has no blob store configured for image build contexts (start with --blob-dir)",
            ),
            StreamDisposition::Close,
        ));
    };

    let query_tenant_id = match req.query_param("tenant_id") {
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(tid) => Some(tid),
            Err(_) => {
                return Some((
                    HttpResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        &format!("invalid `tenant_id` query parameter `{raw}`"),
                    ),
                    StreamDisposition::Close,
                ));
            }
        },
        None => None,
    };

    let effective_tenant_id = match auth {
        AuthIdentity::Tenant(auth_tid) => {
            if let Some(req_tid) = query_tenant_id
                && req_tid != auth_tid
            {
                return Some((
                    HttpResponse::error(
                        true,
                        403,
                        "Forbidden",
                        "tenant_mismatch",
                        &format!(
                            "API key belongs to tenant {auth_tid}, cannot upload context for tenant {req_tid}"
                        ),
                    ),
                    StreamDisposition::Close,
                ));
            }
            auth_tid
        }
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => {
            query_tenant_id.unwrap_or(DEFAULT_TENANT_ID)
        }
    };

    let limits = state.context_upload_limits;
    // Allow small gzip framing overhead above the uncompressed budget so incompressible streams
    // near the limit are still checked on exact uncompressed bytes while oversized wire payloads
    // are capped.
    let max_archive_bytes = limits
        .max_uncompressed_bytes
        .saturating_add((limits.max_uncompressed_bytes / 64).max(64 * 1024));

    match body.framing() {
        BodyFraming::None | BodyFraming::ContentLength(0) => {
            return Some((
                HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_archive",
                    "context upload body must be a non-empty tar or tar.gz stream",
                ),
                StreamDisposition::Close,
            ));
        }
        BodyFraming::ContentLength(len) if len > max_archive_bytes => {
            return Some((
                HttpResponse::error(
                    true,
                    413,
                    "Payload Too Large",
                    "context_too_large",
                    &format!(
                        "context upload Content-Length {len} exceeds maximum archive budget {max_archive_bytes} bytes"
                    ),
                ),
                StreamDisposition::Close,
            ));
        }
        BodyFraming::ContentLength(_) | BodyFraming::Chunked => {}
    }

    let Some(_upload_slot) = state.context_upload_slots.try_acquire() else {
        return Some((
            HttpResponse::error(
                true,
                503,
                "Service Unavailable",
                "too_many_uploads",
                "maximum concurrent context uploads reached",
            )
            .with_header("Retry-After", "1"),
            StreamDisposition::Close,
        ));
    };

    let max_entries_u64 = u64::try_from(limits.max_entries).unwrap_or(u64::MAX);
    let max_total_inodes = u32::try_from(limits.max_entries.saturating_add(1)).unwrap_or(u32::MAX);
    let opts = IngestOptions::default()
        .with_max_archive_bytes(max_archive_bytes)
        .with_max_layer_uncompressed_bytes(limits.max_uncompressed_bytes)
        .with_max_layer_entries(max_entries_u64)
        .with_max_total_uncompressed_bytes(limits.max_uncompressed_bytes)
        // `TreeState` pre-allocates 1 root directory inode, so N entries require N + 1 inodes.
        .with_max_total_inodes(max_total_inodes);

    body.set_max_wire_bytes(max_archive_bytes);

    let ingest = match ingest_rootfs_tar(
        specs.blob_store().as_ref(),
        &mut *body,
        ImageConfig::default(),
        &opts,
    ) {
        Ok(res) => res,
        Err(err) => {
            if let Some(stream_err) = body.take_error() {
                return map_stream_error(stream_err);
            }
            return Some((map_ingest_error(err), StreamDisposition::Close));
        }
    };

    if body.payload_bytes_read() == 0 {
        return Some((
            HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_archive",
                "context upload body must be a non-empty tar or tar.gz stream",
            ),
            StreamDisposition::Close,
        ));
    }

    match body.finish_within(max_archive_bytes) {
        Ok(()) => {}
        Err(StreamFinishError::TooLarge) => {
            return Some((
                HttpResponse::error(
                    true,
                    413,
                    "Payload Too Large",
                    "context_too_large",
                    &format!(
                        "context upload exceeded maximum archive budget {max_archive_bytes} bytes"
                    ),
                ),
                StreamDisposition::Close,
            ));
        }
        Err(StreamFinishError::Stream) => {
            return match body.take_error() {
                Some(stream_err) => map_stream_error(stream_err),
                None => Some((
                    HttpResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "truncated_body",
                        "truncated HTTP request body",
                    ),
                    StreamDisposition::Close,
                )),
            };
        }
    }

    if let Err(ImageBuildStoreError::TooManyContexts { limit }) = state
        .image_builds
        .record_context(effective_tenant_id, ingest.image_id)
    {
        return Some((
            HttpResponse::error(
                true,
                429,
                "Too Many Requests",
                "too_many_contexts",
                &format!("tenant has reached the limit of {limit} uploaded build contexts"),
            ),
            StreamDisposition::KeepAliveIfEof,
        ));
    }

    let entries = ingest.stats.inode_count.saturating_sub(1);
    let mut obj = JsonObject::new();
    obj.insert(
        "context".into(),
        JsonValue::from(format_blob_id_hex(&ingest.image_id)),
    );
    obj.insert("bytes".into(), JsonValue::from(ingest.stats.logical_bytes));
    obj.insert("entries".into(), JsonValue::from(entries));
    Some((
        HttpResponse::json(201, "Created", &JsonValue::Object(obj)),
        StreamDisposition::KeepAliveIfEof,
    ))
}

fn map_stream_error(err: StreamBodyError) -> Option<(HttpResponse, StreamDisposition)> {
    let resp = match err {
        StreamBodyError::Truncated(msg) => {
            HttpResponse::error(true, 400, "Bad Request", "truncated_body", &msg)
        }
        StreamBodyError::BadRequest(msg) => {
            HttpResponse::error(true, 400, "Bad Request", "bad_request", &msg)
        }
        StreamBodyError::TooLarge(msg) => {
            HttpResponse::error(true, 413, "Payload Too Large", "context_too_large", &msg)
        }
        StreamBodyError::HeadersTooLarge(msg) => HttpResponse::error(
            true,
            431,
            "Request Header Fields Too Large",
            "headers_too_large",
            &msg,
        ),
        StreamBodyError::TimedOut => HttpResponse::error(
            true,
            408,
            "Request Timeout",
            "request_timeout",
            "timed out reading HTTP request body",
        ),
        StreamBodyError::Shutdown | StreamBodyError::Io => return None,
    };
    Some((resp, StreamDisposition::Close))
}

fn map_ingest_error(err: ImageError) -> HttpResponse {
    match err {
        ImageError::InvalidArchive(msg) => classify_archive_error(&msg),
        ImageError::Io(io_err) => {
            let msg = io_err.to_string();
            if is_size_budget_msg(&msg) {
                HttpResponse::error(true, 413, "Payload Too Large", "context_too_large", &msg)
            } else if is_entry_budget_msg(&msg) {
                HttpResponse::error(
                    true,
                    413,
                    "Payload Too Large",
                    "context_too_many_entries",
                    &msg,
                )
            } else if io_err.kind() == ErrorKind::UnexpectedEof {
                HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "truncated_body",
                    &format!("truncated archive stream: {io_err}"),
                )
            } else {
                HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_archive",
                    &format!("invalid archive stream: {io_err}"),
                )
            }
        }
        ImageError::Blob(blob_err) => blob_store_unavailable(&blob_err),
        other => HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_archive",
            &other.to_string(),
        ),
    }
}

fn classify_archive_error(msg: &str) -> HttpResponse {
    if is_size_budget_msg(msg) {
        HttpResponse::error(true, 413, "Payload Too Large", "context_too_large", msg)
    } else if is_entry_budget_msg(msg) {
        HttpResponse::error(
            true,
            413,
            "Payload Too Large",
            "context_too_many_entries",
            msg,
        )
    } else {
        HttpResponse::error(true, 400, "Bad Request", "invalid_archive", msg)
    }
}

fn is_size_budget_msg(msg: &str) -> bool {
    msg.contains("max_layer_uncompressed_bytes")
        || msg.contains("max_total_uncompressed_bytes")
        || msg.contains("max_archive_bytes")
}

fn is_entry_budget_msg(msg: &str) -> bool {
    msg.contains("max_layer_entries") || msg.contains("max_total_inodes")
}
