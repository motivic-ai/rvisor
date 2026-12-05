//! Direct sandbox filesystem HTTP/1.1 API (`/v1/sandboxes/<id>/fs/*`, `#2893`).
//!
//! Translates HTTP routes into fenced `WorkerMessage::FsRequest` sessions to the
//! hosting worker, matching the exact JSON and streaming schemas locked in
//! `crates/rvisor-rpc/schema/rvisor_http.toml` and `sdk/ts/src/fs.ts`.

mod stream;

#[cfg(test)]
mod tests;

use std::io::Read;
use std::time::Duration;

use rvisor_protocol::{
    JobId, MAX_FS_CHUNK_BYTES, RuntimeFsDirEntry, RuntimeFsFileKind, RuntimeFsRequest,
    RuntimeFsResponse, RuntimeFsStat, RuntimeFsWatchEvent, RuntimeFsWatchEventKind,
    WorkerFsOutcome, WorkerFsRequest, WorkerMessage, validate_fs_path,
};

use crate::console::{WorkerOperation, locate_worker};
use crate::http::{
    ConnectionHandoff, HttpRequest, HttpResponse, StreamBodyError, StreamDisposition,
    StreamingBody, parse_bool_query_param,
};
use crate::json::{JsonNumber, JsonObject, JsonValue};
use crate::routes::{
    ApiState, authenticate_request, deleted_response, get_non_null, parse_job_id,
    parse_json_body_object,
};
use crate::tenancy::AuthIdentity;
use crate::worker_rpc::{
    WorkerRpcError, WorkerStream, open_fs_request, read_next_worker_message, write_worker_message,
};

pub(crate) use stream::{FsReadStream, FsWatchStream, relay_read, relay_watch};

const FS_OP_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_DIR_MODE: u32 = 0o755;
const DEFAULT_FILE_MODE: u32 = 0o644;

/// Returns `true` for `PUT /v1/sandboxes/<id>/fs/file`, which streams its raw
/// `application/octet-stream` body directly to the worker without the 1 MiB buffered body cap.
pub(crate) fn is_fs_write_route(req: &HttpRequest) -> bool {
    if req.method != "PUT" {
        return false;
    }
    extract_write_sandbox_id(&req.path).is_some()
}

fn extract_write_sandbox_id(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/v1/sandboxes/")?;
    let (id, action) = rest.split_once('/')?;
    (!id.is_empty() && action == "fs/file").then_some(id)
}

/// Dispatch all `/v1/sandboxes/<id>/fs` and `/v1/sandboxes/<id>/fs/*` routes
/// (except streaming `PUT /v1/sandboxes/<id>/fs/file`, handled by [`handle_write_file`]).
pub(crate) fn dispatch_sandbox_fs(
    id_str: &str,
    action: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    match action {
        "fs" => {
            if req.method != "DELETE" {
                return HttpResponse::method_not_allowed(true, "DELETE", "use DELETE");
            }
            handle_rm(id_str, req, auth, state)
        }
        "fs/stat" => {
            if req.method != "GET" {
                return HttpResponse::method_not_allowed(true, "GET", "use GET");
            }
            handle_stat(id_str, req, auth, state)
        }
        "fs/ls" => {
            if req.method != "GET" {
                return HttpResponse::method_not_allowed(true, "GET", "use GET");
            }
            handle_ls(id_str, req, auth, state)
        }
        "fs/mkdir" => {
            if req.method != "POST" {
                return HttpResponse::method_not_allowed(true, "POST", "use POST");
            }
            handle_mkdir(id_str, req, auth, state)
        }
        "fs/mv" => {
            if req.method != "POST" {
                return HttpResponse::method_not_allowed(true, "POST", "use POST");
            }
            handle_mv(id_str, req, auth, state)
        }
        "fs/file" => {
            if req.method != "GET" {
                return HttpResponse::method_not_allowed(true, "GET, PUT", "use GET or PUT");
            }
            handle_read_file(id_str, req, auth, state)
        }
        "fs/watch" => {
            if req.method != "GET" {
                return HttpResponse::method_not_allowed(true, "GET", "use GET");
            }
            handle_watch(id_str, req, auth, state)
        }
        _ => HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            "unknown sandbox filesystem route",
        ),
    }
}

