use rvisor_infra_log::JobState;
use rvisor_protocol::JobRuntime;

use crate::function_store::MAX_FUNCTION_CAS_RETRIES;
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{
    ApiState, backend_unavailable_response, deleted_response, get_non_null,
    parse_idempotency_key_header, parse_json_body_object, parse_json_u32, resolve_tenant_context,
    spec_store_unavailable,
};
use crate::tenancy::AuthIdentity;

use super::admission::handle_admit_function;
use super::cas_loop::{
    HandlerStep, StepCas, compose_inline_spec, count_replica_states, query_live_replicas,
    reserve_and_spawn_slots, resolve_intents, resolve_revision_spawn_digests, run_handler_cas_loop,
    terminate_stopping_replicas_in_rev, try_cas_step,
};
use super::json_codec::{
    attach_cache_age, bad_request, entry_to_json, internal_error_response, not_found,
    push_internal_entry_json, store_conflict_response, store_unavailable_response,
};
use super::model::{
    CachedEntryLookup, FunctionPoolError, FunctionPoolRecord, FunctionPoolUpdate, TrackedReplica,
    normalize_optional_string, parse_job_runtime, parse_job_tier,
};
use super::store::{
    apply_retire_to_entry, apply_rollback_to_entry, apply_update_to_entry, function_id,
    function_queue_name,
};

/// Dispatch `/v1/functions` and `/v1/functions/<name>`.
pub(crate) fn dispatch_functions(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = crate::routes::require_authenticated(auth, true) {
        return resp;
    }
    if req.path == "/v1/functions" {
        return match req.method.as_str() {
            "POST" => handle_create_function(req, auth, state),
            "GET" | "HEAD" => handle_list_functions(req, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, HEAD, POST",
            )
            .with_header("Allow", "GET, HEAD, POST"),
        };
    }

    let Some(rest) = req.path.strip_prefix("/v1/functions/") else {
        return not_found("unknown route");
    };
    if rest.is_empty() {
        return not_found("unknown function path");
    }
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return not_found("unknown function path");
    }

    match segments.as_slice() {
        [name] => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_function(req, auth, state, name),
            "PATCH" => handle_patch_function(req, auth, state, name),
            "DELETE" => handle_delete_function(req, auth, state, name),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, HEAD, PATCH, DELETE",
            )
            .with_header("Allow", "GET, HEAD, PATCH, DELETE"),
        },
        [name, "status"] => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_function_status(req, auth, state, name),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, HEAD",
            )
            .with_header("Allow", "GET, HEAD"),
        },
        [name, "rollback"] => match req.method.as_str() {
            "POST" => handle_rollback_function(req, auth, state, name),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: POST",
            )
            .with_header("Allow", "POST"),
        },
        [name, "admissions"] => match req.method.as_str() {
            "POST" => handle_admit_function(req, auth, state, name),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: POST",
            )
            .with_header("Allow", "POST"),
        },
        [name, "init-snapshot"] => match req.method.as_str() {
            "POST" => handle_set_init_snapshot(req, auth, state, name),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: POST",
            )
            .with_header("Allow", "POST"),
        },
        [name, "revisions", rev_str] => match req.method.as_str() {
            "DELETE" => handle_retire_revision(req, auth, state, name, rev_str),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: DELETE",
            )
            .with_header("Allow", "DELETE"),
        },
        _ => not_found("unknown function path"),
    }
}

/// Admin-only `GET /internal/v1/functions` discovery handler for `rvisor-infra-autoscaler`.
///
/// Caller has already been verified as `AuthIdentity::Admin` by
/// `internal_ingress::dispatch_internal_admin`.
pub(crate) fn handle_internal_list_functions(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use GET",
        )
        .with_header("Allow", "GET, HEAD");
    }
    let (entries, cache_age_ms) = state.functions.list_all_entries_cached();
    let mut items = Vec::new();
    for entry in entries {
        push_internal_entry_json(&entry, &mut items);
    }
    let mut obj = JsonObject::new();
    obj.insert("functions".into(), JsonValue::Array(items));
    attach_cache_age(
        HttpResponse::json(200, "OK", &JsonValue::Object(obj)),
        cache_age_ms,
    )
}

