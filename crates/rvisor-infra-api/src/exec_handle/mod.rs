//! HTTP `/v1/sandboxes/<id>/exec/*` routes for unified managed `ExecHandle` (`#2894`).
//!
//! Preserves existing synchronous `POST /v1/sandboxes/<id>/exec` intact and exposes:
//! - `POST /v1/sandboxes/<id>/exec/start`
//! - `GET  /v1/sandboxes/<id>/exec/<exec_id>`
//! - `GET  /v1/sandboxes/<id>/exec/<exec_id>/output`
//! - `POST /v1/sandboxes/<id>/exec/<exec_id>/kill`
//! - `GET  /v1/sandboxes/<id>/exec/<exec_id>/stream` (chunked `application/x-ndjson`)

mod parse;
mod stream;

#[cfg(test)]
mod tests;

pub(crate) use stream::{ExecStreamRelay, relay_stream};

use rvisor_protocol::{
    JobId, RuntimeExecOutputSlice, RuntimeExecState, RuntimeExecStatus, WorkerExecHandleOp,
    WorkerExecHandleRequest, WorkerExecHandleResult,
};

use crate::console::{WorkerOperation, locate_worker};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{ApiState, parse_job_id};
use crate::tenancy::AuthIdentity;
use crate::worker_rpc::{WorkerRpcError, exec_handle_on_worker};

/// Dispatch `/v1/sandboxes/<id>/exec/<subpath>` requests.
pub(crate) fn dispatch(
    id_str: &str,
    action: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let Some(sub) = action.strip_prefix("exec/") else {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    };
    if sub.is_empty() {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    }

    if sub == "start" {
        if req.method != "POST" {
            return HttpResponse::method_not_allowed(true, "POST", "use POST");
        }
        return handle_start(id_str, req, auth, state);
    }

    if let Some((exec_id_str, leaf)) = sub.split_once('/') {
        if leaf.contains('/') {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown exec action");
        }
        return match leaf {
            "output" => {
                if req.method != "GET" && req.method != "HEAD" {
                    return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
                }
                handle_output(id_str, exec_id_str, req, auth, state)
            }
            "kill" => {
                if req.method != "POST" {
                    return HttpResponse::method_not_allowed(true, "POST", "use POST");
                }
                handle_kill(id_str, exec_id_str, req, auth, state)
            }
            "stream" => {
                if req.method != "GET" {
                    return HttpResponse::method_not_allowed(true, "GET", "use GET");
                }
                stream::handle_stream(id_str, exec_id_str, req, auth, state)
            }
            _ => HttpResponse::error(true, 404, "Not Found", "not_found", "unknown exec action"),
        };
    }

    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
    }
    handle_poll(id_str, sub, auth, state)
}

fn handle_start(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &e),
    };
    let start = match parse::parse_start_request(&req.body) {
        Ok(v) => v,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &e),
    };
    let target = match locate_worker(job_id, auth, state, true, WorkerOperation::ExecHandle) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let worker_req = WorkerExecHandleRequest {
        job_id,
        epoch: target.epoch,
        op: WorkerExecHandleOp::Start(start),
        auth: [0; 32],
    };
    let res = match call_unary(&target.listen_addr, worker_req, state) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match res {
        WorkerExecHandleResult::Started { exec_id, pid } => {
            let mut obj = JsonObject::new();
            obj.insert("exec_id".into(), JsonValue::from(exec_id.to_string()));
            obj.insert("pid".into(), JsonValue::from(pid));
            obj.insert("state".into(), JsonValue::from("running"));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        WorkerExecHandleResult::Error { code, message } => map_warden_error(code, &message),
        _ => unexpected_result_response(),
    }
}

fn handle_poll(
    id_str: &str,
    exec_id_str: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let (job_id, exec_id) = match parse_ids(id_str, exec_id_str) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let target = match locate_worker(job_id, auth, state, true, WorkerOperation::ExecHandle) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let worker_req = WorkerExecHandleRequest {
        job_id,
        epoch: target.epoch,
        op: WorkerExecHandleOp::Poll { exec_id },
        auth: [0; 32],
    };
    let res = match call_unary(&target.listen_addr, worker_req, state) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match res {
        WorkerExecHandleResult::Status(status) => {
            HttpResponse::json(200, "OK", &format_status(&status))
        }
        WorkerExecHandleResult::Error { code, message } => map_warden_error(code, &message),
        _ => unexpected_result_response(),
    }
}

fn handle_output(
    id_str: &str,
    exec_id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let (job_id, exec_id) = match parse_ids(id_str, exec_id_str) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (stdout_offset, stderr_offset, max_bytes) = match parse::parse_output_query(req) {
        Ok(v) => v,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &e),
    };
    let target = match locate_worker(job_id, auth, state, true, WorkerOperation::ExecHandle) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let worker_req = WorkerExecHandleRequest {
        job_id,
        epoch: target.epoch,
        op: WorkerExecHandleOp::Output {
            exec_id,
            stdout_offset,
            stderr_offset,
            max_bytes,
        },
        auth: [0; 32],
    };
    let res = match call_unary(&target.listen_addr, worker_req, state) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match res {
        WorkerExecHandleResult::Output(slice) => {
            HttpResponse::json(200, "OK", &format_output(&slice))
        }
        WorkerExecHandleResult::Error { code, message } => map_warden_error(code, &message),
        _ => unexpected_result_response(),
    }
}

