//! Synchronous mTLS 1.3 transport wiring and SPIFFE peer authorization for `rvisor-infra-api`.
//!
//! Wraps [`rvisor_infra_svid::MtlsTcpAcceptor`], [`rvisor_infra_svid::MtlsTcpConnector`],
//! [`rvisor_infra_svid::LeafRotationSchedule`], and [`rvisor_infra_svid::SvidRotationWorker`]
//! to complete the control-plane X.509-SVID mTLS 1.3 transport mesh:
//! - [`ApiMtlsConnector`] dials `Log`, `Membership`, `Worker`, `Scheduler`, and `Edge`
//!   peers while presenting an `Api` leaf SVID and enforcing target role, trust domain,
//!   and optional region at both the TLS 1.3 handshake and post-handshake verification.
//! - [`ApiMtlsListener`] accepts internal/edge mTLS links (such as `/v1/internal/ingress/*`
//!   and `rvisor-infra-edge` -> `rvisor-infra-api` control connections), enforcing either
//!   the configured internal role allowlist ([`ApiMtlsListener::accept_internal_peer`]) or
//!   strictly `SvidRoleKind::Edge` ([`ApiMtlsListener::accept_edge`]).
//! - Both support zero-downtime Loop 2 leaf SVID rotation via [`RotatingSvidStore`] and
//!   [`SvidRotationWorker`] without restarting listeners or interrupting open streams.

use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_infra_svid::{
    LeafRotationSchedule, LeafSvid, MtlsClientStream, MtlsServerStream, MtlsTcpAcceptor,
    MtlsTcpConnector, MtlsTransportError, PeerPolicy, RotatingSvidStore, SvidError, SvidId,
    SvidRole, SvidRoleKind, SvidRotationWorker, TrustBundleStore, build_mtls_client_config,
    build_mtls_server_config, now_unix_secs,
};

/// Default TCP connect and TLS 1.3 handshake timeout applied by API mTLS wrappers.
pub const DEFAULT_API_MTLS_TIMEOUT: Duration = Duration::from_secs(5);

/// Default allowed peer roles for internal control/edge connections accepted by
/// [`ApiMtlsListener::accept_internal_peer`].
pub const DEFAULT_INTERNAL_ALLOWED_ROLES: [SvidRoleKind; 4] = [
    SvidRoleKind::Edge,
    SvidRoleKind::Scheduler,
    SvidRoleKind::Api,
    SvidRoleKind::Worker,
];

/// Errors returned by [`ApiMtlsConnector`], [`ApiMtlsListener`], and [`verify_api_peer`].
#[derive(Debug)]
pub enum ApiMtlsError {
    /// Underlying TCP socket error.
    Io(io::Error),
    /// SPIFFE identity, trust bundle, or TLS configuration error.
    Svid(SvidError),
    /// Underlying mTLS 1.3 transport handshake error.
    Transport(MtlsTransportError),
    /// Peer SVID belongs to a different SPIFFE trust domain than configured.
    TrustDomainMismatch { expected: String, actual: String },
    /// Peer SVID belongs to a different region than configured.
    RegionMismatch { expected: String, actual: String },
    /// Peer SVID workload path is not a canonical rvisor role.
    InvalidPeerRole {
        spiffe_uri: String,
        source: SvidError,
    },
    /// Peer SVID role is not in the configured allowlist.
    UnauthorizedPeer {
        spiffe_uri: String,
        actual: SvidRoleKind,
        allowed: Vec<SvidRoleKind>,
    },
    /// Configuration specified an empty allowed-role set.
    EmptyAllowedRoles,
}

