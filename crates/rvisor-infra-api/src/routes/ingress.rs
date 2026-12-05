use rvisor_common::id::{ID_PREFIX_CERT, format_opaque_id_u64, parse_opaque_id_u64};
use rvisor_infra_log::JobQueryStatus;
use rvisor_protocol::{JobId, JobRuntime, TenantId};

use crate::directory::{
    BalancingPolicy, CertificateMetadata, CustomDomainRecord, DirectoryError, DomainKind,
    DomainOwnership, ExposureMode, IngressLookupOutcome, IngressLookupRecord, IngressRouteRecord,
    IngressTarget, PLATFORM_WILDCARD_TENANT_ID, PatchUpsertOutcome, PrivateKeyBytes,
    ReplicaAddress, private_network_id,
};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::router_tokens::{RouterTokenScope, router_scope_forbidden};
use crate::tenancy::AuthIdentity;

use super::auth::{is_admin_identity, require_admin, resolve_tenant_context};
use super::create_parse::get_non_null;
use super::parse_helpers::{
    ParsedIngressTarget, deleted_response, parse_ingress_target_json, parse_json_body_object,
};
use super::view::backend_unavailable_response;
use super::{ApiState, VIVID_NO_PORTS};

pub(crate) fn dispatch_scoped_ingress_lookup(
    req: &HttpRequest,
    scope: &RouterTokenScope,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
    }
    handle_ingress_lookup_inner(req, state, Some(scope))
}

/// Public `/v1/ingress/*` dispatcher.
///
/// Rejects internal-only routes (`/v1/ingress/lookup`, `GET /v1/ingress/acme/*`,
/// `POST /v1/ingress/domains/<h>/verify`, platform wildcard cert admin) with `404 not_found`,
/// strips `network_id` and `directory_version`, and uses opaque `cert-*` IDs.
pub(crate) fn dispatch_ingress(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    dispatch_ingress_inner(req, auth, state, false)
}

/// Internal `/internal/v1/ingress/*` dispatcher (rewritten to `/v1/ingress/*`).
///
/// Serves `lookup`, `GET acme/*`, `POST domains/<h>/verify`, `wildcard-certs*`, and retains
/// internal fields (`directory_version`, `network_id`) where appropriate.
pub(crate) fn dispatch_ingress_internal(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    dispatch_ingress_inner(req, auth, state, true)
}

