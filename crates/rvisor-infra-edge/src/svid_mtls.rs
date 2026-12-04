//! Per-connection mTLS 1.3 X.509-SVID transport helpers for `rvisor-infra-edge` internal links
//! (Phase 2 Step 6, Issues #685, #687, #799).
//!
//! Pure-Rust, `#![forbid(unsafe_code)]`, built on centralized `rvisor-infra-svid::service`
//! and `rvisor-infra-svid::transport` helpers (`MtlsTcpConnector`, `MtlsTcpAcceptor`,
//! `ServiceMtlsListener`, `ServiceMtlsConnector`, `ServicePemBootstrap`).
//!
//! Provides:
//! 1. Canonical SPIFFE [`PeerPolicy`] constructors matching Issue #799:
//!    - Edge -> API (`ApiIngressDirectory`, `AsyncRemoteSignerPool`, etc.)
//!    - Edge <-> Edge (`ReplicatedPortBlockGroup` Raft peers)
//!    - Inter-region edge control / `RVTN` UDP dataplane key-rotation channel
//! 2. Blocking TLS 1.3 mTLS client/server wrappers ([`SvidMtlsClient`], [`SvidMtlsServer`],
//!    [`SvidMtlsTransportConfig`]) supporting zero-downtime two-loop leaf SVID and CA rotation
//!    via [`RotatingSvidStore`] and [`TrustBundleStore`].
//! 3. Framed SVID-authenticated [`RvtnKeyRotationServer`] & [`RvtnKeyRotationClient`] for
//!    rotating `RVTN` UDP dataplane keys (`key_id`, `tx_key`, `rx_key`, `region_id`, `epoch`)
//!    over mTLS 1.3 with automatic key-buffer zeroization on drop.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, compiler_fence};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::ServerName;
use rvisor_common::bin::{BinReader, BinWriter};
pub use rvisor_infra_svid::service::{
    DEFAULT_SERVICE_MTLS_TIMEOUT, LoadedServicePem, ServiceMtlsClientConfig, ServiceMtlsConnector,
    ServiceMtlsError, ServiceMtlsListener, ServiceMtlsServerConfig, ServicePemBootstrap,
    VerifiedPeer,
};
use rvisor_infra_svid::{
    MtlsTcpAcceptor, MtlsTcpConnector, MtlsTransportError, PeerPolicy, RotatingSvidStore,
    SvidError, SvidId, SvidRoleKind, TrustBundleStore, build_mtls_client_config,
    build_mtls_server_config,
};

/// Default SNI placeholder used on internal SPIFFE mTLS 1.3 links (peer authentication is
/// governed by the X.509-SVID URI SAN and [`PeerPolicy`], never DNS hostname matching).
pub const DEFAULT_INTERNAL_SNI: &str = "rvisor.internal";

/// 4-byte binary magic for `RVTN` UDP key-rotation frames carried over mTLS 1.3 (`"RVKR"`).
pub const RVTN_KEY_ROTATION_MAGIC: [u8; 4] = *b"RVKR";

/// Wire version of the `RVKR` key-rotation protocol.
pub const RVTN_KEY_ROTATION_VERSION: u8 = 1;

const RVTN_MSG_KEY_PUSH: u8 = 1;
const RVTN_MSG_KEY_ACK: u8 = 2;

const RVTN_PUSH_FRAME_LEN: usize = 84;
const RVTN_ACK_FRAME_LEN: usize = 20;

const RVTN_ACK_STATUS_OK: u8 = 0;
const RVTN_ACK_STATUS_REJECTED: u8 = 1;

// ===========================================================================
// 1. Canonical SPIFFE Peer Policies (Issue #799)
// ===========================================================================

/// Canonical peer policy for `rvisor-infra-edge` -> `rvisor-infra-api` links:
/// verifies the API server presents a valid `region/<r>/api/<id>` SVID in `trust_domain`.
pub fn api_server_peer_policy(trust_domain: impl Into<String>) -> PeerPolicy {
    PeerPolicy::roles_in_trust_domain(trust_domain, [SvidRoleKind::Api])
}

/// Canonical regional peer policy for `rvisor-infra-edge` -> `rvisor-infra-api` links:
/// verifies the API server presents `region/<region>/api/<id>` in `trust_domain`.
pub fn api_server_peer_policy_in_region(
    trust_domain: impl Into<String>,
    region: impl Into<String>,
) -> PeerPolicy {
    PeerPolicy::roles_in_region(trust_domain, region, [SvidRoleKind::Api])
}

