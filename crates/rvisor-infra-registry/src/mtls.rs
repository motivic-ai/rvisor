//! `rvisor-infra-svid` mTLS 1.3 helpers for `rvisor-infra-registry`.
//!
//! Loads X.509-SVID PEM certificate chains, PKCS#8 Ed25519 private keys, and trust bundles from
//! disk with fail-closed startup validation (leaf-key public-key binding, SPIFFE trust-domain
//! check, and chain verification against the trust bundle) and builds TLS 1.3 `rustls` configs
//! for:
//! - Inbound `RegistryHttpServer` mTLS 1.3 listeners ([`build_registry_server_tls`], enforcing
//!   an explicit `SvidRoleKind` allowlist in the configured trust domain and optional region).
//! - Outbound `VolumeServiceRootSource` GC root walks ([`build_volume_client_tls`], authorizing
//!   `SvidRoleKind::Log` servers in the configured trust domain, region, and optional volume
//!   shard cluster).

use std::fs;
use std::path::Path;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rvisor_infra_svid::{
    Ed25519KeyMaterial, LeafSvid, ParsedCert, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, SvidServerCertVerifier, TrustBundle, TrustBundleStore, build_mtls_client_config,
    build_mtls_server_config, extract_peer_svid, now_unix_secs,
};

use crate::error::RegistryError;

/// Default SNI server name used when dialing `rvisor-infra-volume` over TLS 1.3 mTLS.
pub const DEFAULT_VOLUME_TLS_SERVER_NAME: &str = "rvisor-volume.internal";

/// Default inbound client SVID roles authorized to call `rvisor-infra-registry` over mTLS 1.3.
pub const DEFAULT_REGISTRY_CLIENT_ROLES: &[SvidRoleKind] = &[
    SvidRoleKind::Worker,
    SvidRoleKind::Api,
    SvidRoleKind::Scheduler,
    SvidRoleKind::Autoscaler,
];

/// Loaded, verified X.509-SVID identity material ready to wire into `rvisor-infra-registry`
/// mTLS 1.3 servers and clients.
#[derive(Clone)]
pub struct RegistrySvidPemMaterial {
    /// Verified SPIFFE identity extracted from the leaf certificate.
    pub svid_id: SvidId,
    /// Dynamic certificate resolver backed by the loaded leaf + intermediate chain and key.
    pub resolver: Arc<RotatingSvidStore>,
    /// Verified trust-anchor bundle store for peer certificate verification.
    pub trust_bundle: TrustBundleStore,
}

impl std::fmt::Debug for RegistrySvidPemMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistrySvidPemMaterial")
            .field("svid_id", &self.svid_id)
            .finish_non_exhaustive()
    }
}