fn dispatch_ingress_inner(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    is_internal: bool,
) -> HttpResponse {
    if req.path == "/v1/ingress/lookup" {
        if !is_internal {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
        }
        if let Err(resp) = require_admin(auth, true, "only admin/edge can query ingress lookup") {
            return resp;
        }
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
        }
        return handle_ingress_lookup(req, state);
    }

    if req.path == "/v1/ingress/wildcard-certs"
        || req.path.starts_with("/v1/ingress/wildcard-certs/")
    {
        if !is_internal {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
        }
        if let Err(resp) = require_admin(
            auth,
            true,
            "only admin can manage platform wildcard certificates",
        ) {
            return resp;
        }
        return handle_internal_wildcard_certs(req, state);
    }

    if req.path == "/v1/ingress/routes" {
        return match req.method.as_str() {
            "POST" | "PUT" => handle_ingress_upsert_route(req, auth, state, is_internal),
            "DELETE" => handle_ingress_delete_route(req, auth, state),
            _ => HttpResponse::method_not_allowed(
                true,
                "POST, PUT, DELETE",
                "supported methods: POST, PUT, DELETE",
            ),
        };
    }

    if req.path == "/v1/ingress/domains" {
        return match req.method.as_str() {
            "POST" => handle_ingress_register_domain(req, auth, state, is_internal),
            _ => HttpResponse::method_not_allowed(true, "POST", "use POST"),
        };
    }

    if let Some(rest) = req.path.strip_prefix("/v1/ingress/domains/") {
        if let Some((host, action)) = rest.split_once('/') {
            if action.contains('/') {
                return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
            }
            return match action {
                "verify" => {
                    if !is_internal {
                        return HttpResponse::error(
                            true,
                            404,
                            "Not Found",
                            "not_found",
                            "unknown route",
                        );
                    }
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(true, "POST", "use POST");
                    }
                    handle_ingress_verify_domain(host, req, auth, state)
                }
                "revoke" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(true, "POST", "use POST");
                    }
                    handle_ingress_revoke_domain(host, req, auth, state, is_internal)
                }
                _ => HttpResponse::error(true, 404, "Not Found", "not_found", "unknown action"),
            };
        }
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
        }
        return handle_ingress_get_domain(rest, auth, state, is_internal);
    }

    if let Some(rest) = req.path.strip_prefix("/v1/ingress/acme/")
        && let Some((host, token)) = rest.split_once('/')
        && !token.is_empty()
        && !token.contains('/')
    {
        return match req.method.as_str() {
            "PUT" => handle_ingress_set_acme(host, token, req, auth, state, is_internal),
            "GET" | "HEAD" => {
                if !is_internal {
                    return HttpResponse::error(
                        true,
                        404,
                        "Not Found",
                        "not_found",
                        "unknown route",
                    );
                }
                if let Err(resp) = require_admin(
                    auth,
                    true,
                    "only admin/edge can query ACME HTTP-01 challenges",
                ) {
                    return resp;
                }
                handle_ingress_lookup_acme(host, token, state)
            }
            _ => HttpResponse::method_not_allowed(
                true,
                if is_internal { "GET, HEAD, PUT" } else { "PUT" },
                if is_internal {
                    "supported methods: GET, PUT"
                } else {
                    "use PUT"
                },
            ),
        };
    }

    if req.path == "/v1/ingress/certs" {
        return match req.method.as_str() {
            "POST" | "PUT" => handle_ingress_store_cert(req, auth, state),
            "GET" | "HEAD" => {
                let tid = match resolve_tenant_context(auth, req, None) {
                    Ok(t) => t,
                    Err(resp) => return resp,
                };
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
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, POST, PUT",
                "supported methods: GET, POST, PUT",
            ),
        };
    }

    if let Some(cert_id_str) = req.path.strip_prefix("/v1/ingress/certs/") {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
        }
        let cert_id = match parse_opaque_id_u64(ID_PREFIX_CERT, cert_id_str) {
            Ok(id) => id,
            Err(err) => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_cert_id",
                    &format!("invalid cert_id: {err}"),
                );
            }
        };
        let tid = match resolve_tenant_context(auth, req, None) {
            Ok(t) => t,
            Err(resp) => return resp,
        };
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

