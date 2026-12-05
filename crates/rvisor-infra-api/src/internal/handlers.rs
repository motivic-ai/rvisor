use std::time::{Duration, Instant};

use rvisor_protocol::{JobActivitySample, MAX_TELEMETRY_JOB_ACTIVITY, ProjectId};

use crate::directory::{
    CertificateMaterial, DirectoryError, DomainKind, IngressDirectory, IngressLookupOutcome,
    IngressLookupRecord, PLATFORM_WILDCARD_TENANT_ID, normalize_dns_label, parse_directory_epoch,
};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::router_tokens::{RouterTokenScope, router_scope_forbidden};
use crate::routes::parse_json_body_object;
use crate::routes::{ApiState, get_non_null, handle_resume, parse_job_id};
use crate::tenancy::AuthIdentity;

use super::codec::{base64_decode, base64_encode, percent_decode_query};
use super::signer::{
    IngressSignError, IngressSignRequest, IngressSignScheme,
    validate_tls13_server_cert_verify_payload,
};
use super::wake_demand::{
    IngressWakeupError, IngressWakeupRequest, apply_wake_demand, default_wakeup_service,
};
use super::{
    DEFAULT_WAKEUP_TIMEOUT_MS, MAX_VERSION_WAIT_TIMEOUT_MS, MAX_WAKEUP_TIMEOUT_MS,
    TLS13_SERVER_CERT_VERIFY_SHA256_LEN, TLS13_SERVER_CERT_VERIFY_SHA384_LEN,
};

const TLS13_SERVER_CERT_VERIFY_SHA256_B64_LEN: usize =
    TLS13_SERVER_CERT_VERIFY_SHA256_LEN.div_ceil(3) * 4;
const TLS13_SERVER_CERT_VERIFY_SHA384_B64_LEN: usize =
    TLS13_SERVER_CERT_VERIFY_SHA384_LEN.div_ceil(3) * 4;

pub(super) fn handle_internal_alias_lookup(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    let Some(raw_net) = req.query_param("network_id") else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "missing required `network_id` query parameter",
        );
    };
    if raw_net.is_empty() || !raw_net.bytes().all(|b| b.is_ascii_digit()) {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!("invalid `network_id` query parameter `{raw_net}`"),
        );
    }
    let Ok(network_id) = raw_net.parse::<u64>() else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!("invalid `network_id` query parameter `{raw_net}`"),
        );
    };

    let Some(raw_alias) = req.query_param("alias") else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "missing required `alias` query parameter",
        );
    };
    let decoded_alias = match percent_decode_query(raw_alias) {
        Ok(s) => s,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
        }
    };
    let trimmed_alias = decoded_alias.trim();
    if trimmed_alias.is_empty() {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`alias` query parameter must not be empty",
        );
    }

    let Some((tenant_id, job_id)) = state
        .aliases
        .lookup_by_network_owner(network_id, trimmed_alias)
    else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "alias_not_found",
            &format!("alias `{trimmed_alias}` not found on network_id {network_id}"),
        );
    };

    let normalized_alias =
        normalize_dns_label(trimmed_alias).unwrap_or_else(|_| trimmed_alias.to_owned());
    let mut obj = JsonObject::new();
    obj.insert("network_id".into(), JsonValue::from(network_id));
    obj.insert("alias".into(), JsonValue::from(normalized_alias));
    obj.insert("tenant_id".into(), JsonValue::from(tenant_id));
    obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

// ----------------------------------------------------------------------------
// Endpoint 2: `POST /v1/internal/ingress/wakeup`
// ----------------------------------------------------------------------------