fn handle_create_function(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    if let Err(resp) = parse_idempotency_key_header(req) {
        return resp;
    }
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    if obj.contains_key("queue_object_id") {
        return bad_request("`queue_object_id` is server-assigned and cannot be specified");
    }
    if obj.contains_key("shape_class") {
        return bad_request("`shape_class` is not a supported field");
    }
    if obj.contains_key("cpu_millis") {
        return bad_request("`cpu_millis` is not supported; use `vcpus`");
    }
    if obj.contains_key("memory_mib") {
        return bad_request("`memory_mib` is not supported; use `ram_mib`");
    }
    if obj.contains_key("argv") {
        return bad_request("use `command` instead of `argv`");
    }

    let runtime = match get_non_null(&obj, "runtime") {
        None => JobRuntime::Warden,
        Some(v) => match v
            .as_str()
            .ok_or_else(|| "`runtime` must be a string".to_owned())
        {
            Ok(s) => match parse_job_runtime(s) {
                Ok(rt) => rt,
                Err(msg) => return bad_request(&msg),
            },
            Err(msg) => return bad_request(&msg),
        },
    };

    if runtime == JobRuntime::Bare && !matches!(auth, AuthIdentity::Admin) {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden_runtime",
            "runtime `bare` runs without isolation and is restricted to the admin API key",
        );
    }

    let body_tenant_id = match get_non_null(&obj, "tenant_id") {
        None => None,
        Some(v) => match v.as_u64() {
            Some(tid) => Some(tid),
            None => return bad_request("`tenant_id` must be a non-negative integer"),
        },
    };

    let tenant_id = if runtime == JobRuntime::Bare {
        if let Some(tid) = body_tenant_id
            && tid != crate::routes::OPERATOR_TENANT_ID
        {
            return bad_request("a `bare` function belongs to the operator (`tenant_id` 0)");
        }
        if let Some(raw) = req.query_param("tenant_id") {
            match raw.trim().parse::<u64>() {
                Ok(tid) if tid == crate::routes::OPERATOR_TENANT_ID => {}
                _ => {
                    return bad_request(
                        "a `bare` function belongs to the operator (`tenant_id` 0)",
                    );
                }
            }
        }
        crate::routes::OPERATOR_TENANT_ID
    } else {
        match resolve_tenant_context(auth, req, body_tenant_id) {
            Ok(tid) => tid,
            Err(resp) => return resp,
        }
    };

    let Some(name) = get_non_null(&obj, "name").and_then(JsonValue::as_str) else {
        return bad_request("`name` is required and must be a string");
    };

    let mut rec = FunctionPoolRecord::new(tenant_id, name, 1);
    rec.runtime = runtime;

    if let Some(v) = get_non_null(&obj, "image") {
        let Some(s) = v.as_str() else {
            return bad_request("`image` must be a string");
        };
        rec.image = Some(s.to_owned());
    }
    if let Some(v) = get_non_null(&obj, "spec_digest") {
        let Some(s) = v.as_str() else {
            return bad_request("`spec_digest` must be a string");
        };
        rec.spec_digest = Some(s.to_owned());
    }
    let create_queue_name = function_queue_name(name, 1);
    let inline_spec = match compose_inline_spec(&obj, auth, tenant_id, &create_queue_name, state) {
        Ok(Some((spec, digest))) => {
            rec.spec_digest = Some(digest);
            Some(spec)
        }
        Ok(None) => None,
        Err(resp) => return resp,
    };
    if let Some(v) = get_non_null(&obj, "vcpus") {
        match crate::constraints::parse_vcpu_millis(v, "vcpus") {
            Ok(n) => rec.cpu_millis = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "ram_mib") {
        match parse_json_u32(v, "ram_mib") {
            Ok(n) => rec.memory_mib = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "tier") {
        let Some(s) = v.as_str() else {
            return bad_request("`tier` must be a string");
        };
        match parse_job_tier(s) {
            Ok(t) => rec.tier = t,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "target_concurrency") {
        match parse_json_u32(v, "target_concurrency") {
            Ok(n) => {
                rec.target_concurrency = n;
                rec.max_concurrency = n;
            }
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "max_concurrency") {
        match parse_json_u32(v, "max_concurrency") {
            Ok(n) => rec.max_concurrency = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "min_replicas") {
        match parse_json_u32(v, "min_replicas") {
            Ok(n) => rec.min_replicas = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "max_replicas") {
        match parse_json_u32(v, "max_replicas") {
            Ok(n) => rec.max_replicas = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "buffer_replicas") {
        match parse_json_u32(v, "buffer_replicas") {
            Ok(n) => rec.buffer_replicas = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "scaleup_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaleup_window_ms` must be a non-negative integer");
        };
        rec.scaleup_window_ms = n;
    }
    if let Some(v) = get_non_null(&obj, "scaledown_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaledown_window_ms` must be a non-negative integer");
        };
        rec.scaledown_window_ms = n;
    }
    if let Some(v) = get_non_null(&obj, "stale_after_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`stale_after_ms` must be a positive integer");
        };
        rec.stale_after_ms = n;
    }
    if let Some(v) = get_non_null(&obj, "queue_age_target_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`queue_age_target_ms` must be a positive integer");
        };
        rec.queue_age_target_ms = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "max_queued") {
        let Some(n) = v.as_u64() else {
            return bad_request("`max_queued` must be a positive integer");
        };
        rec.max_queued = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "init_snapshot") {
        let Some(b) = v.as_bool() else {
            return bad_request("`init_snapshot` must be a boolean");
        };
        rec.init_snapshot = b;
    }
    if let Some(v) = get_non_null(&obj, "init_snapshot_id") {
        let Some(s) = v.as_str() else {
            return bad_request("`init_snapshot_id` must be a string");
        };
        rec.init_snapshot_id = Some(s.to_owned());
    }
    if let Some(v) = get_non_null(&obj, "base_snapshot_id") {
        let Some(s) = v.as_str() else {
            return bad_request("`base_snapshot_id` must be a string");
        };
        rec.base_snapshot_id = Some(s.to_owned());
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    if let Some(spec) = &inline_spec {
        normalize_optional_string(&mut rec.image);
        normalize_optional_string(&mut rec.spec_digest);
        normalize_optional_string(&mut rec.init_snapshot_id);
        normalize_optional_string(&mut rec.base_snapshot_id);
        rec.revision = 1;
        if let Err(err) = rec.validate() {
            return map_store_error(err);
        }
        if state.functions.get(tenant_id, name).is_some() {
            return map_store_error(FunctionPoolError::AlreadyExists {
                tenant_id,
                name: rec.name,
            });
        }
        if let Some(specs) = &state.spec_store
            && let Err(err) = specs.put(spec)
        {
            return spec_store_unavailable(&err, true);
        }
    }

    match state.functions.create_entry(rec) {
        Ok(created) => HttpResponse::json(201, "Created", &entry_to_json(&created)),
        Err(err) => map_store_error(err),
    }
}

