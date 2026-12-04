use rvisor_protocol::{JobRuntime, JobTier, TenantId};

use crate::http::{HttpRequest, HttpResponse, trim_ascii_ows};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::routes::{
    ApiState, DEFAULT_TENANT_ID, get_non_null, now_unix_ms, parse_job_id, parse_json_u32,
};
use crate::routes::{parse_json_body_object, require_authenticated};
use crate::tenancy::AuthIdentity;

use super::json_codec::{
    bad_request, cross_tenant_forbidden, workflow_def_to_json, workflow_error_response,
    workflow_not_found, workflow_run_to_json, workflow_step_to_json,
};
use super::model::{
    CreateWorkflowInput, DEFAULT_WORKFLOW_MAX_RETRIES, DEFAULT_WORKFLOW_TIMEOUT_MS,
    MAX_SMALL_TOKEN_LEN, MAX_STEPS_PER_RUN, PatchWorkflowInput, StepCheckpointInput,
    WorkflowStepStatus,
};
use super::validate::{
    parse_complete_run, parse_workflow_runtime, parse_workflow_tier, validate_description,
    validate_entry_function, validate_idempotency_key, validate_output_digest, validate_step_error,
    validate_step_key, validate_workflow_name,
};

pub(crate) fn dispatch_workflows(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if req.path == "/v1/workflows" {
        return match req.method.as_str() {
            "POST" => handle_create_workflow(req, auth, state),
            "GET" | "HEAD" => handle_list_workflows(req, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST",
            )
            .with_header("Allow", "GET, HEAD, POST"),
        };
    }

    let Some(rest) = req.path.strip_prefix("/v1/workflows/") else {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    };
    if rest.is_empty() {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    }

    let segments: Vec<&str> = rest.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    }

    match segments.as_slice() {
        [name] => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_workflow(req, name, auth, state),
            "PATCH" => handle_patch_workflow(req, name, auth, state),
            "DELETE" => handle_delete_workflow(req, name, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, PATCH, DELETE",
            )
            .with_header("Allow", "GET, HEAD, PATCH, DELETE"),
        },
        [name, "runs"] => match req.method.as_str() {
            "POST" => handle_start_run(req, name, auth, state),
            "GET" | "HEAD" => handle_list_runs(req, name, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST",
            )
            .with_header("Allow", "GET, HEAD, POST"),
        },
        [name, "runs", run_id] => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_run(req, name, run_id, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: GET",
            )
            .with_header("Allow", "GET, HEAD"),
        },
        [name, "runs", run_id, "cancel"] => match req.method.as_str() {
            "POST" => handle_cancel_run(req, name, run_id, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            )
            .with_header("Allow", "POST"),
        },
        [name, "runs", run_id, "runner"] => match req.method.as_str() {
            "POST" => handle_claim_runner(req, name, run_id, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            )
            .with_header("Allow", "POST"),
        },
        [name, "runs", run_id, "steps", step_key] => match req.method.as_str() {
            "POST" => handle_record_step(req, name, run_id, step_key, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            )
            .with_header("Allow", "POST"),
        },
        _ => HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route"),
    }
}