pub(super) fn handle_internal_ingress_wakeup(
    req: &HttpRequest,
    state: &ApiState,
    scope: Option<&RouterTokenScope>,
) -> HttpResponse {
    let dir_ver = state.ingress.directory_version();
    let dir_epoch = state.ingress.directory_epoch_hex();
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch,
            );
        }
    };

    let Some(service_id_raw) = get_non_null(&obj, "service_id").and_then(JsonValue::as_str) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`service_id` must be a non-empty string",
            dir_ver,
            &dir_epoch,
        );
    };
    let service_id = service_id_raw.trim();
    if service_id.is_empty() {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`service_id` must not be empty",
            dir_ver,
            &dir_epoch,
        );
    }

    let timeout_ms = match get_non_null(&obj, "timeout_ms") {
        Some(v) => match v.as_u64() {
            Some(ms) => ms.min(MAX_WAKEUP_TIMEOUT_MS),
            None => {
                return error_with_dir_version(
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`timeout_ms` must be an unsigned integer",
                    dir_ver,
                    &dir_epoch,
                );
            }
        },
        None => DEFAULT_WAKEUP_TIMEOUT_MS,
    };

    let hostname = match get_non_null(&obj, "hostname") {
        Some(v) => match v.as_str() {
            Some(h) if !h.trim().is_empty() => Some(h.trim().to_owned()),
            _ => {
                return error_with_dir_version(
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`hostname` must be a non-empty string when provided",
                    dir_ver,
                    &dir_epoch,
                );
            }
        },
        None => None,
    };

    let wait = match obj.get("wait") {
        None => true,
        Some(JsonValue::Bool(b)) => *b,
        Some(_) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                "`wait` must be a boolean",
                dir_ver,
                &dir_epoch,
            );
        }
    };

    let queued = match get_non_null(&obj, "queued") {
        Some(v) => match v.as_u64() {
            Some(q) => q,
            None => {
                return error_with_dir_version(
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`queued` must be an unsigned integer",
                    dir_ver,
                    &dir_epoch,
                );
            }
        },
        None => 1,
    };

    let in_flight = match get_non_null(&obj, "in_flight") {
        Some(v) => match v.as_u64() {
            Some(n) => n,
            None => {
                return error_with_dir_version(
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`in_flight` must be an unsigned integer",
                    dir_ver,
                    &dir_epoch,
                );
            }
        },
        None => 0,
    };

    if let Some(scope) = scope {
        if service_id != scope.service_id {
            return router_scope_forbidden(Some((dir_ver, &dir_epoch)));
        }
        match state.ingress.service_auth(service_id) {
            Some((owner_tid, _, _)) if owner_tid == scope.tenant_id => {}
            Some((_, _, cur_ver)) => return router_scope_forbidden(Some((cur_ver, &dir_epoch))),
            None => {
                return router_scope_forbidden(Some((
                    state.ingress.directory_version(),
                    &dir_epoch,
                )));
            }
        }
        if let Some(ref host) = hostname {
            match state.ingress.lookup(host) {
                IngressLookupOutcome::Resolved(ref rec) if scope.allows_lookup(rec) => {}
                _ => {
                    return router_scope_forbidden(Some((
                        state.ingress.directory_version(),
                        &dir_epoch,
                    )));
                }
            }
        }
    }

    let wakeup_req = IngressWakeupRequest {
        service_id: service_id.to_owned(),
        hostname,
        timeout: Duration::from_millis(timeout_ms),
        queued,
        in_flight,
        wait,
    };

    if !wakeup_req.wait {
        return match apply_wake_demand(&wakeup_req, state) {
            Ok((final_ver, _)) => {
                let mut out = JsonObject::new();
                out.insert("directory_version".into(), JsonValue::from(final_ver));
                out.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
                HttpResponse::json(202, "Accepted", &JsonValue::Object(out))
            }
            Err(err) => map_wakeup_error(err, &state.ingress),
        };
    }

    let outcome = match state.ingress_wakeup_handler {
        Some(ref handler) => handler.wakeup_service(&wakeup_req, &state.ingress),
        None => match apply_wake_demand(&wakeup_req, state) {
            Ok(_) => default_wakeup_service(&wakeup_req, &state.ingress, Some(&state.stop)),
            Err(err) => Err(err),
        },
    };

    match outcome {
        Ok(res) => {
            if !res.ready {
                return error_with_dir_version(
                    503,
                    "Service Unavailable",
                    "wakeup_not_ready",
                    &format!("service `{service_id}` is not ready"),
                    res.directory_version,
                    &dir_epoch,
                )
                .with_header("Retry-After", "1");
            }
            let mut out = JsonObject::new();
            out.insert("ready".into(), JsonValue::from(true));
            out.insert("endpoint".into(), JsonValue::from(res.endpoint.to_string()));
            out.insert("job_id".into(), JsonValue::from(res.job_id.to_string()));
            out.insert(
                "directory_version".into(),
                JsonValue::from(res.directory_version),
            );
            out.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
            HttpResponse::json(200, "OK", &JsonValue::Object(out))
        }
        Err(err) => map_wakeup_error(err, &state.ingress),
    }
}