/// Canonical peer policy for `rvisor-infra-edge` Raft peers and inter-region edge links:
/// verifies the peer presents `region/<r>/edge/<id>` in `trust_domain`.
pub fn edge_peer_policy(trust_domain: impl Into<String>) -> PeerPolicy {
    PeerPolicy::roles_in_trust_domain(trust_domain, [SvidRoleKind::Edge])
}

/// Canonical regional peer policy for `ReplicatedPortBlockGroup` Raft peers:
/// verifies every Raft peer presents `region/<region>/edge/<id>` in `trust_domain`.
pub fn edge_peer_policy_in_region(
    trust_domain: impl Into<String>,
    region: impl Into<String>,
) -> PeerPolicy {
    PeerPolicy::roles_in_region(trust_domain, region, [SvidRoleKind::Edge])
}

/// Canonical peer policy for the SVID-authenticated `RVTN` UDP dataplane key-rotation channel:
/// verifies the peer presents an `edge`, `worker`, or `switch` SVID in `trust_domain`.
pub fn rvtn_key_rotation_peer_policy(trust_domain: impl Into<String>) -> PeerPolicy {
    PeerPolicy::roles_in_trust_domain(
        trust_domain,
        [
            SvidRoleKind::Edge,
            SvidRoleKind::Worker,
            SvidRoleKind::Switch,
        ],
    )
}

/// Regional variant of [`rvtn_key_rotation_peer_policy`] restricting peers to `region`.
pub fn rvtn_key_rotation_peer_policy_in_region(
    trust_domain: impl Into<String>,
    region: impl Into<String>,
) -> PeerPolicy {
    PeerPolicy::roles_in_region(
        trust_domain,
        region,
        [
            SvidRoleKind::Edge,
            SvidRoleKind::Worker,
            SvidRoleKind::Switch,
        ],
    )
}

// ===========================================================================
// 2. Error Types & Safe Key Zeroization
// ===========================================================================

/// Errors returned by `rvisor-infra-edge` mTLS 1.3 SVID transport helpers.
#[derive(Debug)]
pub enum SvidMtlsError {
    /// SPIFFE identity, trust bundle, or TLS configuration error.
    Svid(SvidError),
    /// Socket or TLS stream I/O error (including TLS handshake alerts).
    Io(io::Error),
    /// `rustls` connection initialization or protocol error.
    Tls(rustls::Error),
    /// Application-level framing or protocol error (e.g. `RVKR` frame validation).
    Protocol(String),
}

impl fmt::Display for SvidMtlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Svid(e) => write!(f, "svid error: {e}"),
            Self::Io(e) => write!(f, "mTLS io error: {e}"),
            Self::Tls(e) => write!(f, "mTLS handshake/protocol error: {e}"),
            Self::Protocol(msg) => write!(f, "mTLS protocol error: {msg}"),
        }
    }
}

impl std::error::Error for SvidMtlsError {}

impl From<SvidError> for SvidMtlsError {
    fn from(err: SvidError) -> Self {
        Self::Svid(err)
    }
}

impl From<io::Error> for SvidMtlsError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<rustls::Error> for SvidMtlsError {
    fn from(err: rustls::Error) -> Self {
        Self::Tls(err)
    }
}

impl From<MtlsTransportError> for SvidMtlsError {
    fn from(err: MtlsTransportError) -> Self {
        match err {
            MtlsTransportError::Io(e) => Self::Io(e),
            MtlsTransportError::Tls(e) => Self::Tls(e),
            MtlsTransportError::Svid(e) => Self::Svid(e),
            MtlsTransportError::MissingPeerSvid => {
                Self::Protocol("peer completed TLS handshake without an SVID".into())
            }
            MtlsTransportError::InvalidServerName(name) => {
                Self::Svid(SvidError::TlsConfig(format!("invalid SNI: {name}")))
            }
        }
    }
}

impl From<ServiceMtlsError> for SvidMtlsError {
    fn from(err: ServiceMtlsError) -> Self {
        match err {
            ServiceMtlsError::Io(e) => Self::Io(e),
            ServiceMtlsError::Svid(e) | ServiceMtlsError::InvalidPeerRole(e) => Self::Svid(e),
            ServiceMtlsError::Transport(e) => Self::from(e),
            other => Self::Protocol(other.to_string()),
        }
    }
}

