use std::fmt::Write as _;
use std::time::Duration;

use rvisor_infra_log::{ExitOutcome, JobQueryStatus, JobState, SHARD_SM_VERSION_V2};
use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, HashAlgorithm, JobCreateRequest, JobId,
    JobRuntime, PlacementRecord, RECORD_VERSION, SnapshotMode, SnapshotParts, SnapshotRequest,
    SnapshotStatus,
};

use crate::backend::BackendError;
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::tenancy::{AuthIdentity, QuotaDenial};
use crate::worker_rpc::send_snapshot_request;

use super::attach_query::{
    WorkerLookupError, manifest_not_found, not_resumable_response, resolve_worker,
};
use super::create_parse::get_non_null;
use super::parse_helpers::{job_tier_str, now_unix_ms, parse_digest, parse_job_id, parse_kv_lines};
use super::view::backend_unavailable_response;
use super::{
    ApiState, DEFAULT_TENANT_ID, DEFAULT_WAIT_TIMEOUT_MS, GPU_RESUME_WAIT_TIMEOUT_MS,
    VIVID_NO_CHECKPOINT,
};

pub(super) fn handle_delete_snapshot(
    manifest_hex: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let digest = match parse_digest(manifest_hex, "manifest_digest") {
        Ok(d) if d != [0u8; 32] => d,
        Ok(_) => {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_manifest_digest",
                "manifest_digest must be non-zero",
            );
        }
        Err(msg) => {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_manifest_digest",
                &msg,
            );
        }
    };

    let tenant_id = match auth {
        AuthIdentity::Tenant(tid) => tid,
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => match req.query_param("tenant_id") {
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(tid) => tid,
                Err(_) => {
                    return HttpResponse::error(
                        wants_json,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "query parameter `tenant_id` must be an unsigned integer",
                    );
                }
            },
            None => DEFAULT_TENANT_ID,
        },
    };

    match state.backend.remove_manifest_owner(tenant_id, digest) {
        Ok(Ok(true)) => {
            let hex = hex_string(&digest);
            if wants_json {
                let mut obj = JsonObject::new();
                obj.insert("deleted".into(), JsonValue::from(true));
                obj.insert("manifest_digest".into(), JsonValue::from(hex));
                HttpResponse::json(200, "OK", &JsonValue::Object(obj))
            } else {
                HttpResponse::text(200, "OK", format!("deleted {hex}\n"))
            }
        }
        Ok(Ok(false)) => HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "snapshot_not_found",
            &manifest_not_found(&digest),
        ),
        Ok(Err(msg)) => {
            HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg)
        }
        Err(err) => backend_unavailable_response(&err, wants_json),
    }
}

pub(super) fn handle_snapshot(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };
    let mode = match parse_snapshot_mode(req) {
        Ok(Some(m)) => m,
        Ok(None) => {
            if let Err(err) = snapshot_target(job_id, auth, state) {
                return snapshot_error_response(job_id, err, wants_json);
            }
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "not_implemented",
                "snapshot modes `template` and `pass` are not served by the API yet",
            );
        }
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };
    let ok = match execute_snapshot(job_id, mode, auth, state) {
        Ok(ok) => ok,
        Err(err) => return snapshot_error_response(job_id, err, wants_json),
    };
    let digest = hex_string(&ok.manifest.digest);
    if wants_json {
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
        obj.insert("mode".into(), JsonValue::from(snapshot_mode_str(mode)));
        obj.insert("snapshot_id".into(), JsonValue::from(digest.as_str()));
        obj.insert("manifest_digest".into(), JsonValue::from(digest));
        obj.insert(
            "captured_parts".into(),
            JsonValue::from(u64::from(ok.captured_parts.0)),
        );
        HttpResponse::json(200, "OK", &JsonValue::Object(obj))
    } else {
        HttpResponse::text(
            200,
            "OK",
            format!(
                "job_id={}\nmode={}\nsnapshot_id={digest}\nmanifest_digest={digest}\ncaptured_parts={}\n",
                job_id,
                snapshot_mode_str(mode),
                ok.captured_parts.0
            ),
        )
    }
}

