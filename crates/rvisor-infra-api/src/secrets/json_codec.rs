//! JSON request parsing and response rendering for `/v1/secrets*` and
//! `/internal/v1/secrets/resolve`.

use rvisor_protocol::TenantId;

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{get_non_null, parse_json_body_object};

use super::model::{
    CreateOrUpdateSecretRequest, MAX_SECRET_ALLOW_HOSTS, ResolvedSecretEntry, SecretMetadata,
    SecretMountMode, parse_secret_mode, secret_mode_as_str,
};
use super::store::SecretStoreError;

const MAX_RESOLVE_NAMES: usize = 256;

pub(super) fn bad_request(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
}

pub(super) fn secret_not_found(name: &str) -> HttpResponse {
    HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        &format!("secret `{name}` not found"),
    )
}

pub(super) fn secret_error_response(err: SecretStoreError) -> HttpResponse {
    match err {
        SecretStoreError::InvalidArgument(msg) => bad_request(&msg),
        SecretStoreError::AlreadyExists(msg) => {
            HttpResponse::error(true, 409, "Conflict", "already_exists", &msg)
        }
        SecretStoreError::NotFound(msg) => {
            HttpResponse::error(true, 404, "Not Found", "not_found", &msg)
        }
        SecretStoreError::LimitExceeded(msg) => {
            HttpResponse::error(true, 429, "Too Many Requests", "quota_exceeded", &msg)
        }
        SecretStoreError::Backend(_) => HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "service_unavailable",
            "secrets store unavailable",
        ),
    }
}

pub(super) fn parse_create_secret_request(
    req: &HttpRequest,
) -> Result<CreateOrUpdateSecretRequest, HttpResponse> {
    let obj = parse_json_body_object(req).map_err(|msg| bad_request(&msg))?;
    let Some(name) = get_non_null(&obj, "name").and_then(JsonValue::as_str) else {
        return Err(bad_request("missing or non-string required field `name`"));
    };
    parse_secret_fields(&obj, name.to_owned())
}

pub(super) fn parse_upsert_secret_request(
    req: &HttpRequest,
    path_name: &str,
) -> Result<CreateOrUpdateSecretRequest, HttpResponse> {
    let obj = parse_json_body_object(req).map_err(|msg| bad_request(&msg))?;
    if let Some(body_name_val) = get_non_null(&obj, "name") {
        let Some(body_name) = body_name_val.as_str() else {
            return Err(bad_request("`name` must be a string"));
        };
        if body_name != path_name {
            return Err(bad_request(&format!(
                "request body `name` (`{body_name}`) does not match path name (`{path_name}`)"
            )));
        }
    }
    parse_secret_fields(&obj, path_name.to_owned())
}

fn parse_secret_fields(
    obj: &JsonObject,
    name: String,
) -> Result<CreateOrUpdateSecretRequest, HttpResponse> {
    let Some(value) = get_non_null(obj, "value").and_then(JsonValue::as_str) else {
        return Err(bad_request("missing or non-string required field `value`"));
    };

    let mode = match get_non_null(obj, "mode") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return Err(bad_request("`mode` must be a string (`egress` or `env`)"));
            };
            parse_secret_mode(s).map_err(|msg| bad_request(&msg))?
        }
        None => SecretMountMode::Egress,
    };

    let allow_hosts = match get_non_null(obj, "allow_hosts") {
        Some(v) => {
            let Some(arr) = v.as_array() else {
                return Err(bad_request("`allow_hosts` must be an array of strings"));
            };
            if arr.len() > MAX_SECRET_ALLOW_HOSTS {
                return Err(bad_request(&format!(
                    "`allow_hosts` count {} exceeds maximum {MAX_SECRET_ALLOW_HOSTS}",
                    arr.len()
                )));
            }
            let mut hosts = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(bad_request("each `allow_hosts` entry must be a string"));
                };
                hosts.push(s.to_owned());
            }
            hosts
        }
        None => Vec::new(),
    };

    let default_inject_headers = matches!(mode, SecretMountMode::Egress);
    let inject_headers = match get_non_null(obj, "inject_headers") {
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad_request("`inject_headers` must be a boolean"))?,
        None => default_inject_headers,
    };

    let inject_body = match get_non_null(obj, "inject_body") {
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad_request("`inject_body` must be a boolean"))?,
        None => false,
    };

    Ok(CreateOrUpdateSecretRequest {
        name,
        value: value.to_owned(),
        mode,
        allow_hosts,
        inject_headers,
        inject_body,
    })
}

