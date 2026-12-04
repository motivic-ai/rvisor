//! M5 C8 tenancy admin/inspection, tenant alias directory, Issue #105 shared-address
//! ingress name/certificate directory, and Issue #98 read-only `/v1/frontend/*` JSON
//! display routes.

use rvisor_infra_log::rpc::JobSummary;
use rvisor_infra_log::{JobQueryStatus, JobState};
use rvisor_protocol::{JobId, JobRuntime, TenantId};

use crate::cursor::{
    CursorScope, CursorToken, DEFAULT_PAGE_LIMIT, NextCursor, PageMode, paginate_jobs, parse_limit,
    parse_state_filter,
};
use crate::directory::{
    BalancingPolicy, CertificateMetadata, CustomDomainRecord, DirectoryError, DomainKind,
    DomainOwnership, ExposureMode, IngressLookupOutcome, IngressLookupRecord, IngressRouteRecord,
    IngressTarget, IngressTlsMode, PLATFORM_WILDCARD_TENANT_ID, PatchUpsertOutcome,
    PrivateKeyBytes, ReplicaAddress, ReplicaEndpoint, ReplicaPoolPatch, ReplicaState,
    private_network_id,
};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::router::TenantQuotaMode;
use crate::router_tokens::{RouterTokenScope, router_scope_forbidden};
use crate::routes::{
    ApiState, DEFAULT_TENANT_ID, SandboxView, VIVID_NO_PORTS, backend_unavailable_response,
    get_non_null, job_summary_to_json, membership_unavailable_response, membership_worker_to_json,
    now_unix_ms, parse_job_id, parse_json_u32, worker_summary_to_json,
};
use crate::service_auth::ServiceAuthMode;
use crate::tenancy::{
    ApiKeyMetadata, AuthIdentity, TenancyError, TenantQuotaSnapshot, TenantRecord, TenantRegistry,
    TierQuota, TierQuotaUsage,
};

// ============================================================================
// 1. Read-Only `/v1/frontend/*` JSON Display Surface (Issue #98)
// ============================================================================

/// Dispatch read-only `/v1/frontend/*` requests.
///
/// Guarantees:
/// - ALWAYS returns `Content-Type: application/json` regardless of `Accept`.
/// - Strictly read-only: rejects every non-`GET`/`HEAD` method with `405 Method Not Allowed`.
pub(crate) fn dispatch_frontend(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "/v1/frontend/* is read-only; use GET",
        )
        .with_header("Allow", "GET, HEAD");
    }

    if req.path == "/v1/frontend/sandboxes" {
        return handle_frontend_list_sandboxes(req, auth, state);
    }
    if let Some(id_str) = req.path.strip_prefix("/v1/frontend/sandboxes/") {
        if id_str.is_empty() || id_str.contains('/') {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
        }
        return handle_frontend_get_sandbox(id_str, auth, state);
    }
    if req.path == "/v1/frontend/workers" {
        if matches!(auth, AuthIdentity::Tenant(_)) {
            return HttpResponse::error(
                true,
                403,
                "Forbidden",
                "forbidden",
                "tenant API keys cannot list cluster workers",
            );
        }
        return handle_frontend_list_workers(state);
    }
    if req.path == "/v1/frontend/quotas" {
        return handle_frontend_quotas(req, auth, state);
    }

    HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        "unknown frontend route",
    )
}

/// List sandboxes on the read-only frontend surface, with optional cursor/watermark pagination.
///
/// Without `limit`, `cursor`, or `after`, returns the legacy envelope (`sandboxes` and `summary`);
/// an optional `state` parameter still filters `sandboxes` and `summary` counts only the filtered
/// set.
///
/// A job is listed by its state when its page is read. With a `state` filter a job that changes
/// state mid-walk may be missed or repeated; only the unfiltered walk is exact.
fn handle_frontend_list_sandboxes(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let state_filter = match req.query_param("state") {
        Some(raw) => match parse_state_filter(raw) {
            Ok(st) => Some(st),
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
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
        if let AuthIdentity::Tenant(tid) = auth {
            jobs.retain(|j| j.tenant_id == tid);
        }
        if let Some(st) = state_filter {
            jobs.retain(|j| j.state == st);
        }

        let mut pending = 0u64;
        let mut placed = 0u64;
        let mut running = 0u64;
        let mut exited = 0u64;
        let mut items = Vec::with_capacity(jobs.len());
        for job in &jobs {
            match job.state {
                JobState::Pending => pending += 1,
                JobState::Placed => placed += 1,
                JobState::Running => running += 1,
                JobState::Exited => exited += 1,
            }
            items.push(frontend_sandbox_to_json(job));
        }

        let mut summary = JsonObject::new();
        summary.insert("total".into(), JsonValue::from(jobs.len() as u64));
        summary.insert("pending".into(), JsonValue::from(pending));
        summary.insert("placed".into(), JsonValue::from(placed));
        summary.insert("running".into(), JsonValue::from(running));
        summary.insert("exited".into(), JsonValue::from(exited));
        summary.insert(
            "shard_count".into(),
            JsonValue::from(u64::from(state.backend.shard_count())),
        );

        let mut obj = JsonObject::new();
        obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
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
    if let AuthIdentity::Tenant(tid) = auth {
        jobs.retain(|j| j.tenant_id == tid);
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
    let items: Vec<JsonValue> = page.items.iter().map(frontend_sandbox_to_json).collect();

    let mut obj = JsonObject::new();
    obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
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

fn frontend_sandbox_to_json(job: &JobSummary) -> JsonValue {
    let mut val = job_summary_to_json(job);
    if let JsonValue::Object(ref mut map) = val {
        map.insert("tenant_id".into(), JsonValue::from(job.tenant_id));
    }
    val
}

fn handle_frontend_get_sandbox(id_str: &str, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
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
    if let AuthIdentity::Tenant(tid) = auth
        && status.create_request.is_none_or(|r| r.tenant_id != tid)
    {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        );
    }

    let view = SandboxView::from_query_status(&status);
    let mut val = view.to_json_value();
    if let JsonValue::Object(ref mut map) = val {
        map.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
        if let Some(cr) = status.create_request {
            map.insert("tenant_id".into(), JsonValue::from(cr.tenant_id));
            map.insert("cpu_millis".into(), JsonValue::from(cr.cpu_millis));
            map.insert("memory_mib".into(), JsonValue::from(cr.memory_mib));
        }
    }
    HttpResponse::json(200, "OK", &val)
}

fn handle_frontend_list_workers(state: &ApiState) -> HttpResponse {
    if let Some(ref membership) = state.membership {
        let workers = match membership.list_membership_workers() {
            Ok(w) => w,
            Err(err) => return membership_unavailable_response(&err, true),
        };
        let mut ready = 0u64;
        let mut draining = 0u64;
        let mut reclaimable = 0u64;
        for w in &workers {
            if w.draining {
                draining += 1;
            } else {
                ready += 1;
            }
            if w.reclaimable {
                reclaimable += 1;
            }
        }
        let mut summary = JsonObject::new();
        summary.insert("total".into(), JsonValue::from(workers.len() as u64));
        summary.insert("ready".into(), JsonValue::from(ready));
        summary.insert("draining".into(), JsonValue::from(draining));
        summary.insert("reclaimable".into(), JsonValue::from(reclaimable));

        let items: Vec<JsonValue> = workers.iter().map(membership_worker_to_json).collect();
        let mut obj = JsonObject::new();
        obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
        obj.insert("workers".into(), JsonValue::Array(items));
        obj.insert("summary".into(), JsonValue::Object(summary));
        return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
    }

    let workers = match state.backend.list_workers() {
        Ok(w) => w,
        Err(err) => return backend_unavailable_response(&err, true),
    };

    let mut ready = 0u64;
    let mut draining = 0u64;
    let mut reclaimable = 0u64;
    for w in &workers {
        if w.draining {
            draining += 1;
        } else {
            ready += 1;
        }
        if w.reclaimable {
            reclaimable += 1;
        }
    }

    let mut summary = JsonObject::new();
    summary.insert("total".into(), JsonValue::from(workers.len() as u64));
    summary.insert("ready".into(), JsonValue::from(ready));
    summary.insert("draining".into(), JsonValue::from(draining));
    summary.insert("reclaimable".into(), JsonValue::from(reclaimable));

    let items: Vec<JsonValue> = workers.iter().map(worker_summary_to_json).collect();
    let mut obj = JsonObject::new();
    obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
    obj.insert("workers".into(), JsonValue::Array(items));
    obj.insert("summary".into(), JsonValue::Object(summary));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_frontend_quotas(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let shard_ids = reconcile_all_shards(state);

    match auth {
        AuthIdentity::Tenant(tid) => {
            let Some(snap) = state.tenants.quota_snapshot(tid, &shard_ids) else {
                return HttpResponse::error(
                    true,
                    404,
                    "Not Found",
                    "not_found",
                    &format!("tenant {tid} not found"),
                );
            };
            let mut obj = JsonObject::new();
            obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
            obj.insert(
                "quotas".into(),
                JsonValue::Array(vec![quota_snapshot_to_json(&snap)]),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => {
            if let Some(raw_tid) = req.query_param("tenant_id") {
                let Ok(tid) = raw_tid.trim().parse::<u64>() else {
                    return HttpResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "invalid tenant_id query parameter",
                    );
                };
                let Some(snap) = state.tenants.quota_snapshot(tid, &shard_ids) else {
                    return HttpResponse::error(
                        true,
                        404,
                        "Not Found",
                        "not_found",
                        &format!("tenant {tid} not found"),
                    );
                };
                let mut obj = JsonObject::new();
                obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
                obj.insert(
                    "quotas".into(),
                    JsonValue::Array(vec![quota_snapshot_to_json(&snap)]),
                );
                return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
            }
            let tenants = state.tenants.list_tenants();
            let mut items = Vec::with_capacity(tenants.len());
            for t in tenants {
                if let Some(snap) = state.tenants.quota_snapshot(t.tenant_id, &shard_ids) {
                    items.push(quota_snapshot_to_json(&snap));
                }
            }
            let mut obj = JsonObject::new();
            obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
            obj.insert("quotas".into(), JsonValue::Array(items));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
    }
}

// ============================================================================
// 2. Tenancy Admin & Inspection (`/v1/tenants*`)
// ============================================================================

pub(crate) fn dispatch_tenants(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    if req.path == "/v1/tenants" {
        return match req.method.as_str() {
            "POST" => handle_create_tenant(req, auth, state),
            "GET" | "HEAD" => {
                if let Err(resp) = require_authenticated(auth, true) {
                    return resp;
                }
                handle_list_tenants(auth, state)
            }
            _ => HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST",
            ),
        };
    }

    let Some(rest) = req.path.strip_prefix("/v1/tenants/") else {
        return HttpResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route");
    };
    if rest.is_empty() {
        return HttpResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route");
    }

    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if let Some((id_str, action)) = rest.split_once('/') {
        let tenant_id = match parse_tenant_id(id_str) {
            Ok(id) => id,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_tenant_id", &msg);
            }
        };
        if let AuthIdentity::Tenant(caller_tid) = auth
            && caller_tid != tenant_id
        {
            return HttpResponse::error(
                true,
                403,
                "Forbidden",
                "forbidden",
                "cannot access another tenant's resources",
            );
        }
        return match action {
            "keys" => match req.method.as_str() {
                "POST" => {
                    if let Err(resp) = require_admin(
                        auth,
                        true,
                        "only admin can issue or register tenant API keys",
                    ) {
                        return resp;
                    }
                    handle_create_tenant_key(tenant_id, req, state)
                }
                "GET" | "HEAD" => handle_list_tenant_keys(tenant_id, state),
                _ => HttpResponse::error(
                    true,
                    405,
                    "Method Not Allowed",
                    "method_not_allowed",
                    "supported methods: GET, POST",
                ),
            },
            "quotas" => match req.method.as_str() {
                "GET" | "HEAD" => handle_get_tenant_quotas(tenant_id, state),
                _ => HttpResponse::error(
                    true,
                    405,
                    "Method Not Allowed",
                    "method_not_allowed",
                    "use GET",
                ),
            },
            _ => HttpResponse::error(true, 404, "Not Found", "not_found", "unknown tenant route"),
        };
    }

    let tenant_id = match parse_tenant_id(rest) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_tenant_id", &msg);
        }
    };
    if let AuthIdentity::Tenant(caller_tid) = auth
        && caller_tid != tenant_id
    {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "cannot access another tenant's record",
        );
    }

    match req.method.as_str() {
        "GET" | "HEAD" => handle_get_tenant(tenant_id, state),
        _ => HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use GET",
        ),
    }
}

