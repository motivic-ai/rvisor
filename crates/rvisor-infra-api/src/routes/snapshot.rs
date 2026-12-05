use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rvisor_common::id::{ID_PREFIX_SNAP, format_opaque_id_from_bytes, validate_opaque_id};
use rvisor_infra_log::{ExitOutcome, JobQueryStatus, JobState, SHARD_SM_VERSION_V2};
use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, Digest, ExitReason, ExitRecord, HashAlgorithm, JobCreateRequest,
    JobId, JobRuntime, PlacementRecord, ProjectId, RECORD_VERSION, SnapshotMode, SnapshotParts,
    SnapshotRequest, SnapshotStatus,
};

use crate::backend::BackendError;
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::tenancy::{AuthIdentity, QuotaDenial};
use crate::worker_rpc::send_snapshot_request;

use super::attach_query::{WorkerLookupError, not_resumable_response, resolve_worker};
use super::auth::resolve_tenant_context;
use super::create_parse::get_non_null;
use super::parse_helpers::{deleted_response, job_tier_str, now_unix_ms, parse_job_id};
use super::view::backend_unavailable_response;
use super::{
    ApiState, BARE_NO_CHECKPOINT, DEFAULT_TENANT_ID, DEFAULT_WAIT_TIMEOUT_MS,
    GPU_RESUME_WAIT_TIMEOUT_MS,
};

/// Deterministically derive the canonical opaque snapshot ID (`snap-<20 Crockford base32>`)
/// from a 32-byte manifest digest.
pub(crate) fn format_snapshot_id(digest: &Digest) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.snapshot-id.v1\0");
    ctx.update(digest);
    let hash = ctx.finish();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_ref()[..16]);
    format_opaque_id_from_bytes(ID_PREFIX_SNAP, &bytes)
}

/// Thread-safe mapping between opaque `snap-*` IDs and `(ProjectId, Digest)`.
#[derive(Clone, Default)]
pub(crate) struct SnapshotIdMap {
    inner: Arc<RwLock<HashMap<(ProjectId, String), Digest>>>,
}

impl SnapshotIdMap {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn register(&self, tenant_id: ProjectId, digest: Digest) -> String {
        let id = format_snapshot_id(&digest);
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.insert((tenant_id, id.clone()), digest);
        id
    }

    pub(crate) fn resolve(&self, tenant_id: ProjectId, snap_id: &str) -> Option<Digest> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.get(&(tenant_id, snap_id.to_owned())).copied()
    }

    pub(crate) fn remove(&self, tenant_id: ProjectId, snap_id: &str) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(tenant_id, snap_id.to_owned()));
    }
}

pub(super) fn handle_delete_snapshot(
    snap_id: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(err) = validate_opaque_id(ID_PREFIX_SNAP, snap_id) {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_snapshot_id",
            &format!("invalid snapshot_id: {err}"),
        );
    }

    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let Some(digest) = state.snapshots.resolve(tenant_id, snap_id) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "snapshot_not_found",
            &format!("snapshot {snap_id} not found"),
        );
    };

    match state.backend.remove_manifest_owner(tenant_id, digest) {
        Ok(Ok(true)) => {
            state.snapshots.remove(tenant_id, snap_id);
            deleted_response(snap_id)
        }
        Ok(Ok(false)) => {
            state.snapshots.remove(tenant_id, snap_id);
            HttpResponse::error(
                true,
                404,
                "Not Found",
                "snapshot_not_found",
                &format!("snapshot {snap_id} not found"),
            )
        }
        Ok(Err(msg)) => HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
        Err(err) => backend_unavailable_response(&err, true),
    }
}

pub(super) fn handle_snapshot(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };
    let mode = match parse_snapshot_mode(req) {
        Ok(Some(m)) => m,
        Ok(None) => {
            if let Err(err) = snapshot_target(job_id, auth, state) {
                return snapshot_error_response(job_id, err, true);
            }
            return HttpResponse::error(
                true,
                501,
                "Not Implemented",
                "not_implemented",
                "snapshot modes `template` and `pass` are not served by the API yet",
            );
        }
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
        }
    };
    let ok = match execute_snapshot(job_id, mode, auth, state) {
        Ok(ok) => ok,
        Err(err) => return snapshot_error_response(job_id, err, true),
    };
    let snapshot_id = format_snapshot_id(&ok.manifest.digest);
    let mut obj = JsonObject::new();
    obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
    obj.insert("mode".into(), JsonValue::from(snapshot_mode_str(mode)));
    obj.insert("snapshot_id".into(), JsonValue::from(snapshot_id));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

