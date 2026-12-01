//! Single-owner buffered transport and TLS 1.3 mTLS handshake helpers for `rvisor-infra-data`.
//!
//! Each `RVDT` connection (`DataServer` handler thread, `DataClient`, and `RemoteRegionPool`
//! pooled connection) reads and writes sequentially on one owner without needing `try_clone()`
//! or a mutex. [`BufferedConn`] holds one stream plus its read and write buffers, keeping
//! zero-copy plaintext fast paths and preserving B1 complete-frame-gated pipelined flush
//! coalescing over both plaintext TCP/Unix and `rustls` TLS 1.3 connections.

use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, ServerConfig,
    ServerConnection, SignatureScheme, StreamOwned,
};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rvisor_infra_log::raft::RaftPeerMtlsConfig;
use rvisor_infra_svid::{
    Ed25519KeyMaterial, LeafSvid, MtlsTcpAcceptor, MtlsTcpConnector, ParsedCert, PeerPolicy,
    RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, SvidServerCertVerifier, TrustBundle,
    TrustBundleStore, build_mtls_client_config, build_mtls_server_config, extract_peer_svid,
    now_unix_secs,
};

use crate::error::DataError;

/// Default SPIFFE `SvidRole::Log` shard segment used by `rvisor-infra-data` Raft nodes
/// (`spiffe://<trust_domain>/region/<region>/log/data/<node>`).
pub const DEFAULT_DATA_SVID_SHARD: &str = "data";

/// Default SPIFFE client roles permitted to connect to the client-facing `RVDT` listener when
/// `--tls-client-roles` is not explicitly restricted.
pub const DEFAULT_DATA_CLIENT_ROLES: [SvidRoleKind; 8] = [
    SvidRoleKind::Worker,
    SvidRoleKind::Switch,
    SvidRoleKind::Edge,
    SvidRoleKind::Api,
    SvidRoleKind::Scheduler,
    SvidRoleKind::Log,
    SvidRoleKind::Membership,
    SvidRoleKind::Autoscaler,
];

/// Default TLS SNI server name used when connecting to internal `rvisor-infra-data` peers.
///
/// `rvisor-infra-svid` authenticates peers via SPIFFE URI SANs and `PeerPolicy` rather than DNS
/// CN/SAN matching, while `rustls` still requires a syntactically valid [`ServerName`].
pub const DEFAULT_TLS_SERVER_NAME: &str = "rvisor-data.internal";

/// Default upper bound on a single TLS 1.3 handshake before timing out.
pub const DEFAULT_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

const ALERT_FLUSH_TIMEOUT: Duration = Duration::from_millis(200);
const HANDSHAKE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Returns the default internal [`ServerName`] (`"rvisor-data.internal"`).
pub fn default_tls_server_name() -> ServerName<'static> {
    ServerName::try_from(DEFAULT_TLS_SERVER_NAME)
        .expect("DEFAULT_TLS_SERVER_NAME is a valid DNS name")
}

/// Parses a hostname or IP string into an owned [`ServerName`].
pub fn parse_tls_server_name(host: &str) -> Result<ServerName<'static>, DataError> {
    ServerName::try_from(host.to_owned())
        .map_err(|e| DataError::InvalidArgument(format!("invalid TLS server name '{host}': {e}")))
}

/// Parses a comma-separated list of SPIFFE workload role kinds
/// (`worker|switch|edge|api|scheduler|log|membership|autoscaler`), rejecting empty entries,
/// unknown role names, or an empty list, and deduplicating while preserving order.
pub fn parse_svid_role_list(spec: &str) -> Result<Vec<SvidRoleKind>, DataError> {
    if spec.trim().is_empty() {
        return Err(DataError::InvalidArgument(
            "SPIFFE client role list must not be empty".into(),
        ));
    }
    let mut roles = Vec::new();
    for raw in spec.split(',') {
        let token = raw.trim();
        if token.is_empty() {
            return Err(DataError::InvalidArgument(format!(
                "invalid empty role entry in SPIFFE role list '{spec}'"
            )));
        }
        let kind = match token.to_ascii_lowercase().as_str() {
            "worker" => SvidRoleKind::Worker,
            "switch" => SvidRoleKind::Switch,
            "edge" => SvidRoleKind::Edge,
            "api" => SvidRoleKind::Api,
            "scheduler" => SvidRoleKind::Scheduler,
            "log" => SvidRoleKind::Log,
            "membership" => SvidRoleKind::Membership,
            "autoscaler" => SvidRoleKind::Autoscaler,
            other => {
                return Err(DataError::InvalidArgument(format!(
                    "unknown SPIFFE role '{other}' (expected one of: worker, switch, edge, api, scheduler, log, membership, autoscaler)"
                )));
            }
        };
        if !roles.contains(&kind) {
            roles.push(kind);
        }
    }
    Ok(roles)
}