/// Load and validate an X.509-SVID certificate chain, PKCS#8 Ed25519 private key, and trust
/// bundle from PEM files.
///
/// Fails closed if:
/// - any file cannot be read or contains invalid/empty PEM blocks,
/// - the private key is not PKCS#8 Ed25519 or does not match the leaf certificate's public key,
/// - the leaf certificate lacks a valid SPIFFE SAN matching `trust_domain`, or
/// - the leaf chain does not verify against the trust bundle at the current wall-clock time.
pub fn load_svid_from_pem_files(
    cert_chain_path: &Path,
    private_key_path: &Path,
    trust_bundle_path: &Path,
    trust_domain: &str,
) -> Result<RegistrySvidPemMaterial, RegistryError> {
    if trust_domain.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }

    let cert_pem = fs::read(cert_chain_path).map_err(|e| {
        RegistryError::InvalidInput(format!(
            "failed to read SVID cert chain {}: {e}",
            cert_chain_path.display()
        ))
    })?;
    let key_pem = fs::read(private_key_path).map_err(|e| {
        RegistryError::InvalidInput(format!(
            "failed to read SVID private key {}: {e}",
            private_key_path.display()
        ))
    })?;
    let bundle_pem = fs::read(trust_bundle_path).map_err(|e| {
        RegistryError::InvalidInput(format!(
            "failed to read SVID trust bundle {}: {e}",
            trust_bundle_path.display()
        ))
    })?;

    let cert_chain_der: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            RegistryError::InvalidInput(format!(
                "invalid PEM certificate in {}: {e}",
                cert_chain_path.display()
            ))
        })?;
    if cert_chain_der.is_empty() {
        return Err(RegistryError::InvalidInput(format!(
            "SVID cert chain {} contains no certificates",
            cert_chain_path.display()
        )));
    }

    let key_der = PrivateKeyDer::from_pem_slice(&key_pem).map_err(|e| {
        RegistryError::InvalidInput(format!(
            "invalid PEM private key in {}: {e}",
            private_key_path.display()
        ))
    })?;
    let pkcs8_der: PrivatePkcs8KeyDer<'static> = match key_der {
        PrivateKeyDer::Pkcs8(k) => k,
        _ => {
            return Err(RegistryError::InvalidInput(format!(
                "SVID private key {} must be PKCS#8-encoded",
                private_key_path.display()
            )));
        }
    };
    let private_key_pkcs8_der = pkcs8_der.secret_pkcs8_der().to_vec();
    let key_mat =
        Ed25519KeyMaterial::from_pkcs8_der(private_key_pkcs8_der.clone()).map_err(|e| {
            RegistryError::InvalidInput(format!(
                "SVID private key {} is not a valid Ed25519 PKCS#8 key: {e}",
                private_key_path.display()
            ))
        })?;

    let anchor_ders: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&bundle_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            RegistryError::InvalidInput(format!(
                "invalid PEM anchor in {}: {e}",
                trust_bundle_path.display()
            ))
        })?;
    if anchor_ders.is_empty() {
        return Err(RegistryError::InvalidInput(format!(
            "SVID trust bundle {} contains no certificates",
            trust_bundle_path.display()
        )));
    }

    let leaf_parsed = ParsedCert::from_der(cert_chain_der[0].as_ref()).map_err(|e| {
        RegistryError::InvalidInput(format!(
            "failed to parse leaf X.509-SVID certificate in {}: {e}",
            cert_chain_path.display()
        ))
    })?;
    if key_mat.public_key() != &leaf_parsed.public_key {
        return Err(RegistryError::InvalidInput(format!(
            "SVID private key {} does not match leaf certificate public key in {}",
            private_key_path.display(),
            cert_chain_path.display()
        )));
    }
    let svid_id = leaf_parsed.spiffe_id().map_err(|e| {
        RegistryError::InvalidInput(format!(
            "leaf certificate in {} lacks a valid SPIFFE URI SAN: {e}",
            cert_chain_path.display()
        ))
    })?;
    if svid_id.trust_domain != trust_domain {
        return Err(RegistryError::InvalidInput(format!(
            "leaf SVID trust domain {:?} does not match configured trust domain {trust_domain:?}",
            svid_id.trust_domain
        )));
    }

    let bundle = TrustBundle::from_der_anchors(trust_domain, &anchor_ders).map_err(|e| {
        RegistryError::InvalidInput(format!(
            "failed to construct SVID trust bundle from {}: {e}",
            trust_bundle_path.display()
        ))
    })?;
    let intermediates: Vec<&[u8]> = cert_chain_der[1..].iter().map(|c| c.as_ref()).collect();
    bundle
        .verify_leaf_chain(cert_chain_der[0].as_ref(), &intermediates, now_unix_secs())
        .map_err(|e| {
            RegistryError::InvalidInput(format!(
                "SVID leaf certificate {} failed trust-bundle verification: {e}",
                cert_chain_path.display()
            ))
        })?;

    let leaf = LeafSvid {
        svid_id: svid_id.clone(),
        cert_chain_der,
        private_key_pkcs8_der,
        not_before_unix_secs: leaf_parsed.not_before_unix_secs,
        not_after_unix_secs: leaf_parsed.not_after_unix_secs,
    };
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).map_err(|e| {
        RegistryError::InvalidInput(format!("failed to initialize SVID resolver: {e}"))
    })?);
    let trust_bundle = TrustBundleStore::new(bundle);

    Ok(RegistrySvidPemMaterial {
        svid_id,
        resolver,
        trust_bundle,
    })
}

/// Parse a comma-separated list of [`SvidRoleKind`] names (case-insensitive) for inbound
/// registry mTLS authorization.
///
/// Supported role names: `worker`, `switch`, `edge`, `api`, `scheduler`, `log`, `membership`,
/// `autoscaler`. Rejects empty input, empty segments, whitespace-padded segments, and unknown
/// roles.
pub fn parse_client_roles(raw: &str) -> Result<Vec<SvidRoleKind>, RegistryError> {
    if raw.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS client roles list must be non-empty".into(),
        ));
    }
    let mut roles = Vec::new();
    for segment in raw.split(',') {
        if segment.is_empty() || segment.trim() != segment {
            return Err(RegistryError::InvalidInput(format!(
                "invalid mTLS client roles list {raw:?}: empty or whitespace-padded segment"
            )));
        }
        let kind = match segment.to_ascii_lowercase().as_str() {
            "worker" => SvidRoleKind::Worker,
            "switch" => SvidRoleKind::Switch,
            "edge" => SvidRoleKind::Edge,
            "api" => SvidRoleKind::Api,
            "scheduler" => SvidRoleKind::Scheduler,
            "log" => SvidRoleKind::Log,
            "membership" => SvidRoleKind::Membership,
            "autoscaler" => SvidRoleKind::Autoscaler,
            other => {
                return Err(RegistryError::InvalidInput(format!(
                    "unknown mTLS client role {other:?} (expected one of: worker, switch, edge, api, scheduler, log, membership, autoscaler)"
                )));
            }
        };
        if !roles.contains(&kind) {
            roles.push(kind);
        }
    }
    Ok(roles)
}

