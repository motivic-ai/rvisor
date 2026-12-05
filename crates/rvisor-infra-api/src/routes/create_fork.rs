use rvisor_common::id::{ID_PREFIX_SNAP, validate_opaque_id};
use rvisor_infra_log::{CreateOutcome, JobQueryStatus, stage_trace};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, Digest, HashAlgorithm,
    JobCreateRequest, JobId, JobRuntime, JobTier, PlacementSpec, PreemptionOutcome, RECORD_VERSION,
    RequestId, ShardId, SnapshotMode,
};

use crate::backend::BackendError;

use crate::constraints::apply_constraints_selective;
use crate::http::{HttpRequest, HttpResponse, parse_bool_query_param};
use crate::json::{JsonValue, parse_json};
use crate::spec::ComposeError;
use crate::tenancy::{AuthIdentity, QuotaReservation, scope_request_id_for_tenant};

use super::attach_query::{
    manifest_allowed, manifest_not_found, not_resumable_response, resume_target,
};
use super::auth::resolve_tenant_context;
use super::create_parse::{
    CreateParseError, ParsedCreate, batch_start_deadline, create_deadline, get_non_null,
    parse_create_json, parse_create_request, validate_runtime_create,
};
use super::parse_helpers::{
    derive_request_id_from_idempotency_key, generate_request_id, now_unix_ms,
    parse_idempotency_key_header, parse_job_id,
};
use super::snapshot::{
    default_wait_ready_timeout_ms, map_log_create_error, quota_denial_response,
    snapshot_error_response, snapshot_job, spawn_failed_response,
};
use super::view::{SandboxView, backend_unavailable_response, format_sandbox_response};
use super::{ApiState, OPERATOR_TENANT_ID};

pub(crate) struct RoutedCreateResult {
    pub(crate) outcome: CreateOutcome,
    pub(crate) verified_dedup_status: Option<JobQueryStatus>,
}

pub(crate) const RESUME_MISSING_SNAPSHOT_MSG: &str =
    "cannot resume a stopped sandbox with no current snapshot";

pub(crate) fn is_resume_missing_manifest_error(msg: &str) -> bool {
    msg.starts_with("resume precondition failed")
        && msg.ends_with("a resume must name its manifest")
}

pub(crate) enum RoutedCreateError {
    RequestExpired(HttpResponse),
    ResumeMissingManifest(HttpResponse),
    Response(HttpResponse),
}

impl RoutedCreateError {
    pub(crate) fn into_response(self) -> HttpResponse {
        match self {
            Self::RequestExpired(resp)
            | Self::ResumeMissingManifest(resp)
            | Self::Response(resp) => resp,
        }
    }
}

pub(crate) fn served_job_policy(
    state: &ApiState,
    flags: CreateFlags,
) -> Result<(JobTier, PreemptionOutcome), &'static str> {
    match (flags.tier(), flags.preemption_outcome()) {
        (Ok(tier), Ok(outcome)) if tier != JobTier::Batch || state.enable_batch_tier => {
            Ok((tier, outcome))
        }
        _ => Err("the resumed job's tier or preemption outcome is not served by this API"),
    }
}

pub(crate) fn ensure_batch_tier_enabled(
    state: &ApiState,
    tier: JobTier,
    wants_json: bool,
) -> Result<(), HttpResponse> {
    match tier {
        JobTier::OnDemand | JobTier::Spot => Ok(()),
        JobTier::Batch if state.enable_batch_tier => Ok(()),
        JobTier::Batch => Err(HttpResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "unsupported_job_tier",
            "tier `batch` is not enabled",
        )),
    }
}

/// Shared batch-tier gate, shard routing, tenant request-ID scoping, quota reservation,
/// idempotency verification, and log append path for sandbox and function-replica creates.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_routed_create<F>(
    state: &ApiState,
    auth: AuthIdentity,
    mut job_req: JobCreateRequest,
    now_ms: u64,
    wants_json: bool,
    accept_ns: Option<u64>,
    mut requested_spec_digest: Digest,
    before_append: F,
) -> Result<RoutedCreateResult, RoutedCreateError>
where
    F: FnOnce(
        ShardId,
        RequestId,
        &QuotaReservation,
        &mut JobCreateRequest,
        &mut Digest,
    ) -> Result<(), HttpResponse>,
{
    let tier = job_req.flags.tier().map_err(|_| {
        RoutedCreateError::Response(HttpResponse::error(
            wants_json,
            400,
            "Bad Request",
            "invalid_request",
            "invalid job tier",
        ))
    })?;
    ensure_batch_tier_enabled(state, tier, wants_json).map_err(RoutedCreateError::Response)?;

    let effective_tenant_id = job_req.tenant_id;
    let quota_mode = state.tenants.quota_mode_for(effective_tenant_id);
    // Route on the caller's request_id before tenant domain separation so routing stays
    // predictable while ShardLog.dedup stays isolated per tenant.
    let target_shard = state.backend.resolve_request_shard(&job_req, quota_mode);
    let log_request_id = match auth {
        AuthIdentity::Tenant(auth_tid) => scope_request_id_for_tenant(auth_tid, job_req.request_id),
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => job_req.request_id,
    };
    job_req.request_id = log_request_id;
    let shard_count = state.backend.shard_count();

    let reservation = state
        .tenants
        .try_reserve_create(
            effective_tenant_id,
            target_shard,
            log_request_id,
            tier,
            job_req.memory_mib,
            job_req.deadline_unix_ms,
            shard_count,
            now_ms,
            || state.backend.list_jobs_for_shard(target_shard).ok(),
            |jid| state.backend.query_job(jid).ok(),
        )
        .map_err(|denial| {
            RoutedCreateError::Response(quota_denial_response(&denial, wants_json))
        })?;

    before_append(
        target_shard,
        log_request_id,
        &reservation,
        &mut job_req,
        &mut requested_spec_digest,
    )
    .map_err(RoutedCreateError::Response)?;

    match state
        .backend
        .append_create_to_shard(target_shard, job_req, now_ms)
    {
        Ok(Ok(out)) => {
            if !out.deduplicated
                && let Some(accept_ns) = accept_ns
            {
                let committed_ns = stage_trace::stamp();
                stage_trace::emit_at("api_accept", out.job_id, accept_ns);
                stage_trace::emit_at("create_committed", out.job_id, committed_ns);
            }
            // Verify fail-closed on dedup before committing known_requests or replying.
            let dedup_status = if out.deduplicated {
                let queried = state.backend.query_job(out.job_id).map_err(|err| {
                    RoutedCreateError::Response(backend_unavailable_response(&err, wants_json))
                })?;
                let other_tenant = matches!(auth, AuthIdentity::Tenant(auth_tid)
                    if !queried.found
                        || queried.create_request.is_none_or(|r| r.tenant_id != auth_tid));
                let other_create = queried.create_request.is_some_and(|r| {
                    r.runtime != job_req.runtime
                        || (r.request_id == log_request_id
                            && spec_conflicts(
                                job_req.runtime,
                                r.spec_digest,
                                requested_spec_digest,
                            ))
                });
                if other_tenant || other_create {
                    return Err(RoutedCreateError::Response(request_id_conflict(wants_json)));
                }
                Some(queried)
            } else {
                None
            };
            reservation.commit(out.job_id, out.deduplicated);
            Ok(RoutedCreateResult {
                outcome: out,
                verified_dedup_status: dedup_status,
            })
        }
        Ok(Err(log_msg)) => {
            let resp = map_log_create_error(&log_msg, wants_json);
            if log_msg.starts_with("request expired:") {
                Err(RoutedCreateError::RequestExpired(resp))
            } else if is_resume_missing_manifest_error(&log_msg) {
                Err(RoutedCreateError::ResumeMissingManifest(resp))
            } else {
                Err(RoutedCreateError::Response(resp))
            }
        }
        Err(err) => Err(RoutedCreateError::Response(backend_unavailable_response(
            &err, wants_json,
        ))),
    }
}