impl fmt::Display for ApiMtlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "API mTLS I/O error: {err}"),
            Self::Svid(err) => write!(f, "API mTLS SVID error: {err}"),
            Self::Transport(err) => write!(f, "API mTLS transport error: {err}"),
            Self::TrustDomainMismatch { expected, actual } => write!(
                f,
                "API mTLS trust domain mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::RegionMismatch { expected, actual } => write!(
                f,
                "API mTLS region mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::InvalidPeerRole { spiffe_uri, source } => {
                write!(f, "API mTLS invalid peer role for '{spiffe_uri}': {source}")
            }
            Self::UnauthorizedPeer {
                spiffe_uri,
                actual,
                allowed,
            } => write!(
                f,
                "API mTLS unauthorized peer '{spiffe_uri}': role {actual:?} not in {allowed:?}"
            ),
            Self::EmptyAllowedRoles => write!(
                f,
                "API mTLS configuration must allow at least one peer role"
            ),
        }
    }
}

impl std::error::Error for ApiMtlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Svid(err) => Some(err),
            Self::Transport(err) => Some(err),
            Self::InvalidPeerRole { source, .. } => Some(source),
            Self::TrustDomainMismatch { .. }
            | Self::RegionMismatch { .. }
            | Self::UnauthorizedPeer { .. }
            | Self::EmptyAllowedRoles => None,
        }
    }
}

impl From<io::Error> for ApiMtlsError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<SvidError> for ApiMtlsError {
    fn from(err: SvidError) -> Self {
        Self::Svid(err)
    }
}

impl From<MtlsTransportError> for ApiMtlsError {
    fn from(err: MtlsTransportError) -> Self {
        Self::Transport(err)
    }
}

/// Authenticated peer identity extracted from an mTLS 1.3 connection verified by
/// [`ApiMtlsConnector`] or [`ApiMtlsListener`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedApiPeer {
    /// Parsed canonical SPIFFE identity.
    pub spiffe_id: SvidId,
    /// Canonical `spiffe://<trust_domain>/<path>` URI string.
    pub spiffe_uri: String,
    /// Authenticated canonical role kind.
    pub role: SvidRoleKind,
    /// Workload or node identifier extracted from the canonical SPIFFE path.
    pub peer_id: String,
    /// Verified region from the peer's SPIFFE identity.
    pub region: String,
    /// Verified SPIFFE trust domain.
    pub trust_domain: String,
}

/// Validates an authenticated peer's [`SvidId`] against the expected trust domain,
/// optional region, and allowed [`SvidRoleKind`] list.
pub fn verify_api_peer(
    peer: &SvidId,
    expected_trust_domain: &str,
    expected_region: Option<&str>,
    allowed_roles: &[SvidRoleKind],
) -> Result<VerifiedApiPeer, ApiMtlsError> {
    if allowed_roles.is_empty() {
        return Err(ApiMtlsError::EmptyAllowedRoles);
    }

    if peer.trust_domain != expected_trust_domain {
        return Err(ApiMtlsError::TrustDomainMismatch {
            expected: expected_trust_domain.to_owned(),
            actual: peer.trust_domain.clone(),
        });
    }

    let spiffe_uri = peer.to_spiffe_uri();
    let role = peer
        .role()
        .map_err(|source| ApiMtlsError::InvalidPeerRole {
            spiffe_uri: spiffe_uri.clone(),
            source,
        })?;

    if let Some(required_region) = expected_region
        && role.region() != required_region
    {
        return Err(ApiMtlsError::RegionMismatch {
            expected: required_region.to_owned(),
            actual: role.region().to_owned(),
        });
    }

    let kind = role.kind();
    if !allowed_roles.contains(&kind) {
        return Err(ApiMtlsError::UnauthorizedPeer {
            spiffe_uri,
            actual: kind,
            allowed: allowed_roles.to_vec(),
        });
    }

    Ok(VerifiedApiPeer {
        spiffe_id: peer.clone(),
        spiffe_uri,
        role: kind,
        peer_id: extract_peer_id(&role),
        region: role.region().to_owned(),
        trust_domain: peer.trust_domain.clone(),
    })
}