/// Loads and validates a workload [`LeafSvid`] and [`TrustBundle`] from PEM files on disk.
///
/// Enforces:
/// - Non-empty certificate chain PEM (`cert_path`, `[leaf, intermediate, ...]`).
/// - PKCS#8 Ed25519 private key PEM (`key_path`) whose public key matches the leaf certificate's
///   subject public key.
/// - Non-empty CA trust anchor PEM (`trust_bundle_path`) valid for `expected_trust_domain`.
/// - Valid SPIFFE URI SAN on the leaf certificate belonging to `expected_trust_domain`.
/// - Full cryptographic chain and wall-clock validity verification against the trust bundle
///   (fail-closed on expired certs, untrusted CAs, broken chains, or trust-domain mismatches).
pub fn load_svid_from_pem_files(
    cert_path: &Path,
    key_path: &Path,
    trust_bundle_path: &Path,
    expected_trust_domain: &str,
) -> Result<(LeafSvid, TrustBundle), DataError> {
    if expected_trust_domain.trim().is_empty() {
        return Err(DataError::InvalidArgument(
            "expected trust domain must not be empty".into(),
        ));
    }

    let cert_iter = CertificateDer::pem_file_iter(cert_path).map_err(|e| {
        DataError::InvalidArgument(format!(
            "failed to read certificate PEM '{}': {e}",
            cert_path.display()
        ))
    })?;
    let mut chain = Vec::new();
    for item in cert_iter {
        let cert = item.map_err(|e| {
            DataError::InvalidArgument(format!(
                "failed to parse certificate PEM '{}': {e}",
                cert_path.display()
            ))
        })?;
        chain.push(cert);
    }
    if chain.is_empty() {
        return Err(DataError::InvalidArgument(format!(
            "certificate PEM '{}' contains no certificates",
            cert_path.display()
        )));
    }

    let key_der = PrivateKeyDer::from_pem_file(key_path).map_err(|e| {
        DataError::InvalidArgument(format!(
            "failed to read private key PEM '{}': {e}",
            key_path.display()
        ))
    })?;
    let pkcs8 = match key_der {
        PrivateKeyDer::Pkcs8(k) => k,
        _ => {
            return Err(DataError::InvalidArgument(format!(
                "private key PEM '{}' must be a PKCS#8 Ed25519 private key",
                key_path.display()
            )));
        }
    };
    let key_material = Ed25519KeyMaterial::from_pkcs8_der(pkcs8.secret_pkcs8_der().to_vec())
        .map_err(|e| {
            DataError::InvalidArgument(format!(
                "invalid Ed25519 PKCS#8 private key '{}': {e}",
                key_path.display()
            ))
        })?;

    let anchor_iter = CertificateDer::pem_file_iter(trust_bundle_path).map_err(|e| {
        DataError::InvalidArgument(format!(
            "failed to read trust bundle PEM '{}': {e}",
            trust_bundle_path.display()
        ))
    })?;
    let mut anchors = Vec::new();
    for item in anchor_iter {
        let cert = item.map_err(|e| {
            DataError::InvalidArgument(format!(
                "failed to parse trust bundle PEM '{}': {e}",
                trust_bundle_path.display()
            ))
        })?;
        anchors.push(cert);
    }
    if anchors.is_empty() {
        return Err(DataError::InvalidArgument(format!(
            "trust bundle PEM '{}' contains no CA certificates",
            trust_bundle_path.display()
        )));
    }
    let trust_bundle =
        TrustBundle::from_der_anchors(expected_trust_domain, &anchors).map_err(|e| {
            DataError::InvalidArgument(format!(
                "invalid trust bundle '{}': {e}",
                trust_bundle_path.display()
            ))
        })?;

    let parsed_leaf = ParsedCert::from_der(chain[0].as_ref()).map_err(|e| {
        DataError::InvalidArgument(format!(
            "failed to parse leaf certificate '{}': {e}",
            cert_path.display()
        ))
    })?;
    if parsed_leaf.public_key != *key_material.public_key() {
        return Err(DataError::InvalidArgument(format!(
            "private key '{}' does not match leaf certificate '{}'",
            key_path.display(),
            cert_path.display()
        )));
    }
    let svid_id = parsed_leaf.spiffe_id().map_err(|e| {
        DataError::InvalidArgument(format!(
            "leaf certificate '{}' has invalid SPIFFE ID: {e}",
            cert_path.display()
        ))
    })?;
    if svid_id.trust_domain != expected_trust_domain {
        return Err(DataError::InvalidArgument(format!(
            "leaf certificate '{}' trust domain '{}' does not match expected '{}'",
            cert_path.display(),
            svid_id.trust_domain,
            expected_trust_domain
        )));
    }

    let intermediates: Vec<&[u8]> = chain[1..].iter().map(|c| c.as_ref()).collect();
    trust_bundle
        .verify_leaf_chain(chain[0].as_ref(), &intermediates, now_unix_secs())
        .map_err(|e| {
            DataError::InvalidArgument(format!(
                "leaf certificate chain '{}' failed verification against trust bundle '{}': {e}",
                cert_path.display(),
                trust_bundle_path.display()
            ))
        })?;

    let leaf = LeafSvid {
        svid_id,
        cert_chain_der: chain,
        private_key_pkcs8_der: key_material.pkcs8_der().to_vec(),
        not_before_unix_secs: parsed_leaf.not_before_unix_secs,
        not_after_unix_secs: parsed_leaf.not_after_unix_secs,
    };
    let _ = leaf.to_certified_key().map_err(|e| {
        DataError::InvalidArgument(format!(
            "failed to build TLS CertifiedKey from '{}' and '{}': {e}",
            cert_path.display(),
            key_path.display()
        ))
    })?;

    Ok((leaf, trust_bundle))
}

/// Custom `rustls` [`ServerCertVerifier`] for outbound cross-region `--remote-region` links.
///
/// Delegates full X.509-SVID chain, validity, trust-bundle, and role verification to
/// [`SvidServerCertVerifier`] with
/// `PeerPolicy::roles_in_trust_domain(&trust_domain, [SvidRoleKind::Log])`, then enforces that the
/// remote server presents `SvidRole::Log` in `expected_trust_domain` with exact `expected_shard`
/// (default `"data"`). This permits peers in other regions while rejecting non-data log shards
/// (such as `shard = "0"`) and non-`Log` roles.
#[derive(Debug)]
pub struct DataPeerShardServerVerifier {
    inner: SvidServerCertVerifier,
    expected_trust_domain: String,
    expected_shard: String,
}

impl DataPeerShardServerVerifier {
    /// Creates a new cross-region `rvisor-infra-data` server verifier.
    pub fn new(
        trust_bundle: TrustBundleStore,
        trust_domain: impl Into<String>,
        expected_shard: impl Into<String>,
    ) -> Self {
        let trust_domain = trust_domain.into();
        let expected_shard = expected_shard.into();
        let inner = SvidServerCertVerifier::new(
            trust_bundle,
            PeerPolicy::roles_in_trust_domain(&trust_domain, [SvidRoleKind::Log]),
        );
        Self {
            inner,
            expected_trust_domain: trust_domain,
            expected_shard,
        }
    }
}