fn handle_kill(
    id_str: &str,
    exec_id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let (job_id, exec_id) = match parse_ids(id_str, exec_id_str) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let signo = match parse::parse_kill_signal(&req.body) {
        Ok(s) => s,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_signal", &e),
    };
    let target = match locate_worker(job_id, auth, state, true, WorkerOperation::ExecHandle) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let worker_req = WorkerExecHandleRequest {
        job_id,
        epoch: target.epoch,
        op: WorkerExecHandleOp::Kill { exec_id, signo },
        auth: [0; 32],
    };
    let res = match call_unary(&target.listen_addr, worker_req, state) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match res {
        WorkerExecHandleResult::KillAck => {
            let mut obj = JsonObject::new();
            obj.insert("exec_id".into(), JsonValue::from(exec_id.to_string()));
            obj.insert("signaled".into(), JsonValue::from(true));
            obj.insert("signal".into(), JsonValue::from(signo));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        WorkerExecHandleResult::Error { code, message } => map_warden_error(code, &message),
        _ => unexpected_result_response(),
    }
}

pub(super) fn parse_ids(id_str: &str, exec_id_str: &str) -> Result<(JobId, u64), HttpResponse> {
    let job_id = parse_job_id(id_str)
        .map_err(|e| HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &e))?;
    let exec_id = parse::parse_exec_id(exec_id_str)
        .map_err(|e| HttpResponse::error(true, 400, "Bad Request", "invalid_exec_id", &e))?;
    Ok((job_id, exec_id))
}

fn call_unary(
    listen_addr: &str,
    req: WorkerExecHandleRequest,
    state: &ApiState,
) -> Result<WorkerExecHandleResult, HttpResponse> {
    exec_handle_on_worker(
        listen_addr,
        req,
        state.worker_rpc_timeout,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
        &state.stop,
    )
    .map_err(map_rpc_error)
}

pub(super) fn map_rpc_error(err: WorkerRpcError) -> HttpResponse {
    match err {
        WorkerRpcError::NoReply => HttpResponse::error(
            true,
            502,
            "Bad Gateway",
            "exec_no_reply",
            "worker closed without an exec handle reply",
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
        _ => HttpResponse::error(
            true,
            502,
            "Bad Gateway",
            "worker_unreachable",
            "hosting worker is unreachable",
        ),
    }
}

pub(super) fn map_warden_error(code: i32, message: &str) -> HttpResponse {
    let (status, reason, kind) = match code {
        -2 => (404, "Not Found", "exec_not_found"),
        -22 => (400, "Bad Request", "invalid_request"),
        -3 => (409, "Conflict", "worker_job_not_found"),
        -116 => (409, "Conflict", "stale_placement"),
        -95 => (501, "Not Implemented", "not_implemented"),
        -110 => (408, "Request Timeout", "exec_timeout"),
        -16 => (503, "Service Unavailable", "exec_busy"),
        -7 => (413, "Content Too Large", "exec_limit"),
        -13 | -8 | -20 => (422, "Unprocessable Content", "exec_failed"),
        _ => (500, "Internal Server Error", "exec_failed"),
    };
    HttpResponse::error(true, status, reason, kind, message)
}

pub(super) fn unexpected_result_response() -> HttpResponse {
    HttpResponse::error(
        true,
        502,
        "Bad Gateway",
        "worker_protocol_error",
        "unexpected exec handle reply from worker",
    )
}

pub(super) fn format_status(status: &RuntimeExecStatus) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "exec_id".into(),
        JsonValue::from(status.exec_id.to_string()),
    );
    match &status.state {
        RuntimeExecState::Running { pid } => {
            obj.insert("state".into(), JsonValue::from("running"));
            obj.insert("pid".into(), JsonValue::from(*pid));
        }
        RuntimeExecState::Exited { exit_code, signal } => {
            obj.insert("state".into(), JsonValue::from("exited"));
            obj.insert("exit_code".into(), JsonValue::from(*exit_code));
            if let Some(sig) = signal {
                obj.insert("signal".into(), JsonValue::from(*sig));
            }
        }
        RuntimeExecState::Failed { code, message } => {
            obj.insert("state".into(), JsonValue::from("failed"));
            obj.insert("error_code".into(), JsonValue::from(*code));
            obj.insert("error_message".into(), JsonValue::from(message.clone()));
        }
    }
    obj.insert("stdout_bytes".into(), JsonValue::from(status.stdout_bytes));
    obj.insert("stderr_bytes".into(), JsonValue::from(status.stderr_bytes));
    obj.insert(
        "stdout_dropped_bytes".into(),
        JsonValue::from(status.stdout_dropped_bytes),
    );
    obj.insert(
        "stderr_dropped_bytes".into(),
        JsonValue::from(status.stderr_dropped_bytes),
    );
    JsonValue::Object(obj)
}

pub(super) fn format_output(slice: &RuntimeExecOutputSlice) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("exec_id".into(), JsonValue::from(slice.exec_id.to_string()));
    obj.insert(
        "stdout".into(),
        JsonValue::from(String::from_utf8_lossy(&slice.stdout).into_owned()),
    );
    obj.insert("stdout_offset".into(), JsonValue::from(slice.stdout_offset));
    obj.insert(
        "stdout_next_offset".into(),
        JsonValue::from(slice.stdout_next_offset),
    );
    obj.insert(
        "stderr".into(),
        JsonValue::from(String::from_utf8_lossy(&slice.stderr).into_owned()),
    );
    obj.insert("stderr_offset".into(), JsonValue::from(slice.stderr_offset));
    obj.insert(
        "stderr_next_offset".into(),
        JsonValue::from(slice.stderr_next_offset),
    );
    obj.insert("done".into(), JsonValue::from(slice.done));
    JsonValue::Object(obj)
}