/// Configuration shared by [`ApiMtlsConnector`] and [`ApiMtlsListener`].
#[derive(Clone, Debug)]
pub struct ApiMtlsConfig {
    /// Expected SPIFFE trust domain (for example `"rvisor.internal"`).
    pub trust_domain: String,
    /// Optional region constraint. When `Some(r)`, peers must belong to region `r`.
    pub region: Option<String>,
    /// TCP connect and TLS 1.3 handshake timeout (defaults to [`DEFAULT_API_MTLS_TIMEOUT`]).
    pub timeout: Duration,
    /// Allowed peer roles for [`ApiMtlsListener::accept_internal_peer`] (defaults to
    /// [`DEFAULT_INTERNAL_ALLOWED_ROLES`]).
    pub allowed_roles: Vec<SvidRoleKind>,
    /// Hot-swappable local leaf X.509-SVID store (presenting an `SvidRoleKind::Api` SVID).
    pub resolver: Arc<RotatingSvidStore>,
    /// Live trust bundle store used to verify peer X.509-SVID certificate chains.
    pub trust_bundle: TrustBundleStore,
    /// Loop 2 leaf rotation schedule used by background rotation workers.
    pub rotation_schedule: LeafRotationSchedule,
}

impl ApiMtlsConfig {
    /// Creates a new API mTLS configuration for `trust_domain` with default 5-second timeout,
    /// no region restriction, and [`DEFAULT_INTERNAL_ALLOWED_ROLES`].
    pub fn new(
        trust_domain: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            region: None,
            timeout: DEFAULT_API_MTLS_TIMEOUT,
            allowed_roles: DEFAULT_INTERNAL_ALLOWED_ROLES.to_vec(),
            resolver,
            trust_bundle,
            rotation_schedule: LeafRotationSchedule::default(),
        }
    }

    /// Restricts peer verification to a specific `region`.
    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// Overrides the TCP connect and TLS 1.3 handshake timeout.
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Replaces the allowed peer role list for [`ApiMtlsListener::accept_internal_peer`].
    pub fn with_allowed_roles(mut self, roles: impl IntoIterator<Item = SvidRoleKind>) -> Self {
        self.allowed_roles = roles.into_iter().collect();
        self
    }

    /// Appends an additional allowed peer role for [`ApiMtlsListener::accept_internal_peer`].
    pub fn with_additional_role(mut self, role: SvidRoleKind) -> Self {
        if !self.allowed_roles.contains(&role) {
            self.allowed_roles.push(role);
        }
        self
    }

    /// Overrides the [`LeafRotationSchedule`] used when spawning rotation workers.
    pub const fn with_rotation_schedule(mut self, schedule: LeafRotationSchedule) -> Self {
        self.rotation_schedule = schedule;
        self
    }

    /// Builds the TLS-level [`PeerPolicy`] for [`Self::allowed_roles`].
    pub fn peer_policy(&self) -> Result<PeerPolicy, ApiMtlsError> {
        build_peer_policy(
            &self.trust_domain,
            self.region.as_deref(),
            &self.allowed_roles,
        )
    }
}

/// Outbound mTLS 1.3 TCP connector for `rvisor-infra-api`.
///
/// Presents an `SvidRoleKind::Api` leaf SVID from a shared [`RotatingSvidStore`] and provides
/// role-scoped connect helpers (`connect_log`, `connect_membership`, `connect_worker`,
/// `connect_scheduler`, `connect_edge`) that enforce exact target SPIFFE role, trust domain,
/// and optional region at both the TLS 1.3 handshake and post-handshake verification.
#[derive(Clone)]
pub struct ApiMtlsConnector {
    log_connector: MtlsTcpConnector,
    membership_connector: MtlsTcpConnector,
    worker_connector: MtlsTcpConnector,
    scheduler_connector: MtlsTcpConnector,
    edge_connector: MtlsTcpConnector,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: String,
    region: Option<String>,
    timeout: Duration,
    rotation_schedule: LeafRotationSchedule,
    leaf_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for ApiMtlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiMtlsConnector")
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("timeout", &self.timeout)
            .field("leaf_rotations", &self.leaf_rotations())
            .finish_non_exhaustive()
    }
}

