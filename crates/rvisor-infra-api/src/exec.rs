//! Execute an argv in a placed sandbox through its authenticated worker.
use crate::console::{WorkerOperation, locate_worker};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::routes::{
    ApiState, execute_snapshot, get_non_null, now_unix_ms, parse_job_id, snapshot_error_response,
};
use crate::spec::parse_argv_with;
use crate::tenancy::{AuthIdentity, encode_hex, fill_random_bytes};
use crate::worker_rpc::{WorkerRpcError, exec_on_worker};
use rvisor_protocol::{
    DEFAULT_EXEC_TIMEOUT_MS, MAX_EXEC_ENTRIES, MAX_EXEC_TIMEOUT_MS, SnapshotMode, WardenExec,
    WardenExecResult, WorkerExecRequest,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

// Covers the worker's own exec budget (2 s connect + 2 s Hello + 2 s exec/reap tail) with margin.
const WORKER_EXEC_BUDGET_MARGIN: Duration = Duration::from_secs(10);

fn worker_read_timeout(timeout_ms: u64, worker_rpc_timeout: Duration) -> Duration {
    Duration::from_millis(timeout_ms)
        .saturating_add(worker_rpc_timeout)
        .saturating_add(WORKER_EXEC_BUDGET_MARGIN)
}

#[derive(Debug)]
pub(crate) struct ExecSlots {
    used: Arc<AtomicUsize>,
    max: usize,
}

impl ExecSlots {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            used: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    fn take(&self) -> Option<ExecSlot> {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max).then_some(n + 1)
            })
            .ok()?;
        Some(ExecSlot(Arc::clone(&self.used)))
    }
}

#[derive(Debug)]
struct ExecSlot(Arc<AtomicUsize>);

impl Drop for ExecSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn parse(body: &[u8]) -> Result<(WardenExec, bool), String> {
    let json = parse_json(std::str::from_utf8(body).map_err(|_| "exec body is not UTF-8")?)
        .map_err(|e| e.to_string())?;
    let obj = json.as_object().ok_or("exec body must be a JSON object")?;
    let argv = parse_argv_with(
        obj.get("cmd").ok_or("missing cmd")?,
        "cmd",
        MAX_EXEC_ENTRIES,
    )?;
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
    let timeout_ms = match get_non_null(obj, "timeout_ms") {
        None => DEFAULT_EXEC_TIMEOUT_MS,
        Some(v) => match v.as_u64() {
            Some(ms) if (1..=MAX_EXEC_TIMEOUT_MS).contains(&ms) => ms,
            _ => {
                return Err(format!(
                    "timeout_ms must be an integer between 1 and {MAX_EXEC_TIMEOUT_MS}"
                ));
            }
        },
    };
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
    let job_id = match parse_job_id(id) {
        Ok(id) => id,
        Err(e) => return HttpResponse::error(json, 400, "Bad Request", "invalid_job_id", &e),
    };
    let (exec, snapshot) = match parse(&request.body) {
        Ok(v) => v,
        Err(e) => return HttpResponse::error(json, 400, "Bad Request", "invalid_request", &e),
    };
    let target = match locate_worker(
        job_id,
        auth,
        state,
        json,
        WorkerOperation::Exec { snapshot },
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(_slot) = state.execs.take() else {
        return HttpResponse::error(
            json,
            503,
            "Service Unavailable",
            "exec_busy",
            "too many concurrent sandbox exec requests on this API server",
        )
        .with_header("Retry-After", "1");
    };
    let mut request_id = [0u8; 16];
    if let Err(err) = fill_random_bytes(&mut request_id) {
        return HttpResponse::error(
            json,
            500,
            "Internal Server Error",
            "internal_error",
            &format!("failed to generate exec request id: {err}"),
        );
    }
    let timeout_ms = exec.timeout_ms;
    let timeout = worker_read_timeout(timeout_ms, state.worker_rpc_timeout);
    let req = WorkerExecRequest {
        job_id,
        leader_term: target.leader_term,
        lease_term: target.lease_term,
        epoch: target.epoch,
        request_id,
        issued_unix_ms: now_unix_ms(),
        exec,
        auth: [0; 32],
    };
    let result = match exec_on_worker(
        &target.listen_addr,
        req,
        state.worker_rpc_timeout,
        timeout,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
        &state.stop,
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
        Err(WorkerRpcError::Refused) => {
            return HttpResponse::error(
                json,
                503,
                "Service Unavailable",
                "worker_unavailable",
                "the hosting worker refused the connection (busy or restarting); retry",
            );
        }
        Err(WorkerRpcError::Shutdown) => {
            return HttpResponse::error(
                json,
                503,
                "Service Unavailable",
                "service_unavailable",
                "server shutting down",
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
            if code == -110 && json {
                let mut obj = JsonObject::new();
                obj.insert("error".into(), JsonValue::from("exec_timeout"));
                obj.insert("message".into(), JsonValue::from(message));
                obj.insert("timeout_ms".into(), JsonValue::from(timeout_ms));
                return HttpResponse::json(408, "Request Timeout", &JsonValue::Object(obj));
            }
            let (status, reason, kind) = match code {
                -3 => (409, "Conflict", "worker_job_not_found"),
                -74 => (409, "Conflict", "exec_request_refused"),
                -116 => (409, "Conflict", "stale_placement"),
                -95 => (501, "Not Implemented", "not_implemented"),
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
            obj.insert("timeout_ms".into(), JsonValue::from(timeout_ms));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_read_timeout_outlasts_worker_budget() {
        let worker_budget = |ms| Duration::from_millis(ms) + Duration::from_secs(6);
        assert!(worker_read_timeout(1, Duration::ZERO) > worker_budget(1));
        assert_eq!(
            worker_read_timeout(60_000, Duration::from_secs(5)),
            Duration::from_secs(75)
        );
        assert_eq!(
            worker_read_timeout(MAX_EXEC_TIMEOUT_MS, Duration::from_secs(5)),
            Duration::from_secs(3_615)
        );
        assert_eq!(worker_read_timeout(u64::MAX, Duration::MAX), Duration::MAX);
    }
}
