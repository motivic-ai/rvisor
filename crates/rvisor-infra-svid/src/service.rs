//! Reusable service-level mTLS 1.3 listener, connector, and PEM bootstrap helpers.
//!
//! Centralizes the boilerplate previously duplicated across control-plane, worker, storage,
//! network, and data services (`log`, `membership`, `scheduler`, `worker`, `api`, `edge`,
//! `registry`, `volume`, `pager`, `worker-data`).

use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::ca::{LeafSvid, TrustBundleStore, now_unix_secs};
use crate::identity::{PeerPolicy, SvidError, SvidId, SvidRole, SvidRoleKind};
use crate::pem::{
    LoadedSvidPem, PemSvidError, PemSvidReloader, SvidPemPaths, load_svid_from_pem_files,
};
#[cfg(unix)]
use crate::pem::{PemReloadOutcome, PemReloadTrigger, PemSvidReloadHandle, spawn_pem_reloader};
use crate::tls::{RotatingSvidStore, build_mtls_client_config, build_mtls_server_config};
use crate::transport::{
    LeafRotationSchedule, MtlsClientStream, MtlsServerStream, MtlsTcpAcceptor, MtlsTcpConnector,
    MtlsTransportError, SvidRotationWorker,
};

/// Default TCP connect and TLS handshake timeout for internal service mTLS links.
pub const DEFAULT_SERVICE_MTLS_TIMEOUT: Duration = Duration::from_secs(5);

/// Optional custom peer authorization callback evaluated after SPIFFE role/region verification.
pub type PeerValidator = Arc<dyn Fn(&VerifiedPeer) -> Result<(), String> + Send + Sync>;

/// Verified SPIFFE identity and parsed rvisor workload role of a connected mTLS peer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedPeer {
    /// Parsed SPIFFE identity (`spiffe://<trust_domain>/<path>`).
    pub spiffe_id: SvidId,
    /// Full canonical SPIFFE URI string.
    pub spiffe_uri: String,
    /// Region component extracted from [`Self::role`].
    pub region: String,
    /// Canonical rvisor workload role.
    pub role: SvidRole,
    /// Coarse workload role category.
    pub role_kind: SvidRoleKind,
    /// Workload instance or node identifier extracted from [`Self::role`].
    pub peer_id: String,
}

impl VerifiedPeer {
    /// Parse and extract a [`VerifiedPeer`] from a verified [`SvidId`].
    pub fn from_svid(spiffe_id: SvidId) -> Result<Self, ServiceMtlsError> {
        let role = spiffe_id
            .role()
            .map_err(ServiceMtlsError::InvalidPeerRole)?;
        let spiffe_uri = spiffe_id.to_spiffe_uri();
        let region = role.region().to_owned();
        let role_kind = role.kind();
        let peer_id = match &role {
            SvidRole::Worker { id, .. }
            | SvidRole::Switch { id, .. }
            | SvidRole::Edge { id, .. }
            | SvidRole::Api { id, .. }
            | SvidRole::Scheduler { id, .. }
            | SvidRole::Autoscaler { id, .. } => id.clone(),
            SvidRole::Log { node, .. } | SvidRole::Membership { node, .. } => node.clone(),
        };
        Ok(Self {
            spiffe_id,
            spiffe_uri,
            region,
            role,
            role_kind,
            peer_id,
        })
    }

    /// Returns the log shard name when this peer has [`SvidRole::Log`].
    pub fn shard(&self) -> Option<&str> {
        match &self.role {
            SvidRole::Log { shard, .. } => Some(shard.as_str()),
            _ => None,
        }
    }
}