impl ApiMtlsConnector {
    /// Creates a new outbound API mTLS connector from `config`.
    pub fn new(config: ApiMtlsConfig) -> Result<Self, ApiMtlsError> {
        let log_connector = build_role_connector(&config, SvidRoleKind::Log)?;
        let membership_connector = build_role_connector(&config, SvidRoleKind::Membership)?;
        let worker_connector = build_role_connector(&config, SvidRoleKind::Worker)?;
        let scheduler_connector = build_role_connector(&config, SvidRoleKind::Scheduler)?;
        let edge_connector = build_role_connector(&config, SvidRoleKind::Edge)?;

        Ok(Self {
            log_connector,
            membership_connector,
            worker_connector,
            scheduler_connector,
            edge_connector,
            resolver: config.resolver,
            trust_bundle: config.trust_bundle,
            trust_domain: config.trust_domain,
            region: config.region,
            timeout: config.timeout,
            rotation_schedule: config.rotation_schedule,
            leaf_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Returns the configured SPIFFE trust domain.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Returns the optional region constraint.
    pub fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }

    /// Returns the configured connect/handshake timeout.
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Returns the shared hot-swappable [`RotatingSvidStore`].
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        &self.resolver
    }

    /// Returns the shared live [`TrustBundleStore`].
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        &self.trust_bundle
    }

    /// Returns the configured [`LeafRotationSchedule`].
    pub const fn rotation_schedule(&self) -> LeafRotationSchedule {
        self.rotation_schedule
    }

    /// Returns the total number of completed leaf SVID rotations applied to this connector.
    pub fn leaf_rotations(&self) -> u64 {
        self.leaf_rotations.load(Ordering::Acquire)
    }

    /// Connects to a `rvisor-infra-log` server at `addr`, enforcing [`SvidRoleKind::Log`].
    pub fn connect_log(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, VerifiedApiPeer), ApiMtlsError> {
        self.connect_with(&self.log_connector, addr, server_name, SvidRoleKind::Log)
    }

    /// Connects to a `rvisor-infra-membership` server at `addr`, enforcing
    /// [`SvidRoleKind::Membership`].
    pub fn connect_membership(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, VerifiedApiPeer), ApiMtlsError> {
        self.connect_with(
            &self.membership_connector,
            addr,
            server_name,
            SvidRoleKind::Membership,
        )
    }

    /// Connects to a `rvisor-worker` peer at `addr`, enforcing [`SvidRoleKind::Worker`].
    pub fn connect_worker(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, VerifiedApiPeer), ApiMtlsError> {
        self.connect_with(
            &self.worker_connector,
            addr,
            server_name,
            SvidRoleKind::Worker,
        )
    }

    /// Connects to a `rvisor-infra-scheduler` server at `addr`, enforcing
    /// [`SvidRoleKind::Scheduler`].
    pub fn connect_scheduler(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, VerifiedApiPeer), ApiMtlsError> {
        self.connect_with(
            &self.scheduler_connector,
            addr,
            server_name,
            SvidRoleKind::Scheduler,
        )
    }

    /// Connects to a `rvisor-infra-edge` peer at `addr`, enforcing [`SvidRoleKind::Edge`].
    pub fn connect_edge(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, VerifiedApiPeer), ApiMtlsError> {
        self.connect_with(&self.edge_connector, addr, server_name, SvidRoleKind::Edge)
    }

    /// Wraps an already-connected [`TcpStream`] in TLS 1.3 mTLS, enforcing `expected_role`
    /// (`Log`, `Membership`, `Worker`, `Scheduler`, or `Edge`).
    pub fn wrap_role(
        &self,
        tcp: TcpStream,
        server_name: &str,
        expected_role: SvidRoleKind,
    ) -> Result<(MtlsClientStream, VerifiedApiPeer), ApiMtlsError> {
        let connector = match expected_role {
            SvidRoleKind::Log => &self.log_connector,
            SvidRoleKind::Membership => &self.membership_connector,
            SvidRoleKind::Worker => &self.worker_connector,
            SvidRoleKind::Scheduler => &self.scheduler_connector,
            SvidRoleKind::Edge => &self.edge_connector,
            other => {
                return Err(ApiMtlsError::UnauthorizedPeer {
                    spiffe_uri: format!("role:{other:?}"),
                    actual: other,
                    allowed: vec![
                        SvidRoleKind::Log,
                        SvidRoleKind::Membership,
                        SvidRoleKind::Worker,
                        SvidRoleKind::Scheduler,
                        SvidRoleKind::Edge,
                    ],
                });
            }
        };
        let stream = connector.wrap(tcp, server_name)?;
        let peer = verify_api_peer(
            stream.peer_svid(),
            &self.trust_domain,
            self.region.as_deref(),
            &[expected_role],
        )?;
        Ok((stream, peer))
    }