fn handle_stat(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &e),
    };
    let path = match required_path_query(req, "path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let follow_symlinks = match parse_bool_query_param(req, "follow_symlinks") {
        Ok(v) => v.unwrap_or(true),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };
    let as_root = match parse_bool_query_param(req, "as_root") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };

    let (_, _, outcome) = match send_fs_request(
        job_id,
        auth,
        state,
        RuntimeFsRequest::Stat {
            path,
            follow_symlinks,
            as_root,
        },
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match outcome {
        WorkerFsOutcome::Response(RuntimeFsResponse::Stat(stat)) => {
            HttpResponse::json(200, "OK", &stat_to_json(&stat))
        }
        WorkerFsOutcome::Error { code, message } => map_fs_errno(code, &message),
        WorkerFsOutcome::Response(_) => unexpected_worker_fs_response(),
    }
}

fn handle_ls(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &e),
    };
    let path = match required_path_query(req, "path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let as_root = match parse_bool_query_param(req, "as_root") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };

    let (_, _, outcome) = match send_fs_request(
        job_id,
        auth,
        state,
        RuntimeFsRequest::Ls {
            path: path.clone(),
            as_root,
        },
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match outcome {
        WorkerFsOutcome::Response(RuntimeFsResponse::Entries(entries)) => {
            let mut obj = JsonObject::new();
            obj.insert("path".into(), JsonValue::from(path));
            obj.insert(
                "entries".into(),
                JsonValue::Array(entries.iter().map(dir_entry_to_json).collect()),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        WorkerFsOutcome::Error { code, message } => map_fs_errno(code, &message),
        WorkerFsOutcome::Response(_) => unexpected_worker_fs_response(),
    }
}

fn handle_mkdir(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &e),
    };
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &e),
    };
    let path = match parse_required_json_path(&obj, "path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let mode = match parse_optional_json_u32(&obj, "mode") {
        Ok(v) => v.unwrap_or(DEFAULT_DIR_MODE),
        Err(resp) => return resp,
    };
    let parents = match parse_optional_json_bool(&obj, "parents") {
        Ok(v) => v.unwrap_or(false),
        Err(resp) => return resp,
    };
    let as_root = match parse_optional_json_bool(&obj, "as_root") {
        Ok(v) => v.unwrap_or(false),
        Err(resp) => return resp,
    };

    let (_, _, outcome) = match send_fs_request(
        job_id,
        auth,
        state,
        RuntimeFsRequest::Mkdir {
            path: path.clone(),
            mode,
            parents,
            as_root,
        },
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match outcome {
        WorkerFsOutcome::Response(RuntimeFsResponse::Ok) => fs_op_ok_response(&path, None),
        WorkerFsOutcome::Error { code, message } => map_fs_errno(code, &message),
        WorkerFsOutcome::Response(_) => unexpected_worker_fs_response(),
    }
}

fn handle_rm(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &e),
    };
    let path = match required_path_query(req, "path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let recursive = match parse_bool_query_param(req, "recursive") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };
    let force = match parse_bool_query_param(req, "force") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };
    let as_root = match parse_bool_query_param(req, "as_root") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };

    let (_, _, outcome) = match send_fs_request(
        job_id,
        auth,
        state,
        RuntimeFsRequest::Rm {
            path: path.clone(),
            recursive,
            force,
            as_root,
        },
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match outcome {
        WorkerFsOutcome::Response(RuntimeFsResponse::Ok) => deleted_response(&path),
        WorkerFsOutcome::Error { code, message } => map_fs_errno(code, &message),
        WorkerFsOutcome::Response(_) => unexpected_worker_fs_response(),
    }
}

fn handle_mv(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &e),
    };
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &e),
    };
    let src = match parse_required_json_path(&obj, "src") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let dst = match parse_required_json_path(&obj, "dst") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let replace = match parse_optional_json_bool(&obj, "replace") {
        Ok(v) => v.unwrap_or(false),
        Err(resp) => return resp,
    };
    let as_root = match parse_optional_json_bool(&obj, "as_root") {
        Ok(v) => v.unwrap_or(false),
        Err(resp) => return resp,
    };

    let (_, _, outcome) = match send_fs_request(
        job_id,
        auth,
        state,
        RuntimeFsRequest::Mv {
            src,
            dst: dst.clone(),
            replace,
            as_root,
        },
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match outcome {
        WorkerFsOutcome::Response(RuntimeFsResponse::Ok) => fs_op_ok_response(&dst, None),
        WorkerFsOutcome::Error { code, message } => map_fs_errno(code, &message),
        WorkerFsOutcome::Response(_) => unexpected_worker_fs_response(),
    }
}