impl ServerCertVerifier for DataPeerShardServerVerifier {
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
        let peer_svid = extract_peer_svid(Some(std::slice::from_ref(end_entity)))
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        if peer_svid.trust_domain != self.expected_trust_domain {
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        match peer_svid.role() {
            Ok(SvidRole::Log { shard, .. }) if shard == self.expected_shard => {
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

/// Unified live mTLS 1.3 identity and trust-bundle controller for an `rvisor-infra-data` node.
///
/// Shares a single [`RotatingSvidStore`] and [`TrustBundleStore`] across all three node
/// transports so [`Self::reload_from_pem_files`] (driven by `SIGHUP`) atomically rotates
/// certificates and trust anchors for:
/// 1. The client-facing `RVDT` listener ([`Self::build_rvdt_server_tls`]).
/// 2. The intra-region Raft peer listener and connector ([`Self::build_raft_peer_mtls`]).
/// 3. Outbound cross-region `--remote-region` clients ([`Self::build_remote_region_client_tls`]).
#[derive(Clone, Debug)]
pub struct DataNodeMtlsConfig {
    /// Expected SPIFFE trust domain for this node and its peers.
    pub trust_domain: String,
    /// Local region segment enforced for intra-region Raft peers.
    pub region: String,
    /// Expected `SvidRole::Log` shard segment (default: [`DEFAULT_DATA_SVID_SHARD`]).
    pub expected_shard: String,
    /// TLS SNI server name used on outbound Raft peer and cross-region connections.
    pub server_name: String,
    /// SPIFFE client roles permitted on the client-facing `RVDT` listener.
    pub client_roles: Vec<SvidRoleKind>,
    /// Timeout applied to TCP connect and TLS 1.3 handshakes.
    pub handshake_timeout: Duration,
    /// Hot-swappable leaf X.509-SVID store shared across all three transports.
    pub resolver: Arc<RotatingSvidStore>,
    /// Hot-swappable trust bundle store shared across all three transports.
    pub trust_bundle: TrustBundleStore,
}

impl DataNodeMtlsConfig {
    /// Loads PEM credentials from disk, validates them against `trust_domain` (and, when
    /// `require_log_role` is `true`, enforces `SvidRole::Log { region, shard: expected_shard, .. }`),
    /// and initializes live rotating stores.
    pub fn from_pem_files(
        cert_path: &Path,
        key_path: &Path,
        trust_bundle_path: &Path,
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        expected_shard: impl Into<String>,
        require_log_role: bool,
    ) -> Result<Self, DataError> {
        let trust_domain = trust_domain.into();
        let region = region.into();
        let expected_shard = expected_shard.into();
        if trust_domain.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataNodeMtlsConfig trust_domain must not be empty".into(),
            ));
        }
        if region.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataNodeMtlsConfig region must not be empty".into(),
            ));
        }
        if expected_shard.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataNodeMtlsConfig expected_shard must not be empty".into(),
            ));
        }

        let (leaf, bundle) =
            load_svid_from_pem_files(cert_path, key_path, trust_bundle_path, &trust_domain)?;
        if require_log_role {
            verify_data_raft_peer(&leaf.svid_id, &trust_domain, &region, &expected_shard)
                .map_err(DataError::InvalidArgument)?;
        }

        let resolver = Arc::new(RotatingSvidStore::new(&leaf).map_err(|e| {
            DataError::InvalidArgument(format!("failed to initialize RotatingSvidStore: {e}"))
        })?);
        let trust_bundle = TrustBundleStore::new(bundle);

        Ok(Self {
            trust_domain,
            region,
            expected_shard,
            server_name: DEFAULT_TLS_SERVER_NAME.to_owned(),
            client_roles: DEFAULT_DATA_CLIENT_ROLES.to_vec(),
            handshake_timeout: DEFAULT_TLS_HANDSHAKE_TIMEOUT,
            resolver,
            trust_bundle,
        })
    }

    /// Overrides the TLS SNI server name used on outbound peer connections.
    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = server_name.into();
        self
    }

    /// Overrides the SPIFFE client roles permitted on the client-facing `RVDT` listener.
    pub fn with_client_roles(mut self, client_roles: Vec<SvidRoleKind>) -> Self {
        self.client_roles = client_roles;
        self
    }

    /// Overrides the TCP connect and TLS 1.3 handshake timeout.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Builds the TLS 1.3 mTLS [`ServerConfig`] for the client-facing `RVDT` listener.
    ///
    /// Uses `PeerPolicy::roles_in_trust_domain` so both in-region clients and cross-region
    /// `--remote-region` `SvidRole::Log` peers can connect.
    pub fn build_rvdt_server_tls(&self) -> Result<Arc<ServerConfig>, DataError> {
        if self.trust_domain.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataNodeMtlsConfig trust_domain must not be empty".into(),
            ));
        }
        if self.client_roles.is_empty() {
            return Err(DataError::InvalidArgument(
                "DataNodeMtlsConfig client_roles must not be empty".into(),
            ));
        }
        build_mtls_server_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            PeerPolicy::roles_in_trust_domain(&self.trust_domain, self.client_roles.clone()),
        )
        .map_err(|e| {
            DataError::InvalidArgument(format!("failed to build RVDT mTLS server config: {e}"))
        })
    }

    /// Builds the intra-region [`RaftPeerMtlsConfig`] for `rvisor-infra-log::raft`.
    pub fn build_raft_peer_mtls(&self) -> Result<RaftPeerMtlsConfig, DataError> {
        DataRaftPeerMtlsConfig::new(
            &self.trust_domain,
            &self.region,
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
        )
        .with_expected_shard(&self.expected_shard)
        .with_server_name(&self.server_name)
        .with_handshake_timeout(self.handshake_timeout)
        .build()
    }

    /// Builds the TLS 1.3 mTLS [`ClientConfig`] for outbound `--remote-region` links.
    pub fn build_remote_region_client_tls(&self) -> Result<Arc<ClientConfig>, DataError> {
        if self.trust_domain.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataNodeMtlsConfig trust_domain must not be empty".into(),
            ));
        }
        if self.expected_shard.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataNodeMtlsConfig expected_shard must not be empty".into(),
            ));
        }
        let verifier = Arc::new(DataPeerShardServerVerifier::new(
            self.trust_bundle.clone(),
            self.trust_domain.clone(),
            self.expected_shard.clone(),
        ));
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let resolver: Arc<dyn rustls::client::ResolvesClientCert> = self.resolver.clone();
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| {
                DataError::InvalidArgument(format!(
                    "failed to build remote-region mTLS client config: {e}"
                ))
            })?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_cert_resolver(resolver);
        cfg.resumption = rustls::client::Resumption::disabled();
        Ok(Arc::new(cfg))
    }

    /// Reloads the leaf SVID and trust bundle from PEM files on disk without dropping connections.
    ///
    /// Fully validates the new certificate chain, key binding, trust bundle, and (when
    /// `require_log_role` is `true`) Raft peer role/region/shard BEFORE mutating either live
    /// store. On any error, the previously active identity and trust bundle remain untouched.
    pub fn reload_from_pem_files(
        &self,
        cert_path: &Path,
        key_path: &Path,
        trust_bundle_path: &Path,
        require_log_role: bool,
    ) -> Result<SvidId, DataError> {
        let (next_leaf, next_bundle) =
            load_svid_from_pem_files(cert_path, key_path, trust_bundle_path, &self.trust_domain)?;
        if require_log_role {
            verify_data_raft_peer(
                &next_leaf.svid_id,
                &self.trust_domain,
                &self.region,
                &self.expected_shard,
            )
            .map_err(DataError::InvalidArgument)?;
        }
        self.trust_bundle.update(next_bundle);
        self.resolver.update(&next_leaf).map_err(|e| {
            DataError::InvalidArgument(format!("failed to update RotatingSvidStore: {e}"))
        })?;
        Ok(next_leaf.svid_id)
    }
}

