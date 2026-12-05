use std::sync::atomic::Ordering;
use std::time::Instant;

use rvisor_infra_log::JobState;
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_svid::{AttachTicketClaims, AttachTicketKind};
use rvisor_protocol::{
    AffinityHint, Digest, ExitReason, JobCreateRequest, JobId, JobRuntime, PlacementRecord,
    TerminateRequest, TerminateStatus, WorkerId,
};

use crate::backend::BackendError;
use crate::cursor::{
    CursorScope, CursorToken, DEFAULT_PAGE_LIMIT, NextCursor, PageMode, paginate_jobs, parse_limit,
    parse_state_filter,
};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::tenancy::{AuthIdentity, fill_random_bytes};

use super::create_parse::get_non_null;
use super::parse_helpers::{now_unix_ms, parse_job_id};
use super::snapshot::{hex_string, sandbox_state_str};
use super::terminate::{TerminateOpError, TerminateOpSuccess, TerminateWait};
use super::view::{
    SandboxView, backend_unavailable_response, format_sandbox_response, job_summary_to_json,
    membership_unavailable_response, membership_worker_to_json, worker_summary_to_json,
};
use super::{ApiState, DEFAULT_TENANT_ID, TERMINATE_PLACE_SLICE_MS, VIVID_NO_CHECKPOINT};
use crate::worker_rpc::send_terminate_request;

pub(super) fn handle_attach_ticket(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let wants_json = true;
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };
    let Some(ref issuer) = state.attach_ticket_issuer else {
        return HttpResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "attach_tickets_disabled",
            "direct attach ticket issuance is not configured on this API server",
        );
    };

    let body = match std::str::from_utf8(&req.body) {
        Ok(s) => s.trim(),
        Err(_) => {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "request body must be valid UTF-8",
            );
        }
    };
    let mut kind = AttachTicketKind::Pty;
    if !body.is_empty() {
        let val = match parse_json(body) {
            Ok(v) => v,
            Err(e) => {
                return HttpResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &format!("invalid JSON: {e}"),
                );
            }
        };
        let Some(obj) = val.as_object() else {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "attach-ticket body must be a JSON object",
            );
        };
        if let Some(v) = get_non_null(obj, "kind") {
            let Some(k) = v.as_str() else {
                return HttpResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`kind` must be a string (`pty` or `exec`)",
                );
            };
            kind = match k {
                "pty" => AttachTicketKind::Pty,
                "exec" => AttachTicketKind::Exec,
                other => {
                    return HttpResponse::error(
                        wants_json,
                        400,
                        "Bad Request",
                        "invalid_request",
                        &format!("invalid attach ticket kind `{other}`: expected `pty` or `exec`"),
                    );
                }
            };
        }
        if let Some(v) = get_non_null(obj, "offset")
            && v.as_u64().is_none()
        {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "`offset` must be a non-negative integer",
            );
        }
        if let Some(v) = get_non_null(obj, "kill_on_close")
            && v.as_bool().is_none()
        {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "`kill_on_close` must be a boolean",
            );
        }
    }

    let status = match state.backend.query_job(job_id) {
        Ok(st) => st,
        Err(err) => return backend_unavailable_response(&err, wants_json),
    };
    let owned = status.create_request.is_some_and(|r| match auth {
        AuthIdentity::Tenant(tid) => r.tenant_id == tid,
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => true,
    });
    if !status.found || !owned {
        return HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        );
    }

    let Some(placement) = (status.state == JobState::Placed)
        .then_some(status.placement)
        .flatten()
    else {
        return HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "not_running",
            &format!(
                "sandbox {} is {}",
                job_id,
                sandbox_state_str(status.state, status.exit.map(|e| e.reason))
            ),
        );
    };

    let (target_addr, target_kind) = if let Some(ref edge_addr) = state.attach_ticket_edge_addr {
        (edge_addr.clone(), "edge")
    } else {
        let worker = match resolve_worker(job_id, &placement, state) {
            Ok(w) => w,
            Err(WorkerLookupError::Backend(err)) => {
                return backend_unavailable_response(&err, wants_json);
            }
            Err(WorkerLookupError::NotFound(msg)) => {
                return HttpResponse::error(
                    wants_json,
                    503,
                    "Service Unavailable",
                    "worker_not_found",
                    &msg,
                );
            }
        };
        (worker.listen_addr, "worker")
    };

    let mut session_bytes = [0u8; 16];
    if let Err(msg) = fill_random_bytes(&mut session_bytes) {
        return HttpResponse::error(
            wants_json,
            500,
            "Internal Server Error",
            "internal_error",
            &msg,
        );
    }
    let session_id = u128::from_be_bytes(session_bytes);
    let session_id_hex = format!("{session_id:032x}");
    let tenant_id = status
        .create_request
        .map_or(DEFAULT_TENANT_ID, |r| r.tenant_id);
    let now_ms = now_unix_ms();
    let exp_unix_ms = now_ms.saturating_add(state.attach_ticket_ttl_ms);

    let claims = AttachTicketClaims {
        job_id,
        tenant_id,
        epoch: placement.epoch,
        kind,
        session_id,
        target_addr: target_addr.clone(),
        issued_at_unix_ms: now_ms,
        exp_unix_ms,
    };
    let ticket = match issuer.issue(&claims) {
        Ok(t) => t,
        Err(err) => {
            return HttpResponse::error(
                wants_json,
                500,
                "Internal Server Error",
                "ticket_issue_failed",
                &err.to_string(),
            );
        }
    };

    let fallback_attach_url = format!("/v1/sandboxes/{}/attach", job_id);
    let mut obj = JsonObject::new();
    obj.insert("ticket".into(), JsonValue::from(ticket));
    obj.insert("target_addr".into(), JsonValue::from(target_addr));
    obj.insert("target_kind".into(), JsonValue::from(target_kind));
    obj.insert("session_id".into(), JsonValue::from(session_id_hex));
    obj.insert("expires_at_unix_ms".into(), JsonValue::from(exp_unix_ms));
    obj.insert(
        "fallback_attach_url".into(),
        JsonValue::from(fallback_attach_url),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

pub(super) fn handle_get_sandbox(
    id_str: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };

    let status = match state.backend.query_job(job_id) {
        Ok(st) => st,
        Err(err) => return backend_unavailable_response(&err, true),
    };

    if !status.found {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        );
    }

    if let AuthIdentity::Tenant(auth_tid) = auth
        && status
            .create_request
            .is_none_or(|r| r.tenant_id != auth_tid)
    {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        );
    }

    if let Some(snap_digest) = status.current_snapshot()
        && let Some(cr) = status.create_request
    {
        state.snapshots.register(cr.tenant_id, snap_digest);
    }
    let view = SandboxView::from_query_status(&status)
        .with_idle_policy(state.idle_tracker.policy_for(job_id))
        .with_bucket_mounts(state.bucket_mounts.get(job_id));
    format_sandbox_response(&view, 200, "OK")
}