pub(super) fn handle_create_sandbox(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let parsed = match parse_create_request(req) {
        Ok(p) => p,
        Err(err) => return map_create_parse_error(err),
    };
    execute_create_sandbox(req, auth, state, parsed, "/v1/sandboxes", None)
}

fn map_create_parse_error(err: CreateParseError) -> HttpResponse {
    match err {
        CreateParseError::InvalidRequest(msg) => {
            HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg)
        }
        CreateParseError::InvalidJobKind(msg) => {
            HttpResponse::error(true, 400, "Bad Request", "invalid_job_kind", &msg)
        }
        CreateParseError::UnsupportedJobKind(msg) => {
            HttpResponse::error(true, 501, "Not Implemented", "unsupported_job_kind", &msg)
        }
    }
}

/// `POST /v1/sandboxes/<job_id>/resume`: explicitly resume a stopped sandbox.
///
/// Accepts an optional JSON body `{snapshot_id, wait, wait_timeout_ms}` and optional
/// `Idempotency-Key` header.
pub(crate) fn handle_resume(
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
    let invalid = |msg: &str| HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg);
    let Ok(body) = std::str::from_utf8(&req.body) else {
        return invalid("request body must be valid UTF-8");
    };
    let mut parsed = ParsedCreate {
        mode: CreateMode::Resume,
        job_id: Some(job_id),
        ..ParsedCreate::default()
    };
    let mut requested_snapshot_id: Option<String> = None;
    let trimmed = body.trim();
    if !trimmed.is_empty() {
        let obj = match parse_json(trimmed) {
            Ok(JsonValue::Object(obj)) => obj,
            Ok(_) => return invalid("resume body must be a JSON object"),
            Err(e) => return invalid(&format!("invalid JSON: {e}")),
        };
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "snapshot_id" | "wait" | "wait_timeout_ms" | "allow_gpu_cross_driver_resume"
            ) {
                return invalid(&format!("unknown resume field `{key}`"));
            }
        }
        if let Some(v) = get_non_null(&obj, "snapshot_id") {
            let Some(snap_id) = v.as_str() else {
                return invalid("`snapshot_id` must be a `snap-*` string");
            };
            if let Err(err) = validate_opaque_id(ID_PREFIX_SNAP, snap_id) {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_snapshot_id",
                    &format!("invalid snapshot_id: {err}"),
                );
            }
            requested_snapshot_id = Some(snap_id.to_owned());
        }
        if let Some(v) = get_non_null(&obj, "wait") {
            let Some(b) = v.as_bool() else {
                return invalid("`wait` must be a boolean");
            };
            parsed.wait_ready = Some(b);
        }
        if let Some(v) = get_non_null(&obj, "wait_timeout_ms") {
            let Some(ms) = v.as_u64() else {
                return invalid("`wait_timeout_ms` must be an unsigned integer");
            };
            parsed.wait_timeout_ms = Some(ms);
        }
        if let Some(v) = get_non_null(&obj, "allow_gpu_cross_driver_resume") {
            let Some(allow) = v.as_bool() else {
                return invalid("`allow_gpu_cross_driver_resume` must be a boolean");
            };
            parsed.allow_gpu_cross_driver_resume = allow;
        }
    }
    if let Some(snap_id) = requested_snapshot_id {
        let tenant_id = match auth {
            AuthIdentity::Tenant(tid) => tid,
            AuthIdentity::Admin | AuthIdentity::Unauthenticated => state
                .backend
                .query_job(job_id)
                .ok()
                .and_then(|q| q.create_request.map(|r| r.tenant_id))
                .unwrap_or_else(|| {
                    resolve_tenant_context(auth, req, None).unwrap_or(super::DEFAULT_TENANT_ID)
                }),
        };
        let Some(digest) = state.snapshots.resolve(tenant_id, &snap_id) else {
            return HttpResponse::error(
                true,
                404,
                "Not Found",
                "snapshot_not_found",
                &format!("snapshot {snap_id} not found"),
            );
        };
        parsed.manifest_digest = digest;
    }
    if let Some(wait_q) = match parse_bool_query_param(req, "wait") {
        Ok(v) => v,
        Err(msg) => return invalid(&msg),
    } {
        parsed.wait_ready = Some(wait_q);
    }
    if let Some(timeout_q) = req.query_param("wait_timeout_ms") {
        let Ok(ms) = timeout_q.trim().parse::<u64>() else {
            return invalid(&format!("invalid wait_timeout_ms `{timeout_q}`"));
        };
        parsed.wait_timeout_ms = Some(ms);
    }
    execute_create_sandbox(req, auth, state, parsed, "/v1/sandboxes/resume", None)
}