fn handle_create_tenant(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    if let Err(resp) = require_admin(auth, true, "tenant API keys cannot create tenants") {
        return resp;
    }
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };

    let Some(tenant_id) = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64) else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`tenant_id` must be a non-zero unsigned integer",
        );
    };
    let name = get_non_null(&obj, "name")
        .and_then(JsonValue::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("tenant-{tenant_id}"));

    let quota_mode = match get_non_null(&obj, "quota_mode").and_then(JsonValue::as_str) {
        Some(raw) => match TenantQuotaMode::parse(raw) {
            Ok(m) => m,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        },
        None => TenantQuotaMode::HomeShard,
    };
    let enabled = get_non_null(&obj, "enabled")
        .and_then(JsonValue::as_bool)
        .unwrap_or(true);

    let on_demand = match get_non_null(&obj, "on_demand") {
        Some(v) => match parse_tier_quota_json(v, TierQuota::default_on_demand()) {
            Ok(q) => q,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        },
        None => TierQuota::default_on_demand(),
    };
    let spot = match get_non_null(&obj, "spot") {
        Some(v) => match parse_tier_quota_json(v, TierQuota::default_spot()) {
            Ok(q) => q,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        },
        None => TierQuota::default_spot(),
    };
    let batch = match get_non_null(&obj, "batch") {
        Some(v) => match parse_tier_quota_json(v, TierQuota::default_batch()) {
            Ok(q) => q,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        },
        None => TierQuota::default_batch(),
    };
    let global_rate_limit = match get_non_null(&obj, "global_rate_limit") {
        Some(v) => match v.as_object() {
            Some(gobj) => {
                let rate = get_non_null(gobj, "rate_per_sec")
                    .and_then(|x| parse_json_u32(x, "rate_per_sec").ok());
                let Some(rate) = rate else {
                    return HttpResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "`global_rate_limit.rate_per_sec` must be a u32",
                    );
                };
                let burst = get_non_null(gobj, "burst")
                    .and_then(|x| parse_json_u32(x, "burst").ok())
                    .unwrap_or(rate);
                Some((rate, burst))
            }
            None => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`global_rate_limit` must be a JSON object",
                );
            }
        },
        None => None,
    };

    // Validate optional initial `api_key` BEFORE creating the tenant so an invalid key
    // format never leaves behind a half-created tenant (Minor 4).
    let validated_initial_key = match get_non_null(&obj, "api_key") {
        Some(v) => {
            let Some(raw) = v.as_str() else {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`api_key` must be a string",
                );
            };
            match TenantRegistry::validate_api_key_format(raw) {
                Ok(valid) => Some(valid),
                Err(err) => return map_tenancy_error(&err),
            }
        }
        None => None,
    };

    let record = TenantRecord {
        tenant_id,
        name,
        quota_mode,
        enabled,
        on_demand,
        spot,
        batch,
        global_rate_limit,
        created_at_unix_ms: now_unix_ms(),
    };
    let created = match state.tenants.create_tenant(record) {
        Ok(r) => r,
        Err(err) => return map_tenancy_error(&err),
    };

    let mut out = tenant_record_to_json_obj(&created);
    if let Some(raw_key) = validated_initial_key {
        match state
            .tenants
            .register_api_key(tenant_id, "initial", raw_key)
        {
            Ok(issued) => {
                out.insert("key_id".into(), JsonValue::from(issued.metadata.key_id));
                out.insert("api_key".into(), JsonValue::from(issued.plaintext_key));
            }
            Err(err) => return map_tenancy_error(&err),
        }
    } else if get_non_null(&obj, "issue_key").and_then(JsonValue::as_bool) == Some(true) {
        match state.tenants.issue_api_key(tenant_id, "initial") {
            Ok(issued) => {
                out.insert("key_id".into(), JsonValue::from(issued.metadata.key_id));
                out.insert("api_key".into(), JsonValue::from(issued.plaintext_key));
            }
            Err(err) => return map_tenancy_error(&err),
        }
    }

    HttpResponse::json(201, "Created", &JsonValue::Object(out))
}

fn handle_list_tenants(auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let tenants = match auth {
        AuthIdentity::Tenant(tid) => state.tenants.get_tenant(tid).into_iter().collect(),
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => state.tenants.list_tenants(),
    };
    let items: Vec<JsonValue> = tenants
        .iter()
        .map(|t| JsonValue::Object(tenant_record_to_json_obj(t)))
        .collect();
    let mut obj = JsonObject::new();
    obj.insert("tenants".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_get_tenant(tenant_id: TenantId, state: &ApiState) -> HttpResponse {
    let Some(tenant) = state.tenants.get_tenant(tenant_id) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("tenant {tenant_id} not found"),
        );
    };
    let keys = state.tenants.list_api_keys(tenant_id).unwrap_or_default();
    let mut obj = tenant_record_to_json_obj(&tenant);
    obj.insert(
        "keys".into(),
        JsonValue::Array(keys.iter().map(api_key_metadata_to_json).collect()),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_create_tenant_key(
    tenant_id: TenantId,
    req: &HttpRequest,
    state: &ApiState,
) -> HttpResponse {
    let body_obj = if req.body.iter().all(u8::is_ascii_whitespace) {
        JsonObject::new()
    } else {
        match parse_json_body_object(req) {
            Ok(o) => o,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        }
    };

    let label = get_non_null(&body_obj, "label")
        .and_then(JsonValue::as_str)
        .unwrap_or("default")
        .to_owned();

    let issued = match get_non_null(&body_obj, "key")
        .or_else(|| get_non_null(&body_obj, "api_key"))
        .and_then(JsonValue::as_str)
    {
        Some(custom) => state.tenants.register_api_key(tenant_id, label, custom),
        None => state.tenants.issue_api_key(tenant_id, label),
    };

    match issued {
        Ok(k) => {
            let mut obj = JsonObject::new();
            obj.insert("key_id".into(), JsonValue::from(k.metadata.key_id));
            obj.insert("tenant_id".into(), JsonValue::from(k.metadata.tenant_id));
            obj.insert("label".into(), JsonValue::from(k.metadata.label));
            obj.insert("api_key".into(), JsonValue::from(k.plaintext_key));
            obj.insert(
                "created_at_unix_ms".into(),
                JsonValue::from(k.metadata.created_at_unix_ms),
            );
            HttpResponse::json(201, "Created", &JsonValue::Object(obj))
        }
        Err(err) => map_tenancy_error(&err),
    }
}

fn handle_list_tenant_keys(tenant_id: TenantId, state: &ApiState) -> HttpResponse {
    match state.tenants.list_api_keys(tenant_id) {
        Ok(keys) => {
            let mut obj = JsonObject::new();
            obj.insert("tenant_id".into(), JsonValue::from(tenant_id));
            obj.insert(
                "keys".into(),
                JsonValue::Array(keys.iter().map(api_key_metadata_to_json).collect()),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        Err(err) => map_tenancy_error(&err),
    }
}

fn handle_get_tenant_quotas(tenant_id: TenantId, state: &ApiState) -> HttpResponse {
    let shard_ids = reconcile_all_shards(state);
    let Some(snap) = state.tenants.quota_snapshot(tenant_id, &shard_ids) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("tenant {tenant_id} not found"),
        );
    };
    HttpResponse::json(200, "OK", &quota_snapshot_to_json(&snap))
}

fn reconcile_all_shards(state: &ApiState) -> Vec<u16> {
    let shard_ids = state.backend.shard_ids();
    let now_ms = now_unix_ms();
    for &sid in &shard_ids {
        // Capture commit_gen BEFORE snapshotting the shard log so concurrent commits
        // occurring after this snapshot are preserved during reconciliation (B8).
        let snapshot_gen = state.tenants.current_commit_gen();
        if let Ok(summaries) = state.backend.list_jobs_for_shard(sid) {
            state
                .tenants
                .reconcile_shard_with_gen(sid, &summaries, snapshot_gen, now_ms, |jid| {
                    state.backend.query_job(jid).ok()
                });
        }
    }
    shard_ids
}

// ============================================================================
// 3. Tenant Alias Directory (`/v1/aliases*`)
// ============================================================================

pub(crate) fn dispatch_aliases(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if req.path == "/v1/aliases" {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET",
            );
        }
        let tenant_id = resolve_caller_tenant_id(auth, req, None);
        let bindings = state.aliases.list_for_tenant(tenant_id);
        let items: Vec<JsonValue> = bindings.iter().map(alias_binding_to_json).collect();
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(tenant_id));
        obj.insert("aliases".into(), JsonValue::Array(items));
        return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
    }

    let Some(alias) = req.path.strip_prefix("/v1/aliases/") else {
        return HttpResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route");
    };
    if alias.is_empty() || alias.contains('/') {
        return HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "unknown alias path",
        );
    }

    match req.method.as_str() {
        "PUT" => handle_put_alias(alias, req, auth, state),
        "GET" | "HEAD" => handle_get_alias(alias, req, auth, state),
        "DELETE" => handle_delete_alias(alias, req, auth, state),
        _ => HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "supported methods: GET, PUT, DELETE",
        ),
    }
}

fn handle_put_alias(
    alias: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let Some(job_id_str) = get_non_null(&obj, "job_id").and_then(JsonValue::as_str) else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`job_id` is required",
        );
    };
    let job_id = match parse_job_id(job_id_str) {
        Ok(id) => id,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &msg),
    };

    let status = match query_network_job(state, job_id) {
        Ok(status) => status,
        Err(resp) => return resp,
    };
    let tenant_id = match job_owner(&status, auth, false) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let body_tid = get_non_null(&obj, "tenant_id");
    if body_tid.is_some_and(|id| id.as_u64() != Some(tenant_id))
        || req
            .query_param("tenant_id")
            .is_some_and(|id| id.trim().parse().ok() != Some(tenant_id))
    {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "cannot bind alias for another tenant",
        );
    }
    let home = match job_home_network(&status) {
        Ok(home) => home,
        Err(resp) => return resp,
    };
    let network_id = get_non_null(&obj, "network_id")
        .and_then(JsonValue::as_u64)
        .unwrap_or(home);
    if matches!(auth, AuthIdentity::Tenant(_)) && network_id != home {
        return network_mismatch();
    }
    match state.aliases.set(tenant_id, network_id, alias, job_id) {
        Ok(binding) => HttpResponse::json(200, "OK", &alias_binding_to_json(&binding)),
        Err(err) => map_directory_error(&err),
    }
}

