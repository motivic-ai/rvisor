//! X.509-SVID mTLS 1.3 helpers and live PEM hot-reload coordination for `rvisor-worker-data`
//! upstream connections to `rvisor-infra-data`.
//!
//! Enforces:
//! - TLS 1.3-only mutual authentication with session resumption disabled so every new upstream
//!   connection performs fresh X.509-SVID chain, expiration, and SPIFFE role/region/shard checks.
//! - Live `SIGHUP` and optional periodic PEM hot-reload through [`rvisor_infra_svid::pem::PemSvidReloader`].

use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use rvisor_infra_svid::pem::{
    PemReloadOutcome, PemReloadTrigger, PemSvidError, PemSvidReloadHandle, PemSvidReloader,
    SvidPemPaths, spawn_pem_reloader,
};
use rvisor_infra_svid::{
    ParsedCert, PeerPolicy, RotatingSvidStore, SvidRole, SvidRoleKind, SvidServerCertVerifier,
    TrustBundleStore,
};

use crate::error::WorkerDataError;
use crate::upstream::SocketDataUpstreamRelay;

/// Default TLS SNI server name used when connecting to internal `rvisor-infra-data` servers.
pub const DEFAULT_DATA_TLS_SERVER_NAME: &str = "rvisor-data.internal";

/// Default SPIFFE `SvidRole::Log` shard identifier for `rvisor-infra-data` servers
/// (`spiffe://<trust_domain>/region/<region>/log/data/<node>`).
pub const DEFAULT_DATA_SVID_SHARD: &str = "data";

/// Default on-disk X.509-SVID PEM hot-reload polling interval in milliseconds (`5_000 ms`).
pub const DEFAULT_SVID_RELOAD_INTERVAL_MS: u64 = 5_000;

/// Parses a hostname or IP string into an owned TLS [`ServerName`].
pub fn parse_server_name(host: &str) -> Result<ServerName<'static>, WorkerDataError> {
    if host.trim().is_empty() || host.trim() != host {
        return Err(WorkerDataError::InvalidConfig(format!(
            "invalid TLS server name {host:?}: must be non-empty without surrounding whitespace"
        )));
    }
    ServerName::try_from(host.to_owned()).map_err(|e| {
        WorkerDataError::InvalidConfig(format!("invalid TLS server name {host:?}: {e}"))
    })
}

pub(crate) fn map_pem_svid_error(paths: &SvidPemPaths, err: PemSvidError) -> WorkerDataError {
    match err {
        PemSvidError::ChainVerificationFailed(_) => WorkerDataError::InvalidConfig(format!(
            "{} against trust bundle {} ({err})",
            paths.cert_chain.display(),
            paths.trust_bundle.display()
        )),
        PemSvidError::TrustDomainMismatch { .. } => {
            WorkerDataError::InvalidConfig(format!("{} ({err})", paths.cert_chain.display()))
        }
        other => WorkerDataError::InvalidConfig(other.to_string()),
    }
}

fn reload_interval(reload_interval_ms: u64) -> Option<Duration> {
    (reload_interval_ms > 0).then(|| Duration::from_millis(reload_interval_ms))
}

pub(crate) fn spawn_tls_reloader(
    reloader: PemSvidReloader,
    relay: Arc<SocketDataUpstreamRelay>,
    reload_interval_ms: u64,
) -> Result<PemSvidReloadHandle, WorkerDataError> {
    let mut last_periodic_err = None;
    spawn_pem_reloader(
        reloader,
        reload_interval(reload_interval_ms),
        move |trigger, res| {
            handle_reload_event(&relay, &mut last_periodic_err, trigger, res);
        },
    )
    .map_err(|e| WorkerDataError::InvalidConfig(e.to_string()))
}

fn handle_reload_event(
    relay: &SocketDataUpstreamRelay,
    last_periodic_err: &mut Option<String>,
    trigger: PemReloadTrigger,
    res: Result<&PemReloadOutcome, &PemSvidError>,
) {
    match res {
        Ok(PemReloadOutcome::Swapped(id)) => {
            relay.evict_idle_connections();
            *last_periodic_err = None;
            eprintln!("rvisor-worker-data: reloaded SVID {id}");
        }
        Ok(PemReloadOutcome::Unchanged) => {
            *last_periodic_err = None;
        }
        Err(e) if trigger == PemReloadTrigger::Sighup => {
            eprintln!("rvisor-worker-data: SVID reload failed: {e}");
        }
        Err(e) => {
            let msg = e.to_string();
            if last_periodic_err.as_deref() != Some(msg.as_str()) {
                eprintln!("rvisor-worker-data: SVID reload failed: {msg}");
                *last_periodic_err = Some(msg);
            }
        }
    }
}

#[derive(Debug)]
struct DataUpstreamServerCertVerifier {
    inner: SvidServerCertVerifier,
    expected_trust_domain: String,
    expected_region: String,
    expected_shard: Option<String>,
}