/// `POST /v1/snapshots/<snap_id_or_name>/clone`: explicitly create a new sandbox from an opaque
/// `snap-*` snapshot ID or a tenant-scoped named snapshot in `state.named_registry`, with optional
/// create overrides and `Idempotency-Key` header.
pub(super) fn handle_clone_snapshot(
    snap_id: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let is_opaque_snap = snap_id.starts_with(ID_PREFIX_SNAP);
    if is_opaque_snap {
        if let Err(err) = validate_opaque_id(ID_PREFIX_SNAP, snap_id) {
            return HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_snapshot_id",
                &format!("invalid snapshot_id: {err}"),
            );
        }
    } else if let Err(err) = crate::named_registry::validate_named_object_name(snap_id, "snapshot")
    {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_snapshot_id",
            &format!("invalid snapshot_id: {err}"),
        );
    }
    let mut parsed = match parse_create_request(req) {
        Ok(p) => p,
        Err(err) => return map_create_parse_error(err),
    };
    if parsed.runtime == JobRuntime::Bare {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "a `bare` job has no snapshot: it cannot be cloned from a snapshot",
        );
    }
    if parsed.inline_given {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`command`, `env` and `tty` cannot be combined with snapshot clone",
        );
    }
    let body_tid = parsed.explicit_tenant_id.then_some(parsed.tenant_id);
    let tenant_id = match resolve_tenant_context(auth, req, body_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let now_ms = state.now_unix_ms();
    let digest = if is_opaque_snap {
        state.snapshots.resolve(tenant_id, snap_id).or_else(|| {
            state
                .named_registry
                .registry()
                .list_named_snapshots(tenant_id)
                .into_iter()
                .find(|e| !e.is_expired(now_ms) && e.snapshot_id.as_deref() == Some(snap_id))
                .map(|e| e.manifest.digest)
        })
    } else {
        state
            .named_registry
            .registry()
            .get_named_snapshot(tenant_id, snap_id)
            .filter(|e| !e.is_expired(now_ms))
            .map(|e| e.manifest.digest)
    };
    let Some(digest) = digest else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "snapshot_not_found",
            &format!("snapshot {snap_id} not found"),
        );
    };
    parsed.tenant_id = tenant_id;
    parsed.manifest_digest = digest;
    execute_create_sandbox(req, auth, state, parsed, "/v1/snapshots/clone", None)
}

/// The fields of a fork's body; each means what it means in a create.
const FORK_FIELDS: [&str; 9] = [
    "tier",
    "preemption_outcome",
    "wait",
    "wait_timeout_ms",
    "vcpus",
    "vcpus_limit",
    "ram_mib",
    "ram_mib_limit",
    "allow_gpu_cross_driver_resume",
];

/// `POST /v1/sandboxes/<id>/fork`: a new sandbox from a fork snapshot of a running one, in one
/// request. It is a clone create in the parent's tenant and runtime whose manifest
/// `execute_create_sandbox` takes from the parent right before the append.
pub(super) fn handle_fork(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let parent = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };
    let q = match state.backend.query_job(parent) {
        Ok(q) => q,
        Err(err) => return backend_unavailable_response(&err, true),
    };
    let record = q.create_request.filter(|r| {
        q.found
            && match auth {
                AuthIdentity::Tenant(tid) => r.tenant_id == tid,
                AuthIdentity::Admin | AuthIdentity::Unauthenticated => true,
            }
    });
    let Some(record) = record else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {parent} not found"),
        );
    };
    let invalid = |msg: &str| HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg);
    if record.runtime == JobRuntime::Bare {
        return invalid("a `bare` job has no snapshot to fork from");
    }
    let Ok(body) = std::str::from_utf8(&req.body) else {
        return invalid("request body must be valid UTF-8");
    };
    let trimmed = body.trim();
    let mut parsed = ParsedCreate::default();
    if !trimmed.is_empty() {
        let obj = match parse_json(trimmed) {
            Ok(JsonValue::Object(obj)) => obj,
            Ok(_) => return invalid("fork body must be a JSON object"),
            Err(e) => return invalid(&format!("invalid JSON: {e}")),
        };
        if let Some(key) = obj.keys().find(|k| !FORK_FIELDS.contains(&k.as_str())) {
            return invalid(&format!(
                "unknown fork field `{key}`: a fork takes {}",
                FORK_FIELDS.join(", ")
            ));
        }
        if let Err(err) = parse_create_json(trimmed, &mut parsed) {
            return map_create_parse_error(err);
        }
    }
    if let Some(wait_q) = match parse_bool_query_param(req, "wait") {
        Ok(v) => v,
        Err(msg) => return invalid(&msg),
    } {
        parsed.wait_ready = Some(wait_q);
    }
    if let Some(timeout_q) = req.query_param("wait_timeout_ms") {
        let Ok(ms) = timeout_q.trim().parse::<u64>() else {
            return invalid(&format!("invalid wait_timeout_ms `{timeout_q}`"));
        };
        parsed.wait_timeout_ms = Some(ms);
    }
    parsed.tenant_id = record.tenant_id;
    parsed.runtime = record.runtime;
    parsed.spec_digest = record.spec_digest;
    execute_create_sandbox(
        req,
        auth,
        state,
        parsed,
        "/v1/sandboxes/fork",
        Some((parent, record.spec_digest)),
    )
}