/// Dispatch admin-only `GET /v1/internal/workflows` discovery endpoint.
///
/// Caller (`dispatch_internal_admin`) has already enforced `AuthIdentity::Admin`.
pub(crate) fn dispatch_internal_workflows(req: &HttpRequest, state: &ApiState) -> HttpResponse {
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

    let filter = match parse_query_tenant_id(req) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let defs = state.workflows.list_workflows(filter);
    let items: Vec<JsonValue> = defs.iter().map(workflow_def_to_json).collect();
    let mut obj = JsonObject::new();
    obj.insert("workflows".into(), JsonValue::Array(items));
    obj.insert("count".into(), JsonValue::from(defs.len() as u64));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_create_workflow(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    let Some(name) = get_non_null(&obj, "name").and_then(JsonValue::as_str) else {
        return bad_request("missing or non-string required field `name`");
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }

    let description = match get_non_null(&obj, "description") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`description` must be a string");
            };
            if let Err(err) = validate_description(s) {
                return workflow_error_response(err);
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let entry_function = match get_non_null(&obj, "entry_function") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`entry_function` must be a string");
            };
            if let Err(err) = validate_entry_function(s) {
                return workflow_error_response(err);
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let steps = match parse_steps_array(get_non_null(&obj, "steps")) {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let max_retries = match get_non_null(&obj, "max_retries") {
        Some(v) => match parse_json_u32(v, "max_retries") {
            Ok(n) => n,
            Err(msg) => return bad_request(&msg),
        },
        None => DEFAULT_WORKFLOW_MAX_RETRIES,
    };

    let timeout_ms = match get_non_null(&obj, "timeout_ms") {
        Some(v) => match v.as_u64() {
            Some(n) => n,
            None => return bad_request("`timeout_ms` must be an unsigned integer"),
        },
        None => DEFAULT_WORKFLOW_TIMEOUT_MS,
    };

    let enabled = match get_non_null(&obj, "enabled") {
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => return bad_request("`enabled` must be a boolean"),
        },
        None => true,
    };

    let tier = match get_non_null(&obj, "tier") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`tier` must be a string");
            };
            match parse_workflow_tier(s) {
                Ok(t) => t,
                Err(msg) => return bad_request(&msg),
            }
        }
        None => JobTier::OnDemand,
    };

    let runtime = match get_non_null(&obj, "runtime") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`runtime` must be a string");
            };
            match parse_workflow_runtime(s) {
                Ok(r) => r,
                Err(msg) => return bad_request(&msg),
            }
        }
        None => JobRuntime::Rvisor,
    };

    if runtime == JobRuntime::Bare && !matches!(auth, AuthIdentity::Admin) {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "only admin may create workflows with runtime=bare",
        );
    }

    let input = CreateWorkflowInput {
        name: name.to_owned(),
        description,
        entry_function,
        steps,
        max_retries,
        timeout_ms,
        enabled,
        tier,
        runtime,
    };

    match state
        .workflows
        .create_workflow(tenant_id, input, now_unix_ms())
    {
        Ok(def) => HttpResponse::json(201, "Created", &workflow_def_to_json(&def)),
        Err(err) => workflow_error_response(err),
    }
}

fn handle_list_workflows(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let query_tid = match parse_query_tenant_id(req) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    let filter = match auth {
        AuthIdentity::Tenant(tid) => {
            if let Some(req_tid) = query_tid
                && req_tid != tid
            {
                return cross_tenant_forbidden();
            }
            Some(tid)
        }
        AuthIdentity::Admin => query_tid,
        AuthIdentity::Unauthenticated => {
            return HttpResponse::error(
                true,
                401,
                "Unauthorized",
                "unauthorized",
                "missing or invalid Authorization: Bearer <key>",
            )
            .with_header("WWW-Authenticate", "Bearer");
        }
    };

    let defs = state.workflows.list_workflows(filter);
    let items: Vec<JsonValue> = defs.iter().map(workflow_def_to_json).collect();
    let mut obj = JsonObject::new();
    obj.insert("workflows".into(), JsonValue::Array(items));
    obj.insert("count".into(), JsonValue::from(defs.len() as u64));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_get_workflow(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant(auth, req, None) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }
    match state.workflows.get_workflow(tenant_id, name) {
        Some(def) => HttpResponse::json(200, "OK", &workflow_def_to_json(&def)),
        None => workflow_not_found(name),
    }
}