fn handle_read_file(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &e),
    };
    let path = match required_path_query(req, "path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let offset = match parse_u64_query_param(req, "offset") {
        Ok(v) => v.unwrap_or(0),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };
    let max_bytes = match parse_u64_query_param(req, "max_bytes") {
        Ok(v) => v.unwrap_or(0),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };
    let as_root = match parse_bool_query_param(req, "as_root") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };

    let (worker, _, outcome) = match send_fs_request(
        job_id,
        auth,
        state,
        RuntimeFsRequest::Read {
            path,
            offset,
            max_bytes,
            as_root,
        },
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match outcome {
        WorkerFsOutcome::Response(RuntimeFsResponse::StreamOpened { stream_id }) => {
            HttpResponse::chunked_stream(
                "application/octet-stream",
                ConnectionHandoff::FsRead(Box::new(FsReadStream::new(worker, stream_id))),
            )
        }
        WorkerFsOutcome::Error { code, message } => map_fs_errno(code, &message),
        WorkerFsOutcome::Response(_) => unexpected_worker_fs_response(),
    }
}

fn handle_watch(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &e),
    };
    let path = match required_path_query(req, "path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let recursive = match parse_bool_query_param(req, "recursive") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };
    let as_root = match parse_bool_query_param(req, "as_root") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
    };

    let (worker, corr_id, outcome) = match send_fs_request(
        job_id,
        auth,
        state,
        RuntimeFsRequest::WatchOpen {
            path,
            recursive,
            as_root,
        },
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match outcome {
        WorkerFsOutcome::Response(RuntimeFsResponse::WatchOpened { watch_id }) => {
            HttpResponse::chunked_stream(
                "application/x-ndjson",
                ConnectionHandoff::FsWatch(Box::new(FsWatchStream::new(worker, watch_id, corr_id))),
            )
            .with_header("Cache-Control", "no-cache")
        }
        WorkerFsOutcome::Error { code, message } => map_fs_errno(code, &message),
        WorkerFsOutcome::Response(_) => unexpected_worker_fs_response(),
    }
}

