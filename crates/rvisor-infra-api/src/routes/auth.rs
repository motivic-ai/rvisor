#[cfg(test)]
use crate::tenancy::constant_time_eq;
use rvisor_protocol::ProjectId;

use crate::http::{HttpRequest, HttpResponse, trim_ascii_ows};
use crate::router_tokens::router_scope_forbidden;
use crate::tenancy::AuthIdentity;

use super::{ApiState, DEFAULT_TENANT_ID};

pub(crate) fn extract_bearer_token(req: &HttpRequest) -> Option<&str> {
    let mut auth_headers = req.headers_named("authorization");
    let raw = auth_headers.next()?;
    if auth_headers.next().is_some() {
        // Reject duplicate Authorization headers.
        return None;
    }
    let trimmed = trim_ascii_ows(raw);
    let (scheme, rest) = trimmed.split_once([' ', '\t'])?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = trim_ascii_ows(rest);
    if token.is_empty() || token.bytes().any(|b| b == b' ' || b == b'\t') {
        return None;
    }
    Some(token)
}

pub(crate) fn authenticate_request(
    req: &HttpRequest,
    state: &ApiState,
    wants_json: bool,
) -> Result<AuthIdentity, HttpResponse> {
    let has_admin = state.admin_key.is_some();
    let has_tenants = state.tenants.has_tenants();
    if !has_admin && !has_tenants {
        if let Some(token) = extract_bearer_token(req) {
            if let Some(ref signer_key) = state.ingress_signer_key
                && signer_key.verify(token)
            {
                return Err(HttpResponse::error(
                    wants_json,
                    403,
                    "Forbidden",
                    "forbidden",
                    "ingress signer token is restricted to internal cert fetch and signing endpoints",
                ));
            }
            if state.router_tokens.authenticate(token).is_some() {
                return Err(router_scope_forbidden(None));
            }
        }
        return Ok(AuthIdentity::Unauthenticated);
    }

    let unauthorized = || {
        HttpResponse::error(
            wants_json,
            401,
            "Unauthorized",
            "unauthorized",
            "missing or invalid Authorization: Bearer <key>",
        )
        .with_header("WWW-Authenticate", "Bearer")
    };

    let Some(token) = extract_bearer_token(req) else {
        return Err(unauthorized());
    };

    if let Some(ref admin) = state.admin_key
        && admin.verify(token)
    {
        return Ok(AuthIdentity::Admin);
    }

    if let Some(tenant_id) = state.tenants.authenticate_token(token) {
        if let Some(rec) = state.tenants.get_tenant(tenant_id)
            && !rec.enabled
        {
            return Err(HttpResponse::error(
                wants_json,
                403,
                "Forbidden",
                "tenant_disabled",
                &format!("tenant {tenant_id} is disabled"),
            ));
        }
        return Ok(AuthIdentity::Tenant(tenant_id));
    }

    if let Some(ref signer_key) = state.ingress_signer_key
        && signer_key.verify(token)
    {
        return Err(HttpResponse::error(
            wants_json,
            403,
            "Forbidden",
            "forbidden",
            "ingress signer token is restricted to internal cert fetch and signing endpoints",
        ));
    }

    if state.router_tokens.authenticate(token).is_some() {
        return Err(router_scope_forbidden(None));
    }

    Err(unauthorized())
}

#[cfg(test)]
pub(super) fn is_authorized(req: &HttpRequest, expected_key: &str) -> bool {
    let Some(token) = extract_bearer_token(req) else {
        return false;
    };
    constant_time_eq(token.as_bytes(), expected_key.as_bytes())
}

/// Strictly true ONLY for an authenticated `Admin` principal — NEVER for `Unauthenticated` (B2).
pub(super) fn is_admin_identity(auth: AuthIdentity) -> bool {
    matches!(auth, AuthIdentity::Admin)
}

pub(crate) fn require_admin(
    auth: AuthIdentity,
    wants_json: bool,
    tenant_msg: &str,
) -> Result<(), HttpResponse> {
    match auth {
        AuthIdentity::Admin => Ok(()),
        AuthIdentity::Unauthenticated => Err(HttpResponse::error(
            wants_json,
            401,
            "Unauthorized",
            "unauthorized",
            "admin Authorization: Bearer <key> required",
        )
        .with_header("WWW-Authenticate", "Bearer")),
        AuthIdentity::Tenant(_) => Err(HttpResponse::error(
            wants_json,
            403,
            "Forbidden",
            "forbidden",
            tenant_msg,
        )),
    }
}

pub(crate) fn require_authenticated(
    auth: AuthIdentity,
    wants_json: bool,
) -> Result<(), HttpResponse> {
    match auth {
        AuthIdentity::Admin | AuthIdentity::Tenant(_) => Ok(()),
        AuthIdentity::Unauthenticated => Err(HttpResponse::error(
            wants_json,
            401,
            "Unauthorized",
            "unauthorized",
            "missing or invalid Authorization: Bearer <key>",
        )
        .with_header("WWW-Authenticate", "Bearer")),
    }
}

fn parse_tenant_id_allow_zero(raw: &str) -> Result<ProjectId, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid tenant_id `{raw}`"));
    }
    trimmed
        .parse::<u64>()
        .map_err(|_| format!("invalid tenant_id `{raw}`"))
}

/// Unified public-API tenant resolution:
/// - `Tenant(tid)` always resolves to `tid` and rejects a mismatched explicit `tenant_id` (403).
/// - `Admin` and dev-mode `Unauthenticated` resolve explicit `tenant_id` (rejecting `0` or
///   malformed values with 400 `invalid_tenant_id`), or default to `DEFAULT_TENANT_ID` (`1`).
pub(crate) fn resolve_tenant_context(
    auth: AuthIdentity,
    req: &HttpRequest,
    body_tenant_id: Option<ProjectId>,
) -> Result<ProjectId, HttpResponse> {
    let query_tid = match req.query_param("tenant_id") {
        Some(raw) => Some(parse_tenant_id(raw).map_err(|msg| {
            HttpResponse::error(true, 400, "Bad Request", "invalid_tenant_id", &msg)
        })?),
        None => None,
    };
    if let Some(0) = body_tenant_id {
        return Err(HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_tenant_id",
            "tenant_id must be non-zero",
        ));
    }
    if let (Some(b), Some(q)) = (body_tenant_id, query_tid)
        && b != q
    {
        return Err(HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_tenant_id",
            "conflicting tenant_id in query and request body",
        ));
    }
    let explicit = body_tenant_id.or(query_tid);
    match auth {
        AuthIdentity::Tenant(tid) => {
            if let Some(req_tid) = explicit
                && req_tid != tid
            {
                return Err(HttpResponse::error(
                    true,
                    403,
                    "Forbidden",
                    "forbidden",
                    "cannot access another tenant's resources",
                ));
            }
            Ok(tid)
        }
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => {
            Ok(explicit.unwrap_or(DEFAULT_TENANT_ID))
        }
    }
}

pub(super) fn parse_tenant_id(raw: &str) -> Result<ProjectId, String> {
    let tid = parse_tenant_id_allow_zero(raw)?;
    if tid == 0 {
        return Err("tenant_id must be non-zero".to_owned());
    }
    Ok(tid)
}
