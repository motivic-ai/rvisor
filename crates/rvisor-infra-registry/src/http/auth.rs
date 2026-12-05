//! Peer X.509-SVID role extraction and per-endpoint RBAC enforcement for
//! `rvisor-infra-registry` HTTP endpoints.
//!
//! # Policy
//! - Plaintext connections (`peer_role: None`) are allowed for local/test setups.
//! - mTLS connections MUST extract the verified peer [`SvidRoleKind`] from the peer certificate
//!   chain presented during the TLS 1.3 handshake (fail-closed if extraction fails) and enforce
//!   per-endpoint RBAC before dispatching to route handlers:
//!   - **Read & health endpoints** (`GET /healthz`, `GET /v1/version`, `GET /v1/templates/...`,
//!     `GET /v1/images`, `GET /v1/images/<name>`, `GET /v1/snapshots`, `GET /v1/snapshots/...`,
//!     `GET /v1/builds`, `GET /v1/builds/...`, `GET /v1/families`, `GET /v1/profiles`,
//!     `GET /v1/replication/status`): allowed for any authenticated client role that passed the
//!     mTLS client-role allowlist.
//!   - **Worker + control-plane family snapshot lifecycle** (`POST /v1/families`,
//!     `POST /v1/families/<id>/snapshots`, `DELETE /v1/families/<id>/snapshots/<blob_id>`):
//!     allowed for [`SvidRoleKind::Api`] and [`SvidRoleKind::Worker`].
//!   - **Control-plane-only mutations** (`POST /v1/gc/run`, `POST /v1/gc/families/run`,
//!     `POST /v1/regions/<id>/state`, `POST /v1/regions/<id>/evacuate`,
//!     `POST /v1/builds/<v>`, `POST /v1/builds/<v>/active`, `DELETE /v1/builds/<v>`,
//!     `POST /v1/templates/...`, `DELETE /v1/templates/...`,
//!     `PUT /v1/images/<name>`, `DELETE /v1/images/<name>`,
//!     `POST /v1/snapshots/<id>`, `PUT /v1/snapshots/<name>`, `DELETE /v1/snapshots/<id|name>`,
//!     `DELETE /v1/families/<id>/base_image`, `PUT /v1/profiles`, `DELETE /v1/profiles`):
//!     restricted strictly to [`SvidRoleKind::Api`].

use rustls_pki_types::CertificateDer;
use rvisor_infra_svid::{SvidRoleKind, extract_peer_svid};

use super::{HttpRequest, HttpResponse};

/// Extract the verified [`SvidRoleKind`] from the peer certificate chain of a completed TLS 1.3
/// mTLS server handshake.
///
/// Fails closed if the peer presented no certificate, the leaf lacks a valid SPIFFE URI SAN, or
/// its SPIFFE role path is malformed.
pub(crate) fn extract_peer_role(
    peer_certs: Option<&[CertificateDer<'_>]>,
) -> Result<SvidRoleKind, String> {
    let svid = extract_peer_svid(peer_certs)
        .map_err(|err| format!("failed to extract peer X.509-SVID identity: {err}"))?;
    let role = svid
        .role()
        .map_err(|err| format!("failed to parse peer X.509-SVID role: {err}"))?;
    Ok(role.kind())
}

/// Enforce per-endpoint RBAC on `req`.
///
/// Returns `Ok(())` when `req.peer_role` is `None` (plaintext mode), when the request targets the
/// OCI Distribution v2 surface (`/v2` or `/v2/...`, which is authenticated via OCI Bearer tokens),
/// or when the verified mTLS peer role is authorized for `(req.method, req.path)`. Otherwise
/// returns a `403 Forbidden` JSON [`HttpResponse`].
pub fn authorize_request(req: &HttpRequest) -> Result<(), HttpResponse> {
    if req.path == "/v2" || req.path.starts_with("/v2/") {
        return Ok(());
    }

    let Some(role) = req.peer_role else {
        return Ok(());
    };

    if is_role_authorized(role, req.method.as_str(), req.path.as_str()) {
        return Ok(());
    }

    Err(HttpResponse::json_error(
        403,
        "Forbidden",
        &format!(
            "client role {:?} is not authorized for {} {}",
            role, req.method, req.path
        ),
    ))
}

fn is_role_authorized(role: SvidRoleKind, method: &str, path: &str) -> bool {
    // Control-plane API role is authorized for all registry endpoints.
    if role == SvidRoleKind::Api {
        return true;
    }

    // All read-only GET endpoints (health, version, templates, snapshots, builds, families,
    // profiles, replication status) are allowed for every authenticated client role that passed
    // the mTLS handshake allowlist.
    if method == "GET" {
        return true;
    }

    // Non-mutating or unsupported methods (e.g. HEAD/OPTIONS/PATCH) fall through to route dispatch
    // which returns 405 Method Not Allowed or 404 Not Found without mutating state.
    if !matches!(method, "POST" | "PUT" | "DELETE") {
        return true;
    }

    // Workers may create families and register/drop family snapshot leases for committed
    // snapshots, but may NOT mutate GC, regions, builds, templates, base_image pins, retained
    // snapshots, or tenant working-set profiles.
    if role == SvidRoleKind::Worker && is_worker_family_snapshot_mutation(method, path) {
        return true;
    }

    false
}

fn is_worker_family_snapshot_mutation(method: &str, path: &str) -> bool {
    match method {
        "POST" if path == "/v1/families" => true,
        "POST" => {
            let Some(rest) = path.strip_prefix("/v1/families/") else {
                return false;
            };
            matches!(rest.split_once('/'), Some((id, "snapshots")) if !id.is_empty())
        }
        "DELETE" => {
            let Some(rest) = path.strip_prefix("/v1/families/") else {
                return false;
            };
            let Some((id, after_id)) = rest.split_once('/') else {
                return false;
            };
            let Some(blob) = after_id.strip_prefix("snapshots/") else {
                return false;
            };
            if id.is_empty() || blob.is_empty() {
                return false;
            }
            if !blob.contains('/') {
                return true;
            }
            matches!(
                blob.split_once('/'),
                Some(("d" | "i", rest)) if !rest.is_empty() && !rest.contains('/')
            )
        }
        _ => false,
    }
}