fn map_wakeup_error(err: IngressWakeupError, ingress: &IngressDirectory) -> HttpResponse {
    let dir_epoch = ingress.directory_epoch_hex();
    match err {
        IngressWakeupError::ServiceNotFound {
            service_id,
            directory_version,
        } => error_with_dir_version(
            404,
            "Not Found",
            "service_not_found",
            &format!("service `{service_id}` not found in ingress directory"),
            directory_version,
            &dir_epoch,
        ),
        IngressWakeupError::Timeout {
            service_id,
            directory_version,
            retry_after_secs,
        } => {
            let resp = error_with_dir_version(
                504,
                "Gateway Timeout",
                "wakeup_timeout",
                &format!("timed out waiting for ready replica for service `{service_id}`"),
                directory_version,
                &dir_epoch,
            );
            resp.with_header("Retry-After", retry_after_secs.unwrap_or(1).to_string())
        }
        IngressWakeupError::Unavailable {
            message,
            directory_version,
            retry_after_secs,
        } => {
            let resp = error_with_dir_version(
                503,
                "Service Unavailable",
                "wakeup_unavailable",
                &message,
                directory_version,
                &dir_epoch,
            );
            resp.with_header("Retry-After", retry_after_secs.unwrap_or(1).to_string())
        }
        IngressWakeupError::InvalidRequest(msg) => error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            &msg,
            ingress.directory_version(),
            &dir_epoch,
        ),
    }
}

// ----------------------------------------------------------------------------
// Endpoint 2B: `GET /v1/internal/ingress/version?after=<u64>&timeout_ms=<u64>[&epoch=<16-hex>]`
// ----------------------------------------------------------------------------

fn parse_required_u64_query(req: &HttpRequest, name: &str) -> Result<u64, String> {
    let Some(raw) = req.query_param(name) else {
        return Err(format!("missing required `{name}` query parameter"));
    };
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid `{name}` query parameter `{raw}`"));
    }
    raw.parse::<u64>()
        .map_err(|_| format!("invalid `{name}` query parameter `{raw}`"))
}

fn directory_version_response(version: u64, epoch_hex: &str) -> HttpResponse {
    let mut out = JsonObject::new();
    out.insert("directory_version".into(), JsonValue::from(version));
    out.insert("directory_epoch".into(), JsonValue::from(epoch_hex));
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

pub(super) fn handle_internal_ingress_version(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    let dir_ver = state.ingress.directory_version();
    let dir_epoch = state.ingress.directory_epoch();
    let dir_epoch_hex = state.ingress.directory_epoch_hex();
    let after = match parse_required_u64_query(req, "after") {
        Ok(v) => v,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch_hex,
            );
        }
    };
    let timeout_ms = match parse_required_u64_query(req, "timeout_ms") {
        Ok(v) => v.min(MAX_VERSION_WAIT_TIMEOUT_MS),
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch_hex,
            );
        }
    };
    let req_epoch = match req
        .query_param("epoch")
        .map(parse_directory_epoch)
        .transpose()
    {
        Ok(e) => e,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch_hex,
            );
        }
    };

    let cur_ver = state.ingress.directory_version();
    if req_epoch.is_some_and(|e| e != dir_epoch) || cur_ver > after || timeout_ms == 0 {
        return directory_version_response(cur_ver, &dir_epoch_hex);
    }

    let Some(_slot) = state.version_waiters.try_acquire() else {
        return error_with_dir_version(
            503,
            "Service Unavailable",
            "too_many_waiters",
            "maximum concurrent ingress version waiters reached",
            state.ingress.directory_version(),
            &dir_epoch_hex,
        )
        .with_header("Retry-After", "1");
    };

    let (ver, stopped) = state.ingress.wait_for_version_gt(
        after,
        Duration::from_millis(timeout_ms),
        Some(&state.stop),
    );
    if stopped && ver <= after {
        return error_with_dir_version(
            503,
            "Service Unavailable",
            "server_shutting_down",
            "API server is shutting down",
            ver,
            &dir_epoch_hex,
        )
        .with_header("Retry-After", "1");
    }
    directory_version_response(ver, &dir_epoch_hex)
}