/// Build a TLS 1.3 mTLS [`ServerConfig`] for [`crate::RegistryHttpServer`].
///
/// Authorizes client certificates whose SPIFFE identity belongs to `trust_domain`, optionally
/// scoped to `region`, with one of `allowed_roles`.
pub fn build_registry_server_tls(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: impl Into<String>,
    region: Option<String>,
    allowed_roles: &[SvidRoleKind],
) -> Result<Arc<ServerConfig>, RegistryError> {
    let trust_domain = trust_domain.into();
    if trust_domain.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }
    if region.as_deref() == Some("") {
        return Err(RegistryError::InvalidInput(
            "mTLS region must be non-empty when set".into(),
        ));
    }
    if allowed_roles.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS allowed_roles must be non-empty".into(),
        ));
    }

    let policy = match region {
        Some(region) => PeerPolicy::roles_in_region(trust_domain, region, allowed_roles.to_vec()),
        None => PeerPolicy::roles_in_trust_domain(trust_domain, allowed_roles.to_vec()),
    };
    build_mtls_server_config(resolver, trust_bundle, policy).map_err(|e| {
        RegistryError::InvalidInput(format!("failed to build registry server mTLS config: {e}"))
    })
}

/// Wrapper around [`SvidServerCertVerifier`] enforcing an exact `SvidRole::Log { region, shard }`
/// match during the TLS 1.3 handshake.
#[derive(Debug)]
struct VolumeClusterServerVerifier {
    inner: SvidServerCertVerifier,
    expected_region: String,
    expected_cluster: String,
}

impl ServerCertVerifier for VolumeClusterServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        let peer = extract_peer_svid(Some(std::slice::from_ref(end_entity))).map_err(|e| {
            rustls::Error::General(format!("failed extracting volume server SVID: {e}"))
        })?;
        match peer.role() {
            Ok(SvidRole::Log { region, shard, .. })
                if region == self.expected_region && shard == self.expected_cluster =>
            {
                Ok(verified)
            }
            Ok(SvidRole::Log { region, shard, .. }) => Err(rustls::Error::General(format!(
                "volume server SVID ({region}/{shard}) does not match expected ({}/{})",
                self.expected_region, self.expected_cluster
            ))),
            Ok(other) => Err(rustls::Error::General(format!(
                "volume server SVID role {:?} is not Log",
                other.kind()
            ))),
            Err(e) => Err(rustls::Error::General(format!(
                "invalid volume server SVID role: {e}"
            ))),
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

/// Build a TLS 1.3 mTLS [`ClientConfig`] for [`crate::VolumeServiceRootSource`] targeting an
/// `rvisor-infra-volume` cluster in `(trust_domain, region)` (and optional exact `cluster` shard).
///
/// Enforces that the remote server presents a valid X.509-SVID with role [`SvidRoleKind::Log`]
/// in `trust_domain` and `region`, and (when `expected_cluster` is `Some`) an exact shard match.
pub fn build_volume_client_tls(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: impl Into<String>,
    region: impl Into<String>,
    expected_cluster: Option<String>,
) -> Result<Arc<ClientConfig>, RegistryError> {
    let trust_domain = trust_domain.into();
    let region = region.into();
    if trust_domain.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS trust_domain must be non-empty".into(),
        ));
    }
    if region.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS region must be non-empty".into(),
        ));
    }
    if expected_cluster.as_deref() == Some("") {
        return Err(RegistryError::InvalidInput(
            "mTLS volume cluster must be non-empty when set".into(),
        ));
    }

    let policy = PeerPolicy::roles_in_region(trust_domain, region.clone(), [SvidRoleKind::Log]);
    match expected_cluster {
        None => build_mtls_client_config(resolver, trust_bundle, policy).map_err(|e| {
            RegistryError::InvalidInput(format!("failed to build volume client mTLS config: {e}"))
        }),
        Some(cluster) => {
            let verifier = Arc::new(VolumeClusterServerVerifier {
                inner: SvidServerCertVerifier::new(trust_bundle, policy),
                expected_region: region,
                expected_cluster: cluster,
            });
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut cfg = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|e| {
                    RegistryError::InvalidInput(format!(
                        "failed to build volume client mTLS config: {e}"
                    ))
                })?
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_client_cert_resolver(resolver);
            cfg.resumption = rustls::client::Resumption::disabled();
            Ok(Arc::new(cfg))
        }
    }
}

/// Parse an owned TLS SNI [`ServerName`] from a non-empty hostname or IP literal.
pub fn parse_server_name(server_name: &str) -> Result<ServerName<'static>, RegistryError> {
    if server_name.is_empty() {
        return Err(RegistryError::InvalidInput(
            "mTLS server_name must be non-empty".into(),
        ));
    }
    ServerName::try_from(server_name.to_owned()).map_err(|e| {
        RegistryError::InvalidInput(format!("invalid mTLS server_name {server_name:?}: {e}"))
    })
}
