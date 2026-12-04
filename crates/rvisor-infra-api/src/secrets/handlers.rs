//! HTTP handlers for public `/v1/secrets*` CRUD and internal-only
//! `/internal/v1/secrets/resolve`.

use crate::http::{HttpRequest, HttpResponse};
use crate::routes::{ApiState, require_authenticated, resolve_tenant_context};
use crate::tenancy::AuthIdentity;

use super::json_codec::{
    bad_request, parse_create_secret_request, parse_internal_resolve_request,
    parse_upsert_secret_request, resolved_secrets_to_json, secret_deleted_to_json,
    secret_error_response, secret_list_to_json, secret_metadata_to_json, secret_not_found,
};
use super::model::validate_secret_name;

/// Dispatch public `/v1/secrets` and `/v1/secrets/<name>` routes.
pub(crate) fn dispatch_secrets(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if req.path == "/v1/secrets" {
        return match req.method.as_str() {
            "POST" => handle_create_secret(req, auth, state),
            "GET" | "HEAD" => handle_list_secrets(req, auth, state),
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, POST",
                "supported methods: GET, POST",
            ),
        };
    }

    let Some(name) = req.path.strip_prefix("/v1/secrets/") else {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    };
    if name.is_empty() || name.contains('/') {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    }

    match req.method.as_str() {
        "GET" | "HEAD" => handle_get_secret(req, name, auth, state),
        "PUT" => handle_upsert_secret(req, name, auth, state),
        "DELETE" => handle_delete_secret(req, name, auth, state),
        _ => HttpResponse::method_not_allowed(
            true,
            "GET, HEAD, PUT, DELETE",
            "supported methods: GET, PUT, DELETE",
        ),
    }
}

/// Dispatch internal-only `POST /internal/v1/secrets/resolve` on the internal listener.
///
/// Caller (`dispatch_internal_admin`) has already enforced `AuthIdentity::Admin`.
pub(crate) fn dispatch_internal_secrets_resolve(
    req: &HttpRequest,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "POST" {
        return HttpResponse::method_not_allowed(true, "POST", "use POST");
    }

    let (tenant_id, names) = match parse_internal_resolve_request(req) {
        Ok(parsed) => parsed,
        Err(resp) => return resp,
    };

    match state.secrets.resolve_for_worker(tenant_id, &names) {
        Ok(entries) => HttpResponse::json(200, "OK", &resolved_secrets_to_json(&entries)),
        Err(err) => secret_error_response(err),
    }
}

fn handle_create_secret(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let parsed = match parse_create_secret_request(req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let now = state.now_unix_ms();
    match state.secrets.create(tenant_id, &parsed, now) {
        Ok(meta) => HttpResponse::json(201, "Created", &secret_metadata_to_json(&meta)),
        Err(err) => secret_error_response(err),
    }
}

fn handle_list_secrets(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    match state.secrets.list_metadata(tenant_id) {
        Ok(items) => HttpResponse::json(200, "OK", &secret_list_to_json(&items)),
        Err(err) => secret_error_response(err),
    }
}

fn handle_get_secret(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    if let Err(msg) = validate_secret_name(name) {
        return bad_request(&msg);
    }
    match state.secrets.get_metadata(tenant_id, name) {
        Ok(Some(meta)) => HttpResponse::json(200, "OK", &secret_metadata_to_json(&meta)),
        Ok(None) => secret_not_found(name),
        Err(err) => secret_error_response(err),
    }
}

fn handle_upsert_secret(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    if let Err(msg) = validate_secret_name(name) {
        return bad_request(&msg);
    }
    let parsed = match parse_upsert_secret_request(req, name) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let now = state.now_unix_ms();
    match state.secrets.upsert(tenant_id, name, &parsed, now) {
        Ok((meta, true)) => HttpResponse::json(201, "Created", &secret_metadata_to_json(&meta)),
        Ok((meta, false)) => HttpResponse::json(200, "OK", &secret_metadata_to_json(&meta)),
        Err(err) => secret_error_response(err),
    }
}

fn handle_delete_secret(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    if let Err(msg) = validate_secret_name(name) {
        return bad_request(&msg);
    }
    match state.secrets.delete(tenant_id, name) {
        Ok(true) => HttpResponse::json(200, "OK", &secret_deleted_to_json(name)),
        Ok(false) => secret_not_found(name),
        Err(err) => secret_error_response(err),
    }
}