/// `fork` (keep running, the default) or `stop`; `None` for the SDK's `template` and `pass`.
fn parse_snapshot_mode(req: &HttpRequest) -> Result<Option<SnapshotMode>, String> {
    let body = std::str::from_utf8(&req.body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();
    let raw = if body.is_empty() {
        None
    } else if body.starts_with('{') {
        let val = parse_json(body).map_err(|e| format!("invalid JSON: {e}"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| "snapshot body must be a JSON object".to_owned())?;
        match get_non_null(obj, "mode") {
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| "`mode` must be a string".to_owned())?
                    .to_owned(),
            ),
            None => None,
        }
    } else {
        parse_kv_lines(body)?.get("mode").cloned()
    };
    match raw
        .as_deref()
        .map(|m| m.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("fork") => Ok(Some(SnapshotMode::Fork)),
        Some("stop") => Ok(Some(SnapshotMode::Stop)),
        Some("template" | "pass") => Ok(None),
        Some(other) => Err(format!(
            "invalid snapshot mode `{other}`: expected `fork` (keep running) or `stop`"
        )),
    }
}

pub(crate) const fn snapshot_mode_str(mode: SnapshotMode) -> &'static str {
    match mode {
        SnapshotMode::Fork => "fork",
        SnapshotMode::Stop => "stop",
        SnapshotMode::Pass => "pass",
        SnapshotMode::Move => "move",
    }
}

pub(crate) fn snapshot_error_response(
    job_id: JobId,
    err: SnapshotOpError,
    wants_json: bool,
) -> HttpResponse {
    let id = job_id.to_string();
    match err {
        SnapshotOpError::NotCheckpointable => {
            not_resumable_response(VIVID_NO_CHECKPOINT, wants_json)
        }
        SnapshotOpError::NotFound => HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {id} not found"),
        ),
        SnapshotOpError::NotRunning(st) => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "not_running",
            &format!("sandbox {id} is {st}"),
        ),
        SnapshotOpError::Refused(status, msg) => {
            let (code, reason, error) = match status {
                SnapshotStatus::Committed | SnapshotStatus::Failed => {
                    (500, "Internal Server Error", "snapshot_failed")
                }
                SnapshotStatus::NotFound => (409, "Conflict", "worker_job_not_found"),
                SnapshotStatus::AlreadyExited => (409, "Conflict", "not_running"),
                SnapshotStatus::StaleTerm => (409, "Conflict", "stale_term"),
            };
            HttpResponse::error(wants_json, code, reason, error, &msg)
        }
        SnapshotOpError::StopNotRecorded(msg) => {
            HttpResponse::error(wants_json, 409, "Conflict", "stop_not_recorded", &msg)
        }
        SnapshotOpError::StopUnconfirmed(msg) => HttpResponse::error(
            wants_json,
            503,
            "Service Unavailable",
            "stop_unconfirmed",
            &msg,
        )
        .with_header("Retry-After", "1"),
        SnapshotOpError::WorkerNotFound(msg) => HttpResponse::error(
            wants_json,
            503,
            "Service Unavailable",
            "worker_not_found",
            &msg,
        ),
        SnapshotOpError::WorkerUnreachable(msg) => {
            HttpResponse::error(wants_json, 502, "Bad Gateway", "worker_unreachable", &msg)
        }
        SnapshotOpError::BackendUnavailable(err) => backend_unavailable_response(&err, wants_json),
    }
}

/// Time a worker may take to answer a CPU-only snapshot: the warden's 30 s snapshot
/// timeout plus a stop's exit wait, with headroom.
pub(super) const SNAPSHOT_RPC_TIMEOUT: Duration = Duration::from_secs(45);

/// Time a worker may take to answer a GPU snapshot: the worker's 210 s maximum GPU
/// snapshot timeout plus 15 s stop/RPC headroom (Issue #1951).
pub(super) const GPU_SNAPSHOT_RPC_TIMEOUT: Duration = Duration::from_secs(225);

pub(super) fn snapshot_rpc_timeout(create_request: Option<&JobCreateRequest>) -> Duration {
    if create_request.is_some_and(|r| r.gpu_count > 0) {
        GPU_SNAPSHOT_RPC_TIMEOUT
    } else {
        SNAPSHOT_RPC_TIMEOUT
    }
}