// ----------------------------------------------------------------------------
// Endpoint 3A: `POST /v1/internal/ingress/certs/fetch`
// ----------------------------------------------------------------------------

pub(super) fn handle_internal_cert_fetch(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    let dir_ver = state.ingress.directory_version();
    let dir_epoch = state.ingress.directory_epoch_hex();
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch,
            );
        }
    };

    let Some(hostname) = get_non_null(&obj, "hostname")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`hostname` must be a non-empty string",
            dir_ver,
            &dir_epoch,
        );
    };

    let Some(tenant_id) = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`tenant_id` must be an unsigned integer",
            dir_ver,
            &dir_epoch,
        );
    };

    let Some(cert_id) = get_non_null(&obj, "cert_id").and_then(JsonValue::as_u64) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`cert_id` must be an unsigned integer",
            dir_ver,
            &dir_epoch,
        );
    };

    let (lookup, material) = match resolve_verified_cert_for_internal_signer(
        state, hostname, tenant_id, cert_id, None,
    ) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };

    let mut out = JsonObject::new();
    out.insert("hostname".into(), JsonValue::from(lookup.hostname));
    out.insert("tenant_id".into(), JsonValue::from(material.tenant_id));
    out.insert("cert_id".into(), JsonValue::from(material.cert_id));
    out.insert(
        "directory_version".into(),
        JsonValue::from(lookup.directory_version),
    );
    out.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
    out.insert(
        "cert_chain_pem".into(),
        JsonValue::from(material.cert_chain_pem),
    );
    out.insert(
        "private_key_b64".into(),
        JsonValue::from(base64_encode(material.private_key.as_bytes())),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

// ----------------------------------------------------------------------------
// Endpoint 3B: `POST /v1/internal/ingress/sign`
// ----------------------------------------------------------------------------

pub(super) fn handle_internal_ingress_sign(
    req: &HttpRequest,
    state: &ApiState,
    scope: Option<&RouterTokenScope>,
) -> HttpResponse {
    let dir_ver = state.ingress.directory_version();
    let dir_epoch = state.ingress.directory_epoch_hex();
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_request",
                &msg,
                dir_ver,
                &dir_epoch,
            );
        }
    };

    let Some(hostname) = get_non_null(&obj, "hostname")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`hostname` must be a non-empty string",
            dir_ver,
            &dir_epoch,
        );
    };

    let Some(tenant_id) = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`tenant_id` must be an unsigned integer",
            dir_ver,
            &dir_epoch,
        );
    };

    let Some(cert_id) = get_non_null(&obj, "cert_id").and_then(JsonValue::as_u64) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            "`cert_id` must be an unsigned integer",
            dir_ver,
            &dir_epoch,
        );
    };

    let Some(scheme_raw) = get_non_null(&obj, "scheme").and_then(JsonValue::as_str) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_scheme",
            "`scheme` must be `ecdsa_p256_sha256`, `ecdsa_p384_sha384` or `ed25519`",
            dir_ver,
            &dir_epoch,
        );
    };
    let scheme = match IngressSignScheme::parse(scheme_raw) {
        Ok(s) => s,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_scheme",
                &msg,
                dir_ver,
                &dir_epoch,
            );
        }
    };

    let Some(payload_b64) = get_non_null(&obj, "payload_b64").and_then(JsonValue::as_str) else {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_signing_payload",
            "`payload_b64` must be a standard base64 string",
            dir_ver,
            &dir_epoch,
        );
    };
    // Pre-check exact Base64 length before allocating a decoded buffer so oversized
    // payloads are rejected immediately with zero heap allocation.
    if payload_b64.len() != TLS13_SERVER_CERT_VERIFY_SHA256_B64_LEN
        && payload_b64.len() != TLS13_SERVER_CERT_VERIFY_SHA384_B64_LEN
    {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_signing_payload",
            &format!(
                "invalid `payload_b64` length: expected {} (SHA-256) or {} (SHA-384), got {}",
                TLS13_SERVER_CERT_VERIFY_SHA256_B64_LEN,
                TLS13_SERVER_CERT_VERIFY_SHA384_B64_LEN,
                payload_b64.len()
            ),
            dir_ver,
            &dir_epoch,
        );
    }
    let payload = match base64_decode(payload_b64) {
        Ok(bytes) => bytes,
        Err(msg) => {
            return error_with_dir_version(
                400,
                "Bad Request",
                "invalid_signing_payload",
                &format!("invalid `payload_b64`: {msg}"),
                dir_ver,
                &dir_epoch,
            );
        }
    };

    // Enforce RFC 8446 §4.4.3 server CertificateVerify 98-byte prefix validation BEFORE
    // touching the rate limiter or signer backend so this endpoint can never be abused as
    // a generic signing oracle.
    if let Err(msg) = validate_tls13_server_cert_verify_payload(&payload) {
        return error_with_dir_version(
            400,
            "Bad Request",
            "invalid_signing_payload",
            &msg,
            dir_ver,
            &dir_epoch,
        );
    }

    // Fail-closed domain ownership & strict tenant/certificate verification.
    let (lookup, material) =
        match resolve_verified_cert_for_internal_signer(state, hostname, tenant_id, cert_id, scope)
        {
            Ok(pair) => pair,
            Err(resp) => return resp,
        };

    // Verify a remote signer backend is configured BEFORE consuming a rate-limit token
    // so `503 signer_not_configured` never drains tenant budget or inserts limiter buckets.
    let Some(ref signer) = state.ingress_remote_signer else {
        return error_with_dir_version(
            503,
            "Service Unavailable",
            "signer_not_configured",
            "no remote TLS signing backend is configured on this API server",
            lookup.directory_version,
            &dir_epoch,
        );
    };

    // Enforce per-tenant token-bucket rate limit scoped to the verified route owner so
    // one tenant's TLS handshake flood can never starve another tenant.
    let bucket_tenant = lookup.tenant_id;
    if let Err((retry_after_secs, retry_after_ms)) = state
        .ingress_sign_limiter
        .try_acquire(bucket_tenant, Instant::now())
    {
        let mut err_obj = JsonObject::new();
        err_obj.insert("error".into(), JsonValue::from("rate_limited"));
        err_obj.insert(
            "message".into(),
            JsonValue::from(format!(
                "remote signing rate limit exceeded for tenant {bucket_tenant}"
            )),
        );
        err_obj.insert("tenant_id".into(), JsonValue::from(bucket_tenant));
        err_obj.insert("retry_after_ms".into(), JsonValue::from(retry_after_ms));
        err_obj.insert(
            "directory_version".into(),
            JsonValue::from(lookup.directory_version),
        );
        err_obj.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
        return HttpResponse::json(429, "Too Many Requests", &JsonValue::Object(err_obj))
            .with_header("Retry-After", retry_after_secs.to_string());
    }

    let sign_req = IngressSignRequest {
        hostname: lookup.hostname.clone(),
        tenant_id: material.tenant_id,
        cert_id: material.cert_id,
        scheme,
        payload,
    };

    match signer.sign(&sign_req, &material) {
        Ok(signature) if signature.is_empty() => error_with_dir_version(
            500,
            "Internal Server Error",
            "empty_signature",
            "remote signer backend returned an empty signature",
            lookup.directory_version,
            &dir_epoch,
        ),
        Ok(signature) => {
            let mut out = JsonObject::new();
            out.insert("hostname".into(), JsonValue::from(lookup.hostname));
            out.insert("tenant_id".into(), JsonValue::from(material.tenant_id));
            out.insert("cert_id".into(), JsonValue::from(material.cert_id));
            out.insert("scheme".into(), JsonValue::from(scheme.as_str()));
            out.insert(
                "signature_b64".into(),
                JsonValue::from(base64_encode(&signature)),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(out))
        }
        Err(IngressSignError::Unavailable(msg)) => error_with_dir_version(
            503,
            "Service Unavailable",
            "signer_unavailable",
            &msg,
            lookup.directory_version,
            &dir_epoch,
        ),
        Err(IngressSignError::UnsupportedScheme(msg)) => error_with_dir_version(
            400,
            "Bad Request",
            "unsupported_scheme",
            &msg,
            lookup.directory_version,
            &dir_epoch,
        ),
        Err(IngressSignError::BackendFailed(msg)) => error_with_dir_version(
            502,
            "Bad Gateway",
            "signer_failed",
            &msg,
            lookup.directory_version,
            &dir_epoch,
        ),
    }
}