/// Safe, zero-`unsafe` buffer wipe with a compiler fence and `black_box` to inhibit
/// dead-store elimination on sensitive key material.
#[inline]
pub(crate) fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = 0;
    }
    compiler_fence(Ordering::SeqCst);
    std::hint::black_box(buf);
}

struct ZeroizingArray<const N: usize>([u8; N]);

impl<const N: usize> ZeroizingArray<N> {
    fn new() -> Self {
        Self([0u8; N])
    }
}

impl<const N: usize> Drop for ZeroizingArray<N> {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

// ===========================================================================
// 3. Blocking mTLS 1.3 Client / Server / Transport Wrappers
// ===========================================================================

/// Reusable TLS 1.3 mTLS client backed by `rvisor-infra-svid` (`RotatingSvidStore` +
/// `TrustBundleStore` + `PeerPolicy`) and delegating handshakes to [`MtlsTcpConnector`].
///
/// Rotating leaf SVIDs via [`RotatingSvidStore::update`] or CA trust anchors via
/// [`TrustBundleStore::update`] takes effect automatically on the very next connection
/// with zero downtime and without rebuilding this client.
#[derive(Clone)]
pub struct SvidMtlsClient {
    client_config: Arc<ClientConfig>,
    connector: MtlsTcpConnector,
    server_name: String,
}

impl fmt::Debug for SvidMtlsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SvidMtlsClient")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

impl SvidMtlsClient {
    /// Builds a TLS 1.3 mTLS client presenting `resolver` and verifying servers against
    /// `trust_bundle` and `peer_policy`.
    pub fn new(
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
        peer_policy: PeerPolicy,
    ) -> Result<Self, SvidError> {
        let server_name = trust_bundle.current().trust_domain().to_owned();
        let client_config = build_mtls_client_config(resolver, trust_bundle, peer_policy)?;
        Ok(Self::from_config(client_config, server_name))
    }

    /// Builds a TLS 1.3 mTLS client from a [`LoadedServicePem`] loaded via [`ServicePemBootstrap`].
    pub fn from_service_pem(
        pem: &LoadedServicePem,
        peer_policy: PeerPolicy,
    ) -> Result<Self, SvidError> {
        Self::new(
            Arc::clone(&pem.resolver),
            pem.trust_bundle.clone(),
            peer_policy,
        )
    }

    /// Convenience constructor for Edge -> API links enforcing [`api_server_peer_policy`].
    pub fn for_api(
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
        trust_domain: impl Into<String>,
    ) -> Result<Self, SvidError> {
        let td = trust_domain.into();
        let policy = api_server_peer_policy(td.clone());
        let client_config = build_mtls_client_config(resolver, trust_bundle, policy)?;
        Ok(Self::from_config(client_config, td))
    }

    /// Builds a centralized [`ServiceMtlsConnector`] targeting API servers in `trust_domain`
    /// (optionally pinned to `region`).
    pub fn service_connector_for_api(
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
        trust_domain: impl Into<String>,
        region: Option<String>,
    ) -> Result<ServiceMtlsConnector, ServiceMtlsError> {
        let cfg = ServiceMtlsClientConfig::new(
            trust_domain,
            region,
            vec![SvidRoleKind::Api],
            resolver,
            trust_bundle,
        );
        ServiceMtlsConnector::new(cfg)
    }

    /// Wraps a pre-built `rustls::ClientConfig` (for example from
    /// `rvisor_infra_svid::build_mtls_client_config_with_verifier`).
    pub fn from_config(client_config: Arc<ClientConfig>, server_name: impl Into<String>) -> Self {
        let connector = MtlsTcpConnector::new(Arc::clone(&client_config));
        Self {
            client_config,
            connector,
            server_name: server_name.into(),
        }
    }

    /// Returns the underlying `Arc<rustls::ClientConfig>`.
    pub fn client_config(&self) -> &Arc<ClientConfig> {
        &self.client_config
    }

    /// Returns the SNI string sent in `ClientHello`.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    fn effective_sni(&self) -> &str {
        if ServerName::try_from(self.server_name.as_str()).is_ok() {
            &self.server_name
        } else {
            DEFAULT_INTERNAL_SNI
        }
    }