/// Streaming handler for `PUT /v1/sandboxes/<id>/fs/file`.
pub(crate) fn handle_write_file(
    req: &HttpRequest,
    body: &mut StreamingBody<'_>,
    state: &ApiState,
) -> Option<(HttpResponse, StreamDisposition)> {
    let auth = match authenticate_request(req, state, true) {
        Ok(a) => a,
        Err(resp) => return Some((resp, StreamDisposition::Close)),
    };
    let Some(id_str) = extract_write_sandbox_id(&req.path) else {
        return Some((
            HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route"),
            StreamDisposition::Close,
        ));
    };
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(e) => {
            return Some((
                HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &e),
                StreamDisposition::Close,
            ));
        }
    };
    let path = match required_path_query(req, "path") {
        Ok(p) => p,
        Err(resp) => return Some((resp, StreamDisposition::Close)),
    };
    let atomic = match parse_bool_query_param(req, "atomic") {
        Ok(v) => v.unwrap_or(true),
        Err(e) => {
            return Some((
                HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
                StreamDisposition::Close,
            ));
        }
    };
    let mode = match parse_u32_query_param(req, "mode") {
        Ok(v) => v.unwrap_or(DEFAULT_FILE_MODE),
        Err(e) => {
            return Some((
                HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
                StreamDisposition::Close,
            ));
        }
    };
    let create_parents = match parse_bool_query_param(req, "create_parents") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => {
            return Some((
                HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
                StreamDisposition::Close,
            ));
        }
    };
    let as_root = match parse_bool_query_param(req, "as_root") {
        Ok(v) => v.unwrap_or(false),
        Err(e) => {
            return Some((
                HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e),
                StreamDisposition::Close,
            ));
        }
    };

    let (mut worker, corr_id, outcome) = match send_fs_request(
        job_id,
        auth,
        state,
        RuntimeFsRequest::WriteOpen {
            path: path.clone(),
            atomic,
            mode,
            create_parents,
            as_root,
        },
    ) {
        Ok(v) => v,
        Err(resp) => return Some((resp, StreamDisposition::Close)),
    };

    let stream_id = match outcome {
        WorkerFsOutcome::Response(RuntimeFsResponse::StreamOpened { stream_id }) => stream_id,
        WorkerFsOutcome::Error { code, message } => {
            return Some((map_fs_errno(code, &message), StreamDisposition::Close));
        }
        WorkerFsOutcome::Response(_) => {
            return Some((unexpected_worker_fs_response(), StreamDisposition::Close));
        }
    };

    let mut total_bytes: u64 = 0;
    let mut chunk_buf = vec![0u8; MAX_FS_CHUNK_BYTES];
    loop {
        let mut filled = 0usize;
        let mut hit_eof = false;
        while filled < MAX_FS_CHUNK_BYTES {
            match body.read(&mut chunk_buf[filled..]) {
                Ok(0) => {
                    hit_eof = true;
                    break;
                }
                Ok(n) => {
                    filled += n;
                    total_bytes = total_bytes.saturating_add(n as u64);
                }
                Err(_) => {
                    let resp = match body.take_error() {
                        Some(StreamBodyError::BadRequest(msg)) => {
                            HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg)
                        }
                        Some(StreamBodyError::TooLarge(msg)) => {
                            HttpResponse::error(true, 413, "Payload Too Large", "too_large", &msg)
                        }
                        Some(StreamBodyError::Truncated(msg)) => {
                            HttpResponse::error(true, 400, "Bad Request", "truncated_body", &msg)
                        }
                        _ => HttpResponse::error(
                            true,
                            408,
                            "Request Timeout",
                            "request_timeout",
                            "timed out reading file upload body",
                        ),
                    };
                    return Some((resp, StreamDisposition::Close));
                }
            }
        }

        let msg = WorkerMessage::FsWriteChunk {
            stream_id,
            data: chunk_buf[..filled].to_vec(),
            finish: hit_eof,
        };
        if let Err(err) = write_worker_message(&mut worker, &msg, corr_id, state.worker_rpc_timeout)
        {
            return Some((map_worker_rpc_error(err), StreamDisposition::Close));
        }
        if hit_eof {
            break;
        }
    }

    match read_next_worker_message(&mut worker, FS_OP_TIMEOUT, &state.stop) {
        Ok(Some((_, WorkerMessage::FsResponse(resp)))) if resp.job_id == job_id => {
            match resp.outcome {
                WorkerFsOutcome::Response(RuntimeFsResponse::Ok) => Some((
                    fs_op_ok_response(&path, Some(total_bytes)),
                    StreamDisposition::KeepAliveIfEof,
                )),
                WorkerFsOutcome::Error { code, message } => {
                    Some((map_fs_errno(code, &message), StreamDisposition::Close))
                }
                WorkerFsOutcome::Response(_) => {
                    Some((unexpected_worker_fs_response(), StreamDisposition::Close))
                }
            }
        }
        Ok(_) => Some((unexpected_worker_fs_response(), StreamDisposition::Close)),
        Err(err) => Some((map_worker_rpc_error(err), StreamDisposition::Close)),
    }
}

fn send_fs_request(
    job_id: JobId,
    auth: AuthIdentity,
    state: &ApiState,
    request: RuntimeFsRequest,
) -> Result<(WorkerStream, u64, WorkerFsOutcome), HttpResponse> {
    let target = locate_worker(job_id, auth, state, true, WorkerOperation::Fs)?;
    let req = WorkerFsRequest {
        leader_term: target.leader_term,
        lease_term: target.lease_term,
        job_id,
        epoch: target.epoch,
        request,
        auth: [0; 32],
    };
    open_fs_request(
        &target.listen_addr,
        req,
        state.worker_rpc_timeout,
        FS_OP_TIMEOUT,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
        &state.stop,
    )
    .map_err(map_worker_rpc_error)
}