pub(super) fn handle_list_sandboxes(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let state_filter = match req.query_param("state") {
        Some(raw) => match parse_state_filter(raw) {
            Ok(st) => Some(st),
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_state", &msg);
            }
        },
        None => None,
    };

    let limit_param = req.query_param("limit");
    let cursor_param = req.query_param("cursor");
    let after_param = req.query_param("after");
    let paginated = limit_param.is_some() || cursor_param.is_some() || after_param.is_some();

    if !paginated {
        let mut jobs = match state.backend.list_jobs() {
            Ok(j) => j,
            Err(err) => return backend_unavailable_response(&err, true),
        };
        if let AuthIdentity::Tenant(auth_tid) = auth {
            jobs.retain(|j| j.tenant_id == auth_tid);
        }
        if let Some(st) = state_filter {
            jobs.retain(|j| st.matches(j.state, j.exit_reason));
        }

        let mut pending = 0u64;
        let mut placed = 0u64;
        let mut running = 0u64;
        let mut stopped = 0u64;
        let mut exited = 0u64;
        let mut items = Vec::with_capacity(jobs.len());
        for job in &jobs {
            match job.state {
                JobState::Pending => pending += 1,
                JobState::Placed => placed += 1,
                JobState::Running => running += 1,
                JobState::Exited if job.exit_reason == Some(ExitReason::Moved) => stopped += 1,
                JobState::Exited => exited += 1,
            }
            items.push(job_summary_to_json(job));
        }

        let mut summary = JsonObject::new();
        summary.insert("total".into(), JsonValue::from(jobs.len() as u64));
        summary.insert("pending".into(), JsonValue::from(pending));
        summary.insert("placed".into(), JsonValue::from(placed));
        summary.insert("running".into(), JsonValue::from(running));
        summary.insert("stopped".into(), JsonValue::from(stopped));
        summary.insert("exited".into(), JsonValue::from(exited));

        let mut obj = JsonObject::new();
        obj.insert("sandboxes".into(), JsonValue::Array(items));
        obj.insert("summary".into(), JsonValue::Object(summary));
        return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
    }

    if cursor_param.is_some() && after_param.is_some() {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "cannot specify both `cursor` and `after`",
        );
    }

    let limit = match limit_param {
        Some(raw) => match parse_limit(raw) {
            Ok(n) => n,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        },
        None => DEFAULT_PAGE_LIMIT,
    };

    let scope = CursorScope::from(auth);
    let mode = if let Some(raw) = cursor_param {
        match CursorToken::decode_backward(raw, scope, state_filter) {
            Ok(tok) => PageMode::Backward(tok),
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_cursor", msg);
            }
        }
    } else if let Some(raw) = after_param {
        match CursorToken::decode_watermark(raw, scope, state_filter) {
            Ok(tok) => PageMode::Forward(tok),
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_cursor", msg);
            }
        }
    } else {
        PageMode::FirstBackward
    };

    let mut jobs = match state.backend.list_jobs() {
        Ok(j) => j,
        Err(err) => return backend_unavailable_response(&err, true),
    };
    if let AuthIdentity::Tenant(auth_tid) = auth {
        jobs.retain(|j| j.tenant_id == auth_tid);
    }

    let page = match paginate_jobs(jobs, scope, state_filter, mode, limit) {
        Ok(page) => page,
        Err(msg) => {
            return HttpResponse::error(
                true,
                503,
                "Service Unavailable",
                "cursor_unavailable",
                msg,
            );
        }
    };
    let items: Vec<JsonValue> = page.items.iter().map(job_summary_to_json).collect();

    let mut obj = JsonObject::new();
    obj.insert("sandboxes".into(), JsonValue::Array(items));
    obj.insert("limit".into(), JsonValue::from(page.limit as u64));
    match page.next_cursor {
        NextCursor::More(tok) => {
            obj.insert("next_cursor".into(), JsonValue::from(tok));
        }
        NextCursor::Done => {
            obj.insert("next_cursor".into(), JsonValue::Null);
        }
        NextCursor::Omitted => {}
    }
    obj.insert("watermark".into(), JsonValue::from(page.watermark));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

