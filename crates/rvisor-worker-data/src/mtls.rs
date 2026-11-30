//! X.509-SVID mTLS 1.3 helpers for `rvisor-worker-data` upstream connections to `rvisor-infra-data`.
//!
//! Enforces:
//! - Fail-closed PEM loading of leaf X.509-SVID certificate chains, PKCS#8 Ed25519 private keys,
//!   and CA trust bundles with key-to-certificate matching and trust-chain verification at load time.
//! - TLS 1.3-only mutual authentication with session resumption disabled so every new upstream
//!   connection performs fresh X.509-SVID chain, expiration, and SPIFFE role/region/shard checks.

use std::path::Path;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rvisor_infra_svid::{
    Ed25519KeyMaterial, LeafSvid, ParsedCert, PeerPolicy, RotatingSvidStore, SvidRole,
    SvidRoleKind, SvidServerCertVerifier, TrustBundle, TrustBundleStore, now_unix_secs,
};

use crate::error::WorkerDataError;

/// Default TLS SNI server name used when connecting to internal `rvisor-infra-data` servers.
pub const DEFAULT_DATA_TLS_SERVER_NAME: &str = "rvisor-data.internal";

/// Default SPIFFE `SvidRole::Log` shard identifier for `rvisor-infra-data` servers
/// (`spiffe://<trust_domain>/region/<region>/log/data/<node>`).
pub const DEFAULT_DATA_SVID_SHARD: &str = "data";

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

/// Fail-closed PEM loader for a workload leaf X.509-SVID, its Ed25519 PKCS#8 private key,
/// and the trust-domain CA bundle.
///
/// Verifies at load time that:
/// - the certificate chain is non-empty and valid DER/PEM,
/// - the private key is a valid PKCS#8 Ed25519 key whose public key matches the leaf certificate,
/// - the leaf certificate carries a SPIFFE URI SAN belonging to `expected_trust_domain`,
/// - the trust bundle is non-empty and verifies the leaf chain at the current wall-clock time,
/// - the leaf converts cleanly into a `rustls` `CertifiedKey`.
pub fn load_svid_from_pem_files(
    cert_path: &Path,
    key_path: &Path,
    trust_bundle_path: &Path,
    expected_trust_domain: &str,
) -> Result<(LeafSvid, TrustBundle), WorkerDataError> {
    if expected_trust_domain.trim().is_empty() {
        return Err(WorkerDataError::InvalidConfig(
            "expected_trust_domain must not be empty".into(),
        ));
    }

    let cert_iter = CertificateDer::pem_file_iter(cert_path).map_err(|e| {
        WorkerDataError::InvalidConfig(format!(
            "failed to read TLS certificate PEM file {}: {e}",
            cert_path.display()
        ))
    })?;
    let mut chain = Vec::new();
    for item in cert_iter {
        let cert = item.map_err(|e| {
            WorkerDataError::InvalidConfig(format!(
                "failed to parse certificate in {}: {e}",
                cert_path.display()
            ))
        })?;
        chain.push(cert);
    }
    if chain.is_empty() {
        return Err(WorkerDataError::InvalidConfig(format!(
            "TLS certificate PEM file {} contains no certificates",
            cert_path.display()
        )));
    }

    let private_key = PrivateKeyDer::from_pem_file(key_path).map_err(|e| {
        WorkerDataError::InvalidConfig(format!(
            "failed to read TLS private key PEM file {}: {e}",
            key_path.display()
        ))
    })?;
    let pkcs8_der = match private_key {
        PrivateKeyDer::Pkcs8(der) => der.secret_pkcs8_der().to_vec(),
        _ => {
            return Err(WorkerDataError::InvalidConfig(format!(
                "TLS private key {} must be a PKCS#8 Ed25519 private key",
                key_path.display()
            )));
        }
    };
    let key_mat = Ed25519KeyMaterial::from_pkcs8_der(pkcs8_der).map_err(|e| {
        WorkerDataError::InvalidConfig(format!(
            "invalid Ed25519 PKCS#8 private key in {}: {e}",
            key_path.display()
        ))
    })?;

    let bundle_iter = CertificateDer::pem_file_iter(trust_bundle_path).map_err(|e| {
        WorkerDataError::InvalidConfig(format!(
            "failed to read TLS trust bundle PEM file {}: {e}",
            trust_bundle_path.display()
        ))
    })?;
    let mut anchors = Vec::new();
    for item in bundle_iter {
        let cert = item.map_err(|e| {
            WorkerDataError::InvalidConfig(format!(
                "failed to parse trust anchor in {}: {e}",
                trust_bundle_path.display()
            ))
        })?;
        anchors.push(cert);
    }
    if anchors.is_empty() {
        return Err(WorkerDataError::InvalidConfig(format!(
            "TLS trust bundle PEM file {} contains no trust anchors",
            trust_bundle_path.display()
        )));
    }

    let trust_bundle =
        TrustBundle::from_der_anchors(expected_trust_domain, &anchors).map_err(|e| {
            WorkerDataError::InvalidConfig(format!(
                "invalid TLS trust bundle {}: {e}",
                trust_bundle_path.display()
            ))
        })?;

    let parsed_leaf = ParsedCert::from_der(chain[0].as_ref()).map_err(|e| {
        WorkerDataError::InvalidConfig(format!(
            "failed to parse leaf X.509-SVID in {}: {e}",
            cert_path.display()
        ))
    })?;
    if parsed_leaf.public_key != *key_mat.public_key() {
        return Err(WorkerDataError::InvalidConfig(format!(
            "leaf certificate {} public key does not match private key {}",
            cert_path.display(),
            key_path.display()
        )));
    }

    let svid_id = parsed_leaf.spiffe_id().map_err(|e| {
        WorkerDataError::InvalidConfig(format!(
            "leaf certificate {} missing valid SPIFFE URI SAN: {e}",
            cert_path.display()
        ))
    })?;
    if svid_id.trust_domain != expected_trust_domain {
        return Err(WorkerDataError::InvalidConfig(format!(
            "leaf certificate trust domain '{}' does not match expected '{expected_trust_domain}'",
            svid_id.trust_domain
        )));
    }

    let intermediates: Vec<&[u8]> = chain[1..].iter().map(|c| c.as_ref()).collect();
    trust_bundle
        .verify_leaf_chain(chain[0].as_ref(), &intermediates, now_unix_secs())
        .map_err(|e| {
            WorkerDataError::InvalidConfig(format!(
                "leaf certificate {} failed trust-bundle verification: {e}",
                cert_path.display()
            ))
        })?;

    let leaf = LeafSvid {
        svid_id,
        cert_chain_der: chain,
        private_key_pkcs8_der: key_mat.pkcs8_der().to_vec(),
        not_before_unix_secs: parsed_leaf.not_before_unix_secs,
        not_after_unix_secs: parsed_leaf.not_after_unix_secs,
    };
    let _ = leaf.to_certified_key().map_err(|e| {
        WorkerDataError::InvalidConfig(format!(
            "leaf SVID {} could not construct rustls CertifiedKey: {e}",
            cert_path.display()
        ))
    })?;

    Ok((leaf, trust_bundle))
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