/// Errors returned by [`ServiceMtlsListener`], [`ServiceMtlsConnector`], and [`ServicePemBootstrap`].
#[derive(Debug)]
pub enum ServiceMtlsError {
    /// Underlying TCP/OS I/O error.
    Io(io::Error),
    /// SPIFFE identity or TLS config error.
    Svid(SvidError),
    /// mTLS transport handshake error.
    Transport(MtlsTransportError),
    /// On-disk PEM loading or hot-reload error.
    Pem(PemSvidError),
    /// Peer or local SVID trust domain did not match expected trust domain.
    TrustDomainMismatch { expected: String, actual: String },
    /// Peer or local SVID region did not match expected region.
    RegionMismatch { expected: String, actual: String },
    /// Peer SVID path did not match any canonical rvisor role.
    InvalidPeerRole(SvidError),
    /// Peer role was not in the configured allowed roles set.
    UnauthorizedRole { peer: String, role: SvidRoleKind },
    /// Custom peer validator rejected the peer.
    PeerRejected(String),
    /// Server or client policy was configured with an empty allowed roles list.
    EmptyAllowedRoles,
}

impl fmt::Display for ServiceMtlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "service mTLS I/O error: {e}"),
            Self::Svid(e) => write!(f, "service mTLS SVID error: {e}"),
            Self::Transport(e) => write!(f, "service mTLS transport error: {e}"),
            Self::Pem(e) => write!(f, "service mTLS PEM error: {e}"),
            Self::TrustDomainMismatch { expected, actual } => {
                write!(
                    f,
                    "service mTLS trust domain mismatch: expected {expected:?}, got {actual:?}"
                )
            }
            Self::RegionMismatch { expected, actual } => {
                write!(
                    f,
                    "service mTLS region mismatch: expected {expected:?}, got {actual:?}"
                )
            }
            Self::InvalidPeerRole(e) => write!(f, "invalid peer SVID role: {e}"),
            Self::UnauthorizedRole { peer, role } => {
                write!(f, "unauthorized peer {peer} with role {role:?}")
            }
            Self::PeerRejected(reason) => write!(f, "peer rejected by validator: {reason}"),
            Self::EmptyAllowedRoles => {
                write!(f, "service mTLS allowed_roles must not be empty")
            }
        }
    }
}

impl std::error::Error for ServiceMtlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Svid(e) | Self::InvalidPeerRole(e) => Some(e),
            Self::Transport(e) => Some(e),
            Self::Pem(e) => Some(e),
            Self::TrustDomainMismatch { .. }
            | Self::RegionMismatch { .. }
            | Self::UnauthorizedRole { .. }
            | Self::PeerRejected(_)
            | Self::EmptyAllowedRoles => None,
        }
    }
}

impl From<io::Error> for ServiceMtlsError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<SvidError> for ServiceMtlsError {
    fn from(err: SvidError) -> Self {
        Self::Svid(err)
    }
}

impl From<MtlsTransportError> for ServiceMtlsError {
    fn from(err: MtlsTransportError) -> Self {
        Self::Transport(err)
    }
}

impl From<PemSvidError> for ServiceMtlsError {
    fn from(err: PemSvidError) -> Self {
        Self::Pem(err)
    }
}

fn validate_peer(
    svid: SvidId,
    expected_trust_domain: &str,
    expected_region: Option<&str>,
    allowed_roles: &[SvidRoleKind],
    validator: Option<&PeerValidator>,
) -> Result<VerifiedPeer, ServiceMtlsError> {
    if svid.trust_domain != expected_trust_domain {
        return Err(ServiceMtlsError::TrustDomainMismatch {
            expected: expected_trust_domain.to_owned(),
            actual: svid.trust_domain,
        });
    }
    let peer = VerifiedPeer::from_svid(svid)?;
    if let Some(region) = expected_region
        && peer.region != region
    {
        return Err(ServiceMtlsError::RegionMismatch {
            expected: region.to_owned(),
            actual: peer.region,
        });
    }
    if !allowed_roles.is_empty() && !allowed_roles.contains(&peer.role_kind) {
        return Err(ServiceMtlsError::UnauthorizedRole {
            peer: peer.spiffe_uri,
            role: peer.role_kind,
        });
    }
    if let Some(check) = validator
        && let Err(reason) = check(&peer)
    {
        return Err(ServiceMtlsError::PeerRejected(reason));
    }
    Ok(peer)
}