pub(super) fn default_wait_ready_timeout_ms(
    configured_default_ms: u64,
    gpu_count: u16,
    has_manifest: bool,
) -> u64 {
    if gpu_count > 0 && has_manifest && configured_default_ms == DEFAULT_WAIT_TIMEOUT_MS {
        GPU_RESUME_WAIT_TIMEOUT_MS
    } else {
        configured_default_ms
    }
}

pub(crate) struct SnapshotOk {
    pub(crate) manifest: BlobId,
    pub(crate) captured_parts: SnapshotParts,
}

pub(crate) enum SnapshotOpError {
    NotCheckpointable,
    NotFound,
    NotRunning(&'static str),
    Refused(SnapshotStatus, String),
    StopNotRecorded(String),
    StopUnconfirmed(String),
    WorkerNotFound(String),
    WorkerUnreachable(String),
    BackendUnavailable(BackendError),
}

fn is_stop_exit_for_placement(record: ExitRecord, placement: PlacementRecord) -> bool {
    record.reason == ExitReason::Moved
        && record.worker_id == placement.worker_id
        && record.epoch == placement.epoch
        && record.attempt == placement.attempt
}

/// The answer to a stop on a job the log already shows stopped: the manifest this incarnation's
/// stop recorded, or `StopNotRecorded` when it recorded none.
fn stopped_manifest(
    job_id: JobId,
    q: &JobQueryStatus,
    state: &ApiState,
) -> Result<SnapshotOk, SnapshotOpError> {
    if let Some(digest) = q.current_snapshot() {
        let tenant_id = q.create_request.map_or(DEFAULT_TENANT_ID, |r| r.tenant_id);
        let manifest_ok = state
            .backend
            .manifest_owned(tenant_id, digest)
            .map_err(SnapshotOpError::BackendUnavailable)?;
        if manifest_ok {
            return Ok(SnapshotOk {
                manifest: BlobId::new(
                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                    digest,
                ),
                captured_parts: SnapshotParts::FS_AND_MEMORY,
            });
        }
    }
    Err(SnapshotOpError::StopNotRecorded(format!(
        "sandbox {} is stopped, but the stop of this incarnation recorded no manifest",
        job_id,
    )))
}

/// Shared snapshot workflow for HTTP `POST /v1/sandboxes/<id>/snapshot` and `RVRP`
/// `METHOD_SNAPSHOT_SANDBOX`: ask the hosting worker for a memory+filesystem snapshot at the
/// job's current placement and return the committed manifest, recorded in the log as owned
/// by the job's tenant. A `Stop` snapshot answers after the sandbox exited; its `Moved` exit
/// is committed here, before returning, so a resume sent right after cannot find the job
/// still live.
pub(crate) fn execute_snapshot(
    job_id: JobId,
    mode: SnapshotMode,
    auth: AuthIdentity,
    state: &ApiState,
) -> Result<SnapshotOk, SnapshotOpError> {
    snapshot_job(job_id, mode, auth, state, true)
}

fn snapshot_target(
    job_id: JobId,
    auth: AuthIdentity,
    state: &ApiState,
) -> Result<JobQueryStatus, SnapshotOpError> {
    let q = state
        .backend
        .query_job(job_id)
        .map_err(SnapshotOpError::BackendUnavailable)?;
    let owned = q.create_request.is_some_and(|r| match auth {
        AuthIdentity::Tenant(tid) => r.tenant_id == tid,
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => true,
    });
    if !q.found || !owned {
        return Err(SnapshotOpError::NotFound);
    }
    if q.create_request
        .is_some_and(|r| r.runtime == JobRuntime::Vivid)
    {
        return Err(SnapshotOpError::NotCheckpointable);
    }
    Ok(q)
}

/// `record_owner` is false only for a fork, whose child's create record claims the manifest
/// (see `create_sandbox`).
pub(super) fn snapshot_job(
    job_id: JobId,
    mode: SnapshotMode,
    auth: AuthIdentity,
    state: &ApiState,
    record_owner: bool,
) -> Result<SnapshotOk, SnapshotOpError> {
    let q = snapshot_target(job_id, auth, state)?;
    if mode == SnapshotMode::Stop
        && q.state == JobState::Exited
        && q.exit.is_some_and(|e| e.reason == ExitReason::Moved)
    {
        return stopped_manifest(job_id, &q, state);
    }
    let Some(placement) = q.placement else {
        return Err(SnapshotOpError::NotRunning(sandbox_state_str(
            q.state,
            q.exit.map(|e| e.reason),
        )));
    };
    // A log too old to record a manifest's owner (or a stop), or a mixed-version shard whose
    // effective state-machine version is below v2, fails this check: refuse before the worker
    // touches the sandbox.
    let caps = state
        .backend
        .shard_capabilities(job_id.shard)
        .map_err(SnapshotOpError::BackendUnavailable)?;
    if caps.effective_version < SHARD_SM_VERSION_V2 {
        return Err(SnapshotOpError::BackendUnavailable(BackendError::new(
            format!(
                "shard {} effective state-machine version v{} does not support snapshots/stops (requires v{})",
                job_id.shard, caps.effective_version, SHARD_SM_VERSION_V2
            ),
        )));
    }
    let worker = match resolve_worker(job_id, &placement, state) {
        Ok(w) => w,
        Err(WorkerLookupError::Backend(err)) => {
            return Err(SnapshotOpError::BackendUnavailable(err));
        }
        Err(WorkerLookupError::NotFound(msg)) => {
            return Err(SnapshotOpError::WorkerNotFound(msg));
        }
    };
    let (_, leader_term, _) = state
        .backend
        .ping_shard(job_id.shard)
        .map_err(SnapshotOpError::BackendUnavailable)?;
    let req = SnapshotRequest {
        leader_term,
        lease_term: worker.lease_term,
        job_id,
        epoch: placement.epoch,
        mode,
        parts: SnapshotParts::FS_AND_MEMORY,
    };
    let rpc_timeout = snapshot_rpc_timeout(q.create_request.as_ref());
    let resp = send_snapshot_request(
        &worker.listen_addr,
        req,
        rpc_timeout,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
    )
    .map_err(|e| SnapshotOpError::WorkerUnreachable(e.to_string()))?;
    if resp.status != SnapshotStatus::Committed {
        if mode == SnapshotMode::Stop
            && resp.status == SnapshotStatus::AlreadyExited
            && resp.epoch == placement.epoch
        {
            let after = state
                .backend
                .query_job(job_id)
                .map_err(SnapshotOpError::BackendUnavailable)?;
            if after.found
                && after.state == JobState::Exited
                && after
                    .exit
                    .is_some_and(|e| is_stop_exit_for_placement(e, placement))
            {
                return stopped_manifest(job_id, &after, state);
            }
            if after.found
                && after.state.is_live()
                && after.placement == Some(placement)
                && let Some(digest) = after.last_snapshot
                && after.last_snapshot_incarnation == after.incarnation
            {
                // A plain snapshot of this incarnation followed by the sandbox's own exit also matches; the next call after the exit is recorded answers 409 not_running.
                return Err(SnapshotOpError::StopUnconfirmed(format!(
                    "sandbox {} stopped at manifest {} but the log has not confirmed the stop",
                    job_id,
                    hex_string(&digest)
                )));
            }
        }
        return Err(SnapshotOpError::Refused(resp.status, resp.message));
    }
    if resp.manifest.tag != BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index) {
        return Err(SnapshotOpError::Refused(
            SnapshotStatus::Failed,
            format!(
                "manifest {:?} is not a sha256 index blob",
                resp.manifest.tag
            ),
        ));
    }
    if record_owner {
        state
            .backend
            .record_manifest_owner(job_id, resp.manifest.digest, q.incarnation)
            .and_then(|recorded| recorded.map_err(BackendError::new))
            .map_err(SnapshotOpError::BackendUnavailable)?;
    }
    if mode == SnapshotMode::Stop {
        // Confirm the stop in the log before answering; on an unconfirmed outcome read the
        // job back in case the append or the worker's exit report already landed.
        let stop = state.backend.append_exit_with_result(
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Moved,
                worker_id: placement.worker_id,
                epoch: placement.epoch,
                attempt: placement.attempt,
                exit_code: 0,
                exited_at_unix_ms: now_unix_ms(),
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(resp.manifest),
        );
        let confirmed = match stop {
            Ok(Ok(ExitOutcome::Recorded { .. })) => true,
            Ok(Ok(ExitOutcome::Deduplicated { record, .. })) => {
                if !is_stop_exit_for_placement(record, placement) {
                    return Err(SnapshotOpError::StopNotRecorded(format!(
                        "sandbox {} exited ({:?}) before its stop at manifest {} was recorded",
                        job_id,
                        record.reason,
                        hex_string(&resp.manifest.digest)
                    )));
                }
                true
            }
            Ok(Ok(ExitOutcome::NonTerminalMoved { .. })) => {
                return Err(SnapshotOpError::StopNotRecorded(format!(
                    "sandbox {} stopped at manifest {} but the log did not record the stop \
                     (a move is open, or the log predates stops)",
                    job_id,
                    hex_string(&resp.manifest.digest)
                )));
            }
            Ok(Err(_)) | Err(_) => false,
        };
        if !confirmed {
            let confirmed_on_read = state.backend.query_job(job_id).is_ok_and(|after| {
                after.found
                    && after.state == JobState::Exited
                    && after
                        .exit
                        .is_some_and(|e| is_stop_exit_for_placement(e, placement))
                    && after.last_snapshot == Some(resp.manifest.digest)
                    && after.last_snapshot_incarnation == after.incarnation
            });
            if !confirmed_on_read {
                return Err(SnapshotOpError::StopUnconfirmed(format!(
                    "sandbox {} stopped at manifest {} but the log has not confirmed the stop",
                    job_id,
                    hex_string(&resp.manifest.digest)
                )));
            }
        }
    }
    Ok(SnapshotOk {
        manifest: resp.manifest,
        captured_parts: resp.captured_parts,
    })
}