/// Configuration builder for wiring `rvisor-infra-data` Raft peer transport onto
/// `rvisor-infra-log::raft`'s mTLS 1.3 hooks ([`RaftPeerMtlsConfig`]).
///
/// Enforces:
/// - TLS 1.3 mutual authentication via [`rvisor_infra_svid::build_mtls_server_config`] and
///   [`rvisor_infra_svid::build_mtls_client_config`] using
///   `PeerPolicy::roles_in_region(&self.trust_domain, &self.region, [SvidRoleKind::Log])`.
/// - Strict post-handshake SPIFFE verification requiring the peer to belong to
///   `trust_domain`, `region`, `SvidRole::Log`, and exact `expected_shard` (default `"data"`),
///   preventing non-data `rvisor-infra-log` shards from joining a `rvisor-infra-data` Raft group.
/// - Zero-downtime Loop 2 leaf SVID rotation via [`Self::rotate_leaf`] backed by
///   [`RotatingSvidStore`].
#[derive(Clone, Debug)]
pub struct DataRaftPeerMtlsConfig {
    /// Expected SPIFFE trust domain for all Raft peers.
    pub trust_domain: String,
    /// Expected region segment in each peer's `SvidRole::Log` SPIFFE ID.
    pub region: String,
    /// Expected shard segment in each peer's `SvidRole::Log` SPIFFE ID (default: `"data"`).
    pub expected_shard: String,
    /// Rotating leaf X.509-SVID store for this node's TLS identity.
    pub resolver: Arc<RotatingSvidStore>,
    /// Live trust bundle store shared with `SvidServerCertVerifier` / `SvidClientCertVerifier`.
    pub trust_bundle: TrustBundleStore,
    /// TLS SNI server name sent on outbound Raft peer connections.
    pub server_name: String,
    /// Timeout applied to outbound TCP connect and inbound/outbound TLS 1.3 handshakes.
    pub handshake_timeout: Duration,
}

impl DataRaftPeerMtlsConfig {
    /// Constructs a new [`DataRaftPeerMtlsConfig`] with default shard (`"data"`),
    /// default TLS SNI ([`DEFAULT_TLS_SERVER_NAME`]), and default handshake timeout
    /// ([`DEFAULT_TLS_HANDSHAKE_TIMEOUT`]).
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            region: region.into(),
            expected_shard: DEFAULT_DATA_SVID_SHARD.to_owned(),
            resolver,
            trust_bundle,
            server_name: DEFAULT_TLS_SERVER_NAME.to_owned(),
            handshake_timeout: DEFAULT_TLS_HANDSHAKE_TIMEOUT,
        }
    }

    /// Overrides the expected `SvidRole::Log` shard identifier.
    pub fn with_expected_shard(mut self, shard: impl Into<String>) -> Self {
        self.expected_shard = shard.into();
        self
    }

    /// Overrides the TLS SNI server name sent on outbound Raft peer connections.
    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = server_name.into();
        self
    }

    /// Overrides the TCP connect and TLS 1.3 handshake timeout.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Atomically swaps this node's active leaf X.509-SVID without restarting listeners
    /// or dropping existing Raft peer streams.
    pub fn rotate_leaf(&self, next_leaf: &LeafSvid) -> Result<(), DataError> {
        self.resolver
            .update(next_leaf)
            .map_err(|e| DataError::InvalidArgument(format!("failed to rotate leaf SVID: {e}")))
    }

    /// Validates configuration and builds a [`RaftPeerMtlsConfig`] ready to pass to
    /// `BoundRaftNode::bind_*_with_mtls` and `RaftConfig::with_peer_mtls`.
    pub fn build(&self) -> Result<RaftPeerMtlsConfig, DataError> {
        if self.trust_domain.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataRaftPeerMtlsConfig trust_domain must not be empty".into(),
            ));
        }
        if self.region.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataRaftPeerMtlsConfig region must not be empty".into(),
            ));
        }
        if self.expected_shard.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataRaftPeerMtlsConfig expected_shard must not be empty".into(),
            ));
        }
        if self.handshake_timeout.is_zero() {
            return Err(DataError::InvalidArgument(
                "DataRaftPeerMtlsConfig handshake_timeout must be non-zero".into(),
            ));
        }
        let _ = parse_tls_server_name(&self.server_name)?;

        let server_policy =
            PeerPolicy::roles_in_region(&self.trust_domain, &self.region, [SvidRoleKind::Log]);
        let client_policy =
            PeerPolicy::roles_in_region(&self.trust_domain, &self.region, [SvidRoleKind::Log]);

        let server_cfg = build_mtls_server_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            server_policy,
        )
        .map_err(|e| {
            DataError::InvalidArgument(format!("failed to build Raft peer mTLS server config: {e}"))
        })?;
        let client_cfg = build_mtls_client_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            client_policy,
        )
        .map_err(|e| {
            DataError::InvalidArgument(format!("failed to build Raft peer mTLS client config: {e}"))
        })?;

        let acceptor =
            MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(self.handshake_timeout);
        let connector = MtlsTcpConnector::new(client_cfg)
            .with_connect_timeout(self.handshake_timeout)
            .with_handshake_timeout(self.handshake_timeout);

        let expected_td = self.trust_domain.clone();
        let expected_region = self.region.clone();
        let expected_shard = self.expected_shard.clone();

        Ok(
            RaftPeerMtlsConfig::new(acceptor, connector, self.server_name.clone())
                .with_peer_verifier(move |peer_svid: &SvidId| {
                    verify_data_raft_peer(
                        peer_svid,
                        &expected_td,
                        &expected_region,
                        &expected_shard,
                    )
                }),
        )
    }
}

fn verify_data_raft_peer(
    peer_svid: &SvidId,
    expected_td: &str,
    expected_region: &str,
    expected_shard: &str,
) -> Result<(), String> {
    if peer_svid.trust_domain != expected_td {
        return Err(format!(
            "unexpected trust domain '{}', expected '{expected_td}'",
            peer_svid.trust_domain
        ));
    }
    match peer_svid.role() {
        Ok(SvidRole::Log { region, shard, .. }) => {
            if region != expected_region {
                return Err(format!(
                    "unexpected region '{region}', expected '{expected_region}'"
                ));
            }
            if shard != expected_shard {
                return Err(format!(
                    "unexpected log shard '{shard}', expected '{expected_shard}'"
                ));
            }
            Ok(())
        }
        Ok(other) => Err(format!(
            "unexpected SPIFFE role '{other:?}' for data Raft peer"
        )),
        Err(e) => Err(format!(
            "invalid SPIFFE role path '{}' for data Raft peer: {e}",
            peer_svid.to_spiffe_uri()
        )),
    }
}

