//! X.509-SVID mTLS 1.3 helpers and live PEM hot-reload coordination for `rvisor-worker-data`
//! upstream connections to `rvisor-infra-data`.
//!
//! Enforces:
//! - TLS 1.3-only mutual authentication with session resumption disabled so every new upstream
//!   connection performs fresh X.509-SVID chain, expiration, and SPIFFE role/region/shard checks.
//! - Live `SIGHUP` and optional periodic PEM hot-reload through [`rvisor_infra_svid::pem::PemSvidReloader`].

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use rvisor_infra_svid::pem::{PemSvidError, PemSvidReloader, SvidPemPaths};
#[cfg(unix)]
use rvisor_infra_svid::pem::{PemSvidReloadHandle, spawn_sighup_reloader_with_hook};
use rvisor_infra_svid::{
    ParsedCert, PeerPolicy, RotatingSvidStore, SvidRole, SvidRoleKind, SvidRotationWorker,
    SvidServerCertVerifier, TrustBundleStore,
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

pub(crate) fn fingerprint_pem_files(paths: &SvidPemPaths) -> io::Result<u64> {
    let mut h = DefaultHasher::new();
    for path in [&paths.cert_chain, &paths.private_key, &paths.trust_bundle] {
        fs::read(path)?.hash(&mut h);
    }
    Ok(h.finish())
}

pub(crate) struct TlsReloaderGuard {
    #[cfg(unix)]
    _sighup: PemSvidReloadHandle,
    _periodic: Option<SvidRotationWorker>,
}

pub(crate) fn spawn_tls_reloader(
    reloader: PemSvidReloader,
    relay: Arc<SocketDataUpstreamRelay>,
    initial_fp: Option<u64>,
    reload_interval_ms: u64,
) -> Result<TlsReloaderGuard, WorkerDataError> {
    let last_fp = Arc::new(Mutex::new(initial_fp));

    #[cfg(unix)]
    let _sighup = {
        let r = Arc::clone(&relay);
        let fp_slot = Arc::clone(&last_fp);
        spawn_sighup_reloader_with_hook(reloader.clone(), move |res| {
            // The SIGHUP reload ran outside `last_fp`'s lock, so it may have raced a periodic
            // one: forget the fingerprint and let the next tick re-read the files.
            *fp_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
            match res {
                Ok(id) => {
                    r.evict_idle_connections();
                    eprintln!("rvisor-worker-data: reloaded SVID {id}");
                }
                Err(e) => eprintln!("rvisor-worker-data: SVID reload failed: {e}"),
            }
        })
        .map_err(|e| WorkerDataError::InvalidConfig(e.to_string()))?
    };

    let _periodic = (reload_interval_ms > 0)
        .then(|| {
            let mut last_err = None;
            SvidRotationWorker::spawn(Duration::from_millis(reload_interval_ms), move || {
                let mut last_fp = last_fp.lock().unwrap_or_else(|e| e.into_inner());
                let fp = fingerprint_pem_files(reloader.paths()).ok();
                if fp.is_some() && *last_fp == fp {
                    last_err = None;
                    return;
                }
                match reloader.reload_now() {
                    Ok(id) => {
                        relay.evict_idle_connections();
                        *last_fp = fp;
                        last_err = None;
                        eprintln!("rvisor-worker-data: reloaded SVID {id}");
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if last_err.as_deref() != Some(msg.as_str()) {
                            eprintln!("rvisor-worker-data: SVID reload failed: {msg}");
                            last_err = Some(msg);
                        }
                    }
                }
            })
            .map_err(|e| WorkerDataError::InvalidConfig(format!("SVID reloader: {e}")))
        })
        .transpose()?;

    Ok(TlsReloaderGuard {
        #[cfg(unix)]
        _sighup,
        _periodic,
    })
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
