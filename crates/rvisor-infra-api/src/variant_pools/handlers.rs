use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{
    ApiState, deleted_response, get_non_null, parse_json_body_object, require_authenticated,
    resolve_tenant_context,
};
use crate::tenancy::AuthIdentity;

use super::json_codec::{
    parse_template_json, parse_variant_pool_json, template_to_json, variant_pool_to_json,
};
use super::model::VariantPoolError;

/// Dispatch authenticated `/v1/server-templates` and `/v1/server-templates/<name>*` routes.
pub(crate) fn dispatch_server_templates(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if req.path == "/v1/server-templates" {
        return match req.method.as_str() {
            "POST" => handle_create_template(req, auth, state),
            "GET" | "HEAD" => handle_list_templates(req, auth, state),
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, POST",
                "supported methods: GET, HEAD, POST",
            ),
        };
    }

    let Some(rest) = req.path.strip_prefix("/v1/server-templates/") else {
        return not_found("unknown route");
    };
    if rest.is_empty() {
        return not_found("unknown server template path");
    }
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return not_found("unknown server template path");
    }

    match segments.as_slice() {
        [name] => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_template(req, auth, state, name),
            "PUT" => handle_upsert_template(req, auth, state, name),
            "DELETE" => handle_delete_template(req, auth, state, name),
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, PUT, DELETE",
                "supported methods: GET, HEAD, PUT, DELETE",
            ),
        },
        [name, "pools"] => match req.method.as_str() {
            "GET" | "HEAD" => handle_list_variant_pools(req, auth, state, name),
            _ => {
                HttpResponse::method_not_allowed(true, "GET, HEAD", "supported methods: GET, HEAD")
            }
        },
        [name, "pools", variant] => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_variant_pool(req, auth, state, name, variant),
            "PUT" => handle_upsert_variant_pool(req, auth, state, name, variant),
            "DELETE" => handle_delete_variant_pool(req, auth, state, name, variant),
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, PUT, DELETE",
                "supported methods: GET, HEAD, PUT, DELETE",
            ),
        },
        _ => not_found("unknown server template path"),
    }
}

fn handle_create_template(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_optional_body_tenant_id(&obj) {
        Ok(tid) => tid,
        Err(msg) => return bad_request(&msg),
    };
    let tenant_id = match resolve_tenant_context(auth, req, body_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let spec = match parse_template_json(&obj, tenant_id, None) {
        Ok(s) => s,
        Err(msg) => return bad_request(&msg),
    };
    match state.variant_pools.create_template(spec) {
        Ok(saved) => {
            state.ingress.bump_directory_version();
            HttpResponse::json(201, "Created", &template_to_json(&saved, &[]))
        }
        Err(err) => map_variant_error(err),
    }
}

fn handle_upsert_template(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_optional_body_tenant_id(&obj) {
        Ok(tid) => tid,
        Err(msg) => return bad_request(&msg),
    };
    let tenant_id = match resolve_tenant_context(auth, req, body_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let spec = match parse_template_json(&obj, tenant_id, Some(name)) {
        Ok(s) => s,
        Err(msg) => return bad_request(&msg),
    };
    match state.variant_pools.upsert_template(spec) {
        Ok((saved, created)) => {
            state.ingress.bump_directory_version();
            let pools = state
                .variant_pools
                .list_variant_pools(tenant_id, &saved.name)
                .unwrap_or_default();
            let (status, reason) = if created {
                (201, "Created")
            } else {
                (200, "OK")
            };
            HttpResponse::json(status, reason, &template_to_json(&saved, &pools))
        }
        Err(err) => map_variant_error(err),
    }
}

fn handle_list_templates(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let items: Vec<JsonValue> = state
        .variant_pools
        .list_templates(tenant_id)
        .iter()
        .map(|(spec, pools)| template_to_json(spec, pools))
        .collect();
    let mut obj = JsonObject::new();
    obj.insert("server_templates".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_get_template(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let Some((spec, pools)) = state.variant_pools.get_template(tenant_id, name) else {
        return not_found(&format!("server template `{name}` not found"));
    };
    HttpResponse::json(200, "OK", &template_to_json(&spec, &pools))
}

fn handle_delete_template(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    if !state.variant_pools.delete_template(tenant_id, name) {
        return not_found(&format!("server template `{name}` not found"));
    }
    state.ingress.bump_directory_version();
    deleted_response(name)
}

fn handle_list_variant_pools(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let Some(pools) = state.variant_pools.list_variant_pools(tenant_id, name) else {
        return not_found(&format!("server template `{name}` not found"));
    };
    let mut obj = JsonObject::new();
    obj.insert("template_name".into(), JsonValue::from(name));
    obj.insert(
        "pools".into(),
        JsonValue::Array(pools.iter().map(variant_pool_to_json).collect()),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_get_variant_pool(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
    variant: &str,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let Some(pool) = state
        .variant_pools
        .get_variant_pool(tenant_id, name, variant)
    else {
        return not_found(&format!(
            "variant pool `{variant}` not found on server template `{name}`"
        ));
    };
    HttpResponse::json(200, "OK", &variant_pool_to_json(&pool))
}

fn handle_upsert_variant_pool(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
    variant: &str,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_optional_body_tenant_id(&obj) {
        Ok(tid) => tid,
        Err(msg) => return bad_request(&msg),
    };
    let tenant_id = match resolve_tenant_context(auth, req, body_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let Some((template, _)) = state.variant_pools.get_template(tenant_id, name) else {
        return not_found(&format!("server template `{name}` not found"));
    };
    let pool = match parse_variant_pool_json(&obj, tenant_id, &template, variant) {
        Ok(p) => p,
        Err(msg) => return bad_request(&msg),
    };
    match state.variant_pools.upsert_variant_pool(pool) {
        Ok((saved, created)) => {
            state.ingress.bump_directory_version();
            let (status, reason) = if created {
                (201, "Created")
            } else {
                (200, "OK")
            };
            HttpResponse::json(status, reason, &variant_pool_to_json(&saved))
        }
        Err(err) => map_variant_error(err),
    }
}

fn handle_delete_variant_pool(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
    variant: &str,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    match state
        .variant_pools
        .delete_variant_pool(tenant_id, name, variant)
    {
        Ok(()) => {
            state.ingress.bump_directory_version();
            deleted_response(variant)
        }
        Err(err) => map_variant_error(err),
    }
}

fn parse_optional_body_tenant_id(obj: &JsonObject) -> Result<Option<u64>, String> {
    match get_non_null(obj, "tenant_id") {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| "`tenant_id` must be a non-negative integer".to_owned()),
    }
}

fn map_variant_error(err: VariantPoolError) -> HttpResponse {
    match err {
        VariantPoolError::InvalidInput(msg) => bad_request(&msg),
        VariantPoolError::AlreadyExists(_) | VariantPoolError::ServiceIdConflict { .. } => {
            HttpResponse::error(true, 409, "Conflict", "conflict", &err.to_string())
        }
        VariantPoolError::TemplateNotFound(_) | VariantPoolError::VariantNotFound { .. } => {
            not_found(&err.to_string())
        }
        VariantPoolError::LimitExceeded(msg) => {
            HttpResponse::error(true, 422, "Unprocessable Entity", "limit_exceeded", &msg)
        }
    }
}

fn bad_request(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
}

fn not_found(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 404, "Not Found", "not_found", msg)
}
