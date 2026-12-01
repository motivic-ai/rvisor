//! Execute an argv in a placed sandbox through its authenticated worker.
use crate::console::locate_worker;
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::routes::{
    ApiState, execute_snapshot, get_non_null, parse_job_id, snapshot_error_response,
};
use crate::spec::parse_argv;
use crate::tenancy::{AuthIdentity, encode_hex};
use crate::worker_rpc::{WorkerRpcError, exec_on_worker};
use rvisor_protocol::{SnapshotMode, WardenExec, WardenExecResult, WorkerExecRequest};
use std::time::Duration;

fn parse(body: &[u8]) -> Result<(WardenExec, bool), String> {
    let json = parse_json(std::str::from_utf8(body).map_err(|_| "exec body is not UTF-8")?)
        .map_err(|e| e.to_string())?;
    let obj = json.as_object().ok_or("exec body must be a JSON object")?;
    let argv = parse_argv(obj.get("cmd").ok_or("missing cmd")?)?;
    let mut env = Vec::new();
    if let Some(v) = get_non_null(obj, "env") {
        for (key, val) in v.as_object().ok_or("env must be an object")? {
            env.push((
                key.clone(),
                val.as_str()
                    .ok_or("expected string environment value")?
                    .to_owned(),
            ));
        }
    }
    let workdir = get_non_null(obj, "workdir")
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or("workdir must be a string")
        })
        .transpose()?;
    let timeout_ms = get_non_null(obj, "timeout_ms")
        .map(|v| v.as_u64().ok_or("timeout_ms must be a positive integer"))
        .transpose()?;
    let snapshot = get_non_null(obj, "snapshot")
        .map(|v| v.as_bool().ok_or("snapshot must be a boolean"))
        .transpose()?
        .unwrap_or(false);
    let cmd = WardenExec {
        argv,
        env,
        workdir,
        timeout_ms,
    };
    cmd.validate().map_err(|e| e.to_string())?;
    Ok((cmd, snapshot))
}

pub(crate) fn handle(
    id: &str,
    request: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    json: bool,
) -> HttpResponse {
    let invalid = |s: &str| HttpResponse::error(json, 400, "Bad Request", "invalid_request", s);
    let job_id = match parse_job_id(id) {
        Ok(id) => id,
        Err(e) => return invalid(&e),
    };
    let (exec, snapshot) = match parse(&request.body) {
        Ok(v) => v,
        Err(e) => return invalid(&e),
    };
    let target = match locate_worker(job_id, auth, state, json, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let timeout = exec
        .timeout_ms
        .map(|ms| Duration::from_millis(ms).saturating_add(state.worker_rpc_timeout));
    let req = WorkerExecRequest {
        job_id,
        leader_term: target.leader_term,
        lease_term: target.lease_term,
        epoch: target.epoch,
        exec,
        auth: [0; 32],
    };
    let result = match exec_on_worker(
        &target.listen_addr,
        req,
        state.worker_rpc_timeout,
        timeout,
        state.peer_key.as_ref(),
    ) {
        Ok(v) => v,
        Err(WorkerRpcError::NoReply) => {
            return HttpResponse::error(
                json,
                502,
                "Bad Gateway",
                "exec_no_reply",
                "worker closed without an exec reply; execution status is unknown",
            );
        }
        Err(e) => {
            return HttpResponse::error(
                json,
                502,
                "Bad Gateway",
                "worker_unreachable",
                &e.to_string(),
            );
        }
    };
    match result {
        WardenExecResult::Failed { code, message } => {
            let (status, reason, kind) = match code {
                -3 => (404, "Not Found", "job_not_found"),
                -116 => (409, "Conflict", "stale_placement"),
                -95 => (501, "Not Implemented", "exec_unsupported"),
                -110 => (408, "Request Timeout", "exec_timeout"),
                -16 => (503, "Service Unavailable", "exec_busy"),
                -7 => (413, "Content Too Large", "exec_limit"),
                -2 | -13 | -8 | -20 | -22 => (422, "Unprocessable Content", "exec_failed"),
                _ => (500, "Internal Server Error", "exec_failed"),
            };
            HttpResponse::error(json, status, reason, kind, &message)
        }
        WardenExecResult::Exited {
            exit_code,
            stdout,
            stderr,
        } => {
            let mut obj = JsonObject::new();
            obj.insert("exit_code".into(), JsonValue::from(exit_code));
            obj.insert(
                "stdout".into(),
                JsonValue::from(String::from_utf8_lossy(&stdout).into_owned()),
            );
            obj.insert(
                "stderr".into(),
                JsonValue::from(String::from_utf8_lossy(&stderr).into_owned()),
            );
            if snapshot {
                match execute_snapshot(job_id, SnapshotMode::Fork, auth, state) {
                    Ok(ok) => {
                        obj.insert(
                            "snapshot_id".into(),
                            JsonValue::from(encode_hex(&ok.manifest.digest)),
                        );
                    }
                    Err(e) => return snapshot_error_response(job_id, e, json),
                }
            }
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
    }
}