fn map_worker_rpc_error(err: WorkerRpcError) -> HttpResponse {
    match err {
        WorkerRpcError::NoReply => HttpResponse::error(
            true,
            502,
            "Bad Gateway",
            "fs_no_reply",
            "worker closed without a filesystem reply",
        ),
        WorkerRpcError::Refused => HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "worker_unavailable",
            "the hosting worker refused the connection (busy or restarting); retry",
        ),
        WorkerRpcError::Shutdown => HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "service_unavailable",
            "server shutting down",
        ),
        WorkerRpcError::Io(_) | WorkerRpcError::Protocol(_) => HttpResponse::error(
            true,
            502,
            "Bad Gateway",
            "worker_unreachable",
            "hosting worker is unreachable",
        ),
    }
}

fn unexpected_worker_fs_response() -> HttpResponse {
    HttpResponse::error(
        true,
        502,
        "Bad Gateway",
        "worker_protocol_error",
        "unexpected filesystem reply from hosting worker",
    )
}

pub(super) fn map_fs_errno(code: i32, message: &str) -> HttpResponse {
    let (status, reason, err_code) = match code {
        -2 => (404, "Not Found", "not_found"),
        -1 | -13 => (403, "Forbidden", "permission_denied"),
        -17 => (409, "Conflict", "already_exists"),
        -39 => (409, "Conflict", "directory_not_empty"),
        -20 | -21 | -22 | -36 | -40 => (400, "Bad Request", "invalid_fs_path"),
        -3 => (409, "Conflict", "sandbox_not_running"),
        -116 => (409, "Conflict", "stale_placement"),
        -95 => (501, "Not Implemented", "not_implemented"),
        -110 => (504, "Gateway Timeout", "fs_timeout"),
        -16 => (503, "Service Unavailable", "fs_busy"),
        -28 => (507, "Insufficient Storage", "no_space"),
        _ => (500, "Internal Server Error", "fs_error"),
    };
    HttpResponse::error(true, status, reason, err_code, message)
}

fn fs_op_ok_response(path: &str, bytes_written: Option<u64>) -> HttpResponse {
    let mut obj = JsonObject::new();
    obj.insert("ok".into(), JsonValue::from(true));
    obj.insert("path".into(), JsonValue::from(path));
    if let Some(n) = bytes_written {
        obj.insert("bytes_written".into(), JsonValue::from(n));
    }
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn file_kind_str(kind: RuntimeFsFileKind) -> &'static str {
    match kind {
        RuntimeFsFileKind::Regular => "regular",
        RuntimeFsFileKind::Directory => "directory",
        RuntimeFsFileKind::Symlink => "symlink",
        RuntimeFsFileKind::Fifo => "fifo",
        RuntimeFsFileKind::CharDev => "char_dev",
        RuntimeFsFileKind::BlockDev => "block_dev",
        RuntimeFsFileKind::Socket => "socket",
        RuntimeFsFileKind::Other => "other",
    }
}

pub(super) fn watch_event_kind_str(kind: RuntimeFsWatchEventKind) -> &'static str {
    match kind {
        RuntimeFsWatchEventKind::Created => "created",
        RuntimeFsWatchEventKind::Modified => "modified",
        RuntimeFsWatchEventKind::Deleted => "deleted",
        RuntimeFsWatchEventKind::Renamed => "renamed",
        RuntimeFsWatchEventKind::AttrChanged => "attr_changed",
        RuntimeFsWatchEventKind::Overflow => "overflow",
    }
}

pub(super) fn stat_to_json(stat: &RuntimeFsStat) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("kind".into(), JsonValue::from(file_kind_str(stat.kind)));
    obj.insert("size".into(), JsonValue::from(stat.size));
    obj.insert("mode".into(), JsonValue::from(stat.mode));
    obj.insert("uid".into(), JsonValue::from(stat.uid));
    obj.insert("gid".into(), JsonValue::from(stat.gid));
    obj.insert("nlink".into(), JsonValue::from(stat.nlink));
    obj.insert("ino".into(), JsonValue::from(stat.ino));
    obj.insert(
        "atime_ns".into(),
        JsonValue::Number(JsonNumber::Int(stat.atime_ns)),
    );
    obj.insert(
        "mtime_ns".into(),
        JsonValue::Number(JsonNumber::Int(stat.mtime_ns)),
    );
    obj.insert(
        "ctime_ns".into(),
        JsonValue::Number(JsonNumber::Int(stat.ctime_ns)),
    );
    if let Some(target) = &stat.symlink_target {
        obj.insert("symlink_target".into(), JsonValue::from(target.clone()));
    }
    JsonValue::Object(obj)
}

