use rvisor_infra_log::{CreateOutcome, JobQueryStatus, stage_trace};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, Digest, HashAlgorithm,
    JobCreateRequest, JobId, JobRuntime, JobTier, PreemptionOutcome, RECORD_VERSION, RequestId,
    ShardId, SnapshotMode,
};

use crate::console;
use crate::constraints::apply_constraints_selective;
use crate::http::{HttpRequest, HttpResponse, parse_bool_query_param};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::spec::ComposeError;
use crate::tenancy::{AuthIdentity, QuotaReservation, encode_hex, scope_request_id_for_tenant};

use super::attach_query::{
    manifest_allowed, manifest_not_found, not_resumable_response, resume_target,
};
use super::create_parse::{
    CreateParseError, batch_start_deadline, create_deadline, get_non_null, parse_create_request,
    validate_runtime_create, validate_sandbox_create,
};
use super::parse_helpers::{generate_request_id, job_runtime_str, now_unix_ms, parse_job_id};
use super::snapshot::{
    default_wait_ready_timeout_ms, map_log_create_error, quota_denial_response,
    snapshot_error_response, snapshot_job, spawn_failed_response,
};
use super::view::{SandboxView, backend_unavailable_response, format_sandbox_response};
use super::{ApiState, OPERATOR_TENANT_ID, VIVID_NO_CHECKPOINT};

pub(crate) struct RoutedCreateResult {
    pub(crate) outcome: CreateOutcome,
    pub(crate) verified_dedup_status: Option<JobQueryStatus>,
}

pub(crate) const RESUME_MISSING_SNAPSHOT_MSG: &str =
    "manifest_digest is required to resume a stopped sandbox with no current snapshot";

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
            "JobTier::Batch is disabled on this API front (--enable-batch-tier)",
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
    wants_json: bool,
) -> HttpResponse {
    create_sandbox(req, auth, state, wants_json, None)
}

/// The fields of a fork's body; each means what it means in a create.
const FORK_FIELDS: [&str; 8] = [
    "request_id",
    "tier",
    "preemption_outcome",
    "wait_ready",
    "wait_timeout_ms",
    "cpu_millis",
    "memory_mib",
    "spec_digest",
];

/// `POST /v1/sandboxes/<id>/fork`: a new sandbox from a fork snapshot of a running one, in one
/// request. It is a clone create in the parent's tenant and runtime whose manifest
/// `create_sandbox` takes from the parent right before the append. The body is a JSON object or
/// empty: the `key=value` lines a create also takes are refused as invalid JSON.
pub(super) fn handle_fork(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let parent = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };
    let q = match state.backend.query_job(parent) {
        Ok(q) => q,
        Err(err) => return backend_unavailable_response(&err, wants_json),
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
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {parent} not found"),
        );
    };
    let invalid =
        |msg: &str| HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", msg);
    if record.runtime == JobRuntime::Vivid {
        return invalid(VIVID_NO_CHECKPOINT);
    }
    if record.runtime == JobRuntime::Bare {
        return invalid("a `bare` job has no snapshot to fork from");
    }
    let Ok(body) = std::str::from_utf8(&req.body) else {
        return invalid("request body must be valid UTF-8");
    };
    let mut obj = match body.trim() {
        "" => JsonObject::new(),
        text => match parse_json(text) {
            Ok(JsonValue::Object(obj)) => obj,
            Ok(_) => return invalid("fork body must be a JSON object"),
            Err(e) => return invalid(&format!("invalid JSON: {e}")),
        },
    };
    if let Some(key) = obj.keys().find(|k| !FORK_FIELDS.contains(&k.as_str())) {
        return invalid(&format!(
            "unknown fork field `{key}`: a fork takes {}",
            FORK_FIELDS.join(", ")
        ));
    }
    obj.insert("tenant_id".into(), JsonValue::from(record.tenant_id));
    obj.insert(
        "runtime".into(),
        JsonValue::from(job_runtime_str(record.runtime)),
    );
    // Inherit the parent's spec_digest when the fork declares none so the child cannot
    // shed the parent's per-job net_policy or ColdBootOptions (Issue #1374).
    if get_non_null(&obj, "spec_digest").is_none() && record.spec_digest != [0u8; 32] {
        obj.insert(
            "spec_digest".into(),
            JsonValue::from(encode_hex(&record.spec_digest)),
        );
    }
    let mut create = req.clone();
    create.body = JsonValue::Object(obj).to_json_string().into_bytes();
    create_sandbox(
        &create,
        auth,
        state,
        wants_json,
        Some((parent, record.spec_digest)),
    )
}

/// Whether the job whose latest record is `record` is the child the fork `request_id` made: its
/// create claimed its manifest, and was that request. A request that resumed the child, or made
/// any other job, is not it.
fn made_by_fork(record: &JobCreateRequest, request_id: RequestId) -> bool {
    record.flags.claims_manifest() && record.creating_request_id() == request_id
}