    fn connect_with(
        &self,
        connector: &MtlsTcpConnector,
        addr: SocketAddr,
        server_name: &str,
        expected_role: SvidRoleKind,
    ) -> Result<(MtlsClientStream, VerifiedApiPeer), ApiMtlsError> {
        let stream = connector.connect(addr, server_name)?;
        let peer = verify_api_peer(
            stream.peer_svid(),
            &self.trust_domain,
            self.region.as_deref(),
            &[expected_role],
        )?;
        Ok((stream, peer))
    }

    /// Atomically swaps the API client's active leaf X.509-SVID for all future outbound
    /// connections without interrupting already-established streams.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), ApiMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(ApiMtlsError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: new_leaf.svid_id.trust_domain.clone(),
            });
        }
        self.resolver.update(new_leaf)?;
        self.leaf_rotations.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Spawns a background [`SvidRotationWorker`] using wall-clock UTC time
    /// ([`now_unix_secs`]) and this connector's [`LeafRotationSchedule`].
    pub fn spawn_rotation_worker<F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, ApiMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        self.spawn_rotation_worker_with_clock(interval, initial_leaf, now_unix_secs, issue_fn)
    }

    /// Spawns a background [`SvidRotationWorker`] using an explicit clock closure (useful for
    /// deterministic rotation tests).
    pub fn spawn_rotation_worker_with_clock<C, F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        clock_fn: C,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, ApiMtlsError>
    where
        C: FnMut() -> i64 + Send + 'static,
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        spawn_scheduled_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(&self.resolver),
            Arc::clone(&self.leaf_rotations),
            clock_fn,
            issue_fn,
        )
    }
}

/// Server-side mTLS 1.3 TCP listener for `rvisor-infra-api` internal and edge endpoints
/// (such as `/v1/internal/ingress/*` and `rvisor-infra-edge` -> `rvisor-infra-api` links).
///
/// Supports both general internal peer acceptance ([`Self::accept_internal_peer`], enforcing
/// the configured `allowed_roles`, default `[Edge, Scheduler, Api, Worker]`) and strict
/// edge-only acceptance ([`Self::accept_edge`], enforcing `SvidRoleKind::Edge` only), plus
/// zero-downtime hot leaf SVID rotation.
pub struct ApiMtlsListener {
    listener: TcpListener,
    internal_acceptor: MtlsTcpAcceptor,
    edge_acceptor: MtlsTcpAcceptor,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: String,
    region: Option<String>,
    allowed_roles: Vec<SvidRoleKind>,
    rotation_schedule: LeafRotationSchedule,
    leaf_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for ApiMtlsListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiMtlsListener")
            .field("local_addr", &self.listener.local_addr().ok())
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("allowed_roles", &self.allowed_roles)
            .field("leaf_rotations", &self.leaf_rotations())
            .finish_non_exhaustive()
    }
}

impl ApiMtlsListener {
    /// Binds a TCP listener on `addr` and wraps it with mTLS 1.3 authentication.
    pub fn bind(addr: SocketAddr, config: ApiMtlsConfig) -> Result<Self, ApiMtlsError> {
        let listener = TcpListener::bind(addr)?;
        Self::from_listener(listener, config)
    }