/// Configuration for a [`ServiceMtlsListener`].
#[derive(Clone)]
pub struct ServiceMtlsServerConfig {
    /// Expected SPIFFE trust domain for inbound clients.
    pub trust_domain: String,
    /// Expected region for inbound clients (empty string disables region pinning).
    pub region: String,
    /// Non-empty set of permitted client [`SvidRoleKind`]s.
    pub allowed_roles: Vec<SvidRoleKind>,
    /// Shared hot-swappable local leaf SVID resolver.
    pub resolver: Arc<RotatingSvidStore>,
    /// Shared hot-swappable SPIFFE trust-anchor bundle store.
    pub trust_bundle: TrustBundleStore,
    /// Optional read/write timeout applied during the TLS handshake.
    pub handshake_timeout: Option<Duration>,
    /// Renewal schedule used by [`ServiceMtlsListener::spawn_rotation_worker`].
    pub rotation_schedule: LeafRotationSchedule,
    /// Optional custom peer validator evaluated after role/region checks.
    pub peer_validator: Option<PeerValidator>,
}

impl fmt::Debug for ServiceMtlsServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceMtlsServerConfig")
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("allowed_roles", &self.allowed_roles)
            .field("handshake_timeout", &self.handshake_timeout)
            .field("has_peer_validator", &self.peer_validator.is_some())
            .finish_non_exhaustive()
    }
}

impl ServiceMtlsServerConfig {
    /// Construct a server configuration with [`DEFAULT_SERVICE_MTLS_TIMEOUT`] and default rotation schedule.
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        allowed_roles: Vec<SvidRoleKind>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            region: region.into(),
            allowed_roles,
            resolver,
            trust_bundle,
            handshake_timeout: Some(DEFAULT_SERVICE_MTLS_TIMEOUT),
            rotation_schedule: LeafRotationSchedule::default(),
            peer_validator: None,
        }
    }

    /// Override the TLS handshake timeout.
    pub fn with_handshake_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Override the leaf rotation schedule.
    pub fn with_rotation_schedule(mut self, schedule: LeafRotationSchedule) -> Self {
        self.rotation_schedule = schedule;
        self
    }

    /// Attach an additional custom peer validator (e.g., shard match for log peers).
    pub fn with_peer_validator<F>(mut self, validator: F) -> Self
    where
        F: Fn(&VerifiedPeer) -> Result<(), String> + Send + Sync + 'static,
    {
        self.peer_validator = Some(Arc::new(validator));
        self
    }
}

/// Service-level mTLS 1.3 TCP listener verifying client SPIFFE identities and supporting zero-downtime rotation.
pub struct ServiceMtlsListener {
    listener: TcpListener,
    acceptor: MtlsTcpAcceptor,
    trust_domain: String,
    region: Option<String>,
    allowed_roles: Vec<SvidRoleKind>,
    peer_validator: Option<PeerValidator>,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    rotation_schedule: LeafRotationSchedule,
    leaf_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for ServiceMtlsListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceMtlsListener")
            .field("local_addr", &self.listener.local_addr().ok())
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("allowed_roles", &self.allowed_roles)
            .field("leaf_rotations", &self.leaf_rotations())
            .finish_non_exhaustive()
    }
}

impl ServiceMtlsListener {
    /// Bind a new TCP listener on `addr` and wrap it with mTLS 1.3 verification.
    pub fn bind(
        addr: SocketAddr,
        config: ServiceMtlsServerConfig,
    ) -> Result<Self, ServiceMtlsError> {
        let listener = TcpListener::bind(addr)?;
        Self::from_listener(listener, config)
    }