/// Fail-closed SNI lookup + strict tenant ownership + `CertificateKeySource::fetch_for_sni_signer`
/// resolution shared by `/v1/internal/ingress/certs/fetch` and `/v1/internal/ingress/sign`.
fn resolve_verified_cert_for_internal_signer(
    state: &ApiState,
    raw_host: &str,
    req_tenant_id: ProjectId,
    req_cert_id: u64,
    scope: Option<&RouterTokenScope>,
) -> Result<(IngressLookupRecord, CertificateMaterial), HttpResponse> {
    let dir_epoch = state.ingress.directory_epoch_hex();
    let lookup = match state.ingress.lookup(raw_host) {
        IngressLookupOutcome::Resolved(rec) => {
            if let Some(scope) = scope
                && !scope.allows_lookup(&rec)
            {
                return Err(router_scope_forbidden(Some((
                    rec.directory_version,
                    &dir_epoch,
                ))));
            }
            rec
        }
        IngressLookupOutcome::InvalidHostname { directory_version } => {
            return Err(error_with_dir_version(
                400,
                "Bad Request",
                "invalid_hostname",
                &format!("invalid hostname `{raw_host}`"),
                directory_version,
                &dir_epoch,
            ));
        }
        IngressLookupOutcome::ReservedDomain {
            hostname,
            directory_version,
        } => {
            if scope.is_some() {
                return Err(router_scope_forbidden(Some((
                    directory_version,
                    &dir_epoch,
                ))));
            }
            return Err(error_with_dir_version(
                403,
                "Forbidden",
                "reserved_domain",
                &format!("hostname `{hostname}` is reserved for control-plane use"),
                directory_version,
                &dir_epoch,
            ));
        }
        IngressLookupOutcome::BlockedUnverified {
            hostname,
            directory_version,
            reason,
        } => {
            if scope.is_some() {
                return Err(router_scope_forbidden(Some((
                    directory_version,
                    &dir_epoch,
                ))));
            }
            return Err(error_with_dir_version(
                403,
                "Forbidden",
                "domain_not_verified",
                &format!("custom domain `{hostname}` is not verified ({reason})"),
                directory_version,
                &dir_epoch,
            ));
        }
        IngressLookupOutcome::BlockedRevoked {
            hostname,
            directory_version,
        } => {
            if scope.is_some() {
                return Err(router_scope_forbidden(Some((
                    directory_version,
                    &dir_epoch,
                ))));
            }
            return Err(error_with_dir_version(
                403,
                "Forbidden",
                "domain_revoked",
                &format!("custom domain `{hostname}` has been revoked"),
                directory_version,
                &dir_epoch,
            ));
        }
        IngressLookupOutcome::NotFound {
            hostname,
            directory_version,
        } => {
            if scope.is_some() {
                return Err(router_scope_forbidden(Some((
                    directory_version,
                    &dir_epoch,
                ))));
            }
            return Err(error_with_dir_version(
                404,
                "Not Found",
                "not_found",
                &format!("ingress route for `{hostname}` not found"),
                directory_version,
                &dir_epoch,
            ));
        }
    };

    // Strict tenant ownership check BEFORE reading private key material:
    // - For custom domains and tenant-owned certificates, `req_tenant_id` MUST equal `lookup.tenant_id`.
    // - For platform wildcard routes using the shared wildcard certificate, `req_tenant_id` may be
    //   either the route's owning tenant (`lookup.tenant_id`) or `PLATFORM_WILDCARD_TENANT_ID` (`0`).
    let tenant_allowed = req_tenant_id == lookup.tenant_id
        || (lookup.domain_kind == DomainKind::PlatformWildcard
            && lookup.cert_tenant_id == PLATFORM_WILDCARD_TENANT_ID
            && req_tenant_id == PLATFORM_WILDCARD_TENANT_ID);
    if !tenant_allowed {
        if scope.is_some() {
            return Err(router_scope_forbidden(Some((
                lookup.directory_version,
                &dir_epoch,
            ))));
        }
        return Err(error_with_dir_version(
            403,
            "Forbidden",
            "tenant_mismatch",
            "requested tenant_id does not own this ingress hostname",
            lookup.directory_version,
            &dir_epoch,
        ));
    }

    let material = match state
        .certs
        .fetch_for_sni_signer(true, &state.ingress, &lookup.hostname)
    {
        Ok(mat) => mat,
        Err(err) => {
            let current_ver = state.ingress.directory_version();
            return Err(map_cert_fetch_error(&err, current_ver, &dir_epoch));
        }
    };

    // Defense-in-depth post-fetch tenant check preventing any concurrent domain-transfer race.
    let mat_tenant_allowed = material.tenant_id == lookup.cert_tenant_id
        && (material.tenant_id == req_tenant_id
            || (lookup.domain_kind == DomainKind::PlatformWildcard
                && material.is_wildcard
                && material.tenant_id == PLATFORM_WILDCARD_TENANT_ID
                && req_tenant_id == lookup.tenant_id));
    if !mat_tenant_allowed {
        if scope.is_some() {
            return Err(router_scope_forbidden(Some((
                state.ingress.directory_version(),
                &dir_epoch,
            ))));
        }
        return Err(error_with_dir_version(
            403,
            "Forbidden",
            "tenant_mismatch",
            "certificate tenant does not match requested tenant_id",
            state.ingress.directory_version(),
            &dir_epoch,
        ));
    }

    if let Some(scope) = scope {
        let still_owned = matches!(
            state.ingress.lookup(&lookup.hostname),
            IngressLookupOutcome::Resolved(ref cur) if scope.allows_lookup(cur)
        );
        if !still_owned {
            return Err(router_scope_forbidden(Some((
                state.ingress.directory_version(),
                &dir_epoch,
            ))));
        }
    }

    if req_cert_id != 0 && material.cert_id != req_cert_id {
        if scope.is_some() {
            return Err(router_scope_forbidden(Some((
                state.ingress.directory_version(),
                &dir_epoch,
            ))));
        }
        return Err(error_with_dir_version(
            404,
            "Not Found",
            "cert_not_found",
            &format!(
                "certificate ({}, {}) not active for hostname `{}`",
                req_tenant_id, req_cert_id, lookup.hostname
            ),
            state.ingress.directory_version(),
            &dir_epoch,
        ));
    }

    Ok((lookup, material))
}