    /// Connects to `addr` over TCP and eagerly completes the TLS 1.3 mTLS handshake,
    /// returning the encrypted stream and the server's verified [`SvidId`].
    ///
    /// If the server's certificate chain or SPIFFE [`PeerPolicy`] fails verification,
    /// this returns an error before any application bytes are written.
    pub fn connect(
        &self,
        addr: SocketAddr,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> Result<(StreamOwned<ClientConnection, TcpStream>, SvidId), SvidMtlsError> {
        let tcp = TcpStream::connect_timeout(&addr, connect_timeout)?;
        let _ = tcp.set_nodelay(true);
        tcp.set_read_timeout(Some(io_timeout))?;
        tcp.set_write_timeout(Some(io_timeout))?;
        self.wrap_stream(tcp)
    }

    /// Wraps an already-connected [`TcpStream`] and eagerly completes the TLS 1.3 mTLS
    /// handshake, returning the encrypted stream and verified server [`SvidId`].
    pub fn wrap_stream(
        &self,
        tcp: TcpStream,
    ) -> Result<(StreamOwned<ClientConnection, TcpStream>, SvidId), SvidMtlsError> {
        let stream = self.connector.wrap(tcp, self.effective_sni())?;
        let peer_svid = stream.peer_svid().clone();
        let (conn, sock) = stream.into_inner();
        Ok((StreamOwned::new(conn, sock), peer_svid))
    }
}

/// Reusable TLS 1.3 mTLS server backed by `rvisor-infra-svid` (`RotatingSvidStore` +
/// `TrustBundleStore` + `PeerPolicy`) and delegating handshakes to [`MtlsTcpAcceptor`].
///
/// Supports zero-downtime two-loop leaf SVID and CA rotation without restarting listeners.
#[derive(Clone)]
pub struct SvidMtlsServer {
    server_config: Arc<ServerConfig>,
    acceptor: MtlsTcpAcceptor,
}

impl fmt::Debug for SvidMtlsServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SvidMtlsServer").finish_non_exhaustive()
    }
}

impl SvidMtlsServer {
    /// Builds a TLS 1.3 mTLS server presenting `resolver` and requiring clients to satisfy
    /// `trust_bundle` and `peer_policy`.
    pub fn new(
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
        peer_policy: PeerPolicy,
    ) -> Result<Self, SvidError> {
        let server_config = build_mtls_server_config(resolver, trust_bundle, peer_policy)?;
        Ok(Self::from_config(server_config))
    }

    /// Builds a TLS 1.3 mTLS server from a [`LoadedServicePem`] loaded via [`ServicePemBootstrap`].
    pub fn from_service_pem(
        pem: &LoadedServicePem,
        peer_policy: PeerPolicy,
    ) -> Result<Self, SvidError> {
        Self::new(
            Arc::clone(&pem.resolver),
            pem.trust_bundle.clone(),
            peer_policy,
        )
    }

    /// Binds a centralized [`ServiceMtlsListener`] for inbound edge/worker/switch peers.
    pub fn bind_service_listener(
        bind_addr: SocketAddr,
        config: ServiceMtlsServerConfig,
    ) -> Result<ServiceMtlsListener, ServiceMtlsError> {
        ServiceMtlsListener::bind(bind_addr, config)
    }

    /// Wraps a pre-built `rustls::ServerConfig`.
    pub fn from_config(server_config: Arc<ServerConfig>) -> Self {
        let acceptor = MtlsTcpAcceptor::new(Arc::clone(&server_config));
        Self {
            server_config,
            acceptor,
        }
    }

    /// Returns the underlying `Arc<rustls::ServerConfig>`.
    pub fn server_config(&self) -> &Arc<ServerConfig> {
        &self.server_config
    }

    /// Eagerly completes a TLS 1.3 mTLS server handshake on `tcp`, verifying the client's
    /// X.509-SVID against the live [`TrustBundleStore`] and [`PeerPolicy`].
    ///
    /// Rejects untrusted, expired, or unauthorized clients fail-closed before any application
    /// data is read.
    pub fn accept_stream(
        &self,
        tcp: TcpStream,
        handshake_timeout: Option<Duration>,
    ) -> Result<(StreamOwned<ServerConnection, TcpStream>, SvidId), SvidMtlsError> {
        let _ = tcp.set_nodelay(true);
        let acceptor = match handshake_timeout {
            Some(t) => self.acceptor.clone().with_handshake_timeout(t),
            None => self.acceptor.clone(),
        };
        let stream = acceptor.accept(tcp)?;
        let peer_svid = stream.peer_svid().clone();
        let (conn, sock) = stream.into_inner();
        Ok((StreamOwned::new(conn, sock), peer_svid))
    }
}

