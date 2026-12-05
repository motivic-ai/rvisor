//! Tenant-scoped read-only data-browse HTTP API (`#1580`).
//!
//! Routes:
//! - `GET /v1/data/objects`
//! - `GET /v1/data/objects/{namespace}/{key}`
//! - `GET /v1/data/dicts/{namespace}/{name}`
//! - `GET /v1/data/queues/{namespace}/{name}/peek`
//!
//! Security invariants:
//! - Reserved namespaces (`rvisor.*` or [`rvisor_infra_data::is_reserved_namespace`]) are
//!   unconditionally refused with `403 Forbidden` for EVERY caller, including `AuthIdentity::Admin`.
//! - `AuthIdentity::Tenant(tid)` may only browse `tenant-{tid}`, `tenant-{tid}/...`, or
//!   `tenant-{tid}....` namespaces; all other namespaces return `403 Forbidden`.
//! - `open_object` responses never expose `read_token` or `write_token`.

use rvisor_infra_data::{Consistency, ObjectKind, QueuePeekState, is_reserved_namespace};

use crate::control_store::ControlStoreError;
use crate::http::{HttpRequest, HttpResponse, parse_bool_str};
use crate::internal::codec::{base64_decode, base64_encode, percent_decode_query};
use crate::json::{JsonObject, JsonValue};
use crate::routes::ApiState;
use crate::tenancy::AuthIdentity;

const DEFAULT_BROWSE_LIMIT: u32 = 200;
const MAX_BROWSE_LIMIT: u32 = 200;
const DEFAULT_PREVIEW_BYTES: u32 = 256;
const MAX_PREVIEW_BYTES: u32 = 4096;

/// Dispatch `/v1/data/*` browse routes.
pub(crate) fn dispatch_data_browse(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if req.path == "/v1/data/objects" {
        if !matches!(req.method.as_str(), "GET" | "HEAD") {
            return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
        }
        return handle_list_objects(req, auth, state);
    }

    if let Some(rest) = req.path.strip_prefix("/v1/data/objects/") {
        let Some((raw_ns, raw_key)) = split_two_segments(rest) else {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown data route");
        };
        if !matches!(req.method.as_str(), "GET" | "HEAD") {
            return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
        }
        return handle_get_object(raw_ns, raw_key, req, auth, state);
    }

    if let Some(rest) = req.path.strip_prefix("/v1/data/dicts/") {
        let Some((raw_ns, raw_name)) = split_two_segments(rest) else {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown data route");
        };
        if !matches!(req.method.as_str(), "GET" | "HEAD") {
            return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
        }
        return handle_scan_dict(raw_ns, raw_name, req, auth, state);
    }

    if let Some(rest) = req.path.strip_prefix("/v1/data/queues/")
        && let Some(inner) = rest.strip_suffix("/peek")
    {
        let Some((raw_ns, raw_name)) = split_two_segments(inner) else {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown data route");
        };
        if !matches!(req.method.as_str(), "GET" | "HEAD") {
            return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
        }
        return handle_peek_queue(raw_ns, raw_name, req, auth, state);
    }

    HttpResponse::error(true, 404, "Not Found", "not_found", "unknown data route")
}

fn split_two_segments(rest: &str) -> Option<(&str, &str)> {
    let (a, b) = rest.split_once('/')?;
    if b.contains('/') {
        return None;
    }
    Some((a, b))
}

fn decode_non_empty_segment(raw: &str, label: &str) -> Result<String, HttpResponse> {
    let decoded = percent_decode_query(raw).map_err(|err| {
        HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!("invalid URL encoding in `{label}`: {err}"),
        )
    })?;
    if decoded.is_empty() {
        return Err(HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!("`{label}` must not be empty"),
        ));
    }
    Ok(decoded)
}

fn decode_opt_query(req: &HttpRequest, key: &str) -> Result<Option<String>, HttpResponse> {
    match req.query_param(key) {
        None => Ok(None),
        Some(raw) => percent_decode_query(raw).map(Some).map_err(|err| {
            HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                &format!("invalid URL encoding in `{key}`: {err}"),
            )
        }),
    }
}