pub(super) fn handle_list_workers(state: &ApiState) -> HttpResponse {
    if let Some(ref membership) = state.membership {
        let workers = match membership.list_membership_workers() {
            Ok(w) => w,
            Err(err) => return membership_unavailable_response(&err, true),
        };
        let items: Vec<JsonValue> = workers.iter().map(membership_worker_to_json).collect();
        let mut obj = JsonObject::new();
        obj.insert("workers".into(), JsonValue::Array(items));
        return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
    }

    let workers = match state.backend.list_workers() {
        Ok(w) => w,
        Err(err) => return backend_unavailable_response(&err, true),
    };

    let items: Vec<JsonValue> = workers.iter().map(worker_summary_to_json).collect();
    let mut obj = JsonObject::new();
    obj.insert("workers".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

pub(crate) fn wait_for_placement_for_terminate(
    job_id: JobId,
    state: &ApiState,
    call_deadline: Option<Instant>,
) -> Result<TerminateWait, BackendError> {
    let now = Instant::now();
    if call_deadline.is_some_and(|d| now >= d) {
        return Ok(TerminateWait::DeadlineExceeded);
    }
    let service_deadline = now + state.terminate_wait_timeout;
    let deadline = match call_deadline {
        Some(d) => service_deadline.min(d),
        None => service_deadline,
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
        let slice_ms = if state.terminate_wait_timeout.is_zero() {
            0
        } else {
            remaining_ms.clamp(1, TERMINATE_PLACE_SLICE_MS)
        };
        let st = state.backend.wait_ready_once(job_id, slice_ms)?;
        if !st.found {
            return Ok(TerminateWait::NotFound);
        }
        if st.state == JobState::Exited {
            return Ok(TerminateWait::AlreadyExited(st.exit));
        }
        if let Some(placement) = st.placement {
            return Ok(TerminateWait::Placed(
                placement,
                st.ready || st.state == JobState::Running,
            ));
        }
        let now = Instant::now();
        if state.stop.load(Ordering::Acquire) || now >= deadline {
            if call_deadline.is_some_and(|d| now >= d) {
                return Ok(TerminateWait::DeadlineExceeded);
            }
            return Ok(TerminateWait::TimedOut);
        }
    }
}

pub(super) enum TerminateDeliveryOutcome {
    Done(Result<TerminateOpSuccess, TerminateOpError>),
    WorkerNotFound,
}

pub(super) fn deliver_terminate_to_worker(
    job_id: JobId,
    placement: PlacementRecord,
    grace_ms: u32,
    state: &ApiState,
    deadline_at: Option<Instant>,
) -> TerminateDeliveryOutcome {
    if deadline_at.is_some_and(|d| Instant::now() >= d) {
        return TerminateDeliveryOutcome::Done(Err(TerminateOpError::DeadlineExceeded));
    }

    let (_, leader_term, _) = match state.backend.ping_shard(job_id.shard) {
        Ok(p) => p,
        Err(err) => {
            return TerminateDeliveryOutcome::Done(Err(TerminateOpError::BackendUnavailable(err)));
        }
    };

    let worker = match resolve_worker(job_id, &placement, state) {
        Ok(w) => w,
        Err(WorkerLookupError::Backend(err)) => {
            return TerminateDeliveryOutcome::Done(Err(TerminateOpError::BackendUnavailable(err)));
        }
        Err(WorkerLookupError::NotFound(msg)) => {
            return TerminateDeliveryOutcome::Done(Err(TerminateOpError::WorkerNotFound(msg)));
        }
    };

    let rpc_timeout = match deadline_at {
        Some(d) => {
            let rem = d.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return TerminateDeliveryOutcome::Done(Err(TerminateOpError::DeadlineExceeded));
            }
            state.worker_rpc_timeout.min(rem)
        }
        None => state.worker_rpc_timeout,
    };

    let term_req = TerminateRequest {
        leader_term,
        lease_term: worker.lease_term,
        job_id,
        epoch: placement.epoch,
        grace_ms,
    };

    match send_terminate_request(
        &worker.listen_addr,
        term_req,
        rpc_timeout,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
    ) {
        Ok(reply) => match reply.status {
            TerminateStatus::Delivered => TerminateDeliveryOutcome::Done(Ok(TerminateOpSuccess {
                status: TerminateStatus::Delivered,
                exit_code: 0,
            })),
            TerminateStatus::AlreadyExited => {
                TerminateDeliveryOutcome::Done(Ok(TerminateOpSuccess {
                    status: TerminateStatus::AlreadyExited,
                    exit_code: 0,
                }))
            }
            TerminateStatus::StaleTerm => {
                TerminateDeliveryOutcome::Done(Err(TerminateOpError::StaleTerm))
            }
            TerminateStatus::NotFound => TerminateDeliveryOutcome::WorkerNotFound,
        },
        Err(err) => {
            if deadline_at.is_some_and(|d| Instant::now() >= d) {
                TerminateDeliveryOutcome::Done(Err(TerminateOpError::DeadlineExceeded))
            } else {
                TerminateDeliveryOutcome::Done(Err(TerminateOpError::WorkerUnreachable(
                    err.to_string(),
                )))
            }
        }
    }
}

pub(crate) enum WorkerLookupError {
    Backend(BackendError),
    NotFound(String),
}

/// The worker hosting `placement`, among the registrations of the job's shard, with a non-empty
/// `listen_addr`. A worker id is assigned by a shard's scheduler, so the same number elsewhere
/// is another worker.
pub(crate) fn resolve_worker(
    job_id: JobId,
    placement: &PlacementRecord,
    state: &ApiState,
) -> Result<WorkerSummary, WorkerLookupError> {
    let worker = state
        .backend
        .list_workers_for_shard(job_id.shard)
        .map_err(WorkerLookupError::Backend)?
        .into_iter()
        .find(|w| w.worker_id == placement.worker_id);

    let Some(worker) = worker else {
        return Err(WorkerLookupError::NotFound(format!(
            "hosting worker for sandbox {} is not registered",
            job_id
        )));
    };

    if worker.listen_addr.trim().is_empty() {
        return Err(WorkerLookupError::NotFound(format!(
            "hosting worker for sandbox {} is unavailable",
            job_id
        )));
    }
    Ok(worker)
}

/// The job a resume names, as the log has it.
pub(crate) struct ResumeTarget {
    pub(super) prev: JobCreateRequest,
    pub(super) remembered_worker: WorkerId,
    /// Incarnation observed in the log when this resume was prepared (`0` if an older log did not
    /// report it).
    pub(super) incarnation: u64,
    /// Its last exit is a stop: only a snapshot manifest brings its state back.
    pub(super) stopped: bool,
    /// The manifest the job's current incarnation recorded, if any: what a resume of a stopped
    /// job defaults to. An earlier incarnation's manifest is never a default.
    pub(super) last_snapshot: Option<Digest>,
}

/// Only a job that ran under a warden has a snapshot to come back from.
pub(super) const fn runtime_resumable(runtime: JobRuntime) -> Result<(), &'static str> {
    match runtime {
        JobRuntime::Rvisor => Ok(()),
        JobRuntime::Bare => Err("a `bare` job has no snapshot: it cannot be resumed"),
        JobRuntime::Vivid => Err(VIVID_NO_CHECKPOINT),
    }
}