fn handle_get_alias(
    alias: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = resolve_caller_tenant_id(auth, req, None);
    let Some(binding) = state.aliases.get(tenant_id, alias) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("alias `{alias}` not found"),
        );
    };
    HttpResponse::json(200, "OK", &alias_binding_to_json(&binding))
}

fn handle_delete_alias(
    alias: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = resolve_caller_tenant_id(auth, req, None);
    let Some(removed) = state.aliases.delete(tenant_id, alias) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("alias `{alias}` not found"),
        );
    };
    let mut obj = JsonObject::new();
    obj.insert("deleted".into(), JsonValue::from(true));
    obj.insert("alias".into(), JsonValue::from(removed.alias));
    obj.insert("tenant_id".into(), JsonValue::from(removed.tenant_id));
    obj.insert("job_id".into(), JsonValue::from(removed.job_id.to_string()));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

// ============================================================================
// 4. Shared-Address Ingress Name & Certificate Directory (`/v1/ingress/*`)
// ============================================================================

pub(crate) fn dispatch_scoped_ingress_lookup(
    req: &HttpRequest,
    scope: &RouterTokenScope,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use GET",
        );
    }
    handle_ingress_lookup_inner(req, state, Some(scope))
}

pub(crate) fn dispatch_ingress(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if req.path == "/v1/ingress/lookup" {
        if let Err(resp) = require_admin(auth, true, "only admin/edge can query ingress lookup") {
            return resp;
        }
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET",
            );
        }
        return handle_ingress_lookup(req, state);
    }

    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if req.path == "/v1/ingress/routes" {
        return match req.method.as_str() {
            "POST" | "PUT" => handle_ingress_upsert_route(req, auth, state),
            "DELETE" => handle_ingress_delete_route(req, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: POST, PUT, DELETE",
            ),
        };
    }

    if req.path == "/v1/ingress/domains" {
        return match req.method.as_str() {
            "POST" => handle_ingress_register_domain(req, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            ),
        };
    }

    if let Some(rest) = req.path.strip_prefix("/v1/ingress/domains/") {
        if let Some((host, action)) = rest.split_once('/') {
            if action.contains('/') {
                return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
            }
            return match action {
                "verify" => {
                    if req.method != "POST" {
                        return HttpResponse::error(
                            true,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    handle_ingress_verify_domain(host, req, auth, state)
                }
                "revoke" => {
                    if req.method != "POST" {
                        return HttpResponse::error(
                            true,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    handle_ingress_revoke_domain(host, auth, state)
                }
                _ => HttpResponse::error(true, 404, "Not Found", "not_found", "unknown action"),
            };
        }
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET",
            );
        }
        return handle_ingress_get_domain(rest, auth, state);
    }

    if let Some(rest) = req.path.strip_prefix("/v1/ingress/acme/")
        && let Some((host, token)) = rest.split_once('/')
        && !token.is_empty()
        && !token.contains('/')
    {
        return match req.method.as_str() {
            "PUT" => handle_ingress_set_acme(host, token, req, auth, state),
            "GET" | "HEAD" => {
                if let Err(resp) = require_admin(
                    auth,
                    true,
                    "only admin/edge can query ACME HTTP-01 challenges",
                ) {
                    return resp;
                }
                handle_ingress_lookup_acme(host, token, state)
            }
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, PUT",
            ),
        };
    }

    if req.path == "/v1/ingress/certs" {
        return match req.method.as_str() {
            "POST" | "PUT" => handle_ingress_store_cert(req, auth, state),
            "GET" | "HEAD" => {
                let tid = resolve_caller_tenant_id(auth, req, None);
                let items: Vec<JsonValue> = state
                    .certs
                    .list_metadata_for_tenant(tid)
                    .iter()
                    .map(cert_metadata_to_json)
                    .collect();
                let mut obj = JsonObject::new();
                obj.insert("tenant_id".into(), JsonValue::from(tid));
                obj.insert("certificates".into(), JsonValue::Array(items));
                HttpResponse::json(200, "OK", &JsonValue::Object(obj))
            }
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST, PUT",
            ),
        };
    }

    if let Some(cert_id_str) = req.path.strip_prefix("/v1/ingress/certs/") {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET",
            );
        }
        let Ok(cert_id) = cert_id_str.trim().parse::<u64>() else {
            return HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                "cert_id must be a u64",
            );
        };
        let tid = resolve_caller_tenant_id(auth, req, None);
        let Some(meta) = state.certs.get_metadata(tid, cert_id) else {
            return HttpResponse::error(
                true,
                404,
                "Not Found",
                "not_found",
                "certificate not found",
            );
        };
        return HttpResponse::json(200, "OK", &cert_metadata_to_json(&meta));
    }

    HttpResponse::error(true, 404, "Not Found", "not_found", "unknown ingress route")
}

fn handle_ingress_register_domain(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let Some(host) = get_non_null(&obj, "hostname")
        .or_else(|| get_non_null(&obj, "host"))
        .and_then(JsonValue::as_str)
    else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`hostname` is required",
        );
    };
    let body_tid = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64);
    if let (AuthIdentity::Tenant(auth_tid), Some(req_tid)) = (auth, body_tid)
        && req_tid != auth_tid
    {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "cannot register custom domain for another tenant",
        );
    }
    let tenant_id = resolve_caller_tenant_id(auth, req, body_tid);

    match state.ingress.register_custom_domain(tenant_id, host) {
        Ok(rec) => HttpResponse::json(201, "Created", &custom_domain_to_json(&rec)),
        Err(err) => map_directory_error(&err),
    }
}

fn handle_ingress_get_domain(host: &str, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let Some(rec) = state.ingress.get_custom_domain(host) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("domain `{host}` not found"),
        );
    };
    if let AuthIdentity::Tenant(tid) = auth
        && rec.tenant_id != tid
    {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("domain `{host}` not found"),
        );
    }
    HttpResponse::json(200, "OK", &custom_domain_to_json(&rec))
}

fn handle_ingress_verify_domain(
    host: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    // B7: Custom domain ownership verification attests out-of-band DNS TXT proof and
    // MUST require Admin privileges so tenants cannot self-verify arbitrary domains.
    if let Err(resp) = require_admin(
        auth,
        true,
        "custom domain verification requires admin DNS TXT attestation",
    ) {
        return resp;
    }
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let Some(txt_token) = get_non_null(&obj, "txt_token").and_then(JsonValue::as_str) else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`txt_token` is required",
        );
    };
    let is_admin = is_admin_identity(auth);
    let tenant_id = resolve_caller_tenant_id(auth, req, None);
    match state
        .ingress
        .verify_custom_domain(tenant_id, is_admin, host, txt_token)
    {
        Ok(rec) => HttpResponse::json(200, "OK", &custom_domain_to_json(&rec)),
        Err(err) => map_directory_error(&err),
    }
}

fn handle_ingress_revoke_domain(host: &str, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let is_admin = is_admin_identity(auth);
    let tenant_id = match auth {
        AuthIdentity::Tenant(tid) => tid,
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => DEFAULT_TENANT_ID,
    };
    match state
        .ingress
        .revoke_custom_domain(tenant_id, is_admin, host)
    {
        Ok(rec) => HttpResponse::json(200, "OK", &custom_domain_to_json(&rec)),
        Err(err) => map_directory_error(&err),
    }
}

fn handle_ingress_set_acme(
    host: &str,
    token: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let Some(key_auth) = get_non_null(&obj, "key_authorization").and_then(JsonValue::as_str) else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`key_authorization` is required",
        );
    };
    let is_admin = is_admin_identity(auth);
    let tenant_id = resolve_caller_tenant_id(auth, req, None);
    match state
        .ingress
        .set_acme_http01(tenant_id, is_admin, host, token, key_auth)
    {
        Ok(ch) => {
            let mut out = JsonObject::new();
            out.insert("hostname".into(), JsonValue::from(ch.hostname));
            out.insert("token".into(), JsonValue::from(ch.token));
            out.insert(
                "key_authorization".into(),
                JsonValue::from(ch.key_authorization),
            );
            out.insert("directory_version".into(), JsonValue::from(ch.version));
            HttpResponse::json(200, "OK", &JsonValue::Object(out))
        }
        Err(err) => map_directory_error(&err),
    }
}