fn map_cert_fetch_error(
    err: &DirectoryError,
    directory_version: u64,
    directory_epoch: &str,
) -> HttpResponse {
    match err {
        DirectoryError::CertificateNotFound { .. } => error_with_dir_version(
            404,
            "Not Found",
            "cert_not_found",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::DomainNotFound(_) => error_with_dir_version(
            404,
            "Not Found",
            "not_found",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::DomainRevoked(_) => error_with_dir_version(
            403,
            "Forbidden",
            "domain_revoked",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::DomainNotVerified(_) => error_with_dir_version(
            403,
            "Forbidden",
            "domain_not_verified",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::ReservedControlPlaneDomain(_) => error_with_dir_version(
            403,
            "Forbidden",
            "reserved_domain",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::InvalidHostname(_)
        | DirectoryError::InvalidAlias(_)
        | DirectoryError::InvalidPlatformLabel(_)
        | DirectoryError::InvalidInput(_) => error_with_dir_version(
            400,
            "Bad Request",
            "invalid_request",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::Forbidden(_)
        | DirectoryError::UnauthorizedSigner
        | DirectoryError::InvalidVerificationToken => error_with_dir_version(
            403,
            "Forbidden",
            "forbidden",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::DomainAlreadyClaimed(_) => error_with_dir_version(
            409,
            "Conflict",
            "domain_claimed",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::RouteOwnedBySandbox(_) => error_with_dir_version(
            409,
            "Conflict",
            "route_owned_by_sandbox",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
        DirectoryError::RngFailed(_) => error_with_dir_version(
            500,
            "Internal Server Error",
            "internal_error",
            &err.to_string(),
            directory_version,
            directory_epoch,
        ),
    }
}

fn error_with_dir_version(
    status: u16,
    reason: &'static str,
    code: &str,
    message: &str,
    directory_version: u64,
    directory_epoch: &str,
) -> HttpResponse {
    let mut obj = JsonObject::new();
    obj.insert("error".into(), JsonValue::from(code));
    obj.insert("message".into(), JsonValue::from(message));
    obj.insert(
        "directory_version".into(),
        JsonValue::from(directory_version),
    );
    obj.insert("directory_epoch".into(), JsonValue::from(directory_epoch));
    HttpResponse::json(status, reason, &JsonValue::Object(obj))
}

// ============================================================================
// 4. Scoped Router-Token Sandbox Resume & Dataplane Activity Ingest
// ============================================================================

/// Authorize a scoped [`RouterTokenScope`] to resume `id_str` via
/// `POST /internal/v1/sandboxes/<job_id>/resume`.
///
/// Requires `job_id` to be either the `owner_job_id` of a routable tunnel route for
/// `(scope.tenant_id, scope.service_id)` (including paused sandboxes with zero active replicas)
/// or a replica listed in that service's pool, AND verifies that the job's create record belongs
/// to `scope.tenant_id`. Returns uniform `403 Forbidden` for any out-of-scope token.
pub(super) fn handle_internal_scoped_sandbox_resume(
    id_str: &str,
    req: &HttpRequest,
    scope: &RouterTokenScope,
    state: &ApiState,
) -> HttpResponse {
    let dir_ver = state.ingress.directory_version();
    let dir_epoch = state.ingress.directory_epoch_hex();
    let Ok(job_id) = parse_job_id(id_str) else {
        return router_scope_forbidden(Some((dir_ver, &dir_epoch)));
    };
    if !state
        .ingress
        .service_owns_or_lists_job(scope.tenant_id, &scope.service_id, job_id)
    {
        return router_scope_forbidden(Some((dir_ver, &dir_epoch)));
    }
    let Ok(status) = state.backend.query_job(job_id) else {
        return router_scope_forbidden(Some((dir_ver, &dir_epoch)));
    };
    let owns_job = status.found
        && status
            .create_request
            .as_ref()
            .is_some_and(|r| r.tenant_id == scope.tenant_id);
    if !owns_job {
        return router_scope_forbidden(Some((dir_ver, &dir_epoch)));
    }
    handle_resume(id_str, req, AuthIdentity::Tenant(scope.tenant_id), state)
}

/// Admin-only `POST /internal/v1/sandboxes/activity`: ingest a batch of worker-reported
/// dataplane activity samples into `state.idle_tracker`.
pub(super) fn handle_internal_sandbox_activity(
    req: &HttpRequest,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
        }
    };
    let Some(items) = get_non_null(&obj, "samples").and_then(JsonValue::as_array) else {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`samples` must be an array of {job_id, last_active_ms} objects",
        );
    };
    if items.len() > MAX_TELEMETRY_JOB_ACTIVITY {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!("`samples` exceeds maximum batch size of {MAX_TELEMETRY_JOB_ACTIVITY}"),
        );
    }
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let Some(entry) = item.as_object() else {
            return HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                "each activity sample must be a JSON object",
            );
        };
        let Some(raw_id) = get_non_null(entry, "job_id").and_then(JsonValue::as_str) else {
            return HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                "each activity sample requires string `job_id`",
            );
        };
        let job_id = match parse_job_id(raw_id) {
            Ok(id) => id,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &msg);
            }
        };
        let Some(last_active_ms) =
            get_non_null(entry, "last_active_ms").and_then(JsonValue::as_u64)
        else {
            return HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                "each activity sample requires unsigned integer `last_active_ms`",
            );
        };
        parsed.push(JobActivitySample {
            job_id,
            last_active_ms,
        });
    }
    let updated = state.idle_tracker.observe_dataplane_activity_batch(&parsed);
    let mut out = JsonObject::new();
    out.insert("received".into(), JsonValue::from(parsed.len() as u64));
    out.insert("updated".into(), JsonValue::from(updated as u64));
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

// ============================================================================
// 5. Strict Pure-Std RFC 3986 Percent-Decoder & RFC 4648 Base64 Codec
// ============================================================================