pub(super) fn not_resumable_response(msg: &str, wants_json: bool) -> HttpResponse {
    HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", msg)
}

impl ResumeTarget {
    /// True when the job was observed stopped with no current-incarnation snapshot and the
    /// caller omitted `manifest_digest`. Letting the create reach the log with a zero digest
    /// allows an accepted retry to replay from dedup while a fresh request is refused by the
    /// log and mapped back to `RESUME_MISSING_SNAPSHOT_MSG`.
    pub(crate) fn missing_current_snapshot(&self, req: &JobCreateRequest) -> bool {
        self.stopped && self.last_snapshot.is_none() && req.manifest_digest == [0; 32]
    }

    /// A resume keeps the job's owner, kind, tier, limits, environment and mesh memberships,
    /// and asks the scheduler for the worker it last ran on first (then that worker's AZ, then
    /// its region).
    pub(crate) fn apply(
        &self,
        mut req: JobCreateRequest,
    ) -> Result<JobCreateRequest, &'static str> {
        let prev = self.prev;
        runtime_resumable(prev.runtime)?;
        if self.stopped
            && req.manifest_digest == [0; 32]
            && let Some(digest) = self.last_snapshot
        {
            req.manifest_digest = digest;
        }
        Ok(JobCreateRequest {
            kind: prev.kind,
            runtime: prev.runtime,
            shape_class: prev.shape_class,
            gpu_count: prev.gpu_count,
            gpu_kind: prev.gpu_kind,
            tenant_id: prev.tenant_id,
            spec_digest: if req.spec_digest == [0u8; 32] {
                prev.spec_digest
            } else {
                req.spec_digest
            },
            cpu_millis: prev.cpu_millis,
            memory_mib: prev.memory_mib,
            flags: prev
                .flags
                .for_resume()
                .with_allow_gpu_cross_driver_resume(req.flags.allow_gpu_cross_driver_resume()),
            policy_id: prev.policy_id,
            affinity_hint: AffinityHint {
                worker_id: self.remembered_worker,
                ..prev.affinity_hint
            },
            batch_start_deadline_unix_ms: prev.batch_start_deadline_unix_ms,
            expected_incarnation: self.incarnation,
            environment_id: prev.environment_id,
            mesh_ids: prev.mesh_ids,
            ..req
        })
    }
}

