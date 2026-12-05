use crate::http::{HttpRequest, HttpResponse};
use crate::locations::{LOCATIONS_PREFIX, LocationAuth};
use crate::mtls::VerifiedApiPeer;
use crate::router_tokens::{
    RouterTokenScope, dispatch_internal_router_tokens, router_scope_forbidden,
};
use crate::routes::require_admin;
use crate::routes::{ApiState, extract_bearer_token};
use crate::service_auth::{
    SERVICE_AUTH_SNAPSHOT_PATH, SERVICE_AUTH_VERIFY_PATH, handle_internal_service_auth_snapshot,
    handle_internal_service_auth_verify,
};
use crate::tenancy::AuthIdentity;
use rvisor_infra_svid::SvidRoleKind;

use super::INGRESS_VERSION_PATH;
use super::handlers::{
    handle_internal_alias_lookup, handle_internal_cert_fetch, handle_internal_ingress_sign,
    handle_internal_ingress_version, handle_internal_ingress_wakeup,
    handle_internal_sandbox_activity, handle_internal_scoped_sandbox_resume,
};

/// Returns `true` for internal signer-token-capable endpoints (`/certs/fetch`, `/sign`,
/// `/service-auth*`, `/version`, and `/v1/internal/locations/<job_id>`).
pub(crate) fn is_internal_signer_path(path: &str) -> bool {
    path.starts_with(LOCATIONS_PREFIX)
        || matches!(
            path,
            "/v1/internal/ingress/certs/fetch"
                | "/v1/internal/ingress/sign"
                | SERVICE_AUTH_SNAPSHOT_PATH
                | SERVICE_AUTH_VERIFY_PATH
                | INGRESS_VERSION_PATH
        )
}

/// Dispatch internal admin-only endpoints (`/v1/internal/aliases`, `/v1/internal/ingress/wakeup`).
pub(crate) fn dispatch_internal_admin(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_admin(
        auth,
        true,
        "tenant API keys cannot access internal ingress or alias endpoints",
    ) {
        return resp;
    }

    if req.path == "/v1/internal/aliases" {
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
        return handle_internal_alias_lookup(req, state);
    }

    if req.path == "/v1/internal/triggers/cron" {
        return crate::cron::dispatch_internal_cron_triggers(req, state);
    }

    if req.path == "/v1/internal/ingress/wakeup" {
        if req.method != "POST" {
            return HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            )
            .with_header("Allow", "POST");
        }
        return handle_internal_ingress_wakeup(req, state, None);
    }

    if req.path.starts_with("/v1/internal/services/") {
        return dispatch_internal_router_tokens(req, auth, state);
    }

    if req.path == "/v1/internal/functions" {
        return crate::functions::handle_internal_list_functions(req, state);
    }

    if req.path == "/v1/internal/functions/scale" {
        return crate::functions::handle_internal_scale_function(req, state);
    }

    if req.path == "/v1/internal/workflows" {
        return crate::workflows::dispatch_internal_workflows(req, state);
    }

    if req.path == "/v1/internal/secrets/resolve" {
        return crate::secrets::dispatch_internal_secrets_resolve(req, state);
    }

    if req.path == "/v1/internal/billing/credits" || req.path == "/v1/internal/billing/debits" {
        return crate::billing::dispatch_internal_billing(req, state);
    }

    if req.path == "/v1/internal/sandboxes/activity" {
        if req.method != "POST" {
            return HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            )
            .with_header("Allow", "POST");
        }
        return handle_internal_sandbox_activity(req, state);
    }

    HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        "unknown internal route",
    )
}

/// Dispatch `POST /v1/internal/ingress/wakeup` for an authenticated scoped router token.
pub(crate) fn dispatch_scoped_ingress_wakeup(
    req: &HttpRequest,
    scope: &RouterTokenScope,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "POST" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use POST",
        )
        .with_header("Allow", "POST");
    }
    handle_internal_ingress_wakeup(req, state, Some(scope))
}

/// Dispatch `POST /internal/v1/sandboxes/<job_id>/resume` for an authenticated scoped router token.
pub(crate) fn dispatch_scoped_sandbox_resume(
    id_str: &str,
    req: &HttpRequest,
    scope: &RouterTokenScope,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "POST" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use POST",
        )
        .with_header("Allow", "POST");
    }
    handle_internal_scoped_sandbox_resume(id_str, req, scope, state)
}

enum InternalSignerAuth {
    Unscoped,
    ScopedRouter(RouterTokenScope),
}

impl InternalSignerAuth {
    fn router_scope(&self) -> Option<&RouterTokenScope> {
        match self {
            Self::Unscoped => None,
            Self::ScopedRouter(scope) => Some(scope),
        }
    }
}