/// A create, and with `fork_of` a fork of that job. A fork takes its snapshot after every check
/// made before the append, and the child's create record makes the manifest the tenant's as
/// the log applies it (`CreateFlags::claims_manifest`). A retry is deduplicated and applies
/// nothing: it returns the child, and a snapshot the tenant deleted in between stays deleted.
/// A request id the log finds on another job is a conflict only then, after a snapshot that
/// nobody comes to own.
fn create_sandbox(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
    fork_of: Option<(JobId, Digest)>,
) -> HttpResponse {
    let accept_ns = stage_trace::stamp();
    let parsed = parse_create_request(req);
    let wants_shell = match parse_bool_query_param(req, "stream_shell") {
        Ok(v) => v.unwrap_or(false),
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };
    if wants_shell
        && let Ok(p) = &parsed
        && let Err(msg) =
            validate_sandbox_create(p.runtime, false, None, [("stream_shell", None)].into_iter())
    {
        return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
    }
    let stream_shell = wants_shell && console::console_upgrade_requested(req);
    if stream_shell && let Err(response) = console::attach_options(req, wants_json) {
        return response;
    }
    let mut parsed = match parsed {
        Ok(p) => p,
        Err(CreateParseError::InvalidRequest(msg)) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
        Err(CreateParseError::InvalidJobKind(msg)) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_kind", &msg);
        }
        Err(CreateParseError::UnsupportedJobKind(msg)) => {
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "unsupported_job_kind",
                &msg,
            );
        }
        Err(CreateParseError::UnsupportedRuntime(msg)) => {
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "unsupported_runtime",
                &msg,
            );
        }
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
        (JobRuntime::Rvisor | JobRuntime::Vivid, _) | (JobRuntime::Bare, AuthIdentity::Admin) => {}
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
        (JobRuntime::Rvisor | JobRuntime::Vivid, AuthIdentity::Tenant(auth_tid)) => {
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
            JobRuntime::Rvisor | JobRuntime::Vivid,
            AuthIdentity::Admin | AuthIdentity::Unauthenticated,
        ) => parsed.tenant_id,
    };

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

    let specs = match (parsed.inline_given, &state.spec_store) {
        (false, _) => None,
        (true, Some(specs)) => Some(specs),
        (true, None) => {
            let msg = if parsed.runtime == JobRuntime::Vivid {
                "this API has no blob store (`--blob-dir`): cannot resolve `image`"
            } else {
                "this API has no blob store (`--blob-dir`): create with `spec_digest`"
            };
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "inline_spec_unavailable",
                msg,
            );
        }
    };

    let raw_request_id = parsed.request_id.unwrap_or_else(generate_request_id);
    let mut job_req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: parsed.kind,
        runtime: parsed.runtime,
        shape_class: parsed.shape_class,
        tenant_id: effective_tenant_id,
        request_id: raw_request_id,
        manifest_digest: parsed.manifest_digest,
        spec_digest: parsed.spec_digest,
        cpu_millis: parsed.cpu_millis,
        memory_mib: parsed.memory_mib,
        deadline_unix_ms,
        flags: CreateFlags::new(parsed.mode, parsed.tier, parsed.preemption_outcome, false),
        policy_id: parsed.policy_id,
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
    if job_req.runtime == JobRuntime::Rvisor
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
                        snapshot_job(parent, SnapshotMode::Fork, auth, state, false)
                            .map_err(|err| snapshot_error_response(parent, err, wants_json))?
                            .manifest
                            .digest
                    }
                };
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
                let raw_id_allowed = !matches!(auth, AuthIdentity::Tenant(_));
                let spec = specs
                    .compose(std::mem::take(&mut parsed.inline), raw_id_allowed, |id| {
                        state
                            .image_builds
                            .tenant_owns_built_image(effective_tenant_id, id)
                    })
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
        (201, "Created")
    };

    let spec_digest = verified_dedup_status
        .as_ref()
        .and_then(|q| q.create_request)
        .map_or(parsed.spec_digest, |r| r.spec_digest);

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
    let wait_ready = stream_shell || parsed.wait_ready.unwrap_or(false);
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

        if stream_shell && ready_status.ready {
            let id = outcome.job_id.to_string();
            let response = console::handle_attach(&id, req, auth, state, wants_json);
            if response.upgrade.is_some() {
                return response.with_header("X-Rvisor-Job-Id", id);
            }
            // Creation succeeded. Return its ID so the client can retry attach or terminate it.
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
        .with_spec_digest(spec_digest)
        .with_batch_start_deadline(batch_deadline);
        return format_sandbox_response(&view, status_code, reason, wants_json, false);
    }

    let view = if outcome.deduplicated {
        if let Some(q) = verified_dedup_status {
            SandboxView::from_query_status(&q)
        } else {
            match state.backend.query_job(outcome.job_id) {
                Ok(q) if q.found => SandboxView::from_query_status(&q),
                Ok(_) => SandboxView::pending(outcome.job_id, parsed.runtime, tier, preemption)
                    .with_spec_digest(spec_digest),
                Err(err) => return backend_unavailable_response(&err, wants_json),
            }
        }
    } else {
        SandboxView::pending(outcome.job_id, parsed.runtime, tier, preemption)
            .with_spec_digest(spec_digest)
            .with_batch_start_deadline(job_req.batch_start_deadline_unix_ms)
    };

    format_sandbox_response(&view, status_code, reason, wants_json, false)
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
            "`image` is not an image alias or the 66-hex id of a stored blob",
        ),
        ComposeError::Store(err) => spec_store_unavailable(&err, wants_json),
    }
}

pub(crate) fn spec_store_unavailable(
    err: &rvisor_blob::BlobError,
    wants_json: bool,
) -> HttpResponse {
    HttpResponse::error(
        wants_json,
        503,
        "Service Unavailable",
        "spec_store_unavailable",
        &err.to_string(),
    )
}