/// Whether the job whose latest record is `record` is the child the fork `request_id` made: its
/// create claimed its manifest, and was that request. A request that resumed the child, or made
/// any other job, is not it.
fn made_by_fork(record: &JobCreateRequest, request_id: RequestId) -> bool {
    record.flags.claims_manifest() && record.creating_request_id() == request_id
}

/// Execute a cold create, snapshot clone, resume, or fork of a sandbox.
fn execute_create_sandbox(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    mut parsed: ParsedCreate,
    route_tag: &str,
    fork_of: Option<(JobId, Digest)>,
) -> HttpResponse {
    let wants_json = true;
    let accept_ns = stage_trace::stamp();
    let idempotency_key = match parse_idempotency_key_header(req) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    // Rollout rule: every decoder of create records (log replicas, schedulers, API fronts) must run
    // a build that knows `Function`, `Workflow` and `Batch` before any such record is accepted, and
    // nothing may be downgraded once one is committed. An N-1 follower skips the record and its
    // sequence diverges; an N-1 scheduler stalls its poller; N-1 WAL replay refuses at startup.
    // Interim gate for `Batch`: `--enable-batch-tier`, off by default, turned on by the operator once
    // every log replica, scheduler and API front runs a build at or after `c468eec`.
    if let Err(resp) = ensure_batch_tier_enabled(state, parsed.tier, wants_json) {
        return resp;
    }
    let now_ms = now_unix_ms();
    let batch_start_deadline_unix_ms =
        match batch_start_deadline(parsed.tier, parsed.within_ms.take(), now_ms) {
            Ok(d) => d,
            Err(msg) => {
                return HttpResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &msg,
                );
            }
        };
    let deadline_unix_ms = match create_deadline(
        parsed.tier,
        parsed.deadline_unix_ms,
        batch_start_deadline_unix_ms,
        now_ms,
    ) {
        Ok(d) => d,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    match (parsed.runtime, auth) {
        (JobRuntime::Warden | JobRuntime::Vivid, _) | (JobRuntime::Bare, AuthIdentity::Admin) => {}
        (JobRuntime::Bare, AuthIdentity::Tenant(_) | AuthIdentity::Unauthenticated) => {
            return HttpResponse::error(
                wants_json,
                403,
                "Forbidden",
                "forbidden_runtime",
                "runtime `bare` runs without isolation and is restricted to the admin API key",
            );
        }
    }
    if let Err(msg) = validate_runtime_create(&mut parsed) {
        return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
    }

    let effective_tenant_id = match (parsed.runtime, auth) {
        (JobRuntime::Bare, _) => OPERATOR_TENANT_ID,
        (JobRuntime::Warden | JobRuntime::Vivid, AuthIdentity::Tenant(auth_tid)) => {
            if parsed.explicit_tenant_id && parsed.tenant_id != auth_tid {
                return HttpResponse::error(
                    wants_json,
                    403,
                    "Forbidden",
                    "tenant_mismatch",
                    "request tenant_id does not match authenticated API key tenant",
                );
            }
            auth_tid
        }
        (
            JobRuntime::Warden | JobRuntime::Vivid,
            AuthIdentity::Admin | AuthIdentity::Unauthenticated,
        ) => parsed.tenant_id,
    };

    if parsed.runtime != JobRuntime::Bare
        && effective_tenant_id != OPERATOR_TENANT_ID
        && state
            .billing
            .check_credit_admission(effective_tenant_id)
            .is_err()
    {
        return HttpResponse::error(
            wants_json,
            402,
            "Payment Required",
            "quota_exhausted",
            "tenant credit balance is exhausted; top up credits to create new sandboxes",
        );
    }

    // Fail-closed tenant isolation on resume before hitting the shard log (B5).
    let resumed = match (parsed.mode, parsed.job_id) {
        (CreateMode::Resume, Some(id)) => match resume_target(state, auth, id) {
            Ok(Some(t)) => Some(t),
            Ok(None) => {
                return HttpResponse::error(
                    wants_json,
                    404,
                    "Not Found",
                    "not_found",
                    &format!("sandbox {} not found", id),
                );
            }
            Err(err) => return backend_unavailable_response(&err, wants_json),
        },
        _ => None,
    };

    // Resolve tenant-scoped named images (`state.named_registry`) and explicit `image_id`
    // references before deciding inline spec composition. Public/built-in aliases in
    // `state.spec_store` are preserved when not shadowed by the tenant's own named image,
    // and cross-tenant private named images return 404 fail-closed.
    let raw_id_allowed = !matches!(auth, AuthIdentity::Tenant(_));
    let mut resolved_named_image: Option<rvisor_protocol::BlobId> = None;
    if let Some(ref img_name) = parsed.inline.image {
        let named_registry = state.named_registry.registry();
        if let Some(entry) = named_registry.get_named_image(effective_tenant_id, img_name) {
            resolved_named_image = Some(entry.image_blob);
            if state.spec_store.is_some() {
                parsed.inline_given = true;
            }
        } else if parsed.image_id_explicit {
            let built = state
                .image_builds
                .resolve_built_image(effective_tenant_id, img_name)
                .or_else(|| {
                    raw_id_allowed
                        .then(|| state.image_builds.resolve_built_image_any(img_name))
                        .flatten()
                });
            if let Some(blob_id) = built {
                resolved_named_image = Some(blob_id);
                if state.spec_store.is_some() {
                    parsed.inline_given = true;
                }
            } else {
                return HttpResponse::error(
                    wants_json,
                    404,
                    "Not Found",
                    "image_not_found",
                    &format!("image `{img_name}` not found"),
                );
            }
        } else {
            let is_public_alias = state
                .spec_store
                .as_ref()
                .is_some_and(|s| s.resolve_alias(img_name).is_some());
            if !is_public_alias
                && named_registry.has_named_image_for_other_tenant(effective_tenant_id, img_name)
            {
                return HttpResponse::error(
                    wants_json,
                    404,
                    "Not Found",
                    "named_image_not_found",
                    &format!("named image `{img_name}` not found"),
                );
            }
        }
    }

    let specs = match (parsed.inline_given, &state.spec_store) {
        (false, _) => None,
        (true, Some(specs)) => Some(specs),
        (true, None) => {
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "inline_spec_unavailable",
                "image composition is not configured on this server",
            );
        }
    };

    let raw_request_id = match idempotency_key {
        Some(ref key) => {
            derive_request_id_from_idempotency_key(effective_tenant_id, route_tag, key)
        }
        None => generate_request_id(),
    };
    let mut job_req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: parsed.kind,
        runtime: parsed.runtime,
        shape_class: 0,
        tenant_id: effective_tenant_id,
        request_id: raw_request_id,
        manifest_digest: parsed.manifest_digest,
        spec_digest: parsed.spec_digest,
        cpu_millis: parsed.cpu_millis,
        memory_mib: parsed.memory_mib,
        deadline_unix_ms,
        flags: CreateFlags::new(parsed.mode, parsed.tier, parsed.preemption_outcome, false)
            .with_allow_gpu_cross_driver_resume(parsed.allow_gpu_cross_driver_resume),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: parsed.job_id.unwrap_or(JobId::ZERO),
        batch_start_deadline_unix_ms,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    if let Some(ref constraints) = parsed.scheduling_constraints
        && let Err(msg) = apply_constraints_selective(
            constraints,
            parsed.explicit_vcpus,
            parsed.explicit_ram_mib,
            &mut job_req,
        )
    {
        return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
    }

    // Multi-region fallback selection (#2902). Single-region fast path: when `parsed.regions`
    // is empty, zero locks and zero allocations are executed.
    let mut placed_region: Option<String> = None;
    if !parsed.regions.is_empty() {
        if let Some(ref router) = state.region_fallback {
            let demand = crate::region_fallback::RegionFallbackDemand {
                cpu_millis: job_req.cpu_millis,
                memory_mib: job_req.memory_mib,
                gpu_count: job_req.gpu_count,
                gpu_kind: job_req.gpu_kind,
                tier: parsed.tier,
                sensitive: job_req.flags.is_sensitive(),
            };
            match router.select_region(&parsed.regions, parsed.region_fallback, &demand) {
                crate::region_fallback::RegionFallbackDecision::Selected {
                    region_name,
                    region_id,
                    ..
                } => {
                    job_req.affinity_hint.region_id = region_id;
                    placed_region = Some(region_name);
                }
                crate::region_fallback::RegionFallbackDecision::Exhausted { skipped } => {
                    let detail = if skipped.is_empty() {
                        "no candidate regions available".to_owned()
                    } else {
                        skipped
                            .iter()
                            .map(|s| format!("{}:{}", s.region_name, s.reason))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    return HttpResponse::error(
                        wants_json,
                        503,
                        "Service Unavailable",
                        "regions_unavailable",
                        &format!("all candidate regions unavailable ({detail})"),
                    );
                }
            }
        } else {
            placed_region = parsed.regions.first().cloned();
        }
    }

    // Durable tenant-scoped mesh resolution (#1479). Zero-lock fast path when omitted.
    if !parsed.mesh_names.is_empty() || !parsed.explicit_mesh_ids.is_empty() {
        match state.meshes.resolve_create_meshes(
            effective_tenant_id,
            &parsed.mesh_names,
            &parsed.explicit_mesh_ids,
            now_ms,
        ) {
            Ok(resolved) => job_req.mesh_ids = resolved,
            Err(crate::meshes::MeshStoreError::Forbidden(msg)) => {
                return HttpResponse::error(wants_json, 403, "Forbidden", "mesh_forbidden", &msg);
            }
            Err(crate::meshes::MeshStoreError::Io(msg)) => {
                return HttpResponse::error(
                    wants_json,
                    503,
                    "Service Unavailable",
                    "mesh_store_unavailable",
                    &msg,
                );
            }
            Err(err) => {
                return HttpResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_mesh",
                    &err.to_string(),
                );
            }
        }
    }
    let mut missing_snapshot = false;
    let mut source_spec_digest: Option<Digest> =
        fork_of.map(|(_, d)| d).filter(|&d| d != [0u8; 32]);
    if fork_of.is_some()
        && !parsed.inline_given
        && job_req.spec_digest == [0u8; 32]
        && let Some(parent_digest) = source_spec_digest
    {
        parsed.spec_digest = parent_digest;
        job_req.spec_digest = parent_digest;
    }
    if let Some(t) = resumed {
        if t.prev.spec_digest != [0u8; 32] {
            source_spec_digest = Some(t.prev.spec_digest);
        }
        missing_snapshot = t.missing_current_snapshot(&job_req);
        job_req = match t.apply(job_req) {
            Ok(req) => req,
            Err(refusal) => return not_resumable_response(refusal, wants_json),
        };
    }
    // Issue #1374: submit-time validation of ColdBootOptions::net_policy (8192-byte cap,
    // `RVNP` magic, version 1) and fail-closed policy inheritance on fork/resume when a
    // replacement spec declares no net_policy of its own.
    let mut inherited_policy_spec: Option<crate::spec::ComposedSpec> = None;
    if job_req.runtime == JobRuntime::Warden
        && let Some(spec_store) = &state.spec_store
    {
        let mut child_spec = if job_req.spec_digest != [0u8; 32] {
            match spec_store.validate_stored_net_policy(job_req.spec_digest) {
                Ok(spec) => spec,
                Err(err) => return compose_error_response(err, wants_json),
            }
        } else {
            None
        };
        if let Some(parent_digest) = source_spec_digest
            && parent_digest != job_req.spec_digest
        {
            let parent_policy = match spec_store.validate_stored_net_policy(parent_digest) {
                Ok(spec) => spec.and_then(|s| s.options.net_policy),
                Err(err) => return compose_error_response(err, wants_json),
            };
            if let Some(parent_policy) = parent_policy {
                if parsed.inline_given {
                    if parsed.inline.net_policy.is_none() {
                        parsed.inline.net_policy = Some(parent_policy);
                    }
                } else if job_req.spec_digest != [0u8; 32] {
                    match child_spec.take() {
                        Some(spec) if spec.options.net_policy.is_none() => {
                            let composed = match spec_store.with_net_policy(&spec, parent_policy) {
                                Ok(c) => c,
                                Err(err) => return compose_error_response(err, wants_json),
                            };
                            parsed.spec_digest = composed.id.digest;
                            job_req.spec_digest = composed.id.digest;
                            inherited_policy_spec = Some(composed);
                        }
                        Some(_) => {}
                        None => {
                            return HttpResponse::error(
                                wants_json,
                                400,
                                "Bad Request",
                                "invalid_request",
                                "cannot inherit parent `net_policy` into an unknown `spec_digest`",
                            );
                        }
                    }
                }
            }
        }
    }
    match manifest_allowed(state, &job_req) {
        Ok(true) => {}
        Ok(false) => {
            return HttpResponse::error(
                wants_json,
                404,
                "Not Found",
                "not_found",
                &manifest_not_found(&job_req.manifest_digest),
            );
        }
        Err(err) => return backend_unavailable_response(&err, wants_json),
    }
    let effective_tenant_id = job_req.tenant_id;
    let (tier, preemption) = match served_job_policy(state, job_req.flags) {
        Ok(policy) => policy,
        Err(msg) => {
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "unsupported_tier",
                msg,
            );
        }
    };

    let mut fork_request_id = None;
    let submitted = match submit_routed_create(
        state,
        auth,
        job_req,
        now_ms,
        wants_json,
        Some(accept_ns),
        parsed.spec_digest,
        |target_shard, log_request_id, reservation, job_req, requested_spec_digest| {
            if let Some((parent, _)) = fork_of {
                fork_request_id = Some(log_request_id);
                // A front that remembers the child names its manifest again and pauses nothing.
                // Only the request that took the snapshot claims it, so a retry the log does
                // not deduplicate cannot give a deleted snapshot back.
                job_req.manifest_digest = match state.tenants.known_request_job(
                    target_shard,
                    effective_tenant_id,
                    log_request_id,
                    now_ms,
                ) {
                    Some(child) => state
                        .backend
                        .query_job(child)
                        .map_err(|err| backend_unavailable_response(&err, wants_json))?
                        .create_request
                        .filter(|r| made_by_fork(r, log_request_id))
                        .map(|r| r.manifest_digest)
                        .ok_or_else(|| request_id_conflict(wants_json))?,
                    None => {
                        job_req.flags = job_req.flags.with_claims_manifest(true);
                        let digest = snapshot_job(parent, SnapshotMode::Fork, auth, state, false)
                            .map_err(|err| snapshot_error_response(parent, err, wants_json))?
                            .manifest
                            .digest;
                        state.snapshots.register(effective_tenant_id, digest);
                        digest
                    }
                };
            }
            if job_req.runtime == JobRuntime::Vivid
                && (job_req.manifest_digest != [0u8; 32] || parsed.vivid_cpu_tag.is_some())
                && let Some(placement_spec) = resolve_vivid_placement_spec(
                    state,
                    target_shard,
                    job_req.manifest_digest,
                    parsed.vivid_cpu_tag.as_deref(),
                )
                .map_err(|err| backend_unavailable_response(&err, wants_json))?
                && let Err(err) = placement_spec.encode()
            {
                return Err(HttpResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &format!("invalid vivid placement spec: {err}"),
                ));
            }
            if let (Some(spec_store), Some(composed)) =
                (&state.spec_store, inherited_policy_spec.take())
                && state
                    .tenants
                    .known_request_job(target_shard, effective_tenant_id, log_request_id, now_ms)
                    .is_none()
            {
                spec_store
                    .put(&composed)
                    .map_err(|err| spec_store_unavailable(&err, wants_json))?;
            }
            if let Some(specs) = specs {
                let spec = specs
                    .compose(
                        std::mem::take(&mut parsed.inline),
                        raw_id_allowed,
                        |id| {
                            state
                                .image_builds
                                .tenant_owns_built_image(effective_tenant_id, id)
                        },
                        |opaque| {
                            resolved_named_image
                                .or_else(|| {
                                    state
                                        .named_registry
                                        .registry()
                                        .get_named_image(effective_tenant_id, opaque)
                                        .map(|e| e.image_blob)
                                })
                                .or_else(|| {
                                    state
                                        .image_builds
                                        .resolve_built_image(effective_tenant_id, opaque)
                                })
                                .or_else(|| {
                                    raw_id_allowed
                                        .then(|| state.image_builds.resolve_built_image_any(opaque))
                                        .flatten()
                                })
                        },
                    )
                    .map_err(|err| compose_error_response(err, wants_json))?;
                parsed.spec_digest = spec.id.digest;
                job_req.spec_digest = spec.id.digest;
                *requested_spec_digest = spec.id.digest;
                match state.tenants.known_request_job(
                    target_shard,
                    effective_tenant_id,
                    log_request_id,
                    now_ms,
                ) {
                    Some(job) => {
                        let recorded = state
                            .backend
                            .query_job(job)
                            .map_err(|err| backend_unavailable_response(&err, wants_json))?
                            .create_request
                            .map(|r| r.spec_digest);
                        if recorded
                            .is_some_and(|d| spec_conflicts(job_req.runtime, d, parsed.spec_digest))
                        {
                            return Err(request_id_conflict(wants_json));
                        }
                    }
                    None => {
                        if !reservation.is_charged()
                            && let Err(denial) = state
                                .tenants
                                .charge_create_rate(effective_tenant_id, parsed.tier)
                        {
                            return Err(quota_denial_response(&denial, wants_json));
                        }
                        specs
                            .put(&spec)
                            .map_err(|err| spec_store_unavailable(&err, wants_json))?;
                    }
                }
            }
            Ok(())
        },
    ) {
        Ok(res) => res,
        Err(RoutedCreateError::ResumeMissingManifest(_)) if missing_snapshot => {
            return not_resumable_response(RESUME_MISSING_SNAPSHOT_MSG, wants_json);
        }
        Err(err) => return err.into_response(),
    };
    let (outcome, verified_dedup_status) = (submitted.outcome, submitted.verified_dedup_status);

    if let Some(fork_request_id) = fork_request_id
        && outcome.deduplicated
    {
        // A retry applies nothing, so a snapshot the tenant deleted since stays deleted.
        let forked = verified_dedup_status
            .as_ref()
            .and_then(|q| q.create_request)
            .is_some_and(|r| made_by_fork(&r, fork_request_id));
        if !forked {
            return request_id_conflict(wants_json);
        }
    }

    let (status_code, reason) = if outcome.deduplicated {
        (200, "OK")
    } else {
        if !parsed.bucket_mounts.is_empty() {
            state
                .bucket_mounts
                .insert(outcome.job_id, parsed.bucket_mounts.clone());
        }
        (201, "Created")
    };

    let tracker_now_ms = state.now_unix_ms();
    if parsed.mode == CreateMode::Resume {
        state
            .idle_tracker
            .mark_resumed(outcome.job_id, tracker_now_ms);
    } else if !outcome.deduplicated
        && let Some(policy) = parsed.idle_policy
    {
        state
            .idle_tracker
            .register(outcome.job_id, effective_tenant_id, policy, tracker_now_ms);
    }

    let effective_gpu_count = verified_dedup_status
        .as_ref()
        .and_then(|q| q.create_request)
        .map_or(job_req.gpu_count, |r| r.gpu_count);
    let has_manifest = job_req.manifest_digest != [0; 32]
        || fork_of.is_some()
        || verified_dedup_status
            .as_ref()
            .and_then(|q| q.create_request)
            .is_some_and(|r| r.manifest_digest != [0; 32]);
    let wait_ready = parsed.wait_ready.unwrap_or(false);
    let wait_timeout_ms = parsed.wait_timeout_ms.unwrap_or_else(|| {
        default_wait_ready_timeout_ms(
            state.default_wait_timeout_ms,
            effective_gpu_count,
            has_manifest,
        )
    });

    if wait_ready {
        let ready_status =
            match state
                .backend
                .wait_ready(outcome.job_id, wait_timeout_ms, &state.stop)
            {
                Ok(st) => st,
                Err(err) => return backend_unavailable_response(&err, wants_json),
            };

        if !ready_status.ready
            && (ready_status.failed_code != 0 || !ready_status.failed_message.is_empty())
        {
            return spawn_failed_response(
                wants_json,
                outcome.job_id,
                ready_status.failed_code,
                &ready_status.failed_message,
            );
        }

        if parsed.mode == CreateMode::Resume && ready_status.ready {
            state.ingress.sync_job_tunnel_members(outcome.job_id, true);
        }

        let (runtime, tier, preemption, batch_deadline) = if outcome.deduplicated {
            let dedup_create_req = verified_dedup_status
                .and_then(|q| q.create_request)
                .or_else(|| {
                    state
                        .backend
                        .query_job(outcome.job_id)
                        .ok()
                        .and_then(|q| q.create_request)
                });
            dedup_create_req.map_or((parsed.runtime, tier, preemption, 0), |r| {
                (
                    r.runtime,
                    r.flags.tier().unwrap_or(tier),
                    r.flags.preemption_outcome().unwrap_or(preemption),
                    r.batch_start_deadline_unix_ms,
                )
            })
        } else {
            (
                parsed.runtime,
                tier,
                preemption,
                job_req.batch_start_deadline_unix_ms,
            )
        };

        let view = SandboxView::from_ready_status(
            &ready_status,
            Some(runtime),
            Some(tier),
            Some(preemption),
        )
        .with_batch_start_deadline(batch_deadline)
        .with_idle_policy(state.idle_tracker.policy_for(outcome.job_id))
        .with_bucket_mounts(state.bucket_mounts.get(outcome.job_id))
        .with_placed_region(placed_region)
        .with_mesh_ids(job_req.mesh_ids);
        return format_sandbox_response(&view, status_code, reason);
    }

    if parsed.mode == CreateMode::Resume && state.ingress.has_job_tunnels(outcome.job_id) {
        if verified_dedup_status
            .as_ref()
            .is_some_and(|q| q.ready && q.placement.is_some())
        {
            state.ingress.sync_job_tunnel_members(outcome.job_id, true);
        } else {
            spawn_resume_ready_tunnel_push(state, outcome.job_id, wait_timeout_ms);
        }
    }

    let view = if outcome.deduplicated {
        if let Some(q) = verified_dedup_status {
            SandboxView::from_query_status(&q)
        } else {
            match state.backend.query_job(outcome.job_id) {
                Ok(q) if q.found => SandboxView::from_query_status(&q),
                Ok(_) => SandboxView::pending(outcome.job_id, parsed.runtime, tier, preemption),
                Err(err) => return backend_unavailable_response(&err, wants_json),
            }
        }
    } else {
        SandboxView::pending(outcome.job_id, parsed.runtime, tier, preemption)
            .with_batch_start_deadline(job_req.batch_start_deadline_unix_ms)
            .with_mesh_ids(job_req.mesh_ids)
    }
    .with_idle_policy(state.idle_tracker.policy_for(outcome.job_id))
    .with_bucket_mounts(state.bucket_mounts.get(outcome.job_id))
    .with_placed_region(placed_region);

    format_sandbox_response(&view, status_code, reason)
}