/// `fork` (keep running, the default) or `stop`; `None` for the SDK's `template` and `pass`.
fn parse_snapshot_mode(req: &HttpRequest) -> Result<Option<SnapshotMode>, String> {
    let body = std::str::from_utf8(&req.body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();
    let raw = if body.is_empty() {
        None
    } else {
        let val = parse_json(body).map_err(|e| format!("invalid JSON: {e}"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| "snapshot body must be a JSON object".to_owned())?;
        for key in obj.keys() {
            if key != "mode" {
                return Err(format!("unknown snapshot field `{key}`"));
            }
        }
        match get_non_null(obj, "mode") {
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| "`mode` must be a string".to_owned())?
                    .to_owned(),
            ),
            None => None,
        }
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
            not_resumable_response(BARE_NO_CHECKPOINT, wants_json)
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
            state.snapshots.register(tenant_id, digest);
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

/// Internal idle-pause helper reusing the `SnapshotMode::Stop` worker RPC path.
pub(crate) fn trigger_idle_stop(
    state: &ApiState,
    job_id: JobId,
    tenant_id: ProjectId,
) -> Result<SnapshotOk, SnapshotOpError> {
    execute_snapshot(
        job_id,
        SnapshotMode::Stop,
        AuthIdentity::Tenant(tenant_id),
        state,
    )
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
        .is_some_and(|r| r.runtime == JobRuntime::Bare)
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
    let pre_stop_generation = (mode == SnapshotMode::Stop)
        .then(|| state.idle_tracker.generation_of(job_id))
        .flatten();
    let rpc_timeout = snapshot_rpc_timeout(q.create_request.as_ref());
    let resp = send_snapshot_request(
        &worker.listen_addr,
        req,
        rpc_timeout,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
    )
    .map_err(|_| SnapshotOpError::WorkerUnreachable("hosting worker is unreachable".to_owned()))?;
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
                let tenant_id = after
                    .create_request
                    .map_or(DEFAULT_TENANT_ID, |r| r.tenant_id);
                let snap_id = state.snapshots.register(tenant_id, digest);
                // A plain snapshot of this incarnation followed by the sandbox's own exit also matches; the next call after the exit is recorded answers 409 not_running.
                return Err(SnapshotOpError::StopUnconfirmed(format!(
                    "sandbox {} stopped at snapshot {} but the stop has not been confirmed yet",
                    job_id, snap_id
                )));
            }
        }
        return Err(SnapshotOpError::Refused(resp.status, resp.message));
    }
    if resp.manifest.tag != BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index) {
        return Err(SnapshotOpError::Refused(
            SnapshotStatus::Failed,
            "hosting worker returned an invalid snapshot manifest".to_owned(),
        ));
    }
    if q.create_request
        .is_some_and(|r| r.runtime == JobRuntime::Vivid)
        && (resp.vivid_cpu_tag.is_some() || resp.vivid_machine_view_digest != [0; 32])
    {
        state
            .backend
            .record_snapshot_vivid_view(
                job_id.shard,
                resp.manifest.digest,
                rvisor_infra_log::VividSnapshotView {
                    cpu_tag: resp.vivid_cpu_tag.clone(),
                    machine_view_digest: resp.vivid_machine_view_digest,
                },
            )
            .map_err(SnapshotOpError::BackendUnavailable)?;
    }
    let owner_tid = q.create_request.map_or(DEFAULT_TENANT_ID, |r| r.tenant_id);
    if record_owner {
        state
            .backend
            .record_manifest_owner(job_id, resp.manifest.digest, q.incarnation)
            .and_then(|recorded| recorded.map_err(BackendError::new))
            .map_err(SnapshotOpError::BackendUnavailable)?;
        state.snapshots.register(owner_tid, resp.manifest.digest);
    }
    if mode == SnapshotMode::Stop {
        let snap_id = state.snapshots.register(owner_tid, resp.manifest.digest);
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
                        "sandbox {} exited ({:?}) before its stop at snapshot {} was recorded",
                        job_id, record.reason, snap_id
                    )));
                }
                true
            }
            Ok(Ok(ExitOutcome::NonTerminalMoved { .. })) => {
                return Err(SnapshotOpError::StopNotRecorded(format!(
                    "sandbox {} stopped at snapshot {} but the stop was not recorded",
                    job_id, snap_id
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
                    "sandbox {} stopped at snapshot {} but the stop has not been confirmed yet",
                    job_id, snap_id
                )));
            }
        }
        if let Some(gen_token) = pre_stop_generation {
            state
                .idle_tracker
                .mark_stopped_for_generation(job_id, gen_token);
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
    rvisor_common::hex::encode_lower(bytes)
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
                .with_header("Retry-After", retry_after_secs.to_string())
        }
        QuotaDenial::ConcurrentJobsExceeded {
            tier,
            current,
            limit,
            ..
        } => {
            let tier_s = job_tier_str(*tier);
            let msg =
                format!("concurrent jobs quota exceeded for tier `{tier_s}`: {current}/{limit}");
            let mut obj = JsonObject::new();
            obj.insert("error".into(), JsonValue::from("quota_exceeded"));
            obj.insert("quota".into(), JsonValue::from("concurrent_jobs"));
            obj.insert("message".into(), JsonValue::from(msg));
            obj.insert("tier".into(), JsonValue::from(tier_s));
            obj.insert("current".into(), JsonValue::from(*current));
            obj.insert("limit".into(), JsonValue::from(*limit));
            HttpResponse::json(403, "Forbidden", &JsonValue::Object(obj))
        }
        QuotaDenial::MemoryQuotaExceeded {
            tier,
            current_mib,
            requested_mib,
            limit_mib,
            ..
        } => {
            let tier_s = job_tier_str(*tier);
            let msg = format!(
                "memory quota exceeded for tier `{tier_s}`: {current_mib} + {requested_mib} > {limit_mib} MiB"
            );
            let mut obj = JsonObject::new();
            obj.insert("error".into(), JsonValue::from("quota_exceeded"));
            obj.insert("quota".into(), JsonValue::from("memory_mib"));
            obj.insert("message".into(), JsonValue::from(msg));
            obj.insert("tier".into(), JsonValue::from(tier_s));
            obj.insert("current_mib".into(), JsonValue::from(*current_mib));
            obj.insert("requested_mib".into(), JsonValue::from(*requested_mib));
            obj.insert("limit_mib".into(), JsonValue::from(*limit_mib));
            HttpResponse::json(403, "Forbidden", &JsonValue::Object(obj))
        }
    }
}