/// Paired server + client mTLS 1.3 SVID configuration for peer-to-peer internal transports
/// (such as [`crate::port_blocks::ReplicatedPortBlockGroup`] Raft peer links).
#[derive(Clone, Debug)]
pub struct SvidMtlsTransportConfig {
    pub server: SvidMtlsServer,
    pub client: SvidMtlsClient,
    pub connect_timeout: Duration,
    pub handshake_timeout: Duration,
}

impl SvidMtlsTransportConfig {
    /// Builds a symmetric peer-to-peer mTLS 1.3 transport configuration using `peer_policy`
    /// for both inbound and outbound peer authentication.
    pub fn new(
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
        peer_policy: PeerPolicy,
    ) -> Result<Self, SvidError> {
        Self::with_policies(resolver, trust_bundle, peer_policy.clone(), peer_policy)
    }

    /// Builds a peer-to-peer mTLS 1.3 transport configuration with distinct inbound
    /// (`server_peer_policy`) and outbound (`client_peer_policy`) SPIFFE policies.
    pub fn with_policies(
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
        server_peer_policy: PeerPolicy,
        client_peer_policy: PeerPolicy,
    ) -> Result<Self, SvidError> {
        let server = SvidMtlsServer::new(
            Arc::clone(&resolver),
            trust_bundle.clone(),
            server_peer_policy,
        )?;
        let client = SvidMtlsClient::new(resolver, trust_bundle, client_peer_policy)?;
        Ok(Self {
            server,
            client,
            connect_timeout: Duration::from_secs(2),
            handshake_timeout: DEFAULT_SERVICE_MTLS_TIMEOUT,
        })
    }

    /// Convenience constructor for `ReplicatedPortBlockGroup` Raft peers in `trust_domain`
    /// (optionally scoped to `region`), requiring every Raft peer to present an `edge` SVID.
    pub fn for_raft_edge_peers(
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
        trust_domain: impl Into<String>,
        region: Option<&str>,
    ) -> Result<Self, SvidError> {
        let policy = match region {
            Some(r) => edge_peer_policy_in_region(trust_domain, r),
            None => edge_peer_policy(trust_domain),
        };
        Self::new(resolver, trust_bundle, policy)
    }

    /// Override connection and handshake timeouts.
    pub fn with_timeouts(mut self, connect_timeout: Duration, handshake_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.handshake_timeout = handshake_timeout;
        self
    }
}

// ===========================================================================
// 4. Framed SVID-Authenticated `RVTN` UDP Key-Rotation Channel
// ===========================================================================

/// `RVTN` UDP dataplane AEAD key material rotated over mTLS 1.3.
///
/// Sensitive `tx_key` and `rx_key` buffers are redacted in [`fmt::Debug`] and wiped on [`Drop`].
#[derive(Clone, Eq, PartialEq)]
pub struct RvtnKeyMaterial {
    pub key_id: u16,
    pub region_id: u16,
    pub epoch: u64,
    tx_key: [u8; 32],
    rx_key: [u8; 32],
}

impl RvtnKeyMaterial {
    /// Constructs a new `RVTN` dataplane key bundle.
    pub fn new(
        key_id: u16,
        region_id: u16,
        epoch: u64,
        tx_key: [u8; 32],
        rx_key: [u8; 32],
    ) -> Self {
        Self {
            key_id,
            region_id,
            epoch,
            tx_key,
            rx_key,
        }
    }

    /// Outbound 256-bit ChaCha20-Poly1305 key.
    pub fn tx_key(&self) -> &[u8; 32] {
        &self.tx_key
    }

    /// Inbound 256-bit ChaCha20-Poly1305 key.
    pub fn rx_key(&self) -> &[u8; 32] {
        &self.rx_key
    }