fn handle_patch_workflow(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }

    if obj.contains_key("name") {
        return bad_request("workflow `name` is immutable");
    }

    let mut patch = PatchWorkflowInput::default();

    if let Some(v) = obj.get("description") {
        if v.is_null() {
            patch.description = Some(None);
        } else {
            let Some(s) = v.as_str() else {
                return bad_request("`description` must be a string or null");
            };
            if let Err(err) = validate_description(s) {
                return workflow_error_response(err);
            }
            patch.description = Some(Some(s.to_owned()));
        }
    }

    if let Some(v) = obj.get("entry_function") {
        if v.is_null() {
            patch.entry_function = Some(None);
        } else {
            let Some(s) = v.as_str() else {
                return bad_request("`entry_function` must be a string or null");
            };
            if let Err(err) = validate_entry_function(s) {
                return workflow_error_response(err);
            }
            patch.entry_function = Some(Some(s.to_owned()));
        }
    }

    if let Some(v) = get_non_null(&obj, "steps") {
        match parse_steps_array(Some(v)) {
            Ok(s) => patch.steps = Some(s),
            Err(resp) => return resp,
        }
    }

    if let Some(v) = get_non_null(&obj, "max_retries") {
        match parse_json_u32(v, "max_retries") {
            Ok(n) => patch.max_retries = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }

    if let Some(v) = get_non_null(&obj, "timeout_ms") {
        match v.as_u64() {
            Some(n) => patch.timeout_ms = Some(n),
            None => return bad_request("`timeout_ms` must be an unsigned integer"),
        }
    }

    if let Some(v) = get_non_null(&obj, "enabled") {
        match v.as_bool() {
            Some(b) => patch.enabled = Some(b),
            None => return bad_request("`enabled` must be a boolean"),
        }
    }

    if let Some(v) = get_non_null(&obj, "tier") {
        let Some(s) = v.as_str() else {
            return bad_request("`tier` must be a string");
        };
        match parse_workflow_tier(s) {
            Ok(t) => patch.tier = Some(t),
            Err(msg) => return bad_request(&msg),
        }
    }

    if let Some(v) = get_non_null(&obj, "runtime") {
        let Some(s) = v.as_str() else {
            return bad_request("`runtime` must be a string");
        };
        let rt = match parse_workflow_runtime(s) {
            Ok(r) => r,
            Err(msg) => return bad_request(&msg),
        };
        if rt == JobRuntime::Bare && !matches!(auth, AuthIdentity::Admin) {
            return HttpResponse::error(
                true,
                403,
                "Forbidden",
                "forbidden",
                "only admin may configure runtime=bare",
            );
        }
        patch.runtime = Some(rt);
    }

    match state
        .workflows
        .patch_workflow(tenant_id, name, patch, now_unix_ms())
    {
        Ok(def) => HttpResponse::json(200, "OK", &workflow_def_to_json(&def)),
        Err(err) => workflow_error_response(err),
    }
}

fn handle_delete_workflow(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant(auth, req, None) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }

    match state
        .workflows
        .delete_workflow(tenant_id, name, now_unix_ms())
    {
        Ok(cancelled_runs) => {
            let mut obj = JsonObject::new();
            obj.insert("deleted".into(), JsonValue::Bool(true));
            obj.insert("tenant_id".into(), JsonValue::from(tenant_id));
            obj.insert("name".into(), JsonValue::from(name));
            obj.insert(
                "cancelled_runs".into(),
                JsonValue::from(cancelled_runs as u64),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        Err(err) => workflow_error_response(err),
    }
}

fn handle_start_run(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_optional_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }

    let body_idem = match get_non_null(&obj, "idempotency_key") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`idempotency_key` must be a string");
            };
            if let Err(err) = validate_idempotency_key(s) {
                return workflow_error_response(err);
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let mut hdr_idem: Option<String> = None;
    for raw in req.headers_named("idempotency-key") {
        let trimmed = trim_ascii_ows(raw);
        if trimmed.is_empty() {
            continue;
        }
        if let Err(err) = validate_idempotency_key(trimmed) {
            return workflow_error_response(err);
        }
        if let Some(ref existing) = hdr_idem {
            if existing != trimmed {
                return bad_request("conflicting `Idempotency-Key` headers");
            }
        } else {
            hdr_idem = Some(trimmed.to_owned());
        }
    }

    let idempotency_key = match (body_idem, hdr_idem) {
        (Some(b), Some(h)) if b != h => {
            return bad_request("conflicting `idempotency_key` in body and header");
        }
        (Some(b), _) => Some(b),
        (None, Some(h)) => Some(h),
        (None, None) => None,
    };

    match state
        .workflows
        .start_run(tenant_id, name, idempotency_key, now_unix_ms())
    {
        Ok((run, created)) => {
            let (status, reason) = if created {
                (201, "Created")
            } else {
                (200, "OK")
            };
            HttpResponse::json(status, reason, &workflow_run_to_json(&run))
        }
        Err(err) => workflow_error_response(err),
    }
}