    /// Wraps an already-bound [`TcpListener`] with mTLS 1.3 authentication.
    pub fn from_listener(
        listener: TcpListener,
        config: ApiMtlsConfig,
    ) -> Result<Self, ApiMtlsError> {
        let internal_policy = config.peer_policy()?;
        let internal_cfg = build_mtls_server_config(
            Arc::clone(&config.resolver),
            config.trust_bundle.clone(),
            internal_policy,
        )?;
        let internal_acceptor =
            MtlsTcpAcceptor::new(internal_cfg).with_handshake_timeout(config.timeout);

        let edge_policy = build_peer_policy(
            &config.trust_domain,
            config.region.as_deref(),
            &[SvidRoleKind::Edge],
        )?;
        let edge_cfg = build_mtls_server_config(
            Arc::clone(&config.resolver),
            config.trust_bundle.clone(),
            edge_policy,
        )?;
        let edge_acceptor = MtlsTcpAcceptor::new(edge_cfg).with_handshake_timeout(config.timeout);

        Ok(Self {
            listener,
            internal_acceptor,
            edge_acceptor,
            resolver: config.resolver,
            trust_bundle: config.trust_bundle,
            trust_domain: config.trust_domain,
            region: config.region,
            allowed_roles: config.allowed_roles,
            rotation_schedule: config.rotation_schedule,
            leaf_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Returns the local socket address of the underlying [`TcpListener`].
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Returns a reference to the underlying [`TcpListener`].
    pub fn listener(&self) -> &TcpListener {
        &self.listener
    }

    /// Returns the shared hot-swappable [`RotatingSvidStore`].
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        &self.resolver
    }

    /// Returns the shared live [`TrustBundleStore`].
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        &self.trust_bundle
    }

    /// Returns the configured SPIFFE trust domain.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Returns the optional region constraint.
    pub fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }

    /// Returns the configured allowed internal peer roles.
    pub fn allowed_roles(&self) -> &[SvidRoleKind] {
        &self.allowed_roles
    }

    /// Returns the configured [`LeafRotationSchedule`].
    pub const fn rotation_schedule(&self) -> LeafRotationSchedule {
        self.rotation_schedule
    }

    /// Returns the total number of completed leaf SVID rotations applied to this listener.
    pub fn leaf_rotations(&self) -> u64 {
        self.leaf_rotations.load(Ordering::Acquire)
    }

    /// Accepts one inbound TCP connection, performs the TLS 1.3 mTLS handshake, and verifies
    /// that the peer belongs to the configured trust domain, optional region, and
    /// `allowed_roles` (default `[Edge, Scheduler, Api, Worker]`).
    pub fn accept_internal_peer(
        &self,
    ) -> Result<(MtlsServerStream, VerifiedApiPeer), ApiMtlsError> {
        let (tcp, _peer_addr) = self.listener.accept()?;
        self.accept_internal_stream(tcp)
    }

    /// Performs the TLS 1.3 mTLS handshake and internal peer SPIFFE authorization on an
    /// already-accepted [`TcpStream`].
    pub fn accept_internal_stream(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsServerStream, VerifiedApiPeer), ApiMtlsError> {
        let stream = self.internal_acceptor.accept(tcp)?;
        let peer = verify_api_peer(
            stream.peer_svid(),
            &self.trust_domain,
            self.region.as_deref(),
            &self.allowed_roles,
        )?;
        Ok((stream, peer))
    }

    /// Accepts one inbound TCP connection, performs the TLS 1.3 mTLS handshake, and verifies
    /// that the peer presents strictly an [`SvidRoleKind::Edge`] X.509-SVID matching the
    /// configured trust domain and optional region.
    pub fn accept_edge(&self) -> Result<(MtlsServerStream, VerifiedApiPeer), ApiMtlsError> {
        let (tcp, _peer_addr) = self.listener.accept()?;
        self.accept_edge_stream(tcp)
    }