const MAX_RESUME_READY_WAITERS: usize = 1024;

/// Watch a resumed sandbox with job tunnels and immediately re-activate its tunnel routes
/// (bumping `directory_version` and waking edge version long-pollers) the moment it reaches
/// `Ready`, instead of waiting for the periodic tunnel watcher poll interval.
fn spawn_resume_ready_tunnel_push(state: &ApiState, job_id: JobId, timeout_ms: u64) {
    let Some(arc_state) = state.self_weak.get().and_then(std::sync::Weak::upgrade) else {
        if let Ok(q) = state.backend.query_job(job_id)
            && q.ready
            && q.placement.is_some()
        {
            state.ingress.sync_job_tunnel_members(job_id, true);
        }
        return;
    };
    {
        let mut in_flight = arc_state
            .resume_ready_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if in_flight.len() >= MAX_RESUME_READY_WAITERS || !in_flight.insert(job_id) {
            return;
        }
    }
    let spawned = std::thread::Builder::new()
        .name("rvisor-api-resume-push".to_owned())
        .spawn(move || {
            struct Guard {
                state: std::sync::Arc<ApiState>,
                job_id: JobId,
            }
            impl Drop for Guard {
                fn drop(&mut self) {
                    let mut in_flight = self
                        .state
                        .resume_ready_in_flight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    in_flight.remove(&self.job_id);
                }
            }
            let guard = Guard {
                state: arc_state,
                job_id,
            };
            if let Ok(ready_status) =
                guard
                    .state
                    .backend
                    .wait_ready(job_id, timeout_ms, &guard.state.stop)
                && ready_status.ready
            {
                guard.state.ingress.sync_job_tunnel_members(job_id, true);
            }
        });
    if spawned.is_err() {
        let mut in_flight = state
            .resume_ready_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        in_flight.remove(&job_id);
    }
}