    /// Wrap an already-bound [`TcpListener`] with mTLS 1.3 verification.
    pub fn from_listener(
        listener: TcpListener,
        config: ServiceMtlsServerConfig,
    ) -> Result<Self, ServiceMtlsError> {
        if config.allowed_roles.is_empty() {
            return Err(ServiceMtlsError::EmptyAllowedRoles);
        }
        let region = (!config.region.is_empty()).then_some(config.region);
        let policy = match &region {
            Some(r) => PeerPolicy::roles_in_region(
                &config.trust_domain,
                r,
                config.allowed_roles.iter().copied(),
            ),
            None => PeerPolicy::roles_in_trust_domain(
                &config.trust_domain,
                config.allowed_roles.iter().copied(),
            ),
        };
        let tls_config = build_mtls_server_config(
            Arc::clone(&config.resolver),
            config.trust_bundle.clone(),
            policy,
        )?;
        let mut acceptor = MtlsTcpAcceptor::new(tls_config);
        if let Some(timeout) = config.handshake_timeout {
            acceptor = acceptor.with_handshake_timeout(timeout);
        }
        Ok(Self {
            listener,
            acceptor,
            trust_domain: config.trust_domain,
            region,
            allowed_roles: config.allowed_roles,
            peer_validator: config.peer_validator,
            resolver: config.resolver,
            trust_bundle: config.trust_bundle,
            rotation_schedule: config.rotation_schedule,
            leaf_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Local socket address the underlying [`TcpListener`] is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Configure non-blocking mode on the underlying [`TcpListener`].
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.listener.set_nonblocking(nonblocking)
    }

    /// Accept the next TCP connection, complete the mTLS 1.3 handshake, and return the stream + [`VerifiedPeer`].
    pub fn accept(&self) -> Result<(MtlsServerStream, VerifiedPeer), ServiceMtlsError> {
        let (tcp, _peer_addr) = self.listener.accept()?;
        self.accept_stream(tcp)
    }

    /// Perform the mTLS 1.3 server handshake and peer authorization on an already-accepted [`TcpStream`].
    pub fn accept_stream(
        &self,
        stream: TcpStream,
    ) -> Result<(MtlsServerStream, VerifiedPeer), ServiceMtlsError> {
        let tls_stream = self.acceptor.accept(stream)?;
        let peer = validate_peer(
            tls_stream.peer_svid().clone(),
            &self.trust_domain,
            self.region.as_deref(),
            &self.allowed_roles,
            self.peer_validator.as_ref(),
        )?;
        Ok((tls_stream, peer))
    }

    /// Hot-swap the active leaf SVID presented to future inbound connections.
    pub fn install_leaf(&self, leaf: &LeafSvid) -> Result<(), ServiceMtlsError> {
        self.resolver.update(leaf)?;
        self.leaf_rotations.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Total number of leaf rotations installed via [`Self::install_leaf`] or [`Self::spawn_rotation_worker`].
    pub fn leaf_rotations(&self) -> u64 {
        self.leaf_rotations.load(Ordering::Relaxed)
    }

    /// Spawn a background worker that periodically checks `rotation_schedule` and renews `initial_leaf`.
    pub fn spawn_rotation_worker<F>(
        &self,
        initial_leaf: LeafSvid,
        poll_interval: Duration,
        mut issue_fn: F,
    ) -> Result<SvidRotationWorker, io::Error>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        let resolver = Arc::clone(&self.resolver);
        let schedule = self.rotation_schedule;
        let counter = Arc::clone(&self.leaf_rotations);
        let current = Mutex::new(initial_leaf);
        SvidRotationWorker::spawn(poll_interval, move || {
            let mut guard = current.lock().expect("rotation leaf lock poisoned");
            if let Ok(true) =
                schedule.maybe_rotate_leaf(&mut guard, &resolver, now_unix_secs(), &mut issue_fn)
            {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        })
    }

    /// Borrow the shared hot-swappable leaf SVID resolver.
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        &self.resolver
    }

    /// Borrow the shared hot-swappable SPIFFE trust-anchor bundle store.
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        &self.trust_bundle
    }
}

/// Configuration for a [`ServiceMtlsConnector`].
#[derive(Clone)]
pub struct ServiceMtlsClientConfig {
    /// Expected SPIFFE trust domain for remote servers.
    pub trust_domain: String,
    /// Optional expected region for remote servers (`None` allows cross-region links in the same trust domain).
    pub region: Option<String>,
    /// Allowed remote server roles (empty allows any valid rvisor role in `trust_domain`).
    pub allowed_roles: Vec<SvidRoleKind>,
    /// TLS SNI server name sent during the handshake.
    pub server_name: String,
    /// Shared hot-swappable local leaf SVID resolver.
    pub resolver: Arc<RotatingSvidStore>,
    /// Shared hot-swappable SPIFFE trust-anchor bundle store.
    pub trust_bundle: TrustBundleStore,
    /// Connect and handshake timeout.
    pub timeout: Duration,
    /// Renewal schedule used by [`ServiceMtlsConnector::spawn_rotation_worker`].
    pub rotation_schedule: LeafRotationSchedule,
    /// Optional custom peer validator evaluated after role/region checks.
    pub peer_validator: Option<PeerValidator>,
}

impl fmt::Debug for ServiceMtlsClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceMtlsClientConfig")
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("allowed_roles", &self.allowed_roles)
            .field("server_name", &self.server_name)
            .field("timeout", &self.timeout)
            .field("has_peer_validator", &self.peer_validator.is_some())
            .finish_non_exhaustive()
    }
}