    pub(crate) fn encode_push_into(&self, out: &mut [u8; RVTN_PUSH_FRAME_LEN]) {
        let mut w = BinWriter::with_capacity(RVTN_PUSH_FRAME_LEN);
        w.put_bytes(&RVTN_KEY_ROTATION_MAGIC);
        w.put_u8(RVTN_KEY_ROTATION_VERSION);
        w.put_u8(RVTN_MSG_KEY_PUSH);
        w.put_u16(self.region_id);
        w.put_u16(self.key_id);
        w.put_u16(0);
        w.put_u64(self.epoch);
        w.put_bytes(&self.tx_key);
        w.put_bytes(&self.rx_key);
        let mut encoded = w.into_vec();
        out.copy_from_slice(&encoded);
        zeroize_bytes(&mut encoded);
    }

    pub(crate) fn decode_push(buf: &[u8; RVTN_PUSH_FRAME_LEN]) -> Result<Self, SvidMtlsError> {
        let mut r = BinReader::new(buf);
        let magic = r
            .get_exact::<4>()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        if magic != RVTN_KEY_ROTATION_MAGIC {
            return Err(SvidMtlsError::Protocol("invalid RVKR magic".into()));
        }
        let version = r
            .get_u8()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        if version != RVTN_KEY_ROTATION_VERSION {
            return Err(SvidMtlsError::Protocol(format!(
                "unsupported RVKR version {version}"
            )));
        }
        let msg_type = r
            .get_u8()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        if msg_type != RVTN_MSG_KEY_PUSH {
            return Err(SvidMtlsError::Protocol(format!(
                "unexpected RVKR message type {msg_type}"
            )));
        }
        let region_id = r
            .get_u16()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        let key_id = r
            .get_u16()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        let _reserved = r
            .get_u16()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        let epoch = r
            .get_u64()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        let tx_key = r
            .get_exact::<32>()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        let rx_key = r
            .get_exact::<32>()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        Ok(Self {
            key_id,
            region_id,
            epoch,
            tx_key,
            rx_key,
        })
    }
}

impl fmt::Debug for RvtnKeyMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RvtnKeyMaterial")
            .field("key_id", &self.key_id)
            .field("region_id", &self.region_id)
            .field("epoch", &self.epoch)
            .field("tx_key", &"[REDACTED]")
            .field("rx_key", &"[REDACTED]")
            .finish()
    }
}

impl Drop for RvtnKeyMaterial {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.tx_key);
        zeroize_bytes(&mut self.rx_key);
    }
}

/// Authenticated key-rotation event delivered to an [`RvtnKeyRotationServer`] handler.
#[derive(Debug)]
pub struct RvtnKeyRotationEvent {
    /// Authenticated SPIFFE identity of the peer that pushed the new key.
    pub peer_svid: SvidId,
    /// Rotated `RVTN` UDP dataplane key material (wiped on drop).
    pub key: RvtnKeyMaterial,
}

/// Point-in-time counters for [`RvtnKeyRotationServer`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RvtnKeyRotationStats {
    pub accepted_rotations: u64,
    pub rejected_handshakes: u64,
    pub protocol_errors: u64,
}

struct RvtnKeyRotationCounters {
    accepted_rotations: AtomicU64,
    rejected_handshakes: AtomicU64,
    protocol_errors: AtomicU64,
}

impl RvtnKeyRotationCounters {
    fn new() -> Self {
        Self {
            accepted_rotations: AtomicU64::new(0),
            rejected_handshakes: AtomicU64::new(0),
            protocol_errors: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> RvtnKeyRotationStats {
        RvtnKeyRotationStats {
            accepted_rotations: self.accepted_rotations.load(Ordering::Acquire),
            rejected_handshakes: self.rejected_handshakes.load(Ordering::Acquire),
            protocol_errors: self.protocol_errors.load(Ordering::Acquire),
        }
    }
}

fn encode_ack_frame(
    region_id: u16,
    key_id: u16,
    epoch: u64,
    status: u8,
) -> [u8; RVTN_ACK_FRAME_LEN] {
    let mut w = BinWriter::with_capacity(RVTN_ACK_FRAME_LEN);
    w.put_bytes(&RVTN_KEY_ROTATION_MAGIC);
    w.put_u8(RVTN_KEY_ROTATION_VERSION);
    w.put_u8(RVTN_MSG_KEY_ACK);
    w.put_u16(region_id);
    w.put_u16(key_id);
    w.put_u8(status);
    w.put_u8(0);
    w.put_u64(epoch);
    let mut out = [0u8; RVTN_ACK_FRAME_LEN];
    out.copy_from_slice(w.as_slice());
    out
}

fn wake_connect_addr(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
        }
        IpAddr::V6(v6) if v6.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port())
        }
        _ => addr,
    }
}

