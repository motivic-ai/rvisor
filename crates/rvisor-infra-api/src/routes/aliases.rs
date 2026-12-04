use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::tenancy::AuthIdentity;

use super::ApiState;
use super::auth::resolve_tenant_context;
use super::create_parse::get_non_null;
use super::ingress::{
    job_home_network, job_owner, map_directory_error, network_mismatch, query_network_job,
};
use super::parse_helpers::{deleted_response, parse_job_id, parse_json_body_object};

pub(crate) fn dispatch_aliases(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    include_internal_fields: bool,
) -> HttpResponse {
    if req.path == "/v1/aliases" {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
        }
        let tenant_id = match resolve_tenant_context(auth, req, None) {
            Ok(tid) => tid,
            Err(resp) => return resp,
        };
        let bindings = state.aliases.list_for_tenant(tenant_id);
        let items: Vec<JsonValue> = bindings
            .iter()
            .map(|b| alias_binding_to_json(b, include_internal_fields))
            .collect();
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(tenant_id));
        obj.insert("aliases".into(), JsonValue::Array(items));
        return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
    }

    let Some(alias) = req.path.strip_prefix("/v1/aliases/") else {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    };
    if alias.is_empty() || alias.contains('/') {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown alias path");
    }

    match req.method.as_str() {
        "PUT" => handle_put_alias(alias, req, auth, state, include_internal_fields),
        "GET" | "HEAD" => handle_get_alias(alias, req, auth, state, include_internal_fields),
        "DELETE" => handle_delete_alias(alias, req, auth, state),
        _ => HttpResponse::method_not_allowed(
            true,
            "GET, HEAD, PUT, DELETE",
            "supported methods: GET, PUT, DELETE",
        ),
    }
}

fn handle_put_alias(
    alias: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    include_internal_fields: bool,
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
    let network_id = if include_internal_fields {
        get_non_null(&obj, "network_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(home)
    } else {
        home
    };
    if matches!(auth, AuthIdentity::Tenant(_)) && network_id != home {
        return network_mismatch();
    }
    match state.aliases.set(tenant_id, network_id, alias, job_id) {
        Ok(binding) => HttpResponse::json(
            200,
            "OK",
            &alias_binding_to_json(&binding, include_internal_fields),
        ),
        Err(err) => map_directory_error(&err),
    }
}

fn handle_get_alias(
    alias: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    include_internal_fields: bool,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let Some(binding) = state.aliases.get(tenant_id, alias) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("alias `{alias}` not found"),
        );
    };
    HttpResponse::json(
        200,
        "OK",
        &alias_binding_to_json(&binding, include_internal_fields),
    )
}

fn handle_delete_alias(
    alias: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let Some(removed) = state.aliases.delete(tenant_id, alias) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("alias `{alias}` not found"),
        );
    };
    deleted_response(&removed.alias)
}

fn alias_binding_to_json(
    b: &crate::directory::AliasBinding,
    include_internal_fields: bool,
) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("alias".into(), JsonValue::from(b.alias.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(b.tenant_id));
    if include_internal_fields {
        obj.insert("network_id".into(), JsonValue::from(b.network_id));
    }
    obj.insert("job_id".into(), JsonValue::from(b.job_id.to_string()));
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(b.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}