impl ServiceMtlsClientConfig {
    /// Construct a client configuration targeting `trust_domain` with default timeout and SNI (`trust_domain`).
    pub fn new(
        trust_domain: impl Into<String>,
        region: Option<String>,
        allowed_roles: Vec<SvidRoleKind>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        let trust_domain = trust_domain.into();
        let server_name = trust_domain.clone();
        Self {
            trust_domain,
            region,
            allowed_roles,
            server_name,
            resolver,
            trust_bundle,
            timeout: DEFAULT_SERVICE_MTLS_TIMEOUT,
            rotation_schedule: LeafRotationSchedule::default(),
            peer_validator: None,
        }
    }

    /// Override the TLS SNI server name.
    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = server_name.into();
        self
    }

    /// Override the connect and handshake timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Override the allowed remote server roles.
    pub fn with_allowed_roles(mut self, roles: Vec<SvidRoleKind>) -> Self {
        self.allowed_roles = roles;
        self
    }

    /// Attach a custom peer validator.
    pub fn with_peer_validator<F>(mut self, validator: F) -> Self
    where
        F: Fn(&VerifiedPeer) -> Result<(), String> + Send + Sync + 'static,
    {
        self.peer_validator = Some(Arc::new(validator));
        self
    }
}

/// Service-level mTLS 1.3 TCP connector verifying remote server SPIFFE identities.
#[derive(Clone)]
pub struct ServiceMtlsConnector {
    connector: MtlsTcpConnector,
    trust_domain: String,
    region: Option<String>,
    allowed_roles: Vec<SvidRoleKind>,
    server_name: String,
    peer_validator: Option<PeerValidator>,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    rotation_schedule: LeafRotationSchedule,
    leaf_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for ServiceMtlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceMtlsConnector")
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("allowed_roles", &self.allowed_roles)
            .field("server_name", &self.server_name)
            .field("leaf_rotations", &self.leaf_rotations())
            .finish_non_exhaustive()
    }
}