/// API state label: a job whose last exit is `Moved` is `stopped` (resumable), not `exited`.
pub(crate) const fn sandbox_state_str(state: JobState, exit: Option<ExitReason>) -> &'static str {
    match (state, exit) {
        (JobState::Exited, Some(ExitReason::Moved)) => "stopped",
        _ => state.as_str(),
    }
}

pub(crate) fn hex_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(crate) fn quota_denial_response(denial: &QuotaDenial, wants_json: bool) -> HttpResponse {
    match denial {
        QuotaDenial::TenantDisabled { tenant_id } => HttpResponse::error(
            wants_json,
            403,
            "Forbidden",
            "tenant_disabled",
            &format!("tenant {tenant_id} is disabled"),
        ),
        QuotaDenial::RateLimited {
            tenant_id,
            tier,
            retry_after_secs,
            retry_after_ms,
        } => {
            let tier_s = job_tier_str(*tier);
            let msg = format!(
                "create rate limit exceeded for tenant {tenant_id} tier `{tier_s}`; retry after {retry_after_secs}s"
            );
            let resp = if wants_json {
                let mut obj = JsonObject::new();
                obj.insert("error".into(), JsonValue::from("rate_limit_exceeded"));
                obj.insert("message".into(), JsonValue::from(msg));
                obj.insert("tier".into(), JsonValue::from(tier_s));
                obj.insert(
                    "retry_after_secs".into(),
                    JsonValue::from(*retry_after_secs),
                );
                obj.insert("retry_after_ms".into(), JsonValue::from(*retry_after_ms));
                HttpResponse::json(429, "Too Many Requests", &JsonValue::Object(obj))
            } else {
                HttpResponse::text(
                    429,
                    "Too Many Requests",
                    format!(
                        "error=rate_limit_exceeded\nmessage={msg}\ntier={tier_s}\nretry_after_secs={retry_after_secs}\n"
                    ),
                )
            };
            resp.with_header("Retry-After", retry_after_secs.to_string())
        }
        QuotaDenial::ConcurrentJobsExceeded {
            tenant_id,
            shard_id,
            tier,
            current,
            limit,
        } => {
            let tier_s = job_tier_str(*tier);
            let msg = format!(
                "concurrent jobs quota exceeded for tenant {tenant_id} tier `{tier_s}` on shard {shard_id}: {current}/{limit}"
            );
            if wants_json {
                let mut obj = JsonObject::new();
                obj.insert("error".into(), JsonValue::from("quota_exceeded"));
                obj.insert("quota".into(), JsonValue::from("concurrent_jobs"));
                obj.insert("message".into(), JsonValue::from(msg));
                obj.insert("tier".into(), JsonValue::from(tier_s));
                obj.insert("shard_id".into(), JsonValue::from(u64::from(*shard_id)));
                obj.insert("current".into(), JsonValue::from(*current));
                obj.insert("limit".into(), JsonValue::from(*limit));
                HttpResponse::json(403, "Forbidden", &JsonValue::Object(obj))
            } else {
                HttpResponse::text(
                    403,
                    "Forbidden",
                    format!(
                        "error=quota_exceeded\nquota=concurrent_jobs\ntier={tier_s}\ncurrent={current}\nlimit={limit}\nmessage={msg}\n"
                    ),
                )
            }
        }
        QuotaDenial::MemoryQuotaExceeded {
            tenant_id,
            shard_id,
            tier,
            current_mib,
            requested_mib,
            limit_mib,
        } => {
            let tier_s = job_tier_str(*tier);
            let msg = format!(
                "memory quota exceeded for tenant {tenant_id} tier `{tier_s}` on shard {shard_id}: {current_mib} + {requested_mib} > {limit_mib} MiB"
            );
            if wants_json {
                let mut obj = JsonObject::new();
                obj.insert("error".into(), JsonValue::from("quota_exceeded"));
                obj.insert("quota".into(), JsonValue::from("memory_mib"));
                obj.insert("message".into(), JsonValue::from(msg));
                obj.insert("tier".into(), JsonValue::from(tier_s));
                obj.insert("shard_id".into(), JsonValue::from(u64::from(*shard_id)));
                obj.insert("current_mib".into(), JsonValue::from(*current_mib));
                obj.insert("requested_mib".into(), JsonValue::from(*requested_mib));
                obj.insert("limit_mib".into(), JsonValue::from(*limit_mib));
                HttpResponse::json(403, "Forbidden", &JsonValue::Object(obj))
            } else {
                HttpResponse::text(
                    403,
                    "Forbidden",
                    format!(
                        "error=quota_exceeded\nquota=memory_mib\ntier={tier_s}\ncurrent_mib={current_mib}\nrequested_mib={requested_mib}\nlimit_mib={limit_mib}\nmessage={msg}\n"
                    ),
                )
            }
        }
    }
}