fn handle_ingress_lookup_acme(host: &str, token: &str, state: &ApiState) -> HttpResponse {
    let dir_ver = state.ingress.directory_version();
    let dir_epoch = state.ingress.directory_epoch_hex();
    let Some(ch) = state.ingress.lookup_acme_http01(host, token) else {
        let mut obj = JsonObject::new();
        obj.insert("error".into(), JsonValue::from("not_found"));
        obj.insert(
            "message".into(),
            JsonValue::from("ACME HTTP-01 challenge not found or domain revoked"),
        );
        obj.insert("directory_version".into(), JsonValue::from(dir_ver));
        obj.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
        return HttpResponse::json(404, "Not Found", &JsonValue::Object(obj));
    };
    let mut obj = JsonObject::new();
    obj.insert("hostname".into(), JsonValue::from(ch.hostname));
    obj.insert("token".into(), JsonValue::from(ch.token));
    obj.insert(
        "key_authorization".into(),
        JsonValue::from(ch.key_authorization),
    );
    obj.insert("directory_version".into(), JsonValue::from(dir_ver));
    obj.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

/// Bounded compare-and-set retries when a tenant's replica-pool patch loses a race to a
/// concurrent update of the same service between B3 validation and the directory write lock.
const MAX_INGRESS_POOL_CAS_RETRIES: usize = 8;

#[cfg(test)]
type BeforePatchUpsertHook = Box<dyn FnMut(usize)>;

#[cfg(test)]
thread_local! {
    static BEFORE_PATCH_UPSERT_HOOK: std::cell::RefCell<Option<BeforePatchUpsertHook>> =
        std::cell::RefCell::new(None);
}

fn handle_ingress_upsert_route(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let Some(host) = get_non_null(&obj, "hostname")
        .or_else(|| get_non_null(&obj, "host"))
        .and_then(JsonValue::as_str)
    else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`hostname` is required",
        );
    };

    let body_tid = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64);
    if let (AuthIdentity::Tenant(auth_tid), Some(req_tid)) = (auth, body_tid)
        && req_tid != auth_tid
    {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "cannot register ingress route for another tenant",
        );
    }
    let tenant_id = resolve_caller_tenant_id(auth, req, body_tid);
    let is_admin = is_admin_identity(auth);

    let exposure_mode = match get_non_null(&obj, "exposure_mode").and_then(JsonValue::as_str) {
        Some(raw) => match ExposureMode::parse(raw) {
            Ok(m) => m,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        },
        None => ExposureMode::SharedProxy,
    };
    let cert_id = get_non_null(&obj, "cert_id").and_then(JsonValue::as_u64);
    let parsed_target = match parse_ingress_target_json(&obj, tenant_id) {
        Ok(t) => t,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };

    match parsed_target {
        ParsedIngressTarget::SingleJob {
            job_id,
            network_id,
            port,
            tls_mode,
            auth_mode,
        } => {
            let network_id = match resolve_ingress_network(state, auth, job_id, network_id) {
                Ok(id) => id,
                Err(resp) => return resp,
            };
            let target = IngressTarget::SingleJob {
                job_id,
                network_id,
                port,
                tls_mode,
                auth_mode,
            };
            match state.ingress.upsert_route_replacing(
                tenant_id,
                is_admin,
                host,
                exposure_mode,
                target,
                cert_id,
            ) {
                Ok((rec, replaced)) => {
                    if let Some(old) = replaced {
                        drop_tokens_if_service_gone(state, &old);
                    }
                    HttpResponse::json(201, "Created", &ingress_route_to_json(&rec))
                }
                Err(err) => map_directory_error(&err),
            }
        }
        ParsedIngressTarget::ReplicaPool(patch) => {
            if let AuthIdentity::Tenant(auth_tid) = auth {
                if patch.tenant_id != auth_tid {
                    return HttpResponse::error(
                        true,
                        403,
                        "Forbidden",
                        "forbidden",
                        "replica_pool target tenant_id does not match authenticated tenant",
                    );
                }
                if patch
                    .replicas
                    .iter()
                    .flatten()
                    .any(|rep| matches!(rep.address, ReplicaAddress::Endpoint(_)))
                {
                    return HttpResponse::error(
                        true,
                        403,
                        "Forbidden",
                        "forbidden",
                        "tenants may not specify replica `endpoint`; use `port` instead",
                    );
                }
                let redact_job_id = patch.replicas.is_none();
                for attempt in 0..=MAX_INGRESS_POOL_CAS_RETRIES {
                    // B3: Unconditionally resolve and validate the full effective pool state
                    // (both supplied and inherited fields), then commit guarded by the observed
                    // pool version token so nothing can slip between check and write.
                    let (existing, pool_version) =
                        state.ingress.service_pool(auth_tid, &patch.service_id);
                    let IngressTarget::ReplicaPool {
                        network_id: resolved_net,
                        replicas: resolved_reps,
                        ..
                    } = patch.clone().resolve(existing.as_ref())
                    else {
                        unreachable!()
                    };
                    if resolved_net != auth_tid {
                        return HttpResponse::error(
                            true,
                            403,
                            "Forbidden",
                            "forbidden",
                            "network_id does not match tenant's owned network",
                        );
                    }
                    if resolved_reps
                        .iter()
                        .any(|rep| matches!(rep.address, ReplicaAddress::Endpoint(_)))
                    {
                        return HttpResponse::error(
                            true,
                            403,
                            "Forbidden",
                            "forbidden",
                            "replica pool contains an admin-managed `endpoint`; tenants must specify `port` replicas",
                        );
                    }
                    for rep in &resolved_reps {
                        let checked = query_network_job(state, rep.job_id).and_then(|status| {
                            job_owner(&status, auth, redact_job_id)?;
                            job_home_network(&status)
                        });
                        if let Err(resp) = checked {
                            return resp;
                        }
                    }

                    #[cfg(test)]
                    BEFORE_PATCH_UPSERT_HOOK.with(|slot| {
                        if let Some(hook) = slot.borrow_mut().as_mut() {
                            hook(attempt);
                        }
                    });

                    match state.ingress.upsert_route_patch_replacing(
                        tenant_id,
                        is_admin,
                        host,
                        exposure_mode,
                        patch.clone(),
                        cert_id,
                        Some(pool_version),
                    ) {
                        Ok(PatchUpsertOutcome::Committed(rec, replaced)) => {
                            if let Some(old) = replaced {
                                drop_tokens_if_service_gone(state, &old);
                            }
                            return HttpResponse::json(
                                201,
                                "Created",
                                &ingress_route_to_json(&rec),
                            );
                        }
                        Ok(PatchUpsertOutcome::StalePoolVersion) => {
                            if attempt == MAX_INGRESS_POOL_CAS_RETRIES {
                                return HttpResponse::error(
                                    true,
                                    503,
                                    "Service Unavailable",
                                    "ingress_pool_conflict",
                                    "service pool changed concurrently; retry request",
                                )
                                .with_header("Retry-After", "1");
                            }
                            continue;
                        }
                        Err(err) => return map_directory_error(&err),
                    }
                }
                unreachable!()
            } else {
                for rep in patch.replicas.iter().flatten() {
                    if let Err(resp) =
                        query_network_job(state, rep.job_id).and_then(|s| refuse_vivid(&s))
                    {
                        return resp;
                    }
                }
                match state.ingress.upsert_route_patch_replacing(
                    tenant_id,
                    is_admin,
                    host,
                    exposure_mode,
                    patch,
                    cert_id,
                    None,
                ) {
                    Ok(PatchUpsertOutcome::Committed(rec, replaced)) => {
                        if let Some(old) = replaced {
                            drop_tokens_if_service_gone(state, &old);
                        }
                        HttpResponse::json(201, "Created", &ingress_route_to_json(&rec))
                    }
                    Ok(PatchUpsertOutcome::StalePoolVersion) => unreachable!(),
                    Err(err) => map_directory_error(&err),
                }
            }
        }
    }
}

/// Service-scoped tokens die with the service: once no route names it, by delete or retarget.
fn drop_tokens_if_service_gone(state: &ApiState, old: &IngressRouteRecord) {
    if let IngressTarget::ReplicaPool { service_id, .. } = &old.target
        && state
            .ingress
            .service_auth(service_id)
            .is_none_or(|(owner, _, _)| owner != old.tenant_id)
    {
        state
            .service_tokens
            .revoke_service(old.tenant_id, service_id);
        state
            .router_tokens
            .revoke_all_for_service(old.tenant_id, service_id);
    }
}

fn query_network_job(state: &ApiState, job_id: JobId) -> Result<JobQueryStatus, HttpResponse> {
    state
        .backend
        .query_job(job_id)
        .map_err(|err| backend_unavailable_response(&err, true))
}

fn job_owner(
    status: &JobQueryStatus,
    auth: AuthIdentity,
    redact_job_id: bool,
) -> Result<TenantId, HttpResponse> {
    if status.found
        && let Some(req) = status.create_request
        && !matches!(auth, AuthIdentity::Tenant(tid) if req.tenant_id != tid)
    {
        return Ok(req.tenant_id);
    }
    let message = if redact_job_id {
        "sandbox in inherited `replicas` not found".to_owned()
    } else {
        format!("sandbox {} not found", status.job_id)
    };
    Err(HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        &message,
    ))
}

/// Called once the caller is known to own the job, so the answer tells nobody else its runtime.
fn refuse_vivid(status: &JobQueryStatus) -> Result<(), HttpResponse> {
    if status
        .create_request
        .is_some_and(|r| r.runtime == JobRuntime::Vivid)
    {
        return Err(HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            VIVID_NO_PORTS,
        ));
    }
    Ok(())
}

fn job_home_network(status: &JobQueryStatus) -> Result<u64, HttpResponse> {
    refuse_vivid(status)?;
    let home = private_network_id(status.job_id).map_err(|err| map_directory_error(&err))?;
    if status.placement.is_some_and(|p| p.network_id != home) {
        return Err(HttpResponse::error(
            true,
            409,
            "Conflict",
            "incompatible_placement",
            "This placement predates private home networks. Please recreate the job.",
        ));
    }
    Ok(home)
}

fn network_mismatch() -> HttpResponse {
    HttpResponse::error(
        true,
        403,
        "Forbidden",
        "forbidden",
        "network_id does not match tenant's owned sandbox network",
    )
}

fn resolve_ingress_network(
    state: &ApiState,
    auth: AuthIdentity,
    job_id: JobId,
    network_id: Option<u64>,
) -> Result<u64, HttpResponse> {
    let status = query_network_job(state, job_id)?;
    if matches!(auth, AuthIdentity::Tenant(_)) {
        job_owner(&status, auth, false)?;
    } else if let Some(id) = network_id {
        refuse_vivid(&status)?;
        return Ok(id);
    }
    let home = job_home_network(&status)?;
    if network_id.is_some_and(|id| id != home) {
        return Err(network_mismatch());
    }
    Ok(home)
}

fn handle_ingress_delete_route(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let Some(host) = req
        .query_param("host")
        .or_else(|| req.query_param("hostname"))
    else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "missing `host` query parameter",
        );
    };
    let is_admin = is_admin_identity(auth);
    let tenant_id = resolve_caller_tenant_id(auth, req, None);
    match state.ingress.delete_route(tenant_id, is_admin, host) {
        Ok(Some(rec)) => {
            drop_tokens_if_service_gone(state, &rec);
            let mut obj = JsonObject::new();
            obj.insert("deleted".into(), JsonValue::from(true));
            obj.insert("hostname".into(), JsonValue::from(rec.hostname));
            obj.insert(
                "directory_version".into(),
                JsonValue::from(state.ingress.directory_version()),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        Ok(None) => HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("route for `{host}` not found"),
        ),
        Err(err) => map_directory_error(&err),
    }
}

fn handle_ingress_lookup(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    handle_ingress_lookup_inner(req, state, None)
}

