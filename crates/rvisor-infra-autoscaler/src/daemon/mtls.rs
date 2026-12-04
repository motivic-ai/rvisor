//! Mutual TLS (`rvisor-infra-svid`) listener setup, PEM reloader lifecycle, and constant-time
//! Bearer token authentication for the autoscaler HTTP listeners.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[allow(deprecated)]
use ring::constant_time::verify_slices_are_equal;
use rvisor_infra_svid::service::{ServiceMtlsError, ServicePemBootstrap};
use rvisor_infra_svid::{
    MtlsTcpAcceptor, PeerPolicy, SvidPemPaths, SvidRole, SvidRoleKind, build_mtls_server_config,
};

#[cfg(unix)]
use rvisor_infra_svid::{PemSvidReloadHandle, spawn_pem_reloader};

use super::cli::TlsCliConfig;
use crate::error::AutoscalerError;

/// Per-connection HTTP/mTLS handshake and I/O timeout.
pub(crate) const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Authentication policy enforced on an HTTP listener.
#[derive(Clone)]
pub(crate) struct EndpointAuthPolicy {
    /// Whether the underlying transport authenticated the peer via X.509-SVID mTLS.
    pub(crate) mtls_enabled: bool,
    /// Optional expected Bearer token loaded from `--control-token-file` or `--notice-token-file`.
    pub(crate) bearer_token: Option<Arc<String>>,
    /// Explicit loopback-only opt-in (`--allow-insecure-local-http`).
    pub(crate) allow_insecure_local_http: bool,
}

/// Outcome of checking request authentication against [`EndpointAuthPolicy`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum AuthCheck {
    Authorized,
    /// Caller presented missing or invalid Bearer credentials (`401 Unauthorized`).
    Unauthorized,
    /// Endpoint has no authentication configured and `--allow-insecure-local-http` is off (`403 Forbidden`).
    DisabledFailClosed,
}

impl EndpointAuthPolicy {
    /// Check authentication for a mutating endpoint (`POST /v1/shutdown`, `POST /v1/notices*`).
    ///
    /// Fail-closed: if neither mTLS nor a Bearer token nor `--allow-insecure-local-http` is
    /// configured, returns [`AuthCheck::DisabledFailClosed`].
    pub(crate) fn authorize_mutating(&self, authorization_header: Option<&str>) -> AuthCheck {
        if let Some(expected) = &self.bearer_token {
            return if verify_bearer_header(authorization_header, expected) {
                AuthCheck::Authorized
            } else {
                AuthCheck::Unauthorized
            };
        }
        if self.mtls_enabled || self.allow_insecure_local_http {
            return AuthCheck::Authorized;
        }
        AuthCheck::DisabledFailClosed
    }

    /// Check authentication for a read endpoint (`GET /status`).
    ///
    /// Enforces Bearer token when configured; when mTLS is enabled the peer SVID was already
    /// verified during the TLS handshake.
    pub(crate) fn authorize_status_read(&self, authorization_header: Option<&str>) -> AuthCheck {
        if let Some(expected) = &self.bearer_token {
            return if verify_bearer_header(authorization_header, expected) {
                AuthCheck::Authorized
            } else {
                AuthCheck::Unauthorized
            };
        }
        AuthCheck::Authorized
    }
}

/// Verify an `Authorization: Bearer <token>` header in constant time using `ring`.
#[allow(deprecated)]
pub(crate) fn verify_bearer_header(header: Option<&str>, expected_token: &str) -> bool {
    let Some(raw) = header else {
        return false;
    };
    let Some(presented) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    verify_slices_are_equal(presented.as_bytes(), expected_token.as_bytes()).is_ok()
}

/// Read a single-line secret token file (rejecting empty files, whitespace, or control chars).
pub(crate) fn read_token_file(path: &Path, flag_name: &str) -> Result<String, AutoscalerError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        AutoscalerError::InvalidInput(format!(
            "cannot read {flag_name} `{}`: {err}",
            path.display()
        ))
    })?;
    let key = raw.trim();
    if key.is_empty()
        || key.contains(char::is_whitespace)
        || key.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(AutoscalerError::InvalidInput(format!(
            "{flag_name} must hold one token without whitespace"
        )));
    }
    Ok(key.to_owned())
}

