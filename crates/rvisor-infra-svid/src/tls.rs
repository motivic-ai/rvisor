//! Real `rustls` TLS 1.3 mTLS integration: hot-swappable leaf SVID resolver,
//! SPIFFE trust-bundle + `PeerPolicy` verifiers, and peer `SvidId` extraction.

use std::sync::{Arc, RwLock};

use rustls::client::ResolvesClientCert;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls13_signature};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, DistinguishedName,
    PeerIncompatible, ServerConfig, ServerConnection, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};

use crate::ca::{LeafSvid, TrustBundleStore};
use crate::identity::{PeerPolicy, SvidError, SvidId};
use crate::revocation::RevocationStore;
use crate::x509::ParsedCert;

#[derive(Clone)]
struct ActiveLeaf {
    svid_id: SvidId,
    certified_key: Arc<CertifiedKey>,
}

/// Hot-swappable workload leaf SVID store implementing both [`ResolvesServerCert`] and
/// [`ResolvesClientCert`].
///
/// Calling [`Self::update`] swaps the active leaf [`CertifiedKey`] atomically without
/// restarting any TLS listeners or client connectors.
#[derive(Clone)]
pub struct RotatingSvidStore {
    inner: Arc<RwLock<ActiveLeaf>>,
}

/// Alias for [`RotatingSvidStore`].
pub type SvidResolver = RotatingSvidStore;

impl std::fmt::Debug for RotatingSvidStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.inner.read().expect("RotatingSvidStore lock poisoned");
        f.debug_struct("RotatingSvidStore")
            .field("svid_id", &guard.svid_id)
            .finish()
    }
}

impl RotatingSvidStore {
    /// Creates a new store initialized with `leaf`.
    pub fn new(leaf: &LeafSvid) -> Result<Self, SvidError> {
        let certified_key = leaf.to_certified_key()?;
        Ok(Self {
            inner: Arc::new(RwLock::new(ActiveLeaf {
                svid_id: leaf.svid_id.clone(),
                certified_key,
            })),
        })
    }

    /// Atomically rotates the active leaf SVID (Loop 2) for all future TLS 1.3 handshakes.
    pub fn update(&self, leaf: &LeafSvid) -> Result<(), SvidError> {
        let certified_key = leaf.to_certified_key()?;
        let mut guard = self.inner.write().expect("RotatingSvidStore lock poisoned");
        *guard = ActiveLeaf {
            svid_id: leaf.svid_id.clone(),
            certified_key,
        };
        Ok(())
    }

    /// Returns the [`SvidId`] of the currently active leaf certificate.
    pub fn current_svid_id(&self) -> SvidId {
        self.inner
            .read()
            .expect("RotatingSvidStore lock poisoned")
            .svid_id
            .clone()
    }

    fn current_certified_key(&self) -> Arc<CertifiedKey> {
        self.inner
            .read()
            .expect("RotatingSvidStore lock poisoned")
            .certified_key
            .clone()
    }
}

impl ResolvesServerCert for RotatingSvidStore {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current_certified_key())
    }
}

impl ResolvesClientCert for RotatingSvidStore {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        if sigschemes.contains(&SignatureScheme::ED25519) {
            Some(self.current_certified_key())
        } else {
            None
        }
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// Custom `rustls` [`ServerCertVerifier`] enforcing SPIFFE trust-bundle chain verification,
/// certificate validity, [`PeerPolicy`] authorization, and optional [`RevocationStore`] checks.
#[derive(Debug)]
pub struct SvidServerCertVerifier {
    trust_bundle: TrustBundleStore,
    policy: PeerPolicy,
    provider: Arc<CryptoProvider>,
    time_override_secs: Option<i64>,
    revocation_store: Option<Arc<RevocationStore>>,
}

impl SvidServerCertVerifier {
    /// Creates a new server certificate verifier backed by `trust_bundle` and `policy`.
    pub fn new(trust_bundle: TrustBundleStore, policy: PeerPolicy) -> Self {
        Self {
            trust_bundle,
            policy,
            provider: Arc::new(rustls::crypto::ring::default_provider()),
            time_override_secs: None,
            revocation_store: None,
        }
    }