/// Look up the job a resume names; `None` when it does not exist or belongs to another tenant.
pub(crate) fn resume_target(
    state: &ApiState,
    auth: AuthIdentity,
    job_id: JobId,
) -> Result<Option<ResumeTarget>, BackendError> {
    let q = state.backend.query_job(job_id)?;
    let prev = q.create_request.filter(|r| {
        q.found
            && match auth {
                AuthIdentity::Tenant(tid) => r.tenant_id == tid,
                AuthIdentity::Admin | AuthIdentity::Unauthenticated => true,
            }
    });
    Ok(prev.map(|prev| ResumeTarget {
        prev,
        remembered_worker: q
            .placement
            .map(|p| p.worker_id)
            .or(q.exit.map(|e| e.worker_id))
            .unwrap_or(0),
        incarnation: q.incarnation,
        stopped: q.state == JobState::Exited
            && q.exit.is_some_and(|e| e.reason == ExitReason::Moved),
        last_snapshot: q.current_snapshot(),
    }))
}

/// A job starts from a snapshot manifest only when the log records the manifest as owned by
/// the job's own tenant, whoever asks (an admin key included). `Ok(false)` is an unknown
/// manifest and another tenant's alike: one lookup, one answer.
pub(crate) fn manifest_allowed(
    state: &ApiState,
    req: &JobCreateRequest,
) -> Result<bool, BackendError> {
    if req.manifest_digest == [0u8; 32] {
        return Ok(true);
    }
    if state
        .backend
        .manifest_owned(req.tenant_id, req.manifest_digest)?
    {
        return Ok(true);
    }
    let now_ms = state.now_unix_ms();
    let in_named_registry = state
        .named_registry
        .registry()
        .list_named_snapshots(req.tenant_id)
        .into_iter()
        .any(|e| !e.is_expired(now_ms) && e.manifest.digest == req.manifest_digest);
    Ok(in_named_registry)
}

pub(crate) fn manifest_not_found(manifest: &Digest) -> String {
    format!("snapshot manifest {} not found", hex_string(manifest))
}

pub(super) fn terminate_ok_response(job_id: JobId, status: &str) -> HttpResponse {
    let mut obj = JsonObject::new();
    obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
    obj.insert("status".into(), JsonValue::from(status));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}