fn handle_list_runs(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant(auth, req, None) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }

    match state.workflows.list_runs(tenant_id, name) {
        Ok(runs) => {
            let items: Vec<JsonValue> = runs.iter().map(workflow_run_to_json).collect();
            let mut obj = JsonObject::new();
            obj.insert("runs".into(), JsonValue::Array(items));
            obj.insert("count".into(), JsonValue::from(runs.len() as u64));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        Err(err) => workflow_error_response(err),
    }
}

fn handle_get_run(
    req: &HttpRequest,
    name: &str,
    run_id: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant(auth, req, None) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    match state.workflows.get_run(tenant_id, name, run_id) {
        Ok(run) => HttpResponse::json(200, "OK", &workflow_run_to_json(&run)),
        Err(err) => workflow_error_response(err),
    }
}

fn handle_cancel_run(
    req: &HttpRequest,
    name: &str,
    run_id: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_optional_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    match state
        .workflows
        .cancel_run(tenant_id, name, run_id, now_unix_ms())
    {
        Ok(run) => HttpResponse::json(200, "OK", &workflow_run_to_json(&run)),
        Err(err) => workflow_error_response(err),
    }
}

fn handle_claim_runner(
    req: &HttpRequest,
    name: &str,
    run_id: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let job_id = match get_non_null(&obj, "job_id").and_then(JsonValue::as_str) {
        Some(raw) => match parse_job_id(raw) {
            Ok(id) => id,
            Err(msg) => return bad_request(&msg),
        },
        None => return bad_request("missing or non-string required field `job_id`"),
    };
    let attempt = match get_non_null(&obj, "attempt").map(|v| parse_json_u32(v, "attempt")) {
        Some(Ok(0)) => return bad_request("`attempt` must be >= 1"),
        Some(Ok(n)) => n,
        Some(Err(msg)) => return bad_request(&msg),
        None => return bad_request("missing required field `attempt`"),
    };

    match state
        .workflows
        .claim_runner(tenant_id, name, run_id, job_id, attempt, now_unix_ms())
    {
        Ok(run) => HttpResponse::json(200, "OK", &workflow_run_to_json(&run)),
        Err(err) => workflow_error_response(err),
    }
}

fn handle_record_step(
    req: &HttpRequest,
    name: &str,
    run_id: &str,
    step_key: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    let Some(status_raw) = get_non_null(&obj, "status").and_then(JsonValue::as_str) else {
        return bad_request("missing or non-string required field `status`");
    };
    let status = match WorkflowStepStatus::parse(status_raw) {
        Ok(s) => s,
        Err(msg) => return bad_request(&msg),
    };

    let output_digest = match get_non_null(&obj, "output_digest") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`output_digest` must be a 64-char hex string");
            };
            if let Err(err) = validate_output_digest(s) {
                return workflow_error_response(err);
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let error = match get_non_null(&obj, "error") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`error` must be a string");
            };
            if let Err(err) = validate_step_error(s) {
                return workflow_error_response(err);
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let attempt = match get_non_null(&obj, "attempt") {
        Some(v) => match parse_json_u32(v, "attempt") {
            Ok(0) => return bad_request("`attempt` must be >= 1"),
            Ok(n) => Some(n),
            Err(msg) => return bad_request(&msg),
        },
        None => None,
    };

    let complete_run = match get_non_null(&obj, "complete_run") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`complete_run` must be a string (`succeeded` or `failed`)");
            };
            match parse_complete_run(s) {
                Ok(st) => Some(st),
                Err(msg) => return bad_request(&msg),
            }
        }
        None => None,
    };

    let job_id = match get_non_null(&obj, "job_id") {
        Some(v) => match v.as_str().map(parse_job_id) {
            Some(Ok(id)) => Some(id),
            Some(Err(msg)) => return bad_request(&msg),
            None => return bad_request("`job_id` must be a job id string"),
        },
        None => None,
    };

    let input = StepCheckpointInput {
        status,
        output_digest,
        error,
        attempt,
        complete_run,
        job_id,
    };

    match state
        .workflows
        .record_step(tenant_id, name, run_id, step_key, input, now_unix_ms())
    {
        Ok((run, step)) => {
            let mut resp = JsonObject::new();
            resp.insert("run_id".into(), JsonValue::from(run.run_id));
            resp.insert("tenant_id".into(), JsonValue::from(run.tenant_id));
            resp.insert("workflow_name".into(), JsonValue::from(run.workflow_name));
            resp.insert("run_status".into(), JsonValue::from(run.status.as_str()));
            if let Some(ts) = run.completed_at_unix_ms {
                resp.insert("completed_at_unix_ms".into(), JsonValue::from(ts));
            }
            resp.insert("step".into(), workflow_step_to_json(&step));
            HttpResponse::json(200, "OK", &JsonValue::Object(resp))
        }
        Err(err) => workflow_error_response(err),
    }
}