pub(super) fn map_log_create_error(msg: &str, wants_json: bool) -> HttpResponse {
    // Match server-side storage/internal/consensus errors FIRST so OS error text
    // (for example, `io error: No such file or directory (not found)`) is never
    // misclassified as a client 4xx status.
    if msg.starts_with("io error:") {
        HttpResponse::error(wants_json, 503, "Service Unavailable", "log_io_error", msg)
    } else if msg.starts_with("log corruption:") || msg.starts_with("counter overflow:") {
        HttpResponse::error(
            wants_json,
            500,
            "Internal Server Error",
            "log_internal_error",
            msg,
        )
    } else if crate::router::is_transient_leader_error(msg) {
        HttpResponse::error(
            wants_json,
            503,
            "Service Unavailable",
            "leader_unavailable",
            msg,
        )
    } else if msg.starts_with("job ") && msg.ends_with(" not found") {
        HttpResponse::error(wants_json, 404, "Not Found", "not_found", msg)
    } else if msg.starts_with("resume precondition failed") {
        HttpResponse::error(wants_json, 409, "Conflict", "resume_conflict", msg)
    } else if (msg.starts_with("job ") && msg.ends_with(" is already live"))
        || msg.starts_with("request_id conflict:")
    {
        HttpResponse::error(wants_json, 409, "Conflict", "conflict", msg)
    } else {
        HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", msg)
    }
}

pub(super) fn spawn_failed_response(
    wants_json: bool,
    job_id: JobId,
    code: i32,
    message: &str,
) -> HttpResponse {
    let msg = if message.is_empty() {
        "sandbox failed to become ready"
    } else {
        message
    };
    if wants_json {
        let mut obj = JsonObject::new();
        obj.insert("error".into(), JsonValue::from("spawn_failed"));
        obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
        obj.insert("code".into(), JsonValue::from(code));
        obj.insert("message".into(), JsonValue::from(msg));
        HttpResponse::json(502, "Bad Gateway", &JsonValue::Object(obj))
    } else {
        HttpResponse::text(
            502,
            "Bad Gateway",
            format!(
                "error=spawn_failed\njob_id={}\ncode={code}\nmessage={msg}\n",
                job_id
            ),
        )
    }
}