/// Stream capability hook for [`BufferedConn::has_pending_write`].
///
/// Plaintext sockets have no hidden userspace write buffer beyond `BufferedConn::wbuf`,
/// whereas `rustls` TLS streams may hold encrypted ciphertext inside `ConnectionCommon`
/// even after `BufferedConn::wbuf` has been drained (for example on writes `>= wcap`
/// that bypass `wbuf` or after partial `write_tls` / `EINTR`).
pub(crate) trait PendingWrite {
    fn wants_write(&self) -> bool {
        false
    }
}

/// Single-owner buffered bidirectional stream replacing split `BufReader<S>` + `BufWriter<S>`.
///
/// Eliminates `try_clone()` (which is impossible on `rustls` connection state and saves a file
/// descriptor on plaintext sockets too) while exposing [`Self::read_buffer`],
/// [`Self::consume_read`], and [`Self::has_pending_write`] for B1 pipelined burst coalescing.
pub(crate) struct BufferedConn<S> {
    stream: S,
    rbuf: Vec<u8>,
    rpos: usize,
    rlen: usize,
    wbuf: Vec<u8>,
    wcap: usize,
}

impl<S> BufferedConn<S> {
    pub(crate) fn new(stream: S, read_cap: usize, write_cap: usize) -> Self {
        let rcap = read_cap.max(4096);
        let wcap = write_cap.max(4096);
        Self {
            stream,
            rbuf: vec![0u8; rcap],
            rpos: 0,
            rlen: 0,
            wbuf: Vec::with_capacity(wcap),
            wcap,
        }
    }

    #[inline]
    pub(crate) fn get_ref(&self) -> &S {
        &self.stream
    }

    #[inline]
    pub(crate) fn get_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    #[inline]
    pub(crate) fn read_buffer(&self) -> &[u8] {
        &self.rbuf[self.rpos..self.rlen]
    }

    #[inline]
    pub(crate) fn consume_read(&mut self, amt: usize) {
        self.rpos = (self.rpos + amt).min(self.rlen);
    }
}

impl<S: PendingWrite> BufferedConn<S> {
    /// Returns `true` if either `self.wbuf` or the underlying stream (e.g. `rustls`
    /// encrypted output buffer) still has unflushed bytes to write.
    #[inline]
    pub(crate) fn has_pending_write(&self) -> bool {
        !self.wbuf.is_empty() || self.stream.wants_write()
    }
}

impl<S: Write> BufferedConn<S> {
    fn flush_wbuf(&mut self) -> io::Result<()> {
        let mut written = 0usize;
        while written < self.wbuf.len() {
            match self.stream.write(&self.wbuf[written..]) {
                Ok(0) => {
                    self.wbuf.drain(..written);
                    return Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "failed to write buffered data to stream",
                    ));
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.wbuf.drain(..written);
                    return Err(e);
                }
            }
        }
        self.wbuf.clear();
        Ok(())
    }
}

impl<S: Read> Read for BufferedConn<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.rpos < self.rlen {
            let avail = self.rlen - self.rpos;
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&self.rbuf[self.rpos..self.rpos + n]);
            self.rpos += n;
            return Ok(n);
        }
        if buf.len() >= self.rbuf.len() {
            return self.stream.read(buf);
        }
        self.rpos = 0;
        self.rlen = 0;
        let n = self.stream.read(&mut self.rbuf)?;
        self.rlen = n;
        let copy = n.min(buf.len());
        buf[..copy].copy_from_slice(&self.rbuf[..copy]);
        self.rpos = copy;
        Ok(copy)
    }
}

impl<S: Write> Write for BufferedConn<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.wbuf.len() + buf.len() > self.wcap {
            self.flush_wbuf()?;
            if buf.len() >= self.wcap {
                return self.stream.write(buf);
            }
        }
        self.wbuf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_wbuf()?;
        self.stream.flush()
    }
}