impl ServiceMtlsConnector {
    /// Build a reusable mTLS 1.3 connector from `config`.
    pub fn new(config: ServiceMtlsClientConfig) -> Result<Self, ServiceMtlsError> {
        let policy = if config.allowed_roles.is_empty() {
            PeerPolicy::any_in_trust_domain(&config.trust_domain)
        } else if let Some(ref region) = config.region {
            PeerPolicy::roles_in_region(
                &config.trust_domain,
                region,
                config.allowed_roles.iter().copied(),
            )
        } else {
            PeerPolicy::roles_in_trust_domain(
                &config.trust_domain,
                config.allowed_roles.iter().copied(),
            )
        };
        let tls_config = build_mtls_client_config(
            Arc::clone(&config.resolver),
            config.trust_bundle.clone(),
            policy,
        )?;
        let connector = MtlsTcpConnector::new(tls_config)
            .with_connect_timeout(config.timeout)
            .with_handshake_timeout(config.timeout);
        Ok(Self {
            connector,
            trust_domain: config.trust_domain,
            region: config.region,
            allowed_roles: config.allowed_roles,
            server_name: config.server_name,
            peer_validator: config.peer_validator,
            resolver: config.resolver,
            trust_bundle: config.trust_bundle,
            rotation_schedule: config.rotation_schedule,
            leaf_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Return a copy of this connector using `server_name` for TLS SNI.
    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = server_name.into();
        self
    }

    /// Return a copy of this connector with connect/handshake timeout set to `timeout`.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.connector = self
            .connector
            .with_connect_timeout(timeout)
            .with_handshake_timeout(timeout);
        self
    }

    /// Return a copy of this connector with an updated post-handshake allowed roles check.
    pub fn with_allowed_roles(mut self, roles: Vec<SvidRoleKind>) -> Self {
        self.allowed_roles = roles;
        self
    }

    /// Return a copy of this connector with an attached custom peer validator.
    pub fn with_peer_validator<F>(mut self, validator: F) -> Self
    where
        F: Fn(&VerifiedPeer) -> Result<(), String> + Send + Sync + 'static,
    {
        self.peer_validator = Some(Arc::new(validator));
        self
    }

    /// Connect to `addr` over TCP + mTLS 1.3 using the configured timeout.
    pub fn connect(
        &self,
        addr: SocketAddr,
    ) -> Result<(MtlsClientStream, VerifiedPeer), ServiceMtlsError> {
        let stream = self.connector.connect(addr, &self.server_name)?;
        let peer = validate_peer(
            stream.peer_svid().clone(),
            &self.trust_domain,
            self.region.as_deref(),
            &self.allowed_roles,
            self.peer_validator.as_ref(),
        )?;
        Ok((stream, peer))
    }

    /// Connect to `addr` over TCP + mTLS 1.3 using an explicit per-call `timeout`.
    pub fn connect_timeout(
        &self,
        addr: SocketAddr,
        timeout: Duration,
    ) -> Result<(MtlsClientStream, VerifiedPeer), ServiceMtlsError> {
        let stream = TcpStream::connect_timeout(&addr, timeout)?;
        let timed = self.connector.clone().with_handshake_timeout(timeout);
        let tls_stream = timed.wrap(stream, &self.server_name)?;
        let peer = validate_peer(
            tls_stream.peer_svid().clone(),
            &self.trust_domain,
            self.region.as_deref(),
            &self.allowed_roles,
            self.peer_validator.as_ref(),
        )?;
        Ok((tls_stream, peer))
    }

    /// Upgrade an already-connected [`TcpStream`] to mTLS 1.3 and verify the server peer.
    pub fn connect_stream(
        &self,
        stream: TcpStream,
    ) -> Result<(MtlsClientStream, VerifiedPeer), ServiceMtlsError> {
        let tls_stream = self.connector.wrap(stream, &self.server_name)?;
        let peer = validate_peer(
            tls_stream.peer_svid().clone(),
            &self.trust_domain,
            self.region.as_deref(),
            &self.allowed_roles,
            self.peer_validator.as_ref(),
        )?;
        Ok((tls_stream, peer))
    }

    /// Hot-swap the active leaf SVID presented on future outbound connections.
    pub fn install_leaf(&self, leaf: &LeafSvid) -> Result<(), ServiceMtlsError> {
        self.resolver.update(leaf)?;
        self.leaf_rotations.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Total number of leaf rotations installed via [`Self::install_leaf`] or [`Self::spawn_rotation_worker`].
    pub fn leaf_rotations(&self) -> u64 {
        self.leaf_rotations.load(Ordering::Relaxed)
    }

    /// Spawn a background worker that periodically checks `rotation_schedule` and renews `initial_leaf`.
    pub fn spawn_rotation_worker<F>(
        &self,
        initial_leaf: LeafSvid,
        poll_interval: Duration,
        mut issue_fn: F,
    ) -> Result<SvidRotationWorker, io::Error>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        let resolver = Arc::clone(&self.resolver);
        let schedule = self.rotation_schedule;
        let counter = Arc::clone(&self.leaf_rotations);
        let current = Mutex::new(initial_leaf);
        SvidRotationWorker::spawn(poll_interval, move || {
            let mut guard = current.lock().expect("rotation leaf lock poisoned");
            if let Ok(true) =
                schedule.maybe_rotate_leaf(&mut guard, &resolver, now_unix_secs(), &mut issue_fn)
            {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        })
    }

    /// Borrow the shared hot-swappable leaf SVID resolver.
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        &self.resolver
    }

    /// Borrow the shared hot-swappable SPIFFE trust-anchor bundle store.
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        &self.trust_bundle
    }
}