fn handle_list_functions(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let entries = if matches!(auth, AuthIdentity::Admin) && req.query_param("tenant_id").is_none() {
        state.functions.list_all_entries_cached().0
    } else {
        let tenant_id = match resolve_function_tenant(auth, req, None) {
            Ok(tid) => tid,
            Err(resp) => return resp,
        };
        state.functions.list_entries_for_tenant_cached(tenant_id).0
    };

    let items: Vec<JsonValue> = entries.iter().map(entry_to_json).collect();
    let mut obj = JsonObject::new();
    obj.insert("functions".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

pub(super) fn resolve_function_tenant(
    auth: AuthIdentity,
    req: &HttpRequest,
    body_tenant_id: Option<u64>,
) -> Result<u64, HttpResponse> {
    if matches!(auth, AuthIdentity::Admin) {
        if let Some(raw) = req.query_param("tenant_id")
            && raw.trim() == "0"
            && body_tenant_id.is_none_or(|b| b == crate::routes::OPERATOR_TENANT_ID)
        {
            return Ok(crate::routes::OPERATOR_TENANT_ID);
        }
        if body_tenant_id == Some(crate::routes::OPERATOR_TENANT_ID)
            && req.query_param("tenant_id").is_none()
        {
            return Ok(crate::routes::OPERATOR_TENANT_ID);
        }
    }
    resolve_tenant_context(auth, req, body_tenant_id)
}

/// Resolve the owning tenant for an existing function `name`.
///
/// Permits `tenant_id=0` (`OPERATOR_TENANT_ID`) for `Admin` callers, and when an `Admin`
/// omits `?tenant_id=` and no pool exists under the default tenant (`1`), falls back to
/// `OPERATOR_TENANT_ID` (`0`) so `bare` functions can be inspected, patched, admitted,
/// rolled back, retired, and deleted seamlessly.
pub(super) fn resolve_existing_function_tenant(
    auth: AuthIdentity,
    req: &HttpRequest,
    state: &ApiState,
    name: &str,
) -> Result<u64, HttpResponse> {
    let explicit_query = req.query_param("tenant_id").is_some();
    let tenant_id = resolve_function_tenant(auth, req, None)?;
    if matches!(auth, AuthIdentity::Admin)
        && !explicit_query
        && matches!(
            state.functions.get_entry_cached(tenant_id, name).0,
            CachedEntryLookup::Missing
        )
        && !matches!(
            state
                .functions
                .get_entry_cached(crate::routes::OPERATOR_TENANT_ID, name)
                .0,
            CachedEntryLookup::Missing
        )
    {
        return Ok(crate::routes::OPERATOR_TENANT_ID);
    }
    Ok(tenant_id)
}

fn handle_get_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_existing_function_tenant(auth, req, state, name) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let (lookup, _cache_age_ms) = state.functions.get_entry_cached(tenant_id, name);
    match lookup {
        CachedEntryLookup::Found(entry) => HttpResponse::json(200, "OK", &entry_to_json(&entry)),
        CachedEntryLookup::Missing => not_found("function pool not found"),
        CachedEntryLookup::Undecodable => internal_error_response("internal server error"),
    }
}

fn handle_get_function_status(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_existing_function_tenant(auth, req, state, name) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let (lookup, cache_age_ms) = state.functions.get_entry_cached(tenant_id, name);
    let mut entry = match lookup {
        CachedEntryLookup::Found(entry) => *entry,
        CachedEntryLookup::Missing => {
            return not_found("function pool not found");
        }
        CachedEntryLookup::Undecodable => {
            return internal_error_response("internal server error");
        }
    };

    if cache_age_ms.is_none() && entry.has_unresolved_intents() {
        let lock = state.functions.lock_function(tenant_id, name);
        let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        match resolve_intents(state, tenant_id, name) {
            Ok(Some(resolved)) => entry = resolved.entry,
            Ok(None) => return not_found("function pool not found"),
            Err(_) => {}
        }
    }

    let mut rev_items = Vec::with_capacity(entry.revisions.len());
    for rev in entry.revisions.values() {
        let mut live = Vec::with_capacity(rev.replicas.len());
        let mut exited = Vec::new();
        for &rep in &rev.replicas {
            let status = match state.backend.query_job(rep.job_id) {
                Ok(st) => st,
                Err(err) => return backend_unavailable_response(&err, true),
            };
            if !status.found || status.state == JobState::Exited {
                exited.push(rep.job_id);
                continue;
            }
            let is_ready = status.ready || status.state == JobState::Running;
            live.push((rep, Some(is_ready)));
        }
        state.functions.prune_exited_replicas_best_effort(
            tenant_id,
            name,
            rev.meta.revision,
            &exited,
        );

        let (starting, ready, stopping) = count_replica_states(&live);
        let mut item = JsonObject::new();
        item.insert("revision".into(), JsonValue::from(rev.meta.revision));
        item.insert(
            "current".into(),
            JsonValue::from(rev.meta.revision == entry.current.revision),
        );
        item.insert("desired".into(), JsonValue::from(rev.desired_replicas));
        item.insert("starting".into(), JsonValue::from(starting));
        item.insert("ready".into(), JsonValue::from(ready));
        item.insert("stopping".into(), JsonValue::from(stopping));
        let (accepted, rejected) =
            state
                .functions
                .get_admission_counters(tenant_id, name, rev.meta.revision);
        item.insert("accepted".into(), JsonValue::from(accepted));
        item.insert("rejected".into(), JsonValue::from(rejected));
        match state
            .functions
            .get_last_sample(tenant_id, name, rev.meta.revision)
        {
            Some(s) => {
                item.insert("queued".into(), JsonValue::from(s.queued));
                item.insert("in_flight".into(), JsonValue::from(s.in_flight));
                item.insert(
                    "oldest_queued_age_ms".into(),
                    JsonValue::from(s.oldest_queued_age_ms),
                );
                item.insert(
                    "sampled_at_unix_ms".into(),
                    JsonValue::from(s.sampled_at_unix_ms),
                );
            }
            None => {
                item.insert("queued".into(), JsonValue::Null);
                item.insert("in_flight".into(), JsonValue::Null);
                item.insert("oldest_queued_age_ms".into(), JsonValue::Null);
                item.insert("sampled_at_unix_ms".into(), JsonValue::Null);
            }
        }
        rev_items.push(JsonValue::Object(item));
    }

    let mut obj = JsonObject::new();
    obj.insert("name".into(), JsonValue::from(entry.current.name.as_str()));
    obj.insert("revisions".into(), JsonValue::Array(rev_items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_patch_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_existing_function_tenant(auth, req, state, name) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    if obj.contains_key("name") {
        return bad_request("`name` is immutable and cannot be patched");
    }
    if obj.contains_key("runtime") {
        return bad_request("`runtime` is immutable and cannot be patched");
    }
    if obj.contains_key("tenant_id") {
        return bad_request("`tenant_id` is immutable and cannot be patched");
    }
    if obj.contains_key("queue_object_id") {
        return bad_request("`queue_object_id` is server-assigned and cannot be patched");
    }
    if obj.contains_key("shape_class") {
        return bad_request("`shape_class` is not a supported field");
    }
    if obj.contains_key("cpu_millis") {
        return bad_request("`cpu_millis` is not supported; use `vcpus`");
    }
    if obj.contains_key("memory_mib") {
        return bad_request("`memory_mib` is not supported; use `ram_mib`");
    }
    if obj.contains_key("argv") {
        return bad_request("use `command` instead of `argv`");
    }

    let mut patch = FunctionPoolUpdate::default();

    if let Some(v) = obj.get("image") {
        if v.is_null() {
            patch.image = Some(None);
        } else if let Some(s) = v.as_str() {
            patch.image = Some(Some(s.to_owned()));
        } else {
            return bad_request("`image` must be a string or null");
        }
    }
    if let Some(v) = obj.get("spec_digest") {
        if v.is_null() {
            patch.spec_digest = Some(None);
        } else if let Some(s) = v.as_str() {
            patch.spec_digest = Some(Some(s.to_owned()));
        } else {
            return bad_request("`spec_digest` must be a string or null");
        }
    }
    if let Some(v) = get_non_null(&obj, "expected_revision") {
        let Some(n) = v.as_u64() else {
            return bad_request("`expected_revision` must be a non-negative integer");
        };
        patch.expected_revision = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "vcpus") {
        match crate::constraints::parse_vcpu_millis(v, "vcpus") {
            Ok(n) => patch.cpu_millis = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "ram_mib") {
        match parse_json_u32(v, "ram_mib") {
            Ok(n) => patch.memory_mib = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "tier") {
        let Some(s) = v.as_str() else {
            return bad_request("`tier` must be a string");
        };
        match parse_job_tier(s) {
            Ok(t) => patch.tier = Some(t),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "target_concurrency") {
        match parse_json_u32(v, "target_concurrency") {
            Ok(n) => patch.target_concurrency = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "max_concurrency") {
        match parse_json_u32(v, "max_concurrency") {
            Ok(n) => patch.max_concurrency = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "min_replicas") {
        match parse_json_u32(v, "min_replicas") {
            Ok(n) => patch.min_replicas = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "max_replicas") {
        match parse_json_u32(v, "max_replicas") {
            Ok(n) => patch.max_replicas = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "buffer_replicas") {
        match parse_json_u32(v, "buffer_replicas") {
            Ok(n) => patch.buffer_replicas = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "scaleup_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaleup_window_ms` must be a non-negative integer");
        };
        patch.scaleup_window_ms = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "scaledown_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaledown_window_ms` must be a non-negative integer");
        };
        patch.scaledown_window_ms = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "stale_after_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`stale_after_ms` must be a positive integer");
        };
        patch.stale_after_ms = Some(n);
    }
    if let Some(v) = obj.get("queue_age_target_ms") {
        if v.is_null() {
            patch.queue_age_target_ms = Some(None);
        } else if let Some(n) = v.as_u64() {
            patch.queue_age_target_ms = Some(Some(n));
        } else {
            return bad_request("`queue_age_target_ms` must be a positive integer or null");
        }
    }
    if let Some(v) = obj.get("max_queued") {
        if v.is_null() {
            patch.max_queued = Some(None);
        } else if let Some(n) = v.as_u64() {
            patch.max_queued = Some(Some(n));
        } else {
            return bad_request("`max_queued` must be a positive integer or null");
        }
    }
    if let Some(v) = get_non_null(&obj, "init_snapshot") {
        let Some(b) = v.as_bool() else {
            return bad_request("`init_snapshot` must be a boolean");
        };
        patch.init_snapshot = Some(b);
    }
    if let Some(v) = obj.get("init_snapshot_id") {
        if v.is_null() {
            patch.init_snapshot_id = Some(None);
        } else if let Some(s) = v.as_str() {
            patch.init_snapshot_id = Some(Some(s.to_owned()));
        } else {
            return bad_request("`init_snapshot_id` must be a string or null");
        }
    }
    if let Some(v) = obj.get("base_snapshot_id") {
        if v.is_null() {
            patch.base_snapshot_id = Some(None);
        } else if let Some(s) = v.as_str() {
            patch.base_snapshot_id = Some(Some(s.to_owned()));
        } else {
            return bad_request("`base_snapshot_id` must be a string or null");
        }
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let has_inline_fields = obj.contains_key("command") || obj.contains_key("env");
    if !has_inline_fields {
        if let Err(resp) = resolve_intents(state, tenant_id, name) {
            return resp;
        }
        return match state.functions.update_entry(tenant_id, name, patch) {
            Ok(updated) => HttpResponse::json(200, "OK", &entry_to_json(&updated)),
            Err(err) => map_store_error(err),
        };
    }

    // Inline spec composition embeds `RVISOR_FUNCTION_QUEUE=fn/<name>/rev/<next_rev>`.
    // Compose and put inside the CAS loop so a concurrent revision bump on another API
    // replica recomposes against the exact winning revision instead of baking a stale queue name.
    run_handler_cas_loop(
        state,
        tenant_id,
        name,
        "exhausted compare-and-set retries updating function pool",
        |loaded| {
            let next_revision = loaded.entry.highest_revision.saturating_add(1);
            let patch_queue_name = function_queue_name(name, next_revision);
            let mut attempt_patch = patch.clone();
            let inline_spec =
                match compose_inline_spec(&obj, auth, tenant_id, &patch_queue_name, state)? {
                    Some((spec, digest)) => {
                        attempt_patch.spec_digest = Some(Some(digest));
                        Some(spec)
                    }
                    None => None,
                };
            let mut candidate = apply_update_to_entry(&loaded.entry, &attempt_patch, None)
                .map_err(map_store_error)?;
            if let Some(spec) = &inline_spec
                && let Some(specs) = &state.spec_store
                && let Err(err) = specs.put(spec)
            {
                return Err(spec_store_unavailable(&err, true));
            }
            if candidate.current.revision != loaded.entry.current.revision {
                match state.functions.provision_revision_queue(
                    tenant_id,
                    name,
                    candidate.current.revision,
                ) {
                    Ok(Some(qid)) => {
                        candidate.current.queue_object_id = qid;
                        if let Some(rev) = candidate.revisions.get_mut(&candidate.current.revision)
                        {
                            rev.meta.queue_object_id = qid;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => return Err(map_store_error(err)),
                }
            }
            if matches!(
                try_cas_step(state, tenant_id, name, &loaded.raw, Some(&candidate))?,
                StepCas::Mismatch(_)
            ) {
                return Ok(HandlerStep::RetryCas);
            }
            Ok(HandlerStep::Done(HttpResponse::json(
                200,
                "OK",
                &entry_to_json(&candidate),
            )))
        },
    )
}

fn handle_set_init_snapshot(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_existing_function_tenant(auth, req, state, name) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let mut patch = FunctionPoolUpdate::default();
    let Some(v) = obj.get("init_snapshot_id") else {
        return bad_request("`init_snapshot_id` is required (string or null)");
    };
    if v.is_null() {
        patch.init_snapshot_id = Some(None);
    } else if let Some(s) = v.as_str() {
        patch.init_snapshot_id = Some(Some(s.to_owned()));
    } else {
        return bad_request("`init_snapshot_id` must be a string or null");
    }

    if let Some(v) = get_non_null(&obj, "init_snapshot") {
        let Some(b) = v.as_bool() else {
            return bad_request("`init_snapshot` must be a boolean");
        };
        patch.init_snapshot = Some(b);
    }
    if let Some(v) = obj.get("base_snapshot_id") {
        if v.is_null() {
            patch.base_snapshot_id = Some(None);
        } else if let Some(s) = v.as_str() {
            patch.base_snapshot_id = Some(Some(s.to_owned()));
        } else {
            return bad_request("`base_snapshot_id` must be a string or null");
        }
    }
    if let Some(v) = get_non_null(&obj, "expected_revision") {
        let Some(n) = v.as_u64() else {
            return bad_request("`expected_revision` must be a non-negative integer");
        };
        patch.expected_revision = Some(n);
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = resolve_intents(state, tenant_id, name) {
        return resp;
    }
    match state.functions.update_entry(tenant_id, name, patch) {
        Ok(updated) => HttpResponse::json(200, "OK", &entry_to_json(&updated)),
        Err(err) => map_store_error(err),
    }
}

fn handle_rollback_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    if let Err(resp) = parse_idempotency_key_header(req) {
        return resp;
    }
    let tenant_id = match resolve_existing_function_tenant(auth, req, state, name) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let Some(revision) = get_non_null(&obj, "revision").and_then(JsonValue::as_u64) else {
        return bad_request("`revision` is required and must be >= 1");
    };
    if revision == 0 {
        return bad_request("`revision` must be >= 1");
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut skipped_slots: u32 = 0;

    run_handler_cas_loop(
        state,
        tenant_id,
        name,
        "exhausted compare-and-set retries rolling back function",
        |loaded| {
            let entry = &loaded.entry;
            let Some(stored_rev) = entry.revisions.get(&revision) else {
                return Err(not_found("function revision not found"));
            };
            if entry.current.revision == revision {
                return Ok(HandlerStep::Done(HttpResponse::json(
                    200,
                    "OK",
                    &entry_to_json(entry),
                )));
            }

            let mut pruned_replicas: Option<Vec<TrackedReplica>> = None;
            if entry.current.min_replicas > 0 {
                let (spec_digest, manifest_digest) =
                    resolve_revision_spawn_digests(state, &entry.current, &stored_rev.meta)?;
                let (live, exited) = query_live_replicas(state, &stored_rev.replicas)?;
                let active_count = live.iter().filter(|(r, _)| !r.stopping).count() as u32;
                if entry.current.min_replicas > active_count {
                    let min_replicas = entry.current.min_replicas;
                    let target_desired = stored_rev.desired_replicas.max(min_replicas);
                    let needed = (min_replicas - active_count) as usize;
                    let Some(outcome) = reserve_and_spawn_slots(
                        state,
                        tenant_id,
                        name,
                        revision,
                        &loaded,
                        live.iter().map(|(r, _)| *r).collect(),
                        target_desired,
                        true,
                        needed,
                        spec_digest,
                        manifest_digest,
                        &mut skipped_slots,
                        |done_entry, active_after| {
                            if active_after >= min_replicas {
                                apply_rollback_to_entry(done_entry, revision)
                                    .map(Some)
                                    .map_err(map_store_error)
                            } else {
                                Ok(None)
                            }
                        },
                    )?
                    else {
                        return Ok(HandlerStep::RetryCas);
                    };
                    if outcome.finished {
                        return Ok(HandlerStep::Done(HttpResponse::json(
                            200,
                            "OK",
                            &entry_to_json(&outcome.entry),
                        )));
                    }
                    return Ok(HandlerStep::Continue);
                }
                if !exited.is_empty() {
                    pruned_replicas = Some(live.iter().map(|(r, _)| *r).collect());
                }
            }

            let mut base = entry.clone();
            if let Some(kept) = pruned_replicas
                && let Some(rev_mut) = base.revisions.get_mut(&revision)
            {
                rev_mut.replicas = kept;
            }
            let candidate = apply_rollback_to_entry(&base, revision).map_err(map_store_error)?;
            if matches!(
                try_cas_step(state, tenant_id, name, &loaded.raw, Some(&candidate))?,
                StepCas::Mismatch(_)
            ) {
                return Ok(HandlerStep::RetryCas);
            }
            Ok(HandlerStep::Done(HttpResponse::json(
                200,
                "OK",
                &entry_to_json(&candidate),
            )))
        },
    )
}

fn handle_retire_revision(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
    rev_str: &str,
) -> HttpResponse {
    let tenant_id = match resolve_existing_function_tenant(auth, req, state, name) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    if !rev_str.bytes().all(|b| b.is_ascii_digit()) {
        return bad_request(&format!("invalid revision `{rev_str}`"));
    }
    let Ok(revision) = rev_str.parse::<u64>() else {
        return bad_request(&format!("invalid revision `{rev_str}`"));
    };
    if revision == 0 {
        return bad_request("`revision` must be >= 1");
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut cas_conflicts = 0usize;
    loop {
        let fresh = match state.functions.load_entry_fresh(tenant_id, name) {
            Ok(Some(l)) => l,
            Ok(None) => return not_found("function pool not found"),
            Err(err) => return map_store_error(err),
        };
        // Check on the freshly loaded entry before any effect (resolve, terminate, or CAS).
        if fresh.entry.current.revision == revision {
            return bad_request(&format!("cannot retire current revision {revision}"));
        }
        if !fresh.entry.revisions.contains_key(&revision) {
            return not_found("function revision not found");
        }

        let loaded = if fresh.entry.has_unresolved_intents() {
            match resolve_intents(state, tenant_id, name) {
                Ok(Some(l)) => l,
                Ok(None) => return not_found("function pool not found"),
                Err(resp) => return resp,
            }
        } else {
            fresh
        };

        let entry = &loaded.entry;
        if entry.current.revision == revision {
            return bad_request(&format!("cannot retire current revision {revision}"));
        }
        let Some(stored_rev) = entry.revisions.get(&revision) else {
            return not_found("function revision not found");
        };

        let (expected_raw, base_entry) = if stored_rev.replicas.iter().any(|r| !r.stopping) {
            // Step (a): mark every replica on this revision `stopping` with desired 0 before terminating.
            let mut intent_entry = entry.clone();
            if let Some(rev_mut) = intent_entry.revisions.get_mut(&revision) {
                rev_mut.desired_replicas = 0;
                for rep in &mut rev_mut.replicas {
                    if !rep.stopping {
                        rep.stopping = true;
                        rep.terminate_delivered = false;
                    }
                }
            }
            let intent_raw =
                match try_cas_step(state, tenant_id, name, &loaded.raw, Some(&intent_entry)) {
                    Ok(StepCas::Ok(Some(raw))) => raw,
                    Ok(StepCas::Ok(None)) => unreachable!(),
                    Ok(StepCas::Mismatch(_)) => {
                        cas_conflicts += 1;
                        if cas_conflicts > MAX_FUNCTION_CAS_RETRIES {
                            return store_conflict_response(
                                "exhausted compare-and-set retries retiring revision",
                            );
                        }
                        continue;
                    }
                    Err(resp) => return resp,
                };

            // Step (b): terminate all undelivered stopping replicas newest-first.
            let mut progress_entry = intent_entry.clone();
            if let Some(rev_mut) = progress_entry.revisions.get_mut(&revision)
                && let Some(err_resp) = terminate_stopping_replicas_in_rev(state, rev_mut, auth)
            {
                if progress_entry != intent_entry {
                    let _ = state.functions.cas_entry(
                        tenant_id,
                        name,
                        Some(&intent_raw),
                        Some(&progress_entry),
                    );
                }
                return err_resp;
            }
            (intent_raw, intent_entry)
        } else {
            (loaded.raw, loaded.entry)
        };

        // Step (c): remove the revision against an entry with no pending slots or unhandled replicas.
        let candidate = match apply_retire_to_entry(&base_entry, revision) {
            Ok(c) => c,
            Err(err) => return map_store_error(err),
        };
        match try_cas_step(state, tenant_id, name, &expected_raw, Some(&candidate)) {
            Ok(StepCas::Ok(_)) => {}
            Ok(StepCas::Mismatch(_)) => {
                cas_conflicts += 1;
                if cas_conflicts > MAX_FUNCTION_CAS_RETRIES {
                    return store_conflict_response(
                        "exhausted compare-and-set retries retiring revision",
                    );
                }
                continue;
            }
            Err(resp) => return resp,
        }
        state
            .functions
            .remove_last_sample(tenant_id, name, revision);
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(true));
        obj.insert("name".into(), JsonValue::from(name));
        obj.insert("revision".into(), JsonValue::from(revision));
        return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
    }
}

pub(super) fn map_store_error(err: FunctionPoolError) -> HttpResponse {
    match err {
        FunctionPoolError::NotFound => not_found("function pool not found"),
        FunctionPoolError::InvalidInput(msg) => bad_request(&msg),
        err @ FunctionPoolError::AlreadyExists { .. } => {
            HttpResponse::error(true, 409, "Conflict", "already_exists", &err.to_string())
        }
        err @ FunctionPoolError::RevisionConflict { .. } => {
            HttpResponse::error(true, 409, "Conflict", "revision_conflict", &err.to_string())
        }
        FunctionPoolError::Unavailable(_) => {
            store_unavailable_response("function store temporarily unavailable")
        }
        FunctionPoolError::Conflict(_) => store_conflict_response("concurrent modification; retry"),
        FunctionPoolError::Internal(_) => internal_error_response("internal server error"),
    }
}

fn handle_delete_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_existing_function_tenant(auth, req, state, name) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    run_handler_cas_loop(
        state,
        tenant_id,
        name,
        "exhausted compare-and-set retries deleting function",
        |loaded| {
            let entry = &loaded.entry;
            let needs_stop = entry
                .revisions
                .values()
                .any(|rev| rev.replicas.iter().any(|r| !r.stopping));
            let expected_raw = if needs_stop {
                // Step (a): set every revision's desired to 0 and mark every replica `stopping`.
                let mut intent_entry = entry.clone();
                for rev_mut in intent_entry.revisions.values_mut() {
                    rev_mut.desired_replicas = 0;
                    for rep in &mut rev_mut.replicas {
                        if !rep.stopping {
                            rep.stopping = true;
                            rep.terminate_delivered = false;
                        }
                    }
                }
                let StepCas::Ok(Some(intent_raw)) =
                    try_cas_step(state, tenant_id, name, &loaded.raw, Some(&intent_entry))?
                else {
                    return Ok(HandlerStep::RetryCas);
                };

                // Step (b): terminate all undelivered stopping replicas newest-first.
                let mut progress_entry = intent_entry.clone();
                for rev_mut in progress_entry.revisions.values_mut() {
                    if let Some(err_resp) = terminate_stopping_replicas_in_rev(state, rev_mut, auth)
                    {
                        if progress_entry != intent_entry {
                            let _ = state.functions.cas_entry(
                                tenant_id,
                                name,
                                Some(&intent_raw),
                                Some(&progress_entry),
                            );
                        }
                        return Err(err_resp);
                    }
                }
                intent_raw
            } else {
                loaded.raw
            };

            // Step (c): delete the entry against an entry with no pending slots or unhandled replicas.
            let func_id = function_id(tenant_id, name, &entry.slot_seed);
            if matches!(
                try_cas_step(state, tenant_id, name, &expected_raw, None)?,
                StepCas::Mismatch(_)
            ) {
                return Ok(HandlerStep::RetryCas);
            }
            state.functions.remove_all_last_samples(tenant_id, name);
            Ok(HandlerStep::Done(deleted_response(&func_id)))
        },
    )
}