fn handle_ingress_lookup_inner(
    req: &HttpRequest,
    state: &ApiState,
    scope: Option<&RouterTokenScope>,
) -> HttpResponse {
    let Some(host) = req
        .query_param("host")
        .or_else(|| req.query_param("hostname"))
    else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "missing `host` query parameter",
        );
    };

    let dir_epoch = state.ingress.directory_epoch_hex();
    match state.ingress.lookup(host) {
        IngressLookupOutcome::Resolved(mut rec) => {
            if let Some(scope) = scope
                && !scope.allows_lookup(&rec)
            {
                return router_scope_forbidden(Some((rec.directory_version, &dir_epoch)));
            }
            if rec.domain_kind == DomainKind::PlatformWildcard
                && rec.cert_tenant_id == PLATFORM_WILDCARD_TENANT_ID
                && state.ingress.explicit_wildcard_cert_id().is_none()
                && let Some(active_cid) = state
                    .certs
                    .active_wildcard_cert_id(&state.ingress.apps_domain())
            {
                rec.cert_id = active_cid;
            }
            HttpResponse::json(200, "OK", &ingress_lookup_to_json(&rec, &dir_epoch))
        }
        IngressLookupOutcome::InvalidHostname { directory_version } => {
            let mut obj = JsonObject::new();
            obj.insert("error".into(), JsonValue::from("invalid_hostname"));
            obj.insert("routable".into(), JsonValue::from(false));
            obj.insert(
                "directory_version".into(),
                JsonValue::from(directory_version),
            );
            obj.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
            HttpResponse::json(400, "Bad Request", &JsonValue::Object(obj))
        }
        IngressLookupOutcome::ReservedDomain {
            hostname,
            directory_version,
        } => {
            if scope.is_some() {
                return router_scope_forbidden(Some((directory_version, &dir_epoch)));
            }
            let mut obj = JsonObject::new();
            obj.insert("error".into(), JsonValue::from("reserved_domain"));
            obj.insert("hostname".into(), JsonValue::from(hostname));
            obj.insert("routable".into(), JsonValue::from(false));
            obj.insert(
                "directory_version".into(),
                JsonValue::from(directory_version),
            );
            obj.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
            HttpResponse::json(403, "Forbidden", &JsonValue::Object(obj))
        }
        IngressLookupOutcome::BlockedUnverified {
            hostname,
            directory_version,
            reason,
        } => {
            if scope.is_some() {
                return router_scope_forbidden(Some((directory_version, &dir_epoch)));
            }
            let mut obj = JsonObject::new();
            obj.insert("error".into(), JsonValue::from("domain_not_verified"));
            obj.insert("reason".into(), JsonValue::from(reason));
            obj.insert("hostname".into(), JsonValue::from(hostname));
            obj.insert("routable".into(), JsonValue::from(false));
            obj.insert(
                "directory_version".into(),
                JsonValue::from(directory_version),
            );
            obj.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
            HttpResponse::json(403, "Forbidden", &JsonValue::Object(obj))
        }
        IngressLookupOutcome::BlockedRevoked {
            hostname,
            directory_version,
        } => {
            if scope.is_some() {
                return router_scope_forbidden(Some((directory_version, &dir_epoch)));
            }
            let mut obj = JsonObject::new();
            obj.insert("error".into(), JsonValue::from("domain_revoked"));
            obj.insert("hostname".into(), JsonValue::from(hostname));
            obj.insert("routable".into(), JsonValue::from(false));
            obj.insert(
                "directory_version".into(),
                JsonValue::from(directory_version),
            );
            obj.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
            HttpResponse::json(403, "Forbidden", &JsonValue::Object(obj))
        }
        IngressLookupOutcome::NotFound {
            hostname,
            directory_version,
        } => {
            if scope.is_some() {
                return router_scope_forbidden(Some((directory_version, &dir_epoch)));
            }
            let mut obj = JsonObject::new();
            obj.insert("error".into(), JsonValue::from("not_found"));
            obj.insert("hostname".into(), JsonValue::from(hostname));
            obj.insert("routable".into(), JsonValue::from(false));
            obj.insert(
                "directory_version".into(),
                JsonValue::from(directory_version),
            );
            obj.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
            HttpResponse::json(404, "Not Found", &JsonValue::Object(obj))
        }
    }
}

fn handle_ingress_store_cert(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let Some(cert_id) = get_non_null(&obj, "cert_id").and_then(JsonValue::as_u64) else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`cert_id` must be a non-zero u64",
        );
    };
    let Some(cert_chain_pem) = get_non_null(&obj, "cert_chain_pem")
        .and_then(JsonValue::as_str)
        .map(ToOwned::to_owned)
    else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`cert_chain_pem` is required",
        );
    };
    let Some(private_key_str) = get_non_null(&obj, "private_key").and_then(JsonValue::as_str)
    else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`private_key` is required",
        );
    };
    let expires_at = get_non_null(&obj, "expires_at_unix_ms").and_then(JsonValue::as_u64);
    let is_wildcard = get_non_null(&obj, "is_wildcard")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let hostname = get_non_null(&obj, "hostname").and_then(JsonValue::as_str);

    if is_wildcard {
        if let Err(resp) = require_admin(
            auth,
            true,
            "only admin can configure platform wildcard certificates",
        ) {
            return resp;
        }
        let apps_domain = state.ingress.apps_domain();
        return match state.certs.store_wildcard_certificate(
            cert_id,
            &apps_domain,
            cert_chain_pem,
            PrivateKeyBytes::new(private_key_str.as_bytes()),
            expires_at,
        ) {
            Ok(meta) => {
                let _ = state.ingress.set_active_wildcard_cert_id(cert_id);
                HttpResponse::json(201, "Created", &cert_metadata_to_json(&meta))
            }
            Err(err) => map_directory_error(&err),
        };
    }

    let body_tid = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64);
    if let (AuthIdentity::Tenant(auth_tid), Some(req_tid)) = (auth, body_tid)
        && req_tid != auth_tid
    {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "cannot store certificate for another tenant",
        );
    }
    let tenant_id = resolve_caller_tenant_id(auth, req, body_tid);
    let res = if let Some(host) = hostname {
        state.certs.store_verified_custom_cert(
            &state.ingress,
            tenant_id,
            cert_id,
            host,
            cert_chain_pem,
            PrivateKeyBytes::new(private_key_str.as_bytes()),
            expires_at,
        )
    } else {
        state.certs.store_certificate(
            tenant_id,
            cert_id,
            None,
            false,
            cert_chain_pem,
            PrivateKeyBytes::new(private_key_str.as_bytes()),
            expires_at,
        )
    };

    match res {
        Ok(meta) => HttpResponse::json(201, "Created", &cert_metadata_to_json(&meta)),
        Err(err) => map_directory_error(&err),
    }
}

// ============================================================================
// Parsing & JSON Serialization Helpers
// ============================================================================

/// Strictly true ONLY for an authenticated `Admin` principal — NEVER for `Unauthenticated` (B2).
fn is_admin_identity(auth: AuthIdentity) -> bool {
    matches!(auth, AuthIdentity::Admin)
}

pub(crate) fn require_admin(
    auth: AuthIdentity,
    wants_json: bool,
    tenant_msg: &str,
) -> Result<(), HttpResponse> {
    match auth {
        AuthIdentity::Admin => Ok(()),
        AuthIdentity::Unauthenticated => Err(HttpResponse::error(
            wants_json,
            401,
            "Unauthorized",
            "unauthorized",
            "admin Authorization: Bearer <key> required",
        )
        .with_header("WWW-Authenticate", "Bearer")),
        AuthIdentity::Tenant(_) => Err(HttpResponse::error(
            wants_json,
            403,
            "Forbidden",
            "forbidden",
            tenant_msg,
        )),
    }
}

pub(crate) fn require_authenticated(
    auth: AuthIdentity,
    wants_json: bool,
) -> Result<(), HttpResponse> {
    match auth {
        AuthIdentity::Admin | AuthIdentity::Tenant(_) => Ok(()),
        AuthIdentity::Unauthenticated => Err(HttpResponse::error(
            wants_json,
            401,
            "Unauthorized",
            "unauthorized",
            "missing or invalid Authorization: Bearer <key>",
        )
        .with_header("WWW-Authenticate", "Bearer")),
    }
}

fn resolve_caller_tenant_id(
    auth: AuthIdentity,
    req: &HttpRequest,
    body_tenant_id: Option<TenantId>,
) -> TenantId {
    match auth {
        AuthIdentity::Tenant(tid) => tid,
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => body_tenant_id
            .or_else(|| {
                req.query_param("tenant_id")
                    .and_then(|s| s.trim().parse::<u64>().ok())
            })
            .unwrap_or(DEFAULT_TENANT_ID),
    }
}

fn parse_tenant_id(raw: &str) -> Result<TenantId, String> {
    let tid = raw
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("invalid tenant_id `{raw}`"))?;
    if tid == 0 {
        return Err("tenant_id must be non-zero".to_owned());
    }
    Ok(tid)
}

pub(crate) fn parse_json_body_object(req: &HttpRequest) -> Result<JsonObject, String> {
    let body_str = std::str::from_utf8(&req.body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();
    if body_str.is_empty() {
        return Err("request body must be a JSON object".to_owned());
    }
    let val = parse_json(body_str).map_err(|e| format!("invalid JSON: {e}"))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| "request body must be a JSON object".to_owned())
}

fn parse_tier_quota_json(val: &JsonValue, defaults: TierQuota) -> Result<TierQuota, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "tier quota must be a JSON object".to_owned())?;
    let max_concurrent_jobs = match get_non_null(obj, "max_concurrent_jobs") {
        Some(v) => parse_json_u32(v, "max_concurrent_jobs")?,
        None => defaults.max_concurrent_jobs,
    };
    let max_create_rate_per_sec = match get_non_null(obj, "max_create_rate_per_sec") {
        Some(v) => parse_json_u32(v, "max_create_rate_per_sec")?,
        None => defaults.max_create_rate_per_sec,
    };
    let burst_override = match get_non_null(obj, "burst") {
        Some(v) => Some(parse_json_u32(v, "burst")?),
        None => defaults.burst_override,
    };
    let max_memory_mib = match get_non_null(obj, "max_memory_mib") {
        Some(v) => v
            .as_u64()
            .ok_or_else(|| "`max_memory_mib` must be a u64".to_owned())?,
        None => defaults.max_memory_mib,
    };
    Ok(TierQuota {
        max_concurrent_jobs,
        max_create_rate_per_sec,
        burst_override,
        max_memory_mib,
    })
}

enum ParsedIngressTarget {
    SingleJob {
        job_id: JobId,
        network_id: Option<u64>,
        port: u16,
        tls_mode: IngressTlsMode,
        auth_mode: ServiceAuthMode,
    },
    ReplicaPool(ReplicaPoolPatch),
}