/// Enforce fail-closed namespace isolation for all data-browse routes (`#1580`).
pub(crate) fn authorize_browse_namespace(
    auth: AuthIdentity,
    namespace: &str,
) -> Result<(), HttpResponse> {
    if namespace.is_empty() {
        return Err(HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`namespace` must not be empty",
        ));
    }
    if namespace.starts_with("rvisor.") || is_reserved_namespace(namespace) {
        return Err(HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden_namespace",
            "reserved `rvisor.*` namespaces cannot be browsed via the data API",
        ));
    }
    if let AuthIdentity::Tenant(tid) = auth {
        let base = format!("tenant-{tid}");
        let allowed = namespace == base
            || namespace
                .strip_prefix(&base)
                .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('.'));
        if !allowed {
            return Err(HttpResponse::error(
                true,
                403,
                "Forbidden",
                "forbidden_namespace",
                "tenant may only browse its own `tenant-<id>` namespaces",
            ));
        }
    }
    Ok(())
}

fn parse_object_kind(raw: &str) -> Result<ObjectKind, HttpResponse> {
    match raw {
        "ring" => Ok(ObjectKind::Ring),
        "queue" => Ok(ObjectKind::Queue),
        "dict" => Ok(ObjectKind::Dict),
        "counter" => Ok(ObjectKind::Counter),
        "lock" => Ok(ObjectKind::Lock),
        "rlock" => Ok(ObjectKind::RLock),
        "rwlock" => Ok(ObjectKind::RWLock),
        "future" => Ok(ObjectKind::Future),
        _ => Err(HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!(
                "invalid `kind` `{raw}`: expected one of ring, queue, dict, counter, lock, rlock, rwlock, future"
            ),
        )),
    }
}

const fn object_kind_str(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Ring => "ring",
        ObjectKind::Queue => "queue",
        ObjectKind::Dict => "dict",
        ObjectKind::Counter => "counter",
        ObjectKind::Lock => "lock",
        ObjectKind::RLock => "rlock",
        ObjectKind::RWLock => "rwlock",
        ObjectKind::Future => "future",
    }
}

const fn consistency_str(consistency: Consistency) -> &'static str {
    match consistency {
        Consistency::Regional => "regional",
        Consistency::Global => "global",
    }
}

const fn queue_peek_state_str(state: QueuePeekState) -> &'static str {
    match state {
        QueuePeekState::Waiting => "waiting",
        QueuePeekState::InFlight => "in_flight",
    }
}

fn parse_limit(req: &HttpRequest) -> Result<u32, HttpResponse> {
    match req.query_param("limit") {
        None => Ok(DEFAULT_BROWSE_LIMIT),
        Some(raw) => {
            let parsed = raw.trim().parse::<u32>().map_err(|_| {
                HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &format!("invalid `limit` `{raw}`: expected a positive integer"),
                )
            })?;
            if parsed == 0 {
                return Err(HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`limit` must be at least 1",
                ));
            }
            Ok(parsed.min(MAX_BROWSE_LIMIT))
        }
    }
}

fn parse_preview_bytes(req: &HttpRequest) -> Result<u32, HttpResponse> {
    match req.query_param("preview_bytes") {
        None => Ok(DEFAULT_PREVIEW_BYTES),
        Some(raw) => {
            let parsed = raw.trim().parse::<u32>().map_err(|_| {
                HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &format!("invalid `preview_bytes` `{raw}`: expected an unsigned integer"),
                )
            })?;
            Ok(parsed.min(MAX_PREVIEW_BYTES))
        }
    }
}

fn parse_stale_ok(req: &HttpRequest) -> Result<bool, HttpResponse> {
    match req.query_param("stale_ok") {
        None => Ok(false),
        Some(raw) => parse_bool_str(raw, "stale_ok")
            .map_err(|msg| HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg)),
    }
}