    /// Overrides the verification clock (useful for deterministic expiration tests).
    pub fn with_time_override(mut self, unix_secs: i64) -> Self {
        self.time_override_secs = Some(unix_secs);
        self
    }

    /// Attaches a live [`RevocationStore`] checked on every handshake after chain and policy
    /// verification succeed.
    pub fn with_revocation_store(mut self, store: Arc<RevocationStore>) -> Self {
        self.revocation_store = Some(store);
        self
    }

    fn verify_peer_chain(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<SvidId, rustls::Error> {
        let now_secs = self
            .time_override_secs
            .unwrap_or_else(|| now.as_secs() as i64);
        let inter_slices: Vec<&[u8]> = intermediates.iter().map(|c| c.as_ref()).collect();
        let bundle = self.trust_bundle.current();
        let (svid_id, parsed_leaf) = bundle
            .verify_leaf_chain_parsed(end_entity.as_ref(), &inter_slices, now_secs)
            .map_err(map_svid_err_to_rustls)?;
        self.policy
            .verify(&svid_id)
            .map_err(map_svid_err_to_rustls)?;
        if let Some(ref revocations) = self.revocation_store {
            let spiffe_uri = svid_id.to_spiffe_uri();
            let now_u64 = u64::try_from(now_secs).unwrap_or(0);
            if revocations
                .is_revoked(&spiffe_uri, &parsed_leaf.serial, now_u64)
                .is_some()
            {
                return Err(rustls::Error::InvalidCertificate(CertificateError::Revoked));
            }
        }
        Ok(svid_id)
    }
}

impl ServerCertVerifier for SvidServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let _svid_id = self.verify_peer_chain(end_entity, intermediates, now)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(
            PeerIncompatible::Tls12NotOfferedOrEnabled,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// Custom `rustls` [`ClientCertVerifier`] requiring client authentication and enforcing
/// SPIFFE trust-bundle chain verification, certificate validity, [`PeerPolicy`], and optional
/// [`RevocationStore`] checks.
#[derive(Debug)]
pub struct SvidClientCertVerifier {
    trust_bundle: TrustBundleStore,
    policy: PeerPolicy,
    provider: Arc<CryptoProvider>,
    time_override_secs: Option<i64>,
    revocation_store: Option<Arc<RevocationStore>>,
}

impl SvidClientCertVerifier {
    /// Creates a new mandatory client certificate verifier backed by `trust_bundle` and `policy`.
    pub fn new(trust_bundle: TrustBundleStore, policy: PeerPolicy) -> Self {
        Self {
            trust_bundle,
            policy,
            provider: Arc::new(rustls::crypto::ring::default_provider()),
            time_override_secs: None,
            revocation_store: None,
        }
    }

    /// Overrides the verification clock (useful for deterministic expiration tests).
    pub fn with_time_override(mut self, unix_secs: i64) -> Self {
        self.time_override_secs = Some(unix_secs);
        self
    }

    /// Attaches a live [`RevocationStore`] checked on every handshake after chain and policy
    /// verification succeed.
    pub fn with_revocation_store(mut self, store: Arc<RevocationStore>) -> Self {
        self.revocation_store = Some(store);
        self
    }
}

impl ClientCertVerifier for SvidClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let now_secs = self
            .time_override_secs
            .unwrap_or_else(|| now.as_secs() as i64);
        let inter_slices: Vec<&[u8]> = intermediates.iter().map(|c| c.as_ref()).collect();
        let bundle = self.trust_bundle.current();
        let (svid_id, parsed_leaf) = bundle
            .verify_leaf_chain_parsed(end_entity.as_ref(), &inter_slices, now_secs)
            .map_err(map_svid_err_to_rustls)?;
        self.policy
            .verify(&svid_id)
            .map_err(map_svid_err_to_rustls)?;
        if let Some(ref revocations) = self.revocation_store {
            let spiffe_uri = svid_id.to_spiffe_uri();
            let now_u64 = u64::try_from(now_secs).unwrap_or(0);
            if revocations
                .is_revoked(&spiffe_uri, &parsed_leaf.serial, now_u64)
                .is_some()
            {
                return Err(rustls::Error::InvalidCertificate(CertificateError::Revoked));
            }
        }
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(
            PeerIncompatible::Tls12NotOfferedOrEnabled,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// Builds a TLS 1.3-only mTLS [`ServerConfig`] using `resolver` for server credentials,
/// `trust_bundle` for live CA verification, and `peer_policy` for client authorization.
pub fn build_mtls_server_config(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    peer_policy: PeerPolicy,
) -> Result<Arc<ServerConfig>, SvidError> {
    let verifier = Arc::new(SvidClientCertVerifier::new(trust_bundle, peer_policy));
    build_mtls_server_config_with_verifier(resolver, verifier)
}

/// Builds a TLS 1.3-only mTLS [`ServerConfig`] with a custom [`SvidClientCertVerifier`].
///
/// Disables TLS 1.3 session tickets so every connection performs fresh per-connection
/// X.509-SVID chain, expiration, and [`PeerPolicy`] verification against the live trust bundle.
pub fn build_mtls_server_config_with_verifier(
    resolver: Arc<RotatingSvidStore>,
    verifier: Arc<SvidClientCertVerifier>,
) -> Result<Arc<ServerConfig>, SvidError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| SvidError::TlsConfig(e.to_string()))?
        .with_client_cert_verifier(verifier)
        .with_cert_resolver(resolver);
    cfg.send_tls13_tickets = 0;
    Ok(Arc::new(cfg))
}

/// Builds a TLS 1.3-only mTLS [`ClientConfig`] using `resolver` for client credentials,
/// `trust_bundle` for live CA verification, and `peer_policy` for server authorization.
pub fn build_mtls_client_config(
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    peer_policy: PeerPolicy,
) -> Result<Arc<ClientConfig>, SvidError> {
    let verifier = Arc::new(SvidServerCertVerifier::new(trust_bundle, peer_policy));
    build_mtls_client_config_with_verifier(resolver, verifier)
}

/// Builds a TLS 1.3-only mTLS [`ClientConfig`] with a custom [`SvidServerCertVerifier`].
///
/// Disables session resumption so every connection performs fresh per-connection
/// X.509-SVID chain, expiration, and [`PeerPolicy`] verification against the live trust bundle.
pub fn build_mtls_client_config_with_verifier(
    resolver: Arc<RotatingSvidStore>,
    verifier: Arc<SvidServerCertVerifier>,
) -> Result<Arc<ClientConfig>, SvidError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| SvidError::TlsConfig(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_cert_resolver(resolver);
    cfg.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(cfg))
}

/// Extracts the authenticated peer [`SvidId`] from a peer certificate chain (typically
/// `conn.peer_certificates()` after a completed TLS 1.3 handshake).
pub fn extract_peer_svid(peer_certs: Option<&[CertificateDer<'_>]>) -> Result<SvidId, SvidError> {
    let certs = peer_certs
        .filter(|c| !c.is_empty())
        .ok_or_else(|| SvidError::TrustVerification("peer presented no certificates".into()))?;
    let parsed = ParsedCert::from_der(certs[0].as_ref())?;
    parsed.spiffe_id()
}

/// Extracts the authenticated client [`SvidId`] from a completed [`ServerConnection`].
pub fn peer_svid_from_server_conn(conn: &ServerConnection) -> Result<SvidId, SvidError> {
    extract_peer_svid(conn.peer_certificates())
}

/// Extracts the authenticated server [`SvidId`] from a completed [`ClientConnection`].
pub fn peer_svid_from_client_conn(conn: &ClientConnection) -> Result<SvidId, SvidError> {
    extract_peer_svid(conn.peer_certificates())
}

fn map_svid_err_to_rustls(err: SvidError) -> rustls::Error {
    match err {
        SvidError::TrustVerification(msg) if msg.contains("expired") => {
            rustls::Error::InvalidCertificate(CertificateError::Expired)
        }
        SvidError::UnauthorizedPeer { .. } => {
            rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
        }
        SvidError::TrustVerification(msg) => {
            rustls::Error::InvalidCertificate(CertificateError::Other(rustls::OtherError(
                Arc::new(SvidError::TrustVerification(msg)),
            )))
        }
        other => rustls::Error::InvalidCertificate(CertificateError::Other(rustls::OtherError(
            Arc::new(other),
        ))),
    }
}