pub(super) fn parse_internal_resolve_request(
    req: &HttpRequest,
) -> Result<(TenantId, Vec<String>), HttpResponse> {
    let obj = parse_json_body_object(req).map_err(|msg| bad_request(&msg))?;
    let Some(tenant_id) = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64) else {
        return Err(bad_request(
            "missing or non-integer required field `tenant_id`",
        ));
    };
    if tenant_id == 0 {
        return Err(bad_request("`tenant_id` must be non-zero"));
    }

    let Some(arr) = get_non_null(&obj, "names").and_then(JsonValue::as_array) else {
        return Err(bad_request("missing or non-array required field `names`"));
    };
    if arr.len() > MAX_RESOLVE_NAMES {
        return Err(bad_request(&format!(
            "`names` count {} exceeds maximum {MAX_RESOLVE_NAMES}",
            arr.len()
        )));
    }
    let mut names = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(bad_request("each entry in `names` must be a string"));
        };
        names.push(s.to_owned());
    }
    Ok((tenant_id, names))
}

/// Render public [`SecretMetadata`] JSON (never includes raw secret value).
pub(super) fn secret_metadata_to_json(meta: &SecretMetadata) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("id".into(), JsonValue::from(meta.id.as_str()));
    obj.insert("name".into(), JsonValue::from(meta.name.as_str()));
    obj.insert(
        "mode".into(),
        JsonValue::from(secret_mode_as_str(meta.mode)),
    );
    obj.insert(
        "allow_hosts".into(),
        JsonValue::Array(
            meta.allow_hosts
                .iter()
                .map(|h| JsonValue::from(h.as_str()))
                .collect(),
        ),
    );
    obj.insert(
        "inject_headers".into(),
        JsonValue::from(meta.inject_headers),
    );
    obj.insert("inject_body".into(), JsonValue::from(meta.inject_body));
    obj.insert("version".into(), JsonValue::from(meta.version));
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(meta.created_at_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(meta.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

/// Render `GET /v1/secrets` list response JSON: `{"secrets": [...]}`.
pub(super) fn secret_list_to_json(items: &[SecretMetadata]) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "secrets".into(),
        JsonValue::Array(items.iter().map(secret_metadata_to_json).collect()),
    );
    JsonValue::Object(obj)
}

/// Render `DELETE /v1/secrets/<name>` response JSON: `{"deleted": true, "name": "<name>"}`.
pub(super) fn secret_deleted_to_json(name: &str) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("deleted".into(), JsonValue::from(true));
    obj.insert("name".into(), JsonValue::from(name));
    JsonValue::Object(obj)
}

/// Render internal-only `POST /internal/v1/secrets/resolve` response JSON.
pub(super) fn resolved_secrets_to_json(entries: &[ResolvedSecretEntry]) -> JsonValue {
    let mut arr = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(entry.name.as_str()));
        obj.insert(
            "mode".into(),
            JsonValue::from(secret_mode_as_str(entry.mode)),
        );
        obj.insert(
            "allow_hosts".into(),
            JsonValue::Array(
                entry
                    .allow_hosts
                    .iter()
                    .map(|h| JsonValue::from(h.as_str()))
                    .collect(),
            ),
        );
        obj.insert(
            "inject_headers".into(),
            JsonValue::from(entry.inject_headers),
        );
        obj.insert("inject_body".into(), JsonValue::from(entry.inject_body));
        obj.insert("value".into(), JsonValue::from(entry.value.as_str()));
        obj.insert("version".into(), JsonValue::from(entry.version));
        arr.push(JsonValue::Object(obj));
    }
    let mut root = JsonObject::new();
    root.insert("secrets".into(), JsonValue::Array(arr));
    JsonValue::Object(root)
}