pub(super) fn dir_entry_to_json(entry: &RuntimeFsDirEntry) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("name".into(), JsonValue::from(entry.name.clone()));
    obj.insert("kind".into(), JsonValue::from(file_kind_str(entry.kind)));
    obj.insert("ino".into(), JsonValue::from(entry.ino));
    obj.insert("size".into(), JsonValue::from(entry.size));
    obj.insert("mode".into(), JsonValue::from(entry.mode));
    obj.insert(
        "mtime_ns".into(),
        JsonValue::Number(JsonNumber::Int(entry.mtime_ns)),
    );
    JsonValue::Object(obj)
}

pub(super) fn watch_event_to_json(event: &RuntimeFsWatchEvent) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("watch_id".into(), JsonValue::from(event.watch_id));
    obj.insert("seq".into(), JsonValue::from(event.seq));
    obj.insert(
        "kind".into(),
        JsonValue::from(watch_event_kind_str(event.kind)),
    );
    obj.insert("path".into(), JsonValue::from(event.path.clone()));
    if let Some(old_path) = &event.old_path {
        obj.insert("old_path".into(), JsonValue::from(old_path.clone()));
    }
    obj.insert("is_dir".into(), JsonValue::from(event.is_dir));
    JsonValue::Object(obj)
}

/// Decode `application/x-www-form-urlencoded` / RFC 3986 `%XX` query values (`+` -> space).
pub(super) fn decode_query_value(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err("truncated percent-encoding in query parameter".to_owned());
                }
                let hi = (bytes[i + 1] as char)
                    .to_digit(16)
                    .ok_or_else(|| "invalid hex digit in query parameter".to_owned())?;
                let lo = (bytes[i + 2] as char)
                    .to_digit(16)
                    .ok_or_else(|| "invalid hex digit in query parameter".to_owned())?;
                out.push(((hi << 4) | lo) as u8);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "query parameter is not valid UTF-8".to_owned())
}

fn required_path_query(req: &HttpRequest, key: &'static str) -> Result<String, HttpResponse> {
    let raw = req.query_param(key).ok_or_else(|| {
        HttpResponse::error(
            true,
            400,
            "Bad Request",
            "missing_query_param",
            &format!("missing required query parameter `{key}`"),
        )
    })?;
    let decoded = decode_query_value(raw)
        .map_err(|e| HttpResponse::error(true, 400, "Bad Request", "invalid_query", &e))?;
    validate_fs_path(&decoded, key).map_err(|e| {
        HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_fs_path",
            &format!("invalid `{key}`: {e}"),
        )
    })?;
    Ok(decoded)
}

fn parse_u64_query_param(req: &HttpRequest, key: &str) -> Result<Option<u64>, String> {
    match req.query_param(key) {
        None => Ok(None),
        Some(raw) => raw
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("invalid integer `{raw}` for `{key}`")),
    }
}

fn parse_u32_query_param(req: &HttpRequest, key: &str) -> Result<Option<u32>, String> {
    match req.query_param(key) {
        None => Ok(None),
        Some(raw) => raw
            .trim()
            .parse::<u32>()
            .map(Some)
            .map_err(|_| format!("invalid integer `{raw}` for `{key}`")),
    }
}

fn parse_required_json_path(obj: &JsonObject, field: &'static str) -> Result<String, HttpResponse> {
    let val = get_non_null(obj, field)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                &format!("missing or non-string field `{field}`"),
            )
        })?;
    validate_fs_path(val, field).map_err(|e| {
        HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_fs_path",
            &format!("invalid `{field}`: {e}"),
        )
    })?;
    Ok(val.to_owned())
}

fn parse_optional_json_u32(
    obj: &JsonObject,
    field: &'static str,
) -> Result<Option<u32>, HttpResponse> {
    match get_non_null(obj, field) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &format!("field `{field}` must be a u32 integer"),
                )
            }),
    }
}

fn parse_optional_json_bool(
    obj: &JsonObject,
    field: &'static str,
) -> Result<Option<bool>, HttpResponse> {
    match get_non_null(obj, field) {
        None => Ok(None),
        Some(v) => v.as_bool().map(Some).ok_or_else(|| {
            HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                &format!("field `{field}` must be a boolean"),
            )
        }),
    }
}