fn handle_internal_wildcard_certs(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    if req.path == "/v1/ingress/wildcard-certs" {
        return match req.method.as_str() {
            "GET" | "HEAD" => {
                let items: Vec<JsonValue> = state
                    .certs
                    .list_metadata_for_tenant(PLATFORM_WILDCARD_TENANT_ID)
                    .iter()
                    .map(cert_metadata_to_json)
                    .collect();
                let mut obj = JsonObject::new();
                obj.insert("certificates".into(), JsonValue::Array(items));
                HttpResponse::json(200, "OK", &JsonValue::Object(obj))
            }
            "POST" | "PUT" => {
                let obj = match parse_json_body_object(req) {
                    Ok(o) => o,
                    Err(msg) => {
                        return HttpResponse::error(
                            true,
                            400,
                            "Bad Request",
                            "invalid_request",
                            &msg,
                        );
                    }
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
                let Some(private_key_str) =
                    get_non_null(&obj, "private_key").and_then(JsonValue::as_str)
                else {
                    return HttpResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "`private_key` is required",
                    );
                };
                let expires_at =
                    get_non_null(&obj, "expires_at_unix_ms").and_then(JsonValue::as_u64);
                let cert_id = state.certs.allocate_cert_id();
                let apps_domain = state.ingress.apps_domain();
                match state.certs.store_wildcard_certificate(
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
                }
            }
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, POST, PUT",
                "supported methods: GET, POST, PUT",
            ),
        };
    }

    if let Some(cert_id_str) = req.path.strip_prefix("/v1/ingress/wildcard-certs/") {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
        }
        let cert_id = match parse_opaque_id_u64(ID_PREFIX_CERT, cert_id_str) {
            Ok(id) => id,
            Err(err) => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_cert_id",
                    &format!("invalid cert_id: {err}"),
                );
            }
        };
        let Some(meta) = state
            .certs
            .get_metadata(PLATFORM_WILDCARD_TENANT_ID, cert_id)
        else {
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
    is_internal: bool,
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
    let tenant_id = match resolve_tenant_context(auth, req, body_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    match state.ingress.register_custom_domain(tenant_id, host) {
        Ok(rec) => HttpResponse::json(201, "Created", &custom_domain_to_json(&rec, is_internal)),
        Err(err) => map_directory_error(&err),
    }
}

fn handle_ingress_get_domain(
    host: &str,
    auth: AuthIdentity,
    state: &ApiState,
    is_internal: bool,
) -> HttpResponse {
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
    HttpResponse::json(200, "OK", &custom_domain_to_json(&rec, is_internal))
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
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    match state
        .ingress
        .verify_custom_domain(tenant_id, is_admin, host, txt_token)
    {
        Ok(rec) => HttpResponse::json(200, "OK", &custom_domain_to_json(&rec, true)),
        Err(err) => map_directory_error(&err),
    }
}

fn handle_ingress_revoke_domain(
    host: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    is_internal: bool,
) -> HttpResponse {
    let is_admin = is_admin_identity(auth);
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    match state
        .ingress
        .revoke_custom_domain(tenant_id, is_admin, host)
    {
        Ok(rec) => HttpResponse::json(200, "OK", &custom_domain_to_json(&rec, is_internal)),
        Err(err) => map_directory_error(&err),
    }
}

fn handle_ingress_set_acme(
    host: &str,
    token: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    is_internal: bool,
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
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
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
            if is_internal {
                out.insert("directory_version".into(), JsonValue::from(ch.version));
            }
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
pub(super) const MAX_INGRESS_POOL_CAS_RETRIES: usize = 8;

#[cfg(test)]
type BeforePatchUpsertHook = Box<dyn FnMut(usize)>;

#[cfg(test)]
thread_local! {
    pub(super) static BEFORE_PATCH_UPSERT_HOOK: std::cell::RefCell<Option<BeforePatchUpsertHook>> =
        std::cell::RefCell::new(None);
}

pub(super) fn handle_ingress_upsert_route(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    is_internal: bool,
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
    let tenant_id = match resolve_tenant_context(auth, req, body_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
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
    let cert_id = match get_non_null(&obj, "cert_id") {
        None => None,
        Some(v) => match v.as_str() {
            Some(s) => match parse_opaque_id_u64(ID_PREFIX_CERT, s) {
                Ok(id) => Some(id),
                Err(err) => {
                    return HttpResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_cert_id",
                        &format!("invalid cert_id: {err}"),
                    );
                }
            },
            None => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_cert_id",
                    "`cert_id` must be an opaque `cert-*` identifier",
                );
            }
        },
    };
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
                    HttpResponse::json(201, "Created", &ingress_route_to_json(&rec, is_internal))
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
                        replicas: resolved_reps,
                        ..
                    } = patch.clone().resolve(existing.as_ref())
                    else {
                        unreachable!()
                    };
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
                                &ingress_route_to_json(&rec, is_internal),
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
                // Admin replica_pool writes must also validate every effective replica (both
                // supplied and inherited from the existing service pool) for existence
                // (`status.found`) and non-Vivid runtime under CAS (#2252).
                for attempt in 0..=MAX_INGRESS_POOL_CAS_RETRIES {
                    let (existing, pool_version) =
                        state.ingress.service_pool(tenant_id, &patch.service_id);
                    let resolved = patch.clone().resolve(existing.as_ref());
                    let IngressTarget::ReplicaPool {
                        replicas: resolved_reps,
                        ..
                    } = resolved
                    else {
                        unreachable!("ReplicaPoolPatch::resolve always returns ReplicaPool")
                    };
                    for rep in &resolved_reps {
                        let status = match query_network_job(state, rep.job_id) {
                            Ok(s) => s,
                            Err(resp) => return resp,
                        };
                        if let Err(resp) = job_owner(&status, auth, false) {
                            return resp;
                        }
                        if let Err(resp) = refuse_vivid(&status) {
                            return resp;
                        }
                    }
                    match state.ingress.upsert_route_patch_replacing(
                        tenant_id,
                        is_admin,
                        host.clone(),
                        exposure_mode,
                        patch.clone(),
                        cert_id.clone(),
                        Some(pool_version),
                    ) {
                        Ok(PatchUpsertOutcome::Committed(rec, replaced)) => {
                            if let Some(old) = replaced {
                                drop_tokens_if_service_gone(state, &old);
                            }
                            return HttpResponse::json(
                                201,
                                "Created",
                                &ingress_route_to_json(&rec, is_internal),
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

pub(super) fn query_network_job(
    state: &ApiState,
    job_id: JobId,
) -> Result<JobQueryStatus, HttpResponse> {
    state
        .backend
        .query_job(job_id)
        .map_err(|err| backend_unavailable_response(&err, true))
}

pub(super) fn job_owner(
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

pub(super) fn job_home_network(status: &JobQueryStatus) -> Result<u64, HttpResponse> {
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

pub(super) fn network_mismatch() -> HttpResponse {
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
    job_owner(&status, auth, false)?;
    if !matches!(auth, AuthIdentity::Tenant(_))
        && let Some(id) = network_id
    {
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
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    match state.ingress.delete_route(tenant_id, is_admin, host) {
        Ok(Some(rec)) => {
            drop_tokens_if_service_gone(state, &rec);
            deleted_response(&rec.hostname)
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
            HttpResponse::json(200, "OK", &ingress_lookup_to_json(&rec, &dir_epoch, state))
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
    if get_non_null(&obj, "cert_id").is_some() {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`cert_id` is server-assigned and must not be provided by the caller",
        );
    }
    if get_non_null(&obj, "is_wildcard")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
    {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            "platform wildcard certificates are managed on the internal listener",
        );
    }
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
    let hostname = get_non_null(&obj, "hostname").and_then(JsonValue::as_str);

    let body_tid = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64);
    let tenant_id = match resolve_tenant_context(auth, req, body_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let cert_id = state.certs.allocate_cert_id();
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

fn custom_domain_to_json(rec: &CustomDomainRecord, include_internal_fields: bool) -> JsonValue {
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
    if include_internal_fields {
        obj.insert("directory_version".into(), JsonValue::from(rec.version));
    }
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(rec.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn ingress_target_to_json(target: &IngressTarget, include_internal_fields: bool) -> JsonValue {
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
            if include_internal_fields {
                obj.insert("auth_mode".into(), JsonValue::from(auth_mode.as_str()));
                obj.insert("network_id".into(), JsonValue::from(*network_id));
            } else {
                obj.insert("auth".into(), JsonValue::from(auth_mode.as_public_str()));
            }
            obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
            obj.insert("port".into(), JsonValue::from(u64::from(*port)));
            obj.insert("tls_mode".into(), JsonValue::from(tls_mode.as_str()));
        }
        IngressTarget::ReplicaPool {
            service_id,
            tenant_id,
            balancing_policy,
            scale_from_zero,
            drain_timeout_ms,
            hold_timeout_ms,
            max_held,
            replicas,
            auth_mode,
        } => {
            obj.insert("kind".into(), JsonValue::from("replica_pool"));
            if include_internal_fields {
                obj.insert("auth_mode".into(), JsonValue::from(auth_mode.as_str()));
            } else {
                obj.insert("auth".into(), JsonValue::from(auth_mode.as_public_str()));
            }
            obj.insert("service_id".into(), JsonValue::from(service_id.as_str()));
            obj.insert("tenant_id".into(), JsonValue::from(*tenant_id));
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

fn ingress_route_to_json(rec: &IngressRouteRecord, include_internal_fields: bool) -> JsonValue {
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
    obj.insert(
        "target".into(),
        ingress_target_to_json(&rec.target, include_internal_fields),
    );
    if let Some(cid) = rec.cert_id {
        obj.insert(
            "cert_id".into(),
            JsonValue::from(format_opaque_id_u64(ID_PREFIX_CERT, cid)),
        );
    }
    if include_internal_fields {
        obj.insert("directory_version".into(), JsonValue::from(rec.version));
    }
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(rec.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn ingress_lookup_to_json(
    rec: &IngressLookupRecord,
    directory_epoch: &str,
    state: &ApiState,
) -> JsonValue {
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
    let mut target = ingress_target_to_json(&rec.target, true);
    // A single job's mode is declared but not enforced until the warden check lands;
    // the hostname lookup answer carries no `network_id` for either target kind (#2329).
    if let JsonValue::Object(t) = &mut target {
        t.remove("network_id");
        if matches!(rec.target, IngressTarget::SingleJob { .. }) {
            t.remove("auth_mode");
        }
        if matches!(rec.target, IngressTarget::ReplicaPool { .. })
            && let Some(owner_job_id) = rec.owner_job_id
            && state
                .idle_tracker
                .policy_for(owner_job_id)
                .is_some_and(|p| p.auto_resume)
        {
            t.insert(
                "owner_job_id".into(),
                JsonValue::from(owner_job_id.to_string()),
            );
            t.insert("auto_resume".into(), JsonValue::from(true));
        }
        if let IngressTarget::ReplicaPool {
            service_id,
            tenant_id,
            balancing_policy,
            scale_from_zero,
            drain_timeout_ms,
            hold_timeout_ms,
            max_held,
            auth_mode,
            ..
        } = &rec.target
            && let Some(resolved) = state
                .variant_pools
                .lookup_routing_for_service(*tenant_id, service_id)
        {
            t.insert(
                "variant_rules".into(),
                crate::variant_pools::variant_rules_to_json(&resolved.variant_rules),
            );
            if let Some(ref def) = resolved.default_variant {
                t.insert("default_variant".into(), JsonValue::from(def.as_str()));
            }
            let variant_entries: Vec<JsonValue> = resolved
                .variants
                .iter()
                .map(|vp| {
                    let variant_target =
                        match state.ingress.service_pool(*tenant_id, &vp.service_id).0 {
                            Some(live @ IngressTarget::ReplicaPool { .. }) => live,
                            _ => IngressTarget::ReplicaPool {
                                service_id: vp.service_id.clone(),
                                tenant_id: *tenant_id,
                                balancing_policy: balancing_policy.clone(),
                                scale_from_zero: *scale_from_zero,
                                drain_timeout_ms: *drain_timeout_ms,
                                hold_timeout_ms: *hold_timeout_ms,
                                max_held: *max_held,
                                replicas: Vec::new(),
                                auth_mode: *auth_mode,
                            },
                        };
                    let mut entry = JsonObject::new();
                    entry.insert("variant".into(), JsonValue::from(vp.variant.as_str()));
                    entry.insert(
                        "target".into(),
                        ingress_target_to_json(&variant_target, true),
                    );
                    JsonValue::Object(entry)
                })
                .collect();
            t.insert("variants".into(), JsonValue::Array(variant_entries));
        }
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
    obj.insert(
        "cert_id".into(),
        JsonValue::from(format_opaque_id_u64(ID_PREFIX_CERT, meta.cert_id)),
    );
    if let Some(ref h) = meta.hostname {
        obj.insert("hostname".into(), JsonValue::from(h.as_str()));
    }
    obj.insert("is_wildcard".into(), JsonValue::from(meta.is_wildcard));
    obj.insert(
        "cert_chain_pem".into(),
        JsonValue::from(meta.cert_chain_pem.as_str()),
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

pub(super) fn map_directory_error(err: &DirectoryError) -> HttpResponse {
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