fn require_control_store(
    state: &ApiState,
) -> Result<&crate::control_store::ControlStore, HttpResponse> {
    state.control_store.as_ref().ok_or_else(|| {
        HttpResponse::error(
            true,
            501,
            "Not Implemented",
            "not_implemented",
            "data store is not configured",
        )
    })
}

fn map_control_store_error(err: ControlStoreError) -> HttpResponse {
    match err {
        ControlStoreError::NotFound(msg) => {
            HttpResponse::error(true, 404, "Not Found", "not_found", &msg)
        }
        ControlStoreError::KindMismatch(msg) => {
            HttpResponse::error(true, 409, "Conflict", "kind_mismatch", &msg)
        }
        ControlStoreError::InvalidArgument(msg) => {
            HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg)
        }
        ControlStoreError::Unauthorized(msg) => {
            HttpResponse::error(true, 403, "Forbidden", "forbidden", &msg)
        }
        other => HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "data_store_unavailable",
            &other.to_string(),
        ),
    }
}

fn handle_list_objects(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let namespace = match decode_opt_query(req, "namespace") {
        Ok(Some(ns)) => ns,
        Ok(None) => match auth {
            AuthIdentity::Tenant(tid) => format!("tenant-{tid}"),
            AuthIdentity::Admin | AuthIdentity::Unauthenticated => {
                match req.query_param("tenant_id") {
                    Some(raw_tid) => match raw_tid.trim().parse::<u64>() {
                        Ok(tid) => format!("tenant-{tid}"),
                        Err(_) => {
                            return HttpResponse::error(
                                true,
                                400,
                                "Bad Request",
                                "invalid_request",
                                &format!("invalid `tenant_id` `{raw_tid}`"),
                            );
                        }
                    },
                    None => {
                        return HttpResponse::error(
                            true,
                            400,
                            "Bad Request",
                            "invalid_request",
                            "`namespace` (or `tenant_id`) query parameter is required",
                        );
                    }
                }
            }
        },
        Err(resp) => return resp,
    };

    if let Err(resp) = authorize_browse_namespace(auth, &namespace) {
        return resp;
    }

    let kind_filter = match req.query_param("kind") {
        None => 0u8,
        Some(raw) => match parse_object_kind(raw) {
            Ok(k) => k as u8,
            Err(resp) => return resp,
        },
    };
    let prefix = match decode_opt_query(req, "prefix") {
        Ok(v) => v.unwrap_or_default(),
        Err(resp) => return resp,
    };
    let after = match decode_opt_query(req, "after") {
        Ok(v) => v.filter(|s| !s.is_empty()),
        Err(resp) => return resp,
    };
    let limit = match parse_limit(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let stale_ok = match parse_stale_ok(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let store = match require_control_store(state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let resp = match store.object_scan(
        &namespace,
        kind_filter,
        &prefix,
        after.as_deref(),
        limit,
        stale_ok,
    ) {
        Ok(r) => r,
        Err(err) => return map_control_store_error(err),
    };

    let items = resp
        .entries
        .into_iter()
        .map(|e| {
            let mut item = JsonObject::new();
            item.insert("object_id".into(), JsonValue::from(e.object_id));
            item.insert("kind".into(), JsonValue::from(object_kind_str(e.kind)));
            item.insert(
                "consistency".into(),
                JsonValue::from(consistency_str(e.consistency)),
            );
            item.insert("name".into(), JsonValue::from(e.name));
            item.insert("count".into(), JsonValue::from(e.count));
            JsonValue::Object(item)
        })
        .collect();

    let mut out = JsonObject::new();
    out.insert("namespace".into(), JsonValue::from(namespace));
    out.insert("done".into(), JsonValue::from(resp.done));
    out.insert("cursor".into(), JsonValue::from(resp.cursor));
    out.insert("items".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

fn handle_get_object(
    raw_ns: &str,
    raw_key: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let namespace = match decode_non_empty_segment(raw_ns, "namespace") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let name = match decode_non_empty_segment(raw_key, "key") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(resp) = authorize_browse_namespace(auth, &namespace) {
        return resp;
    }

    let kind = match req.query_param("kind") {
        None => 0u8,
        Some(raw) => match parse_object_kind(raw) {
            Ok(k) => k as u8,
            Err(resp) => return resp,
        },
    };
    let stale_ok = match parse_stale_ok(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let store = match require_control_store(state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let resp = match store.open_object(&namespace, &name, kind, stale_ok) {
        Ok(r) => r,
        Err(err) => return map_control_store_error(err),
    };

    // Intentionally omit `read_token` and `write_token` from the browse response.
    let mut out = JsonObject::new();
    out.insert("namespace".into(), JsonValue::from(namespace));
    out.insert("name".into(), JsonValue::from(name));
    out.insert("object_id".into(), JsonValue::from(resp.object_id));
    out.insert("kind".into(), JsonValue::from(object_kind_str(resp.kind)));
    out.insert(
        "consistency".into(),
        JsonValue::from(consistency_str(resp.consistency)),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

fn handle_scan_dict(
    raw_ns: &str,
    raw_name: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let namespace = match decode_non_empty_segment(raw_ns, "namespace") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let name = match decode_non_empty_segment(raw_name, "name") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(resp) = authorize_browse_namespace(auth, &namespace) {
        return resp;
    }

    let prefix_utf8 = match decode_opt_query(req, "prefix") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let prefix_b64 = match decode_opt_query(req, "prefix_b64") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if prefix_utf8.is_some() && prefix_b64.is_some() {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`prefix` and `prefix_b64` are mutually exclusive",
        );
    }
    let prefix: Vec<u8> = if let Some(b64) = prefix_b64 {
        match base64_decode(&b64) {
            Ok(bytes) => bytes,
            Err(err) => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &format!("invalid `prefix_b64`: {err}"),
                );
            }
        }
    } else {
        prefix_utf8.map(String::into_bytes).unwrap_or_default()
    };

    let after_utf8 = match decode_opt_query(req, "after") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let after_b64 = match decode_opt_query(req, "after_b64") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if after_utf8.is_some() && after_b64.is_some() {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`after` and `after_b64` are mutually exclusive",
        );
    }
    let after_key: Option<Vec<u8>> = if let Some(b64) = after_b64 {
        match base64_decode(&b64) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &format!("invalid `after_b64`: {err}"),
                );
            }
        }
    } else {
        after_utf8.map(String::into_bytes)
    };

    let limit = match parse_limit(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let preview_bytes = match parse_preview_bytes(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let stale_ok = match parse_stale_ok(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let store = match require_control_store(state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let meta = match store.open_object(&namespace, &name, ObjectKind::Dict as u8, stale_ok) {
        Ok(r) => r,
        Err(err) => return map_control_store_error(err),
    };
    let resp = match store.dict_scan(
        meta.object_id,
        &prefix,
        after_key.as_deref(),
        limit,
        preview_bytes,
        stale_ok,
    ) {
        Ok(r) => r,
        Err(err) => return map_control_store_error(err),
    };

    let next_cursor_b64 = if resp.done {
        JsonValue::Null
    } else {
        resp.entries
            .last()
            .map(|e| JsonValue::from(base64_encode(&e.key)))
            .unwrap_or(JsonValue::Null)
    };

    let items = resp
        .entries
        .into_iter()
        .map(|e| {
            let mut item = JsonObject::new();
            item.insert(
                "key".into(),
                std::str::from_utf8(&e.key)
                    .ok()
                    .map(JsonValue::from)
                    .unwrap_or(JsonValue::Null),
            );
            item.insert("key_b64".into(), JsonValue::from(base64_encode(&e.key)));
            item.insert("version".into(), JsonValue::from(e.version));
            item.insert("value_len".into(), JsonValue::from(e.value_len));
            item.insert(
                "preview_b64".into(),
                JsonValue::from(base64_encode(&e.preview)),
            );
            item.insert(
                "preview_utf8".into(),
                std::str::from_utf8(&e.preview)
                    .ok()
                    .map(JsonValue::from)
                    .unwrap_or(JsonValue::Null),
            );
            JsonValue::Object(item)
        })
        .collect();

    let mut out = JsonObject::new();
    out.insert("namespace".into(), JsonValue::from(namespace));
    out.insert("name".into(), JsonValue::from(name));
    out.insert("object_id".into(), JsonValue::from(meta.object_id));
    out.insert("done".into(), JsonValue::from(resp.done));
    out.insert("dict_version".into(), JsonValue::from(resp.dict_version));
    out.insert("live_len".into(), JsonValue::from(resp.live_len));
    out.insert("next_cursor_b64".into(), next_cursor_b64);
    out.insert("items".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

fn handle_peek_queue(
    raw_ns: &str,
    raw_name: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let namespace = match decode_non_empty_segment(raw_ns, "namespace") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let name = match decode_non_empty_segment(raw_name, "name") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(resp) = authorize_browse_namespace(auth, &namespace) {
        return resp;
    }

    let after_seq = match req.query_param("after_seq") {
        None => None,
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(seq) => Some(seq),
            Err(_) => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &format!("invalid `after_seq` `{raw}`: expected an unsigned integer"),
                );
            }
        },
    };
    let limit = match parse_limit(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let preview_bytes = match parse_preview_bytes(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let stale_ok = match parse_stale_ok(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let store = match require_control_store(state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let meta = match store.open_object(&namespace, &name, ObjectKind::Queue as u8, stale_ok) {
        Ok(r) => r,
        Err(err) => return map_control_store_error(err),
    };
    let resp = match store.queue_peek(meta.object_id, after_seq, limit, preview_bytes, stale_ok) {
        Ok(r) => r,
        Err(err) => return map_control_store_error(err),
    };

    let next_after_seq = if resp.done {
        JsonValue::Null
    } else {
        resp.entries
            .last()
            .map(|e| JsonValue::from(e.seq))
            .unwrap_or(JsonValue::Null)
    };

    let items = resp
        .entries
        .into_iter()
        .map(|e| {
            let mut item = JsonObject::new();
            item.insert("seq".into(), JsonValue::from(e.seq));
            item.insert(
                "state".into(),
                JsonValue::from(queue_peek_state_str(e.state)),
            );
            item.insert("attempts".into(), JsonValue::from(e.attempts));
            item.insert(
                "age_ms".into(),
                e.age_ms.map(JsonValue::from).unwrap_or(JsonValue::Null),
            );
            item.insert("expire_at_unix_ms".into(), JsonValue::from(e.expire_at_ms));
            item.insert(
                "visible_at_unix_ms".into(),
                JsonValue::from(e.visible_at_ms),
            );
            item.insert("consumer_id".into(), JsonValue::from(e.consumer_id));
            item.insert("body_len".into(), JsonValue::from(e.body_len));
            item.insert(
                "preview_b64".into(),
                JsonValue::from(base64_encode(&e.preview)),
            );
            item.insert(
                "preview_utf8".into(),
                std::str::from_utf8(&e.preview)
                    .ok()
                    .map(JsonValue::from)
                    .unwrap_or(JsonValue::Null),
            );
            JsonValue::Object(item)
        })
        .collect();

    let mut out = JsonObject::new();
    out.insert("namespace".into(), JsonValue::from(namespace));
    out.insert("name".into(), JsonValue::from(name));
    out.insert("object_id".into(), JsonValue::from(meta.object_id));
    out.insert("done".into(), JsonValue::from(resp.done));
    out.insert("queued".into(), JsonValue::from(resp.queued));
    out.insert("in_flight".into(), JsonValue::from(resp.in_flight));
    out.insert("next_after_seq".into(), next_after_seq);
    out.insert("items".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

#[cfg(test)]
#[path = "data_browse_test.rs"]
mod tests;