/// Resolve the bounded TLV [`PlacementSpec`] for a `JobRuntime::Vivid` create, resume, clone,
/// or fork (`#2156`): merges any explicit `cpu_tag` with the snapshot manifest's recorded
/// [`rvisor_infra_log::VividSnapshotView`] (`cpu_tag` and non-zero `machine_view_digest`).
pub(super) fn resolve_vivid_placement_spec(
    state: &ApiState,
    shard: ShardId,
    manifest_digest: Digest,
    explicit_cpu_tag: Option<&str>,
) -> Result<Option<PlacementSpec>, BackendError> {
    let view = if manifest_digest != [0u8; 32] {
        state
            .backend
            .query_snapshot_vivid_view(shard, manifest_digest)?
    } else {
        None
    };
    let vivid_cpu_tag = explicit_cpu_tag
        .map(str::to_owned)
        .or_else(|| view.as_ref().and_then(|v| v.cpu_tag.clone()));
    let vivid_machine_view_digest = view
        .as_ref()
        .map(|v| v.machine_view_digest)
        .filter(|d| *d != [0u8; 32]);
    if vivid_cpu_tag.is_none() && vivid_machine_view_digest.is_none() {
        return Ok(None);
    }
    Ok(Some(PlacementSpec {
        vivid_cpu_tag,
        vivid_machine_view_digest,
        ..PlacementSpec::default()
    }))
}