fn flush_server_alerts(conn: &mut ServerConnection, stream: &mut TcpStream) {
    let _ = stream.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while conn.wants_write() {
        match conn.write_tls(stream) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.flush();
}

fn flush_client_alerts(conn: &mut ClientConnection, stream: &mut TcpStream) {
    let _ = stream.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while conn.wants_write() {
        match conn.write_tls(stream) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.flush();
}

/// Complete a server-side TLS 1.3 handshake with bounded timeout and shutdown interruption.
///
/// On any handshake failure (including plaintext clients, untrusted CAs, expired certificates,
/// or `PeerPolicy` rejection), any queued TLS alert is flushed before returning the error.
pub(crate) fn complete_server_handshake(
    tls_config: Arc<ServerConfig>,
    mut stream: TcpStream,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<StreamOwned<ServerConnection, TcpStream>, DataError> {
    let mut conn = ServerConnection::new(tls_config)
        .map_err(|e| DataError::Io(format!("TLS server connection init failed: {e}")))?;
    let poll_read = HANDSHAKE_POLL_INTERVAL.min(timeout);
    let _ = stream.set_read_timeout(Some(poll_read));
    let _ = stream.set_write_timeout(Some(timeout));
    let deadline = Instant::now() + timeout;

    while conn.is_handshaking() {
        if stop.load(Ordering::Relaxed) {
            conn.send_close_notify();
            flush_server_alerts(&mut conn, &mut stream);
            return Err(DataError::Draining(
                "server shutting down during TLS handshake".into(),
            ));
        }
        if Instant::now() >= deadline {
            flush_server_alerts(&mut conn, &mut stream);
            return Err(DataError::Timeout("TLS server handshake timed out".into()));
        }
        match conn.complete_io(&mut stream) {
            Ok((0, 0)) if conn.is_handshaking() => {
                return Err(DataError::Io("TLS server handshake EOF".into()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => {
                flush_server_alerts(&mut conn, &mut stream);
                return Err(DataError::Io(format!("TLS server handshake failed: {e}")));
            }
        }
    }

    Ok(StreamOwned::new(conn, stream))
}

/// Complete a client-side TLS 1.3 handshake with a bounded overall timeout.
pub(crate) fn complete_client_handshake(
    tls_config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
    mut stream: TcpStream,
    timeout: Duration,
) -> Result<StreamOwned<ClientConnection, TcpStream>, DataError> {
    let mut conn = ClientConnection::new(tls_config, server_name)
        .map_err(|e| DataError::Io(format!("TLS client connection init failed: {e}")))?;
    let deadline = Instant::now() + timeout;

    while conn.is_handshaking() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            flush_client_alerts(&mut conn, &mut stream);
            return Err(DataError::Timeout("TLS client handshake timed out".into()));
        }
        let _ = stream.set_read_timeout(Some(remaining));
        let _ = stream.set_write_timeout(Some(remaining));
        match conn.complete_io(&mut stream) {
            Ok((0, 0)) if conn.is_handshaking() => {
                return Err(DataError::Io("TLS client handshake EOF".into()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => {
                flush_client_alerts(&mut conn, &mut stream);
                return Err(DataError::Io(format!("TLS client handshake failed: {e}")));
            }
        }
    }

    Ok(StreamOwned::new(conn, stream))
}

/// Send a best-effort TLS `close_notify` alert and flush it on a server TLS stream.
pub(crate) fn shutdown_server_tls(stream: &mut StreamOwned<ServerConnection, TcpStream>) {
    stream.conn.send_close_notify();
    let _ = stream.sock.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while stream.conn.wants_write() {
        match stream.conn.write_tls(&mut stream.sock) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.sock.flush();
}

/// Send a best-effort TLS `close_notify` alert and flush it on a client TLS stream.
pub(crate) fn shutdown_client_tls(stream: &mut StreamOwned<ClientConnection, TcpStream>) {
    stream.conn.send_close_notify();
    let _ = stream.sock.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while stream.conn.wants_write() {
        match stream.conn.write_tls(&mut stream.sock) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.sock.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    struct MockTlsStream {
        pending_tls: Vec<u8>,
        flushed: Vec<u8>,
    }

    impl PendingWrite for MockTlsStream {
        fn wants_write(&self) -> bool {
            !self.pending_tls.is_empty()
        }
    }

    impl Write for MockTlsStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            // Simulate rustls::Stream::write absorbing payload into internal ciphertext buffer
            // without flushing it to the socket yet.
            self.pending_tls.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushed.append(&mut self.pending_tls);
            Ok(())
        }
    }

    #[test]
    fn buffered_conn_has_pending_write_tracks_inner_wants_write_on_large_bypass() {
        let mock = MockTlsStream {
            pending_tls: Vec::new(),
            flushed: Vec::new(),
        };
        let mut conn = BufferedConn::new(mock, 4096, 4096);
        assert!(!conn.has_pending_write());

        // Write >= wcap (4096) bypasses `wbuf` and writes directly into `stream`.
        let large = vec![0xABu8; 8192];
        conn.write_all(&large).expect("write_all");
        assert!(
            conn.wbuf.is_empty(),
            "large write should bypass BufferedConn::wbuf"
        );
        assert!(
            conn.has_pending_write(),
            "has_pending_write must be true when inner stream wants_write()"
        );

        conn.flush().expect("flush");
        assert!(!conn.has_pending_write());
        assert_eq!(conn.get_ref().flushed.len(), 8192);
    }

    #[test]
    fn complete_client_handshake_classifies_stalled_peer_as_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let _accept = std::thread::spawn(move || {
            let (_s, _) = listener.accept().expect("accept");
            // Hold socket open without sending ServerHello until test finishes.
            std::thread::sleep(Duration::from_millis(500));
        });

        let authority = rvisor_infra_svid::TwoLoopAuthority::new(
            "rvisor.test",
            rvisor_infra_svid::now_unix_secs(),
            rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
            rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("authority");
        let role = rvisor_infra_svid::SvidRole::worker("us-west", "w1");
        let svid_id = rvisor_infra_svid::SvidId::from_role("rvisor.test", &role).expect("svid_id");
        let leaf = authority
            .issue_leaf(
                &svid_id,
                rvisor_infra_svid::now_unix_secs(),
                rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS,
            )
            .expect("leaf");
        let resolver = Arc::new(rvisor_infra_svid::RotatingSvidStore::new(&leaf).expect("store"));
        let client_cfg = rvisor_infra_svid::build_mtls_client_config(
            resolver,
            authority.trust_bundle_store(),
            rvisor_infra_svid::PeerPolicy::any_in_trust_domain("rvisor.test"),
        )
        .expect("client_cfg");

        let stream = TcpStream::connect(addr).expect("connect");
        let res = complete_client_handshake(
            client_cfg,
            default_tls_server_name(),
            stream,
            Duration::from_millis(80),
        );
        assert!(
            matches!(res, Err(DataError::Timeout(_))),
            "expected DataError::Timeout on stalled TLS peer, got {res:?}"
        );
    }

    fn make_test_data_raft_mtls() -> (rvisor_infra_svid::TwoLoopAuthority, DataRaftPeerMtlsConfig) {
        let now = rvisor_infra_svid::now_unix_secs();
        let authority = rvisor_infra_svid::TwoLoopAuthority::new(
            "rvisor.test",
            now,
            rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
            rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("authority");
        let role = SvidRole::log("us-west", DEFAULT_DATA_SVID_SHARD, "node-1");
        let svid_id = SvidId::from_role("rvisor.test", &role).expect("svid_id");
        let leaf = authority
            .issue_leaf(&svid_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .expect("leaf");
        let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("store"));
        let cfg = DataRaftPeerMtlsConfig::new(
            "rvisor.test",
            "us-west",
            resolver,
            authority.trust_bundle_store(),
        );
        (authority, cfg)
    }

    #[test]
    fn data_raft_peer_mtls_config_validation_and_rotate_leaf() {
        let (authority, base) = make_test_data_raft_mtls();

        // Empty trust_domain
        let mut bad_td = base.clone();
        bad_td.trust_domain = "   ".into();
        assert!(matches!(bad_td.build(), Err(DataError::InvalidArgument(_))));

        // Empty region
        let mut bad_region = base.clone();
        bad_region.region = String::new();
        assert!(matches!(
            bad_region.build(),
            Err(DataError::InvalidArgument(_))
        ));

        // Empty expected_shard
        let bad_shard = base.clone().with_expected_shard("");
        assert!(matches!(
            bad_shard.build(),
            Err(DataError::InvalidArgument(_))
        ));

        // Zero handshake_timeout
        let bad_timeout = base.clone().with_handshake_timeout(Duration::ZERO);
        assert!(matches!(
            bad_timeout.build(),
            Err(DataError::InvalidArgument(_))
        ));

        // Invalid SNI server_name
        let bad_sni = base.clone().with_server_name("not a valid sni host!");
        assert!(matches!(
            bad_sni.build(),
            Err(DataError::InvalidArgument(_))
        ));

        // Valid build + custom server name + custom timeout
        let custom = base
            .clone()
            .with_expected_shard("data")
            .with_server_name("data-raft.us-west.internal")
            .with_handshake_timeout(Duration::from_secs(3));
        let built = custom.build().expect("valid DataRaftPeerMtlsConfig::build");
        assert_eq!(built.server_name(), "data-raft.us-west.internal");

        // rotate_leaf swaps the active leaf SVID cleanly
        let now = rvisor_infra_svid::now_unix_secs();
        let next_id = SvidId::from_role(
            "rvisor.test",
            &SvidRole::log("us-west", DEFAULT_DATA_SVID_SHARD, "node-1"),
        )
        .expect("next svid_id");
        let next_leaf = authority
            .issue_leaf(&next_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .expect("next leaf");
        custom
            .rotate_leaf(&next_leaf)
            .expect("rotate_leaf should succeed");
    }

    #[test]
    fn verify_data_raft_peer_checks_trust_domain_region_role_and_shard() {
        let ok = SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "data", "n1")).unwrap();
        assert!(verify_data_raft_peer(&ok, "rvisor.test", "us-west", "data").is_ok());

        let wrong_td =
            SvidId::from_role("other.test", &SvidRole::log("us-west", "data", "n1")).unwrap();
        assert!(verify_data_raft_peer(&wrong_td, "rvisor.test", "us-west", "data").is_err());

        let wrong_region =
            SvidId::from_role("rvisor.test", &SvidRole::log("eu-west", "data", "n1")).unwrap();
        assert!(verify_data_raft_peer(&wrong_region, "rvisor.test", "us-west", "data").is_err());

        let wrong_shard =
            SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "0", "n1")).unwrap();
        assert!(verify_data_raft_peer(&wrong_shard, "rvisor.test", "us-west", "data").is_err());

        let wrong_role =
            SvidId::from_role("rvisor.test", &SvidRole::worker("us-west", "w1")).unwrap();
        assert!(verify_data_raft_peer(&wrong_role, "rvisor.test", "us-west", "data").is_err());
    }

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rvisor-data-tls-unit-{label}-{}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn base64_encode(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        let mut i = 0;
        while i < input.len() {
            let b0 = input[i];
            let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
            let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
            let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
            out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
            if i + 1 < input.len() {
                out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            if i + 2 < input.len() {
                out.push(TABLE[(triple & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            i += 3;
        }
        out
    }

    fn encode_pem(label: &str, der: &[u8]) -> String {
        let b64 = base64_encode(der);
        let mut pem = format!("-----BEGIN {label}-----\n");
        for chunk in b64.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(chunk).unwrap());
            pem.push('\n');
        }
        pem.push_str(&format!("-----END {label}-----\n"));
        pem
    }

    fn write_pem_bundle(
        dir: &Path,
        prefix: &str,
        leaf: &LeafSvid,
        bundle: &TrustBundle,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let cert_path = dir.join(format!("{prefix}.crt.pem"));
        let key_path = dir.join(format!("{prefix}.key.pem"));
        let ca_path = dir.join(format!("{prefix}.ca.pem"));

        let mut chain_pem = String::new();
        for cert in &leaf.cert_chain_der {
            chain_pem.push_str(&encode_pem("CERTIFICATE", cert.as_ref()));
        }
        std::fs::write(&cert_path, chain_pem).expect("write cert pem");
        std::fs::write(
            &key_path,
            encode_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der),
        )
        .expect("write key pem");

        let mut ca_pem = String::new();
        for anchor in bundle.anchors() {
            ca_pem.push_str(&encode_pem("CERTIFICATE", &anchor.raw_der));
        }
        std::fs::write(&ca_path, ca_pem).expect("write trust bundle pem");

        (cert_path, key_path, ca_path)
    }

    #[test]
    fn parse_svid_role_list_parses_dedups_and_rejects_invalid() {
        let roles =
            parse_svid_role_list("worker, log, Worker, API, autoscaler").expect("valid role list");
        assert_eq!(
            roles,
            vec![
                SvidRoleKind::Worker,
                SvidRoleKind::Log,
                SvidRoleKind::Api,
                SvidRoleKind::Autoscaler,
            ]
        );
        let all =
            parse_svid_role_list("worker,switch,edge,api,scheduler,log,membership,autoscaler")
                .expect("all 8 roles");
        assert_eq!(all.as_slice(), &DEFAULT_DATA_CLIENT_ROLES);

        assert!(parse_svid_role_list("").is_err());
        assert!(parse_svid_role_list("   ").is_err());
        assert!(parse_svid_role_list("worker,").is_err());
        assert!(parse_svid_role_list(",worker").is_err());
        assert!(parse_svid_role_list("worker,,log").is_err());
        assert!(parse_svid_role_list("worker,unknown").is_err());
    }

    #[test]
    fn load_svid_from_pem_files_valid_and_failure_cases() {
        let dir = TempDir::new("pem-loader");
        let now = now_unix_secs();
        let authority = rvisor_infra_svid::TwoLoopAuthority::new(
            "rvisor.test",
            now,
            rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
            rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("authority");
        let other_ca = rvisor_infra_svid::TwoLoopAuthority::new(
            "rvisor.test",
            now,
            rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
            rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("other_ca");

        let svid_id = SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "data", "n1"))
            .expect("svid_id");
        let leaf = authority
            .issue_leaf(&svid_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .expect("leaf");
        let leaf2 = authority
            .issue_leaf(&svid_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .expect("leaf2");
        let bundle = authority.trust_bundle_store().current();

        let (cert_p, key_p, ca_p) = write_pem_bundle(dir.path(), "valid", &leaf, &bundle);
        let (loaded_leaf, loaded_bundle) =
            load_svid_from_pem_files(&cert_p, &key_p, &ca_p, "rvisor.test")
                .expect("valid PEM files should load");
        assert_eq!(loaded_leaf.svid_id, svid_id);
        assert_eq!(loaded_bundle.trust_domain(), "rvisor.test");

        // Missing file
        let missing = dir.path().join("does-not-exist.pem");
        assert!(load_svid_from_pem_files(&missing, &key_p, &ca_p, "rvisor.test").is_err());

        // Bad PEM
        let bad_pem = dir.path().join("bad.pem");
        std::fs::write(&bad_pem, "not a pem file").expect("write bad pem");
        assert!(load_svid_from_pem_files(&bad_pem, &key_p, &ca_p, "rvisor.test").is_err());
        assert!(load_svid_from_pem_files(&cert_p, &bad_pem, &ca_p, "rvisor.test").is_err());
        assert!(load_svid_from_pem_files(&cert_p, &key_p, &bad_pem, "rvisor.test").is_err());

        // Mismatched key/cert
        let (_cert2_p, key2_p, _ca2_p) = write_pem_bundle(dir.path(), "leaf2", &leaf2, &bundle);
        assert!(load_svid_from_pem_files(&cert_p, &key2_p, &ca_p, "rvisor.test").is_err());

        // Expired cert (not_before = now - 7200, ttl = 60 => expired)
        let expired_leaf = authority
            .issue_leaf(&svid_id, now - 7200, 60)
            .expect("expired leaf");
        let (exp_cert, exp_key, exp_ca) =
            write_pem_bundle(dir.path(), "expired", &expired_leaf, &bundle);
        assert!(load_svid_from_pem_files(&exp_cert, &exp_key, &exp_ca, "rvisor.test").is_err());

        // Wrong trust domain
        assert!(load_svid_from_pem_files(&cert_p, &key_p, &ca_p, "other.domain").is_err());

        // Untrusted CA
        let foreign_bundle = other_ca.trust_bundle_store().current();
        let (_fc, _fk, foreign_ca_p) =
            write_pem_bundle(dir.path(), "foreign", &leaf, &foreign_bundle);
        assert!(load_svid_from_pem_files(&cert_p, &key_p, &foreign_ca_p, "rvisor.test").is_err());
    }

    #[test]
    fn data_peer_shard_server_verifier_enforces_log_role_and_shard_across_regions() {
        let now = now_unix_secs();
        let authority = rvisor_infra_svid::TwoLoopAuthority::new(
            "rvisor.test",
            now,
            rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
            rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("authority");

        let verifier = DataPeerShardServerVerifier::new(
            authority.trust_bundle_store(),
            "rvisor.test",
            DEFAULT_DATA_SVID_SHARD,
        );
        let sni = default_tls_server_name();
        let unix_now = UnixTime::since_unix_epoch(Duration::from_secs(now as u64));

        // Remote region (eu-west) with shard="data" -> ALLOWED
        let remote_ok_id =
            SvidId::from_role("rvisor.test", &SvidRole::log("eu-west", "data", "n2")).unwrap();
        let remote_ok = authority
            .issue_leaf(&remote_ok_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        assert!(
            verifier
                .verify_server_cert(
                    &remote_ok.cert_chain_der[0],
                    &remote_ok.cert_chain_der[1..],
                    &sni,
                    &[],
                    unix_now,
                )
                .is_ok()
        );

        // Wrong shard ("0") -> REJECTED
        let wrong_shard_id =
            SvidId::from_role("rvisor.test", &SvidRole::log("eu-west", "0", "n2")).unwrap();
        let wrong_shard = authority
            .issue_leaf(
                &wrong_shard_id,
                now,
                rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS,
            )
            .unwrap();
        assert!(
            verifier
                .verify_server_cert(
                    &wrong_shard.cert_chain_der[0],
                    &wrong_shard.cert_chain_der[1..],
                    &sni,
                    &[],
                    unix_now,
                )
                .is_err()
        );

        // Non-Log role (Worker) -> REJECTED
        let worker_id =
            SvidId::from_role("rvisor.test", &SvidRole::worker("eu-west", "w1")).unwrap();
        let worker = authority
            .issue_leaf(&worker_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        assert!(
            verifier
                .verify_server_cert(
                    &worker.cert_chain_der[0],
                    &worker.cert_chain_der[1..],
                    &sni,
                    &[],
                    unix_now,
                )
                .is_err()
        );
    }

    #[test]
    fn data_node_mtls_config_reload_valid_and_fail_safe() {
        let dir = TempDir::new("node-reload");
        let now = now_unix_secs();
        let authority = rvisor_infra_svid::TwoLoopAuthority::new(
            "rvisor.test",
            now,
            rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
            rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("authority");
        let bundle = authority.trust_bundle_store().current();

        let id1 =
            SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "data", "n1")).unwrap();
        let leaf1 = authority
            .issue_leaf(&id1, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let (cert_p, key_p, ca_p) = write_pem_bundle(dir.path(), "node", &leaf1, &bundle);

        let cfg = DataNodeMtlsConfig::from_pem_files(
            &cert_p,
            &key_p,
            &ca_p,
            "rvisor.test",
            "us-west",
            "data",
            true,
        )
        .expect("initial load");
        assert_eq!(cfg.resolver.current_svid_id(), id1);
        assert!(cfg.build_rvdt_server_tls().is_ok());
        assert!(cfg.build_raft_peer_mtls().is_ok());
        assert!(cfg.build_remote_region_client_tls().is_ok());

        // Valid reload with a new node identity in same region/shard
        let id2 =
            SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "data", "n1-rot")).unwrap();
        let leaf2 = authority
            .issue_leaf(&id2, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let (cert2, key2, ca2) = write_pem_bundle(dir.path(), "node-rot", &leaf2, &bundle);
        let reloaded = cfg
            .reload_from_pem_files(&cert2, &key2, &ca2, true)
            .expect("valid reload");
        assert_eq!(reloaded, id2);
        assert_eq!(cfg.resolver.current_svid_id(), id2);

        // Fail-safe reload with corrupted cert leaves active identity untouched
        let bad_cert = dir.path().join("corrupt.pem");
        std::fs::write(&bad_cert, "corrupt").unwrap();
        assert!(
            cfg.reload_from_pem_files(&bad_cert, &key2, &ca2, true)
                .is_err()
        );
        assert_eq!(cfg.resolver.current_svid_id(), id2);

        // Fail-safe reload with wrong role when require_log_role=true leaves active identity untouched
        let worker_id =
            SvidId::from_role("rvisor.test", &SvidRole::worker("us-west", "w1")).unwrap();
        let worker_leaf = authority
            .issue_leaf(&worker_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let (w_cert, w_key, w_ca) = write_pem_bundle(dir.path(), "worker", &worker_leaf, &bundle);
        assert!(
            cfg.reload_from_pem_files(&w_cert, &w_key, &w_ca, true)
                .is_err()
        );
        assert_eq!(cfg.resolver.current_svid_id(), id2);
    }
}