// ============================================================================
// 4. Tenant Resolution, Parsing & JSON Serialization Helpers
// ============================================================================

fn parse_query_tenant_id(req: &HttpRequest) -> Result<Option<TenantId>, HttpResponse> {
    let Some(raw) = req.query_param("tenant_id") else {
        return Ok(None);
    };
    if raw.len() > MAX_SMALL_TOKEN_LEN {
        return Err(bad_request("`tenant_id` query parameter is too long"));
    }
    let tid = raw
        .trim()
        .parse::<u64>()
        .map_err(|_| bad_request(&format!("invalid `tenant_id` query parameter `{raw}`")))?;
    if tid == 0 {
        return Err(bad_request("`tenant_id` must be non-zero"));
    }
    Ok(Some(tid))
}

fn parse_body_tenant_id(obj: &JsonObject) -> Result<Option<TenantId>, HttpResponse> {
    let Some(v) = get_non_null(obj, "tenant_id") else {
        return Ok(None);
    };
    let Some(tid) = v.as_u64() else {
        return Err(bad_request("`tenant_id` must be an unsigned integer"));
    };
    if tid == 0 {
        return Err(bad_request("`tenant_id` must be non-zero"));
    }
    Ok(Some(tid))
}

fn resolve_tenant(
    auth: AuthIdentity,
    req: &HttpRequest,
    body_tid: Option<TenantId>,
) -> Result<TenantId, HttpResponse> {
    let query_tid = parse_query_tenant_id(req)?;
    if let (Some(b), Some(q)) = (body_tid, query_tid)
        && b != q
    {
        return Err(bad_request(
            "conflicting `tenant_id` in query string and request body",
        ));
    }
    let requested = body_tid.or(query_tid);
    match auth {
        AuthIdentity::Tenant(tid) => {
            if let Some(req_tid) = requested
                && req_tid != tid
            {
                return Err(cross_tenant_forbidden());
            }
            Ok(tid)
        }
        AuthIdentity::Admin => Ok(requested.unwrap_or(DEFAULT_TENANT_ID)),
        AuthIdentity::Unauthenticated => Err(HttpResponse::error(
            true,
            401,
            "Unauthorized",
            "unauthorized",
            "missing or invalid Authorization: Bearer <key>",
        )
        .with_header("WWW-Authenticate", "Bearer")),
    }
}

fn parse_optional_json_body_object(req: &HttpRequest) -> Result<JsonObject, String> {
    let body_str = std::str::from_utf8(&req.body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();
    if body_str.is_empty() {
        return Ok(JsonObject::new());
    }
    let val = parse_json(body_str).map_err(|e| format!("invalid JSON: {e}"))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| "request body must be a JSON object".to_owned())
}

fn parse_steps_array(val: Option<&JsonValue>) -> Result<Vec<String>, HttpResponse> {
    let Some(v) = val else {
        return Ok(Vec::new());
    };
    let Some(arr) = v.as_array() else {
        return Err(bad_request(
            "`steps` must be a JSON array of step key strings",
        ));
    };
    if arr.len() > MAX_STEPS_PER_RUN {
        return Err(bad_request(&format!(
            "`steps` exceeds maximum of {MAX_STEPS_PER_RUN} entries"
        )));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(bad_request("every entry in `steps` must be a string"));
        };
        if let Err(err) = validate_step_key(s) {
            return Err(workflow_error_response(err));
        }
        out.push(s.to_owned());
    }
    Ok(out)
}