pub(super) fn map_log_create_error(msg: &str, _wants_json: bool) -> HttpResponse {
    // Match server-side storage/internal/consensus errors FIRST so OS error text
    // (for example, `io error: No such file or directory (not found)`) is never
    // misclassified as a client 4xx status, and never leak internal leader/shard
    // addresses to public clients.
    if msg.starts_with("io error:") {
        HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "service_unavailable",
            "control plane storage is temporarily unavailable",
        )
    } else if msg.starts_with("log corruption:") || msg.starts_with("counter overflow:") {
        HttpResponse::error(
            true,
            500,
            "Internal Server Error",
            "internal_error",
            "internal control plane error",
        )
    } else if crate::router::is_transient_leader_error(msg) {
        HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "service_unavailable",
            "control plane backend is temporarily unavailable; retry",
        )
    } else if msg.starts_with("job ") && msg.ends_with(" not found") {
        HttpResponse::error(true, 404, "Not Found", "not_found", msg)
    } else if msg.starts_with("resume precondition failed") {
        HttpResponse::error(true, 409, "Conflict", "resume_conflict", msg)
    } else if msg.starts_with("job ") && msg.ends_with(" is already live") {
        HttpResponse::error(true, 409, "Conflict", "already_live", msg)
    } else if msg.starts_with("request_id conflict:") {
        HttpResponse::error(true, 409, "Conflict", "conflict", msg)
    } else {
        HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
    }
}

/// Warden control error code for GPU hardware/driver mismatch (`rvisor_warden_control::error_codes::GPU_HARDWARE_MISMATCH`).
const GPU_HARDWARE_MISMATCH_CODE: i32 = -17;

pub(super) fn spawn_failed_response(
    _wants_json: bool,
    job_id: JobId,
    code: i32,
    message: &str,
) -> HttpResponse {
    if code == GPU_HARDWARE_MISMATCH_CODE {
        let msg = if message.is_empty() {
            "gpu_hardware_mismatch: host GPU hardware/driver does not match snapshot"
        } else {
            message
        };
        let mut obj = JsonObject::new();
        obj.insert("error".into(), JsonValue::from("gpu_hardware_mismatch"));
        obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
        obj.insert("code".into(), JsonValue::from(code));
        obj.insert("message".into(), JsonValue::from(msg));
        return HttpResponse::json(409, "Conflict", &JsonValue::Object(obj));
    }
    let msg = if message.is_empty() {
        "sandbox failed to become ready"
    } else {
        message
    };
    let mut obj = JsonObject::new();
    obj.insert("error".into(), JsonValue::from("spawn_failed"));
    obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
    obj.insert("code".into(), JsonValue::from(code));
    obj.insert("message".into(), JsonValue::from(msg));
    HttpResponse::json(502, "Bad Gateway", &JsonValue::Object(obj))
}
