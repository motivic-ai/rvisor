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
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use rvisor_infra_log::raft::RaftPeerMtlsConfig;
use rvisor_infra_svid::{
    LeafSvid, MtlsTcpAcceptor, MtlsTcpConnector, PeerPolicy, PemSvidError, PemSvidReloader,
    RotatingSvidStore, SvidId, SvidPemPaths, SvidRole, SvidRoleKind, SvidServerCertVerifier,
    TrustBundleStore, build_mtls_client_config, build_mtls_server_config, extract_peer_svid,
    load_svid_from_pem_files,
};

use crate::error::DataError;

/// Default SPIFFE `SvidRole::Log` shard segment used by `rvisor-infra-data` Raft nodes
/// (`spiffe://<trust_domain>/region/<region>/log/data/<node>`).
pub const DEFAULT_DATA_SVID_SHARD: &str = "data";

/// Default on-disk X.509-SVID PEM hot-reload polling interval in milliseconds (`5_000 ms`).
pub const DEFAULT_SVID_RELOAD_INTERVAL_MS: u64 = 5_000;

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

fn map_pem_svid_error(paths: &SvidPemPaths, err: PemSvidError) -> DataError {
    let detail = match &err {
        PemSvidError::ChainVerificationFailed(_) => format!(
            "{} against trust bundle {}: {err}",
            paths.cert_chain.display(),
            paths.trust_bundle.display()
        ),
        PemSvidError::TrustDomainMismatch { .. } => {
            format!("{}: {err}", paths.cert_chain.display())
        }
        _ => err.to_string(),
    };
    DataError::InvalidArgument(format!("failed to load TLS SVID PEM files: {detail}"))
}

/// Unified live mTLS 1.3 identity and trust-bundle controller for an `rvisor-infra-data` node.
///
/// Shares a single [`RotatingSvidStore`] and [`TrustBundleStore`] across all three node
/// transports so [`Self::reloader`] (driven by `SIGHUP` or periodic polling) atomically rotates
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
    reloader: PemSvidReloader,
}

impl DataNodeMtlsConfig {
    /// Loads PEM credentials from disk, validates them against `trust_domain` (and, when
    /// `require_log_role` is `true`, enforces `SvidRole::Log { region, shard: expected_shard, .. }`),
    /// and initializes live rotating stores backed by [`PemSvidReloader`].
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

        let paths = SvidPemPaths::new(cert_path, key_path, trust_bundle_path, &trust_domain);
        let loaded = load_svid_from_pem_files(&paths).map_err(|e| map_pem_svid_error(&paths, e))?;
        if require_log_role {
            verify_data_raft_peer(&loaded.svid_id, &trust_domain, &region, &expected_shard)
                .map_err(DataError::InvalidArgument)?;
        }
        let mut reloader = PemSvidReloader::from_loaded(paths, &loaded);
        if require_log_role {
            let expected_td = trust_domain.clone();
            let expected_region = region.clone();
            let expected_shard = expected_shard.clone();
            reloader = reloader.with_validator(move |leaf, _bundle| {
                verify_data_raft_peer(
                    &leaf.svid_id,
                    &expected_td,
                    &expected_region,
                    &expected_shard,
                )
            });
        }

        Ok(Self {
            trust_domain,
            region,
            expected_shard,
            server_name: DEFAULT_TLS_SERVER_NAME.to_owned(),
            client_roles: DEFAULT_DATA_CLIENT_ROLES.to_vec(),
            handshake_timeout: DEFAULT_TLS_HANDSHAKE_TIMEOUT,
            resolver: loaded.resolver,
            trust_bundle: loaded.trust_bundle,
            reloader,
        })
    }

    /// Returns the canonical serialized [`PemSvidReloader`] bound to this node's PEM files and
    /// stores (with the Raft-peer role/region/shard validator attached when enabled).
    pub fn reloader(&self) -> &PemSvidReloader {
        &self.reloader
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
mod tests;