/// Loaded on-disk PEM SVID material validated for a service's trust domain and region.
#[derive(Clone, Debug)]
pub struct LoadedServicePem {
    /// Shared hot-swappable leaf SVID resolver.
    pub resolver: Arc<RotatingSvidStore>,
    /// Shared hot-swappable SPIFFE trust-anchor bundle store.
    pub trust_bundle: TrustBundleStore,
    /// Verified local SPIFFE identity loaded from disk.
    pub local_svid: SvidId,
    paths: SvidPemPaths,
    loaded: LoadedSvidPem,
}

impl LoadedServicePem {
    /// Construct a [`PemSvidReloader`] bound to this loaded PEM bundle's stores.
    pub fn reloader(&self) -> PemSvidReloader {
        PemSvidReloader::from_loaded(self.paths.clone(), &self.loaded)
    }

    /// Spawn a Unix `SIGHUP` + optional periodic polling hot-reloader for this bundle.
    #[cfg(unix)]
    pub fn spawn_reloader(
        &self,
        poll_interval: Option<Duration>,
    ) -> Result<PemSvidReloadHandle, ServiceMtlsError> {
        self.spawn_reloader_with_hook(poll_interval, |_, _| {})
    }

    /// Spawn a Unix `SIGHUP` + optional periodic polling hot-reloader with an event callback.
    #[cfg(unix)]
    pub fn spawn_reloader_with_hook<F>(
        &self,
        poll_interval: Option<Duration>,
        on_event: F,
    ) -> Result<PemSvidReloadHandle, ServiceMtlsError>
    where
        F: FnMut(PemReloadTrigger, Result<&PemReloadOutcome, &PemSvidError>) + Send + 'static,
    {
        let reloader = self.reloader();
        spawn_pem_reloader(reloader, poll_interval, on_event).map_err(ServiceMtlsError::Pem)
    }
}

/// Entrypoint for bootstrapping service mTLS stores from on-disk PEM files.
pub struct ServicePemBootstrap;

impl ServicePemBootstrap {
    /// Load and validate on-disk PEM files, verifying that the local leaf matches `trust_domain`
    /// and (when non-empty) `region`.
    pub fn load_from_paths(
        paths: SvidPemPaths,
        trust_domain: &str,
        region: &str,
    ) -> Result<LoadedServicePem, ServiceMtlsError> {
        if paths.trust_domain != trust_domain {
            return Err(ServiceMtlsError::TrustDomainMismatch {
                expected: trust_domain.to_owned(),
                actual: paths.trust_domain,
            });
        }
        let loaded = load_svid_from_pem_files(&paths)?;
        let peer = VerifiedPeer::from_svid(loaded.svid_id.clone())?;
        if !region.is_empty() && peer.region != region {
            return Err(ServiceMtlsError::RegionMismatch {
                expected: region.to_owned(),
                actual: peer.region,
            });
        }
        Ok(LoadedServicePem {
            resolver: Arc::clone(&loaded.resolver),
            trust_bundle: loaded.trust_bundle.clone(),
            local_svid: loaded.svid_id.clone(),
            paths,
            loaded,
        })
    }
}