/// SVID-authenticated mTLS 1.3 TCP server receiving `RVTN` UDP dataplane key rotations.
///
/// Automatically shuts down and joins its accept and worker threads on [`Drop`].
pub struct RvtnKeyRotationServer {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    counters: Arc<RvtnKeyRotationCounters>,
    accept_thread: Option<JoinHandle<()>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl RvtnKeyRotationServer {
    /// Binds `bind_addr` (pass `"127.0.0.1:0"` in tests) and starts accepting mTLS 1.3
    /// `RVTN` key-rotation pushes verified by `server`.
    ///
    /// Returning `Ok(())` from `on_key` acknowledges the rotation (`status = 0`); returning
    /// `Err(_)` rejects it (`status = 1`).
    pub fn start<F>(bind_addr: SocketAddr, server: SvidMtlsServer, on_key: F) -> io::Result<Self>
    where
        F: Fn(RvtnKeyRotationEvent) -> Result<(), String> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(bind_addr)?;
        let local_addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(RvtnKeyRotationCounters::new());
        let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(on_key);

        let stop_bg = Arc::clone(&stop);
        let counters_bg = Arc::clone(&counters);
        let workers_bg = Arc::clone(&workers);

        let accept_thread = thread::Builder::new()
            .name("rvisor-rvtn-keyrot-accept".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    reap_finished(&workers_bg);
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(tcp) = incoming else {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    };
                    if stop_bg.load(Ordering::Acquire) {
                        let _ = tcp.shutdown(Shutdown::Both);
                        break;
                    }
                    let srv = server.clone();
                    let cb = Arc::clone(&handler);
                    let cnt = Arc::clone(&counters_bg);
                    let h = thread::spawn(move || {
                        handle_key_rotation_conn(tcp, &srv, cb.as_ref(), &cnt);
                    });
                    workers_bg.lock().unwrap_or_else(|e| e.into_inner()).push(h);
                }
            })?;

        Ok(Self {
            local_addr,
            stop,
            counters,
            accept_thread: Some(accept_thread),
            workers,
        })
    }

    /// Returns the bound listener address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns a snapshot of accepted rotations, rejected handshakes, and protocol errors.
    pub fn stats(&self) -> RvtnKeyRotationStats {
        self.counters.snapshot()
    }

    /// Gracefully stops the listener and joins all background threads.
    pub fn shutdown(&mut self) {
        if !self.stop.swap(true, Ordering::AcqRel) {
            let wake = wake_connect_addr(self.local_addr);
            let _ = TcpStream::connect_timeout(&wake, Duration::from_millis(50));
        }
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for RvtnKeyRotationServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn reap_finished(workers: &Mutex<Vec<JoinHandle<()>>>) {
    let mut done = Vec::new();
    {
        let mut guard = workers.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < guard.len() {
            if guard[i].is_finished() {
                done.push(guard.swap_remove(i));
            } else {
                i += 1;
            }
        }
    }
    for h in done {
        let _ = h.join();
    }
}

fn handle_key_rotation_conn<F>(
    tcp: TcpStream,
    server: &SvidMtlsServer,
    on_key: &F,
    counters: &RvtnKeyRotationCounters,
) where
    F: Fn(RvtnKeyRotationEvent) -> Result<(), String>,
{
    let (mut tls, peer_svid) = match server.accept_stream(tcp, Some(DEFAULT_SERVICE_MTLS_TIMEOUT)) {
        Ok(pair) => pair,
        Err(_) => {
            counters.rejected_handshakes.fetch_add(1, Ordering::Release);
            return;
        }
    };
    let _ = tls
        .sock
        .set_read_timeout(Some(DEFAULT_SERVICE_MTLS_TIMEOUT));
    let _ = tls
        .sock
        .set_write_timeout(Some(DEFAULT_SERVICE_MTLS_TIMEOUT));

    let mut frame_buf = ZeroizingArray::<RVTN_PUSH_FRAME_LEN>::new();
    if tls.read_exact(&mut frame_buf.0).is_err() {
        counters.protocol_errors.fetch_add(1, Ordering::Release);
        return;
    }

    let key = match RvtnKeyMaterial::decode_push(&frame_buf.0) {
        Ok(k) => k,
        Err(_) => {
            counters.protocol_errors.fetch_add(1, Ordering::Release);
            return;
        }
    };
    let region_id = key.region_id;
    let key_id = key.key_id;
    let epoch = key.epoch;

    let status = match on_key(RvtnKeyRotationEvent { peer_svid, key }) {
        Ok(()) => {
            counters.accepted_rotations.fetch_add(1, Ordering::Release);
            RVTN_ACK_STATUS_OK
        }
        Err(_) => RVTN_ACK_STATUS_REJECTED,
    };

    let ack = encode_ack_frame(region_id, key_id, epoch, status);
    let _ = tls.write_all(&ack);
    let _ = tls.flush();
}

/// SVID-authenticated mTLS 1.3 client for pushing `RVTN` UDP dataplane key rotations.
#[derive(Clone, Debug)]
pub struct RvtnKeyRotationClient {
    client: SvidMtlsClient,
    connect_timeout: Duration,
    io_timeout: Duration,
}

impl RvtnKeyRotationClient {
    /// Creates a new key-rotation client using `client` for mTLS 1.3 authentication.
    pub fn new(client: SvidMtlsClient) -> Self {
        Self {
            client,
            connect_timeout: Duration::from_secs(2),
            io_timeout: DEFAULT_SERVICE_MTLS_TIMEOUT,
        }
    }

    /// Overrides connect and I/O timeouts.
    pub fn with_timeouts(mut self, connect_timeout: Duration, io_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.io_timeout = io_timeout;
        self
    }

    /// Pushes `key` to `addr` over a fresh per-connection mTLS 1.3 X.509-SVID session and
    /// waits for the server's signed-channel acknowledgement, returning the verified server
    /// [`SvidId`].
    pub fn push_key(
        &self,
        addr: SocketAddr,
        key: &RvtnKeyMaterial,
    ) -> Result<SvidId, SvidMtlsError> {
        let (mut tls, server_svid) =
            self.client
                .connect(addr, self.connect_timeout, self.io_timeout)?;

        let mut frame = ZeroizingArray::<RVTN_PUSH_FRAME_LEN>::new();
        key.encode_push_into(&mut frame.0);
        tls.write_all(&frame.0)?;
        tls.flush()?;
        drop(frame);

        let mut ack = [0u8; RVTN_ACK_FRAME_LEN];
        tls.read_exact(&mut ack)?;

        let mut r = BinReader::new(&ack);
        let magic = r
            .get_exact::<4>()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        if magic != RVTN_KEY_ROTATION_MAGIC {
            return Err(SvidMtlsError::Protocol("invalid RVKR ack magic".into()));
        }
        let version = r
            .get_u8()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        if version != RVTN_KEY_ROTATION_VERSION {
            return Err(SvidMtlsError::Protocol(format!(
                "unsupported RVKR ack version {version}"
            )));
        }
        let msg_type = r
            .get_u8()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        if msg_type != RVTN_MSG_KEY_ACK {
            return Err(SvidMtlsError::Protocol(format!(
                "unexpected RVKR ack message type {msg_type}"
            )));
        }
        let ack_region = r
            .get_u16()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        let ack_key_id = r
            .get_u16()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        let status = r
            .get_u8()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        let _reserved = r
            .get_u8()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;
        let ack_epoch = r
            .get_u64()
            .map_err(|e| SvidMtlsError::Protocol(e.to_string()))?;

        if ack_region != key.region_id || ack_key_id != key.key_id || ack_epoch != key.epoch {
            return Err(SvidMtlsError::Protocol(format!(
                "RVKR ack mismatch: expected (region={}, key_id={}, epoch={}), got ({ack_region}, {ack_key_id}, {ack_epoch})",
                key.region_id, key.key_id, key.epoch
            )));
        }
        if status != RVTN_ACK_STATUS_OK {
            return Err(SvidMtlsError::Protocol(format!(
                "RVKR peer rejected key rotation (status={status})"
            )));
        }

        Ok(server_svid)
    }
}

#[cfg(test)]
#[path = "svid_mtls_test.rs"]
mod tests;