/// Dispatch internal signer endpoints (`/v1/internal/ingress/certs/fetch`, `/v1/internal/ingress/sign`,
/// `/v1/internal/ingress/service-auth`, `/v1/internal/ingress/service-auth/verify`,
/// `/v1/internal/ingress/version`, `/v1/internal/locations/<job_id>`).
///
/// Strictly requires EITHER a constant-time match against `ingress_signer_token` (when
/// configured), `AuthIdentity::Admin`, a scoped service router credential (for `service-auth`
/// snapshot, `sign`, `version`, and the location of a job in its own pool only), or (for
/// `/v1/internal/locations/<job_id>` only, #2352) a verified `SvidRoleKind::Worker` mTLS peer
/// scoped to jobs sharing a home network or mesh with a job placed on that worker. Never permits
/// tenant API keys (`403`) or unauthenticated callers (`401`).
pub(crate) fn dispatch_internal_signer(
    req: &HttpRequest,
    state: &ApiState,
    peer: Option<&VerifiedApiPeer>,
) -> HttpResponse {
    if let Some(job_id) = req.path.strip_prefix(LOCATIONS_PREFIX)
        && extract_bearer_token(req).is_none()
        && let Some(peer) = peer
    {
        if peer.role == SvidRoleKind::Worker {
            return crate::locations::handle_internal_location(
                req,
                job_id,
                state,
                LocationAuth::WorkerPeer(peer),
            );
        }
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "worker SVID role or bearer credential required for location lookup",
        );
    }

    let signer_auth = match authenticate_ingress_signer(req, state) {
        Ok(auth) => auth,
        Err(resp) => return resp,
    };

    if let Some(job_id) = req.path.strip_prefix(LOCATIONS_PREFIX) {
        let loc_auth = match signer_auth.router_scope() {
            Some(scope) => LocationAuth::ScopedRouter(scope),
            None => LocationAuth::Unscoped,
        };
        return crate::locations::handle_internal_location(req, job_id, state, loc_auth);
    }

    if req.path == SERVICE_AUTH_SNAPSHOT_PATH {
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
        return handle_internal_service_auth_snapshot(req, state, signer_auth.router_scope());
    }

    if req.path == INGRESS_VERSION_PATH {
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
        return handle_internal_ingress_version(req, state);
    }

    if (req.path == "/v1/internal/ingress/certs/fetch" || req.path == SERVICE_AUTH_VERIFY_PATH)
        && signer_auth.router_scope().is_some()
    {
        let dir_epoch = state.ingress.directory_epoch_hex();
        return router_scope_forbidden(Some((state.ingress.directory_version(), &dir_epoch)));
    }

    if req.method != "POST" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use POST",
        )
        .with_header("Allow", "POST");
    }

    if req.path == "/v1/internal/ingress/certs/fetch" {
        return handle_internal_cert_fetch(req, state);
    }
    if req.path == "/v1/internal/ingress/sign" {
        return handle_internal_ingress_sign(req, state, signer_auth.router_scope());
    }
    if req.path == SERVICE_AUTH_VERIFY_PATH {
        return handle_internal_service_auth_verify(req, state);
    }

    HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        "unknown internal signer route",
    )
}

fn authenticate_ingress_signer(
    req: &HttpRequest,
    state: &ApiState,
) -> Result<InternalSignerAuth, HttpResponse> {
    let unauthorized = || {
        HttpResponse::error(
            true,
            401,
            "Unauthorized",
            "unauthorized",
            "admin or ingress signer Authorization: Bearer <token> required",
        )
        .with_header("WWW-Authenticate", "Bearer")
    };

    let Some(token) = extract_bearer_token(req) else {
        return Err(unauthorized());
    };

    if let Some(ref signer_key) = state.ingress_signer_key
        && signer_key.verify(token)
    {
        return Ok(InternalSignerAuth::Unscoped);
    }

    if let Some(ref admin_key) = state.admin_key
        && admin_key.verify(token)
    {
        return Ok(InternalSignerAuth::Unscoped);
    }

    if let Some(scope) = state.router_tokens.authenticate(token) {
        return Ok(InternalSignerAuth::ScopedRouter(scope));
    }

    if state.tenants.authenticate_token(token).is_some() {
        return Err(HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "tenant API keys cannot access internal ingress signer endpoints",
        ));
    }

    Err(unauthorized())
}

// ----------------------------------------------------------------------------
// Endpoint 1: `GET /v1/internal/aliases?network_id=<u64>&alias=<name>`
// ----------------------------------------------------------------------------