/// Both a recorded create and its retry name a spec, and not the same one.
pub(crate) fn names_other_spec(recorded: Digest, requested: Digest) -> bool {
    recorded != [0u8; 32] && requested != [0u8; 32] && recorded != requested
}

/// Whether a deduplicated retry conflicts with the recorded spec digest.
///
/// For `vivid`, zero-spec (worker-configured image) and named-image creates select different roots,
/// so any mismatch between `recorded` and `requested` is a conflict.
pub(super) fn spec_conflicts(runtime: JobRuntime, recorded: Digest, requested: Digest) -> bool {
    if runtime == JobRuntime::Vivid {
        recorded != requested
    } else {
        names_other_spec(recorded, requested)
    }
}

pub(crate) fn request_id_conflict(wants_json: bool) -> HttpResponse {
    HttpResponse::error(
        wants_json,
        409,
        "Conflict",
        "request_id_conflict",
        "request_id conflicts with an existing sandbox",
    )
}

pub(crate) fn compose_error_response(err: ComposeError, wants_json: bool) -> HttpResponse {
    match err {
        ComposeError::Invalid(msg) => {
            HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg)
        }
        ComposeError::UnknownImage => HttpResponse::error(
            wants_json,
            400,
            "Bad Request",
            "unknown_image",
            "unknown image",
        ),
        ComposeError::Store(err) => spec_store_unavailable(&err, wants_json),
    }
}

pub(crate) fn spec_store_unavailable(
    _err: &rvisor_blob::BlobError,
    wants_json: bool,
) -> HttpResponse {
    HttpResponse::error(
        wants_json,
        503,
        "Service Unavailable",
        "spec_store_unavailable",
        "image store is temporarily unavailable",
    )
}