    /// Performs the TLS 1.3 mTLS handshake and strict [`SvidRoleKind::Edge`] authorization on
    /// an already-accepted [`TcpStream`].
    pub fn accept_edge_stream(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsServerStream, VerifiedApiPeer), ApiMtlsError> {
        let stream = self.edge_acceptor.accept(tcp)?;
        let peer = verify_api_peer(
            stream.peer_svid(),
            &self.trust_domain,
            self.region.as_deref(),
            &[SvidRoleKind::Edge],
        )?;
        Ok((stream, peer))
    }

    /// Atomically swaps the server's active leaf X.509-SVID for all future connections
    /// without interrupting already-established streams.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), ApiMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(ApiMtlsError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: new_leaf.svid_id.trust_domain.clone(),
            });
        }
        self.resolver.update(new_leaf)?;
        self.leaf_rotations.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Spawns a background [`SvidRotationWorker`] using wall-clock UTC time
    /// ([`now_unix_secs`]) and this listener's [`LeafRotationSchedule`].
    pub fn spawn_rotation_worker<F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, ApiMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        self.spawn_rotation_worker_with_clock(interval, initial_leaf, now_unix_secs, issue_fn)
    }

    /// Spawns a background [`SvidRotationWorker`] using an explicit clock closure (useful for
    /// deterministic rotation tests).
    pub fn spawn_rotation_worker_with_clock<C, F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        clock_fn: C,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, ApiMtlsError>
    where
        C: FnMut() -> i64 + Send + 'static,
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        spawn_scheduled_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(&self.resolver),
            Arc::clone(&self.leaf_rotations),
            clock_fn,
            issue_fn,
        )
    }
}

fn build_peer_policy(
    trust_domain: &str,
    region: Option<&str>,
    allowed_roles: &[SvidRoleKind],
) -> Result<PeerPolicy, ApiMtlsError> {
    if allowed_roles.is_empty() {
        return Err(ApiMtlsError::EmptyAllowedRoles);
    }
    Ok(match region {
        Some(region) => PeerPolicy::roles_in_region(
            trust_domain.to_owned(),
            region.to_owned(),
            allowed_roles.iter().copied(),
        ),
        None => PeerPolicy::roles_in_trust_domain(
            trust_domain.to_owned(),
            allowed_roles.iter().copied(),
        ),
    })
}

fn build_role_connector(
    config: &ApiMtlsConfig,
    target_role: SvidRoleKind,
) -> Result<MtlsTcpConnector, ApiMtlsError> {
    let policy = build_peer_policy(
        &config.trust_domain,
        config.region.as_deref(),
        &[target_role],
    )?;
    let client_cfg = build_mtls_client_config(
        Arc::clone(&config.resolver),
        config.trust_bundle.clone(),
        policy,
    )?;
    Ok(MtlsTcpConnector::new(client_cfg)
        .with_connect_timeout(config.timeout)
        .with_handshake_timeout(config.timeout))
}

fn spawn_scheduled_rotation<C, F>(
    interval: Duration,
    schedule: LeafRotationSchedule,
    mut current_leaf: LeafSvid,
    resolver: Arc<RotatingSvidStore>,
    counter: Arc<AtomicU64>,
    mut clock_fn: C,
    mut issue_fn: F,
) -> Result<SvidRotationWorker, ApiMtlsError>
where
    C: FnMut() -> i64 + Send + 'static,
    F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
{
    let worker = SvidRotationWorker::spawn(interval, move || {
        let now = clock_fn();
        if let Ok(true) =
            schedule.maybe_rotate_leaf(&mut current_leaf, &resolver, now, &mut issue_fn)
        {
            counter.fetch_add(1, Ordering::AcqRel);
        }
    })?;
    Ok(worker)
}

fn extract_peer_id(role: &SvidRole) -> String {
    match role {
        SvidRole::Worker { id, .. }
        | SvidRole::Switch { id, .. }
        | SvidRole::Edge { id, .. }
        | SvidRole::Api { id, .. }
        | SvidRole::Scheduler { id, .. }
        | SvidRole::Autoscaler { id, .. } => id.clone(),
        SvidRole::Membership { node, .. } => node.clone(),
        SvidRole::Log { shard, node, .. } => format!("{shard}/{node}"),
    }
}