/// Live mTLS acceptors and PEM reloader handle constructed from `--tls-*`.
pub(crate) struct DaemonMtlsRuntime {
    pub(crate) status_acceptor: Arc<MtlsTcpAcceptor>,
    pub(crate) notice_acceptor: Arc<MtlsTcpAcceptor>,
    #[cfg(unix)]
    _reloader_handle: Option<PemSvidReloadHandle>,
}

/// Load leaf SVID + trust bundle from disk, validate `Autoscaler` role, build mTLS acceptors,
/// and start background PEM reload on SIGHUP / poll interval.
pub(crate) fn build_mtls_runtime(tls: &TlsCliConfig) -> Result<DaemonMtlsRuntime, AutoscalerError> {
    let paths = SvidPemPaths {
        cert_chain: tls.cert_path.clone(),
        private_key: tls.key_path.clone(),
        trust_bundle: tls.ca_path.clone(),
        trust_domain: tls.trust_domain.clone(),
    };
    let loaded =
        ServicePemBootstrap::load_from_paths(paths, &tls.trust_domain, &tls.region).map_err(
            |err| match err {
                ServiceMtlsError::RegionMismatch { expected, actual } => {
                    AutoscalerError::InvalidInput(format!(
                        "loaded TLS leaf SVID region '{actual}' does not match --tls-region '{expected}'"
                    ))
                }
                other => {
                    AutoscalerError::InvalidInput(format!("failed to load TLS SVID PEMs: {other}"))
                }
            },
        )?;
    let parsed_role = loaded.local_svid.role().map_err(|err| {
        AutoscalerError::InvalidInput(format!(
            "loaded TLS leaf SVID {} has invalid SPIFFE role: {err}",
            loaded.local_svid
        ))
    })?;
    if !matches!(parsed_role, SvidRole::Autoscaler { .. }) {
        return Err(AutoscalerError::InvalidInput(format!(
            "loaded TLS leaf SVID has role {:?}; expected Autoscaler in region '{}'",
            parsed_role.kind(),
            tls.region
        )));
    }
    let reloader = loaded
        .reloader()
        .with_expected_role(SvidRoleKind::Autoscaler);

    let status_policy = PeerPolicy::roles_in_region(
        &tls.trust_domain,
        &tls.region,
        [
            SvidRoleKind::Api,
            SvidRoleKind::Scheduler,
            SvidRoleKind::Autoscaler,
            SvidRoleKind::Membership,
        ],
    );
    let notice_policy = PeerPolicy::roles_in_region(
        &tls.trust_domain,
        &tls.region,
        [
            SvidRoleKind::Worker,
            SvidRoleKind::Api,
            SvidRoleKind::Scheduler,
            SvidRoleKind::Autoscaler,
            SvidRoleKind::Membership,
        ],
    );

    let status_cfg = build_mtls_server_config(
        Arc::clone(&loaded.resolver),
        loaded.trust_bundle.clone(),
        status_policy,
    )
    .map_err(|err| {
        AutoscalerError::InvalidInput(format!("failed to build status mTLS server config: {err}"))
    })?;
    let notice_cfg = build_mtls_server_config(
        Arc::clone(&loaded.resolver),
        loaded.trust_bundle.clone(),
        notice_policy,
    )
    .map_err(|err| {
        AutoscalerError::InvalidInput(format!(
            "failed to build spot-notice mTLS server config: {err}"
        ))
    })?;

    let status_acceptor =
        Arc::new(MtlsTcpAcceptor::new(status_cfg).with_handshake_timeout(HTTP_IO_TIMEOUT));
    let notice_acceptor =
        Arc::new(MtlsTcpAcceptor::new(notice_cfg).with_handshake_timeout(HTTP_IO_TIMEOUT));

    #[cfg(unix)]
    let reloader_handle = {
        let poll_interval = if tls.reload_interval_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(tls.reload_interval_secs))
        };
        let handle = spawn_pem_reloader(reloader, poll_interval, |_, _| {}).map_err(|err| {
            AutoscalerError::InvalidInput(format!("failed to start TLS PEM reloader: {err}"))
        })?;
        Some(handle)
    };

    Ok(DaemonMtlsRuntime {
        status_acceptor,
        notice_acceptor,
        #[cfg(unix)]
        _reloader_handle: reloader_handle,
    })
}