impl ServerCertVerifier for DataUpstreamServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;

        let parsed = ParsedCert::from_der(end_entity.as_ref())
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        let svid_id = parsed.spiffe_id().map_err(|_| {
            rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
        })?;
        if svid_id.trust_domain != self.expected_trust_domain {
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }

        match svid_id.role() {
            Ok(SvidRole::Log { region, shard, .. }) => {
                if region != self.expected_region {
                    return Err(rustls::Error::InvalidCertificate(
                        CertificateError::ApplicationVerificationFailure,
                    ));
                }
                if let Some(ref expected_shard) = self.expected_shard
                    && shard != *expected_shard
                {
                    return Err(rustls::Error::InvalidCertificate(
                        CertificateError::ApplicationVerificationFailure,
                    ));
                }
                Ok(ServerCertVerified::assertion())
            }
            _ => Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Builds a TLS 1.3-only mTLS [`ClientConfig`] (with session resumption disabled) for connecting
/// to `rvisor-infra-data` servers.
///
/// Enforces:
/// - Live trust-bundle chain and expiration verification via [`SvidServerCertVerifier`].
/// - Server SPIFFE identity matching `trust_domain`, `region`, and [`SvidRole::Log`].
/// - When `expected_shard` is `Some(shard)`, additionally requires `SvidRole::Log { shard, .. }`
///   to match `shard` exactly (e.g. [`DEFAULT_DATA_SVID_SHARD`]).
pub fn build_data_upstream_client_tls(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: &str,
    region: &str,
    expected_shard: Option<&str>,
) -> Result<Arc<ClientConfig>, WorkerDataError> {
    if trust_domain.trim().is_empty() {
        return Err(WorkerDataError::InvalidConfig(
            "TLS trust_domain must not be empty".into(),
        ));
    }
    if region.trim().is_empty() {
        return Err(WorkerDataError::InvalidConfig(
            "TLS region must not be empty".into(),
        ));
    }
    if let Some(shard) = expected_shard
        && shard.trim().is_empty()
    {
        return Err(WorkerDataError::InvalidConfig(
            "TLS expected_shard must not be empty".into(),
        ));
    }

    let policy = PeerPolicy::roles_in_region(trust_domain, region, [SvidRoleKind::Log]);
    let inner = SvidServerCertVerifier::new(trust_bundle, policy);
    let verifier = Arc::new(DataUpstreamServerCertVerifier {
        inner,
        expected_trust_domain: trust_domain.to_owned(),
        expected_region: region.to_owned(),
        expected_shard: expected_shard.map(str::to_owned),
    });

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| {
            WorkerDataError::InvalidConfig(format!("failed to build mTLS 1.3 ClientConfig: {e}"))
        })?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_cert_resolver(resolver);
    cfg.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upstream::UpstreamEndpoint;
    use rvisor_infra_svid::SvidId;

    #[test]
    fn zero_reload_interval_disables_the_periodic_reload() {
        assert_eq!(reload_interval(0), None);
        assert_eq!(reload_interval(1), Some(Duration::from_millis(1)));
        assert_eq!(
            reload_interval(DEFAULT_SVID_RELOAD_INTERVAL_MS),
            Some(Duration::from_millis(5_000))
        );
    }

    #[test]
    fn reload_hook_evicts_pool_only_on_swapped_and_tracks_periodic_errors() {
        let relay =
            SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp("127.0.0.1:1".into())])
                .expect("relay");
        let id = SvidId::from_role("rvisor.test", &SvidRole::worker("us-west", "w1")).unwrap();
        let err = PemSvidError::ReloadFailed("bad pem".into());
        let mut last_err = None;

        // Unchanged does not evict.
        handle_reload_event(
            &relay,
            &mut last_err,
            PemReloadTrigger::Interval,
            Ok(&PemReloadOutcome::Unchanged),
        );
        assert_eq!(relay.pool_epoch(), 0);
        assert!(last_err.is_none());

        // Interval error does not evict and records error for deduplication.
        handle_reload_event(&relay, &mut last_err, PemReloadTrigger::Interval, Err(&err));
        assert_eq!(relay.pool_epoch(), 0);
        assert_eq!(last_err.as_deref(), Some(err.to_string().as_str()));

        // SIGHUP error does not evict.
        handle_reload_event(&relay, &mut last_err, PemReloadTrigger::Sighup, Err(&err));
        assert_eq!(relay.pool_epoch(), 0);

        // Unchanged clears recorded periodic error without evicting.
        handle_reload_event(
            &relay,
            &mut last_err,
            PemReloadTrigger::Interval,
            Ok(&PemReloadOutcome::Unchanged),
        );
        assert_eq!(relay.pool_epoch(), 0);
        assert!(last_err.is_none());

        // Swapped (Interval and SIGHUP) evicts and clears recorded periodic error.
        last_err = Some("stale".into());
        handle_reload_event(
            &relay,
            &mut last_err,
            PemReloadTrigger::Interval,
            Ok(&PemReloadOutcome::Swapped(id.clone())),
        );
        assert_eq!(relay.pool_epoch(), 1);
        assert!(last_err.is_none());

        last_err = Some("stale".into());
        handle_reload_event(
            &relay,
            &mut last_err,
            PemReloadTrigger::Sighup,
            Ok(&PemReloadOutcome::Swapped(id)),
        );
        assert_eq!(relay.pool_epoch(), 2);
        assert!(last_err.is_none());
    }
}