fn parse_ingress_target_json(
    root: &JsonObject,
    tenant_id: TenantId,
) -> Result<ParsedIngressTarget, String> {
    let target_obj = match get_non_null(root, "target") {
        Some(v) => v
            .as_object()
            .ok_or_else(|| "`target` must be a JSON object".to_owned())?,
        None => root,
    };

    let kind = get_non_null(target_obj, "kind")
        .and_then(JsonValue::as_str)
        .unwrap_or("single_job")
        .trim()
        .to_ascii_lowercase();
    let auth_mode = match get_non_null(target_obj, "auth_mode") {
        Some(v) => Some(ServiceAuthMode::parse(
            v.as_str().ok_or("`auth_mode` must be a string")?,
        )?),
        None => None,
    };

    match kind.as_str() {
        "single_job" | "single-job" => {
            let job_id_str = get_non_null(target_obj, "job_id")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "`target.job_id` is required for single_job target".to_owned())?;
            let job_id = parse_job_id(job_id_str)?;
            let network_id = get_non_null(target_obj, "network_id").and_then(JsonValue::as_u64);
            let port_u64 = get_non_null(target_obj, "port")
                .and_then(JsonValue::as_u64)
                .unwrap_or(8080);
            let port = u16::try_from(port_u64).map_err(|_| "`port` must fit in u16".to_owned())?;
            let tls_mode = match get_non_null(target_obj, "tls_mode").and_then(JsonValue::as_str) {
                Some(s) => IngressTlsMode::parse(s)?,
                None => IngressTlsMode::Terminate,
            };
            Ok(ParsedIngressTarget::SingleJob {
                job_id,
                network_id,
                port,
                tls_mode,
                auth_mode: auth_mode.unwrap_or_default(),
            })
        }
        "replica_pool" | "replica-pool" => {
            let service_id = get_non_null(target_obj, "service_id")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "`target.service_id` is required for replica_pool".to_owned())?
                .trim()
                .to_owned();
            let pool_tid = match get_non_null(target_obj, "tenant_id") {
                Some(v) => v
                    .as_u64()
                    .ok_or_else(|| "`tenant_id` must be an unsigned integer".to_owned())?,
                None => tenant_id,
            };
            let network_id = match get_non_null(target_obj, "network_id") {
                Some(v) => Some(
                    v.as_u64()
                        .ok_or_else(|| "`network_id` must be an unsigned integer".to_owned())?,
                ),
                None => None,
            };
            let balancing_policy = match get_non_null(target_obj, "balancing_policy") {
                Some(v) => Some(parse_balancing_policy(Some(v))?),
                None => None,
            };
            let scale_from_zero = match get_non_null(target_obj, "scale_from_zero") {
                Some(v) => Some(
                    v.as_bool()
                        .ok_or_else(|| "`scale_from_zero` must be a boolean".to_owned())?,
                ),
                None => None,
            };
            let drain_timeout_ms = match get_non_null(target_obj, "drain_timeout_ms") {
                Some(v) => Some(parse_json_u32(v, "drain_timeout_ms")?),
                None => None,
            };
            let hold_timeout_ms = match target_obj.get("hold_timeout_ms") {
                None => None,
                Some(JsonValue::Null) => Some(None),
                Some(v) => {
                    let ms = v.as_u64().ok_or_else(|| {
                        "`hold_timeout_ms` must be a positive unsigned integer".to_owned()
                    })?;
                    if ms == 0 {
                        return Err("`hold_timeout_ms` must be greater than zero".to_owned());
                    }
                    Some(Some(ms))
                }
            };
            let max_held = match target_obj.get("max_held") {
                None => None,
                Some(JsonValue::Null) => Some(None),
                Some(v) => {
                    let n = parse_json_u32(v, "max_held")?;
                    if n == 0 {
                        return Err("`max_held` must be greater than zero".to_owned());
                    }
                    Some(Some(n))
                }
            };
            let replicas = match get_non_null(target_obj, "replicas") {
                None => None,
                Some(arr) => {
                    let items = arr
                        .as_array()
                        .ok_or_else(|| "`replicas` must be a JSON array".to_owned())?;
                    let mut parsed = Vec::with_capacity(items.len());
                    for item in items {
                        let robj = item
                            .as_object()
                            .ok_or_else(|| "replica entry must be a JSON object".to_owned())?;
                        let job_id_str =
                            get_non_null(robj, "job_id")
                                .and_then(JsonValue::as_str)
                                .ok_or_else(|| "replica `job_id` is required".to_owned())?;
                        let job_id = parse_job_id(job_id_str)?;
                        let address =
                            match (get_non_null(robj, "endpoint"), get_non_null(robj, "port")) {
                                (Some(_), Some(_)) => {
                                    return Err(
                                        "replica must specify either `endpoint` or `port`, not both"
                                            .to_owned(),
                                    );
                                }
                                (None, None) => {
                                    return Err("replica must specify either `endpoint` or `port`"
                                        .to_owned());
                                }
                                (Some(v), None) => {
                                    let ep = v.as_str().ok_or_else(|| {
                                        "replica `endpoint` must be a string".to_owned()
                                    })?;
                                    if ep.trim().is_empty() {
                                        return Err(
                                            "replica `endpoint` must not be empty".to_owned()
                                        );
                                    }
                                    ReplicaAddress::Endpoint(ep.to_owned())
                                }
                                (None, Some(v)) => {
                                    let port_u64 = v.as_u64().ok_or_else(|| {
                                        "replica `port` must be an integer in 1..=65535".to_owned()
                                    })?;
                                    if !(1..=65535).contains(&port_u64) {
                                        return Err(
                                            "replica `port` must be in 1..=65535".to_owned()
                                        );
                                    }
                                    ReplicaAddress::Port(port_u64 as u16)
                                }
                            };
                        let state =
                            match get_non_null(robj, "state") {
                                Some(v) => ReplicaState::parse(v.as_str().ok_or_else(|| {
                                    "replica `state` must be a string".to_owned()
                                })?)?,
                                None => ReplicaState::Ready,
                            };
                        let reported_load_score = match get_non_null(robj, "reported_load_score") {
                            Some(v) => parse_json_u32(v, "reported_load_score")?,
                            None => 0,
                        };
                        parsed.push(ReplicaEndpoint {
                            job_id,
                            address,
                            state,
                            reported_load_score,
                        });
                    }
                    Some(parsed)
                }
            };
            Ok(ParsedIngressTarget::ReplicaPool(ReplicaPoolPatch {
                service_id,
                tenant_id: pool_tid,
                network_id,
                balancing_policy,
                scale_from_zero,
                drain_timeout_ms,
                hold_timeout_ms,
                max_held,
                replicas,
                auth_mode,
            }))
        }
        other => Err(format!(
            "invalid target kind `{other}`: expected `single_job` or `replica_pool`"
        )),
    }
}

fn parse_balancing_policy(val: Option<&JsonValue>) -> Result<BalancingPolicy, String> {
    let Some(v) = val else {
        return Ok(BalancingPolicy::RoundRobin);
    };
    if let Some(s) = v.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "round_robin" | "round-robin" => Ok(BalancingPolicy::RoundRobin),
            "least_in_flight" | "least-in-flight" => Ok(BalancingPolicy::LeastInFlight),
            "least_loaded_reported" | "least-loaded-reported" => {
                Ok(BalancingPolicy::LeastLoadedReported)
            }
            other => Err(format!("invalid balancing_policy `{other}`")),
        };
    }
    if let Some(obj) = v.as_object() {
        let kind = get_non_null(obj, "kind")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "`balancing_policy.kind` must be a string".to_owned())?
            .to_ascii_lowercase();
        if kind == "bounded_consistent_hash" {
            let key = match get_non_null(obj, "key") {
                Some(k) => k
                    .as_str()
                    .ok_or_else(|| "`balancing_policy.key` must be a string".to_owned())?
                    .to_owned(),
                None => "default".to_owned(),
            };
            let load_bound = match get_non_null(obj, "load_bound") {
                Some(b) => parse_json_u32(b, "load_bound")?,
                None => 125,
            };
            return Ok(BalancingPolicy::BoundedConsistentHash { key, load_bound });
        }
        return Err(format!("invalid balancing_policy object kind `{kind}`"));
    }
    Err("`balancing_policy` must be a string or object".to_owned())
}

fn tenant_record_to_json_obj(t: &TenantRecord) -> JsonObject {
    let mut obj = JsonObject::new();
    obj.insert("tenant_id".into(), JsonValue::from(t.tenant_id));
    obj.insert("name".into(), JsonValue::from(t.name.as_str()));
    obj.insert("quota_mode".into(), JsonValue::from(t.quota_mode.as_str()));
    obj.insert("enabled".into(), JsonValue::from(t.enabled));
    obj.insert("on_demand".into(), tier_quota_to_json(&t.on_demand));
    obj.insert("spot".into(), tier_quota_to_json(&t.spot));
    obj.insert("batch".into(), tier_quota_to_json(&t.batch));
    if let Some((rate, burst)) = t.global_rate_limit {
        let mut g = JsonObject::new();
        g.insert("rate_per_sec".into(), JsonValue::from(rate));
        g.insert("burst".into(), JsonValue::from(burst));
        obj.insert("global_rate_limit".into(), JsonValue::Object(g));
    }
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(t.created_at_unix_ms),
    );
    obj
}

fn tier_quota_to_json(q: &TierQuota) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "max_concurrent_jobs".into(),
        JsonValue::from(q.max_concurrent_jobs),
    );
    obj.insert(
        "max_create_rate_per_sec".into(),
        JsonValue::from(q.max_create_rate_per_sec),
    );
    obj.insert("burst".into(), JsonValue::from(q.effective_burst()));
    obj.insert("max_memory_mib".into(), JsonValue::from(q.max_memory_mib));
    JsonValue::Object(obj)
}

fn api_key_metadata_to_json(m: &ApiKeyMetadata) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("key_id".into(), JsonValue::from(m.key_id.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(m.tenant_id));
    obj.insert("label".into(), JsonValue::from(m.label.as_str()));
    obj.insert("revoked".into(), JsonValue::from(m.revoked));
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(m.created_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn tier_quota_usage_to_json(u: &TierQuotaUsage) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("configured".into(), tier_quota_to_json(&u.configured));
    obj.insert(
        "per_shard_max_concurrent_jobs".into(),
        JsonValue::from(u.per_shard_max_concurrent_jobs),
    );
    obj.insert(
        "per_shard_max_memory_mib".into(),
        JsonValue::from(u.per_shard_max_memory_mib),
    );
    obj.insert("active_jobs".into(), JsonValue::from(u.total_active_jobs));
    obj.insert(
        "active_memory_mib".into(),
        JsonValue::from(u.total_active_memory_mib),
    );
    let mut shards_obj = JsonObject::new();
    for (&sid, usage) in &u.per_shard {
        let mut s = JsonObject::new();
        s.insert("active_jobs".into(), JsonValue::from(usage.active_jobs));
        s.insert(
            "active_memory_mib".into(),
            JsonValue::from(usage.active_memory_mib),
        );
        shards_obj.insert(sid.to_string(), JsonValue::Object(s));
    }
    obj.insert("per_shard".into(), JsonValue::Object(shards_obj));
    JsonValue::Object(obj)
}

fn quota_snapshot_to_json(snap: &TenantQuotaSnapshot) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("tenant_id".into(), JsonValue::from(snap.tenant_id));
    obj.insert("name".into(), JsonValue::from(snap.name.as_str()));
    obj.insert(
        "quota_mode".into(),
        JsonValue::from(snap.quota_mode.as_str()),
    );
    obj.insert("enabled".into(), JsonValue::from(snap.enabled));
    obj.insert(
        "shard_count".into(),
        JsonValue::from(u64::from(snap.shard_count)),
    );
    if let Some(hs) = snap.home_shard {
        obj.insert("home_shard".into(), JsonValue::from(u64::from(hs)));
    }
    obj.insert(
        "on_demand".into(),
        tier_quota_usage_to_json(&snap.on_demand),
    );
    obj.insert("spot".into(), tier_quota_usage_to_json(&snap.spot));
    obj.insert("batch".into(), tier_quota_usage_to_json(&snap.batch));
    JsonValue::Object(obj)
}

