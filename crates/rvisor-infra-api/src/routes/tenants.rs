use rvisor_common::id::{ID_PREFIX_WS, format_opaque_id_u64, parse_opaque_id_u64};
use rvisor_protocol::ProjectId;

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::router::TenantQuotaMode;
use crate::tenancy::{
    ApiKeyMetadata, AuthIdentity, TenancyError, TenantQuotaSnapshot, TenantRecord, TenantRegistry,
    TierQuota, TierQuotaUsage,
};

use super::ApiState;
use super::auth::{parse_tenant_id, require_admin, require_authenticated, resolve_tenant_context};
use super::create_parse::{get_non_null, parse_json_u32};
use super::parse_helpers::{now_unix_ms, parse_json_body_object, parse_tier_quota_json};

/// Parse either an opaque `ws-*` workspace ID or a positive numeric tenant ID (for internal admin).
fn parse_workspace_or_tenant_id(raw: &str) -> Result<ProjectId, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with(ID_PREFIX_WS) {
        let tid = parse_opaque_id_u64(ID_PREFIX_WS, trimmed)
            .map_err(|err| format!("invalid workspace_id: {err}"))?;
        if tid == 0 {
            return Err("workspace_id must be non-zero".to_owned());
        }
        return Ok(tid);
    }
    parse_tenant_id(trimmed)
}

/// Public `GET /v1/quotas` returning the authenticated tenant's clean quota view with NO
/// shard/placement internals (`shard_id`, `shard_count`, `home_shard`, `quota_mode`, `per_shard`,
/// `per_shard_max_*`).
pub(crate) fn handle_public_quotas(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let shard_ids = reconcile_all_shards(state);
    let Some(snap) = state.tenants.quota_snapshot(tenant_id, &shard_ids) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!(
                "workspace {} not found",
                format_opaque_id_u64(ID_PREFIX_WS, tenant_id)
            ),
        );
    };
    HttpResponse::json(200, "OK", &public_quota_snapshot_to_json(&snap))
}

fn public_tier_quota_usage_to_json(u: &TierQuotaUsage) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("configured".into(), tier_quota_to_json(&u.configured));
    obj.insert("active_jobs".into(), JsonValue::from(u.total_active_jobs));
    obj.insert(
        "active_memory_mib".into(),
        JsonValue::from(u.total_active_memory_mib),
    );
    JsonValue::Object(obj)
}

fn public_quota_snapshot_to_json(snap: &TenantQuotaSnapshot) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "workspace_id".into(),
        JsonValue::from(format_opaque_id_u64(ID_PREFIX_WS, snap.tenant_id)),
    );
    obj.insert("name".into(), JsonValue::from(snap.name.as_str()));
    obj.insert("enabled".into(), JsonValue::from(snap.enabled));
    obj.insert(
        "on_demand".into(),
        public_tier_quota_usage_to_json(&snap.on_demand),
    );
    obj.insert("spot".into(), public_tier_quota_usage_to_json(&snap.spot));
    obj.insert("batch".into(), public_tier_quota_usage_to_json(&snap.batch));
    JsonValue::Object(obj)
}

pub(crate) fn dispatch_tenants(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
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
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, POST",
                "supported methods: GET, POST",
            ),
        };
    }

    let Some(rest) = req.path.strip_prefix("/v1/tenants/") else {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    };
    if rest.is_empty() {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    }

    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if let Some((id_str, action)) = rest.split_once('/') {
        let tenant_id = match parse_workspace_or_tenant_id(id_str) {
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
        if let Some(key_id) = action.strip_prefix("keys/")
            && !key_id.is_empty()
            && !key_id.contains('/')
        {
            return match req.method.as_str() {
                "DELETE" => {
                    if let Err(resp) =
                        require_admin(auth, true, "only admin can revoke tenant API keys")
                    {
                        return resp;
                    }
                    handle_revoke_tenant_key(tenant_id, key_id, state)
                }
                _ => HttpResponse::method_not_allowed(true, "DELETE", "use DELETE"),
            };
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
                _ => HttpResponse::method_not_allowed(
                    true,
                    "GET, HEAD, POST",
                    "supported methods: GET, POST",
                ),
            },
            "quotas" => match req.method.as_str() {
                "GET" | "HEAD" => handle_get_tenant_quotas(tenant_id, state),
                _ => HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET"),
            },
            _ => HttpResponse::error(true, 404, "Not Found", "not_found", "unknown tenant route"),
        };
    }

    let tenant_id = match parse_workspace_or_tenant_id(rest) {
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
        _ => HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET"),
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

fn handle_get_tenant(tenant_id: ProjectId, state: &ApiState) -> HttpResponse {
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
    tenant_id: ProjectId,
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

fn handle_revoke_tenant_key(tenant_id: ProjectId, key_id: &str, state: &ApiState) -> HttpResponse {
    match state.tenants.revoke_api_key(tenant_id, key_id) {
        Ok(true) => {
            if let Some(ref cs) = state.control_store {
                let _ =
                    cs.publish_revocation(&crate::control_store::RevocationEvent::TenantApiKey {
                        project_id: tenant_id,
                        key_id: key_id.to_owned(),
                        revoked_at_unix_ms: state.now_unix_ms(),
                    });
            }
            super::deleted_response(key_id)
        }
        Ok(false) => HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("API key `{key_id}` not found for tenant {tenant_id}"),
        ),
        Err(err) => map_tenancy_error(&err),
    }
}

fn handle_list_tenant_keys(tenant_id: ProjectId, state: &ApiState) -> HttpResponse {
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

fn handle_get_tenant_quotas(tenant_id: ProjectId, state: &ApiState) -> HttpResponse {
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

pub(super) fn reconcile_all_shards(state: &ApiState) -> Vec<u16> {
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

fn tenant_record_to_json_obj(t: &TenantRecord) -> JsonObject {
    let mut obj = JsonObject::new();
    obj.insert(
        "workspace_id".into(),
        JsonValue::from(format_opaque_id_u64(ID_PREFIX_WS, t.tenant_id)),
    );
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

pub(super) fn quota_snapshot_to_json(snap: &TenantQuotaSnapshot) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "workspace_id".into(),
        JsonValue::from(format_opaque_id_u64(ID_PREFIX_WS, snap.tenant_id)),
    );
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