fn alias_binding_to_json(b: &crate::directory::AliasBinding) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("alias".into(), JsonValue::from(b.alias.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(b.tenant_id));
    obj.insert("network_id".into(), JsonValue::from(b.network_id));
    obj.insert("job_id".into(), JsonValue::from(b.job_id.to_string()));
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(b.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn custom_domain_to_json(rec: &CustomDomainRecord) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("hostname".into(), JsonValue::from(rec.hostname.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(rec.tenant_id));
    obj.insert(
        "ownership_state".into(),
        JsonValue::from(rec.ownership.state_str()),
    );
    match &rec.ownership {
        DomainOwnership::PendingOwnership { txt_token } => {
            obj.insert("txt_token".into(), JsonValue::from(txt_token.as_str()));
        }
        DomainOwnership::Verified {
            owner_since_unix_ms,
            ..
        } => {
            obj.insert(
                "owner_since_unix_ms".into(),
                JsonValue::from(*owner_since_unix_ms),
            );
        }
        DomainOwnership::Revoked => {}
    }
    obj.insert("directory_version".into(), JsonValue::from(rec.version));
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(rec.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn ingress_target_to_json(target: &IngressTarget) -> JsonValue {
    let mut obj = JsonObject::new();
    match target {
        IngressTarget::SingleJob {
            job_id,
            network_id,
            port,
            tls_mode,
            auth_mode,
        } => {
            obj.insert("kind".into(), JsonValue::from("single_job"));
            obj.insert("auth_mode".into(), JsonValue::from(auth_mode.as_str()));
            obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
            obj.insert("network_id".into(), JsonValue::from(*network_id));
            obj.insert("port".into(), JsonValue::from(u64::from(*port)));
            obj.insert("tls_mode".into(), JsonValue::from(tls_mode.as_str()));
        }
        IngressTarget::ReplicaPool {
            service_id,
            tenant_id,
            network_id,
            balancing_policy,
            scale_from_zero,
            drain_timeout_ms,
            hold_timeout_ms,
            max_held,
            replicas,
            auth_mode,
        } => {
            obj.insert("kind".into(), JsonValue::from("replica_pool"));
            obj.insert("auth_mode".into(), JsonValue::from(auth_mode.as_str()));
            obj.insert("service_id".into(), JsonValue::from(service_id.as_str()));
            obj.insert("tenant_id".into(), JsonValue::from(*tenant_id));
            obj.insert("network_id".into(), JsonValue::from(*network_id));
            let mut bp = JsonObject::new();
            bp.insert("kind".into(), JsonValue::from(balancing_policy.kind_str()));
            if let BalancingPolicy::BoundedConsistentHash { key, load_bound } = balancing_policy {
                bp.insert("key".into(), JsonValue::from(key.as_str()));
                bp.insert("load_bound".into(), JsonValue::from(*load_bound));
            }
            obj.insert("balancing_policy".into(), JsonValue::Object(bp));
            obj.insert("scale_from_zero".into(), JsonValue::from(*scale_from_zero));
            obj.insert(
                "drain_timeout_ms".into(),
                JsonValue::from(*drain_timeout_ms),
            );
            if let Some(ms) = hold_timeout_ms {
                obj.insert("hold_timeout_ms".into(), JsonValue::from(*ms));
            }
            if let Some(max) = max_held {
                obj.insert("max_held".into(), JsonValue::from(*max));
            }
            let reps: Vec<JsonValue> = replicas
                .iter()
                .map(|r| {
                    let mut ro = JsonObject::new();
                    ro.insert("job_id".into(), JsonValue::from(r.job_id.to_string()));
                    match &r.address {
                        ReplicaAddress::Endpoint(ep) => {
                            ro.insert("endpoint".into(), JsonValue::from(ep.as_str()));
                        }
                        ReplicaAddress::Port(port) => {
                            ro.insert("port".into(), JsonValue::from(u64::from(*port)));
                        }
                    }
                    ro.insert("state".into(), JsonValue::from(r.state.as_str()));
                    ro.insert(
                        "reported_load_score".into(),
                        JsonValue::from(r.reported_load_score),
                    );
                    JsonValue::Object(ro)
                })
                .collect();
            obj.insert("replicas".into(), JsonValue::Array(reps));
        }
    }
    JsonValue::Object(obj)
}

fn ingress_route_to_json(rec: &IngressRouteRecord) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("hostname".into(), JsonValue::from(rec.hostname.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(rec.tenant_id));
    obj.insert(
        "domain_kind".into(),
        JsonValue::from(rec.domain_kind.as_str()),
    );
    obj.insert(
        "exposure_mode".into(),
        JsonValue::from(rec.exposure_mode.as_str()),
    );
    obj.insert("target".into(), ingress_target_to_json(&rec.target));
    if let Some(cid) = rec.cert_id {
        obj.insert("cert_id".into(), JsonValue::from(cid));
    }
    obj.insert("directory_version".into(), JsonValue::from(rec.version));
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(rec.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn ingress_lookup_to_json(rec: &IngressLookupRecord, directory_epoch: &str) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("routable".into(), JsonValue::from(true));
    obj.insert("hostname".into(), JsonValue::from(rec.hostname.as_str()));
    obj.insert(
        "directory_version".into(),
        JsonValue::from(rec.directory_version),
    );
    obj.insert("directory_epoch".into(), JsonValue::from(directory_epoch));
    obj.insert("tenant_id".into(), JsonValue::from(rec.tenant_id));
    obj.insert(
        "domain_kind".into(),
        JsonValue::from(rec.domain_kind.as_str()),
    );
    obj.insert(
        "exposure_mode".into(),
        JsonValue::from(rec.exposure_mode.as_str()),
    );
    let mut target = ingress_target_to_json(&rec.target);
    // A single job's mode is declared but not enforced until the warden check lands.
    if let (IngressTarget::SingleJob { .. }, JsonValue::Object(t)) = (&rec.target, &mut target) {
        t.remove("auth_mode");
    }
    obj.insert("target".into(), target);
    obj.insert("cert_id".into(), JsonValue::from(rec.cert_id));
    obj.insert("cert_tenant_id".into(), JsonValue::from(rec.cert_tenant_id));
    if let Some(ref own) = rec.ownership {
        obj.insert("ownership_state".into(), JsonValue::from(own.state_str()));
    } else {
        obj.insert(
            "ownership_state".into(),
            JsonValue::from("platform_wildcard"),
        );
    }
    JsonValue::Object(obj)
}

fn cert_metadata_to_json(meta: &CertificateMetadata) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("tenant_id".into(), JsonValue::from(meta.tenant_id));
    obj.insert("cert_id".into(), JsonValue::from(meta.cert_id));
    if let Some(ref h) = meta.hostname {
        obj.insert("hostname".into(), JsonValue::from(h.as_str()));
    }
    obj.insert("is_wildcard".into(), JsonValue::from(meta.is_wildcard));
    obj.insert(
        "cert_chain_pem".into(),
        JsonValue::from(meta.cert_chain_pem.as_str()),
    );
    obj.insert(
        "private_key".into(),
        JsonValue::from("<redacted-private-key>"),
    );
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(meta.created_at_unix_ms),
    );
    if let Some(exp) = meta.expires_at_unix_ms {
        obj.insert("expires_at_unix_ms".into(), JsonValue::from(exp));
    }
    JsonValue::Object(obj)
}

fn map_tenancy_error(err: &TenancyError) -> HttpResponse {
    match err {
        TenancyError::TenantNotFound(_) => {
            HttpResponse::error(true, 404, "Not Found", "not_found", &err.to_string())
        }
        TenancyError::TenantAlreadyExists(_) => {
            HttpResponse::error(true, 409, "Conflict", "conflict", &err.to_string())
        }
        TenancyError::InvalidInput(_) => HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &err.to_string(),
        ),
        TenancyError::RngFailed(_) => HttpResponse::error(
            true,
            500,
            "Internal Server Error",
            "internal_error",
            &err.to_string(),
        ),
    }
}

fn map_directory_error(err: &DirectoryError) -> HttpResponse {
    match err {
        DirectoryError::InvalidAlias(_)
        | DirectoryError::InvalidHostname(_)
        | DirectoryError::InvalidPlatformLabel(_)
        | DirectoryError::InvalidInput(_) => HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &err.to_string(),
        ),
        DirectoryError::ReservedControlPlaneDomain(_) => {
            HttpResponse::error(true, 403, "Forbidden", "reserved_domain", &err.to_string())
        }
        DirectoryError::InvalidVerificationToken => HttpResponse::error(
            true,
            403,
            "Forbidden",
            "invalid_verification_token",
            &err.to_string(),
        ),
        DirectoryError::DomainNotVerified(_) => HttpResponse::error(
            true,
            403,
            "Forbidden",
            "domain_not_verified",
            &err.to_string(),
        ),
        DirectoryError::DomainRevoked(_) => {
            HttpResponse::error(true, 403, "Forbidden", "domain_revoked", &err.to_string())
        }
        DirectoryError::Forbidden(_) | DirectoryError::UnauthorizedSigner => {
            HttpResponse::error(true, 403, "Forbidden", "forbidden", &err.to_string())
        }
        DirectoryError::DomainNotFound(_) | DirectoryError::CertificateNotFound { .. } => {
            HttpResponse::error(true, 404, "Not Found", "not_found", &err.to_string())
        }
        DirectoryError::DomainAlreadyClaimed(_) => {
            HttpResponse::error(true, 409, "Conflict", "domain_claimed", &err.to_string())
        }
        DirectoryError::RouteOwnedBySandbox(_) => HttpResponse::error(
            true,
            409,
            "Conflict",
            "route_owned_by_sandbox",
            &err.to_string(),
        ),
        DirectoryError::RngFailed(_) => HttpResponse::error(
            true,
            500,
            "Internal Server Error",
            "internal_error",
            &err.to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rvisor_infra_log::{ShardLog, SharedShardLog};
    use rvisor_protocol::{
        AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobCreateRequest,
        JobKind, JobRuntime, JobTier, LeaderTerm, PreemptionOutcome, RECORD_VERSION,
    };

    use super::*;
    use crate::{ApiBackend, ApiConfig, ApiServer, IngressDirectory};

    struct HookGuard;

    impl HookGuard {
        fn set<F: FnMut(usize) + 'static>(f: F) -> Self {
            BEFORE_PATCH_UPSERT_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(f));
            });
            Self
        }
    }

    impl Drop for HookGuard {
        fn drop(&mut self) {
            BEFORE_PATCH_UPSERT_HOOK.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    fn json_req(method: &str, path: &str, body: &str) -> HttpRequest {
        HttpRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            query: None,
            headers: vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("Accept".to_owned(), "application/json".to_owned()),
            ],
            body: body.as_bytes().to_vec(),
            keep_alive: false,
        }
    }

    fn seed_job(log: &SharedShardLog, tenant_id: TenantId, req_byte: u8) -> JobId {
        let req = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            shape_class: 0,
            tenant_id,
            request_id: [req_byte; 16],
            manifest_digest: [0u8; 32],
            spec_digest: [req_byte; 32],
            cpu_millis: 1000,
            memory_mib: 512,
            deadline_unix_ms: u64::MAX,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
                false,
            ),
            policy_id: 0,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        log.append_create(Some(LeaderTerm(1)), req, now_unix_ms())
            .unwrap()
            .job_id
    }

    #[test]
    fn pool_retry_rechecks_inherited_replica_ownership() {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let owned = seed_job(&log, 10, 1);
        let foreign = seed_job(&log, 20, 2);
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let srv = ApiServer::start(
            ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
                .with_ingress(dir.clone()),
        )
        .unwrap();
        let tenant = AuthIdentity::Tenant(10);
        let route = |body: &str| {
            handle_ingress_upsert_route(
                &json_req("POST", "/v1/ingress/routes", body),
                tenant,
                srv.test_state(),
            )
        };
        let seed = route(&format!(
            r#"{{"hostname":"pool.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"pool","replicas":[{{"job_id":"{owned}","port":80}}]}}}}"#
        ));
        assert_eq!(seed.status, 201);
        let mut admin_pool = dir.service_pool(10, "pool").0.unwrap();
        let IngressTarget::ReplicaPool { replicas, .. } = &mut admin_pool else {
            panic!("expected the seeded pool");
        };
        replicas.push(ReplicaEndpoint {
            job_id: foreign,
            address: ReplicaAddress::Port(80),
            state: ReplicaState::Ready,
            reported_load_score: 0,
        });
        let update = admin_pool.clone();
        let admin_dir = dir.clone();
        let _guard = HookGuard::set(move |attempt| {
            if attempt == 0 {
                admin_dir
                    .upsert_route(
                        10,
                        true,
                        "pool.apps.rvisor.local",
                        ExposureMode::SharedProxy,
                        update.clone(),
                        None,
                    )
                    .unwrap();
            }
        });
        let resp = route(
            r#"{"hostname":"tenant.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"pool","drain_timeout_ms":321}}"#,
        );
        assert_eq!(
            resp.status, 404,
            "a pool retry must refuse an inherited foreign replica"
        );
        let body = String::from_utf8(resp.body).unwrap();
        assert!(body.contains("sandbox in inherited `replicas` not found"));
        assert!(
            !body.contains(&foreign.to_string()),
            "the retry must redact the inherited job ID"
        );
        assert!(matches!(
            dir.lookup("tenant.apps.rvisor.local"),
            IngressLookupOutcome::NotFound { .. }
        ));
        assert_eq!(dir.service_pool(10, "pool").0, Some(admin_pool));
    }

    #[test]
    fn handle_ingress_upsert_route_retries_on_concurrent_pool_change_and_rechecks_b3() {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let job1 = seed_job(&log, 10, 1);
        let job2 = seed_job(&log, 10, 2);
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let srv = ApiServer::start(
            ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
                .with_ingress(dir.clone()),
        )
        .expect("start api");
        let state = srv.test_state();

        // 1. First-write race: service does not exist when tenant reads; admin inserts it with
        //    foreign network_id=77 before the write lock. Handler retries, re-runs B3, and refuses.
        {
            let dir_hook = dir.clone();
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_hook = Arc::clone(&attempts);
            let _guard = HookGuard::set(move |attempt| {
                attempts_hook.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    dir_hook
                        .upsert_route(
                            10,
                            true,
                            "race-first-a.apps.rvisor.local",
                            ExposureMode::SharedProxy,
                            IngressTarget::ReplicaPool {
                                service_id: "svc-race-first".to_owned(),
                                tenant_id: 10,
                                network_id: 77,
                                balancing_policy: BalancingPolicy::RoundRobin,
                                scale_from_zero: false,
                                drain_timeout_ms: 10_000,
                                hold_timeout_ms: None,
                                max_held: None,
                                replicas: vec![],
                                auth_mode: ServiceAuthMode::BearerToken,
                            },
                            None,
                        )
                        .unwrap();
                }
            });
            let req = json_req(
                "POST",
                "/v1/ingress/routes",
                r#"{"hostname":"race-first-b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-race-first"}}"#,
            );
            let resp = handle_ingress_upsert_route(&req, AuthIdentity::Tenant(10), state);
            assert_eq!(
                resp.status,
                403,
                "body={}",
                String::from_utf8_lossy(&resp.body)
            );
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
            assert!(matches!(
                dir.lookup("race-first-b.apps.rvisor.local"),
                IngressLookupOutcome::NotFound { .. }
            ));
        }

        // 2. Concurrent valid update: between read and write, another valid update adds job2 and
        //    changes drain_timeout_ms. Handler retries once, re-validates both jobs, and commits.
        dir.upsert_route(
            10,
            false,
            "race-ok-a.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::ReplicaPool {
                service_id: "svc-race-ok".to_owned(),
                tenant_id: 10,
                network_id: 10,
                balancing_policy: BalancingPolicy::RoundRobin,
                scale_from_zero: false,
                drain_timeout_ms: 10_000,
                hold_timeout_ms: None,
                max_held: None,
                replicas: vec![ReplicaEndpoint {
                    job_id: job1,
                    address: ReplicaAddress::Port(19801),
                    state: ReplicaState::Ready,
                    reported_load_score: 0,
                }],
                auth_mode: ServiceAuthMode::BearerToken,
            },
            None,
        )
        .unwrap();
        {
            let dir_hook = dir.clone();
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_hook = Arc::clone(&attempts);
            let _guard = HookGuard::set(move |attempt| {
                attempts_hook.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    dir_hook
                        .upsert_route(
                            10,
                            false,
                            "race-ok-a.apps.rvisor.local",
                            ExposureMode::SharedProxy,
                            IngressTarget::ReplicaPool {
                                service_id: "svc-race-ok".to_owned(),
                                tenant_id: 10,
                                network_id: 10,
                                balancing_policy: BalancingPolicy::LeastInFlight,
                                scale_from_zero: true,
                                drain_timeout_ms: 4321,
                                hold_timeout_ms: None,
                                max_held: None,
                                replicas: vec![
                                    ReplicaEndpoint {
                                        job_id: job1,
                                        address: ReplicaAddress::Port(19801),
                                        state: ReplicaState::Ready,
                                        reported_load_score: 0,
                                    },
                                    ReplicaEndpoint {
                                        job_id: job2,
                                        address: ReplicaAddress::Port(19802),
                                        state: ReplicaState::Ready,
                                        reported_load_score: 0,
                                    },
                                ],
                                auth_mode: ServiceAuthMode::Public,
                            },
                            None,
                        )
                        .unwrap();
                }
            });
            let req = json_req(
                "POST",
                "/v1/ingress/routes",
                r#"{"hostname":"race-ok-b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-race-ok"}}"#,
            );
            let resp = handle_ingress_upsert_route(&req, AuthIdentity::Tenant(10), state);
            assert_eq!(
                resp.status,
                201,
                "body={}",
                String::from_utf8_lossy(&resp.body)
            );
            assert_eq!(attempts.load(Ordering::SeqCst), 2);
            let IngressLookupOutcome::Resolved(rec_b) = dir.lookup("race-ok-b.apps.rvisor.local")
            else {
                panic!("expected race-ok-b to resolve");
            };
            if let IngressTarget::ReplicaPool {
                drain_timeout_ms,
                replicas,
                auth_mode,
                ..
            } = rec_b.target
            {
                assert_eq!(drain_timeout_ms, 4321);
                assert_eq!(replicas.len(), 2);
                assert_eq!(auth_mode, ServiceAuthMode::Public);
            } else {
                panic!("expected ReplicaPool");
            }
        }

        // 3. Exhausted retries: every attempt loses the race -> 503 with Retry-After, nothing written.
        {
            let dir_hook = dir.clone();
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_hook = Arc::clone(&attempts);
            let _guard = HookGuard::set(move |attempt| {
                attempts_hook.fetch_add(1, Ordering::SeqCst);
                dir_hook
                    .upsert_route(
                        10,
                        false,
                        "race-exhaust-a.apps.rvisor.local",
                        ExposureMode::SharedProxy,
                        IngressTarget::ReplicaPool {
                            service_id: "svc-race-exhaust".to_owned(),
                            tenant_id: 10,
                            network_id: 10,
                            balancing_policy: BalancingPolicy::RoundRobin,
                            scale_from_zero: false,
                            drain_timeout_ms: 10_000 + u32::try_from(attempt).unwrap(),
                            hold_timeout_ms: None,
                            max_held: None,
                            replicas: vec![],
                            auth_mode: ServiceAuthMode::BearerToken,
                        },
                        None,
                    )
                    .unwrap();
            });
            let req = json_req(
                "POST",
                "/v1/ingress/routes",
                r#"{"hostname":"race-exhaust-b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-race-exhaust"}}"#,
            );
            let resp = handle_ingress_upsert_route(&req, AuthIdentity::Tenant(10), state);
            assert_eq!(
                resp.status,
                503,
                "body={}",
                String::from_utf8_lossy(&resp.body)
            );
            assert!(
                String::from_utf8_lossy(&resp.body).contains("ingress_pool_conflict"),
                "body={}",
                String::from_utf8_lossy(&resp.body)
            );
            assert!(
                resp.extra_headers
                    .iter()
                    .any(|(k, v)| k.eq_ignore_ascii_case("retry-after") && v == "1"),
                "expected Retry-After header: {:?}",
                resp.extra_headers
            );
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                MAX_INGRESS_POOL_CAS_RETRIES + 1
            );
            assert!(matches!(
                dir.lookup("race-exhaust-b.apps.rvisor.local"),
                IngressLookupOutcome::NotFound { .. }
            ));
        }
    }

    #[test]
    fn tenant_replica_pool_refuses_explicit_and_inherited_endpoints() {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let owned = seed_job(&log, 10, 1);
        let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
        let srv = ApiServer::start(
            ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
                .with_ingress(dir.clone()),
        )
        .unwrap();
        let state = srv.test_state();

        // 1. Tenant specifying explicit `endpoint` is refused with 403 and nothing is written.
        let explicit = handle_ingress_upsert_route(
            &json_req(
                "POST",
                "/v1/ingress/routes",
                &format!(
                    r#"{{"hostname":"explicit.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-ep","replicas":[{{"job_id":"{owned}","endpoint":"127.0.0.1:8080"}}]}}}}"#
                ),
            ),
            AuthIdentity::Tenant(10),
            state,
        );
        assert_eq!(explicit.status, 403);
        assert!(matches!(
            dir.lookup("explicit.apps.rvisor.local"),
            IngressLookupOutcome::NotFound { .. }
        ));

        // 2. Admin seeds the pool with an explicit `endpoint`; tenant cannot inherit it
        //    (including when inserted concurrently between read and CAS commit).
        let admin_seed = handle_ingress_upsert_route(
            &json_req(
                "POST",
                "/v1/ingress/routes",
                &format!(
                    r#"{{"tenant_id":10,"hostname":"admin-ep.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-admin-ep","tenant_id":10,"replicas":[{{"job_id":"{owned}","endpoint":"127.0.0.1:9090"}}]}}}}"#
                ),
            ),
            AuthIdentity::Admin,
            state,
        );
        assert_eq!(admin_seed.status, 201);

        let inherit = handle_ingress_upsert_route(
            &json_req(
                "POST",
                "/v1/ingress/routes",
                r#"{"hostname":"inherit-ep.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-admin-ep"}}"#,
            ),
            AuthIdentity::Tenant(10),
            state,
        );
        assert_eq!(inherit.status, 403);
        assert!(matches!(
            dir.lookup("inherit-ep.apps.rvisor.local"),
            IngressLookupOutcome::NotFound { .. }
        ));

        // 3. Tenant replacing replicas with `port` entries succeeds.
        let replace_port = handle_ingress_upsert_route(
            &json_req(
                "POST",
                "/v1/ingress/routes",
                &format!(
                    r#"{{"hostname":"port-ok.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-admin-ep","replicas":[{{"job_id":"{owned}","port":8080}}]}}}}"#
                ),
            ),
            AuthIdentity::Tenant(10),
            state,
        );
        assert_eq!(replace_port.status, 201);
        let IngressLookupOutcome::Resolved(rec) = dir.lookup("port-ok.apps.rvisor.local") else {
            panic!("expected port-ok to resolve");
        };
        let IngressTarget::ReplicaPool { replicas, .. } = rec.target else {
            panic!("expected replica_pool");
        };
        assert_eq!(replicas.len(), 1);
        assert_eq!(replicas[0].address, ReplicaAddress::Port(8080));
    }
}
