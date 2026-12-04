//! Synchronous mTLS 1.3 transport wiring for `rvisor-worker`.
//!
//! Thin worker-scoped wrapper around [`rvisor_infra_svid::service`] (`ServiceMtlsListener`,
//! `ServiceMtlsConnector`, `ServiceMtlsServerConfig`, `ServiceMtlsClientConfig`) that preserves
//! the `WorkerMtls*` API for inbound control-plane/peer-worker RPCs and outbound dials to the
//! scheduler, membership, log, and peer workers.

use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_infra_svid::service::{
    DEFAULT_SERVICE_MTLS_TIMEOUT, ServiceMtlsClientConfig, ServiceMtlsConnector, ServiceMtlsError,
    ServiceMtlsListener, ServiceMtlsServerConfig, VerifiedPeer,
};
use rvisor_infra_svid::{
    LeafRotationSchedule, LeafSvid, MtlsClientStream, MtlsServerStream, MtlsTransportError,
    RotatingSvidStore, SvidError, SvidId, SvidRoleKind, SvidRotationWorker, TrustBundleStore,
};

/// Default TCP connect and TLS 1.3 handshake timeout applied by worker mTLS wrappers.
pub const DEFAULT_WORKER_MTLS_TIMEOUT: Duration = DEFAULT_SERVICE_MTLS_TIMEOUT;

/// Default SPIFFE peer roles authorized to dial a worker's mTLS control listener:
/// scheduler, API, edge, and peer workers (for live upgrade / move transfers).
pub const DEFAULT_CONTROL_PEER_ROLES: [SvidRoleKind; 4] = [
    SvidRoleKind::Scheduler,
    SvidRoleKind::Api,
    SvidRoleKind::Edge,
    SvidRoleKind::Worker,
];

/// Errors returned by [`WorkerMtlsListener`] and [`WorkerMtlsConnector`].
#[derive(Debug)]
pub enum WorkerMtlsError {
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
    /// Peer SVID role is not authorized for this endpoint or connection.
    UnauthorizedPeer {
        peer: String,
        expected: &'static str,
    },
    /// Listener configuration specified an empty allowed-role set.
    EmptyAllowedRoles,
}

impl fmt::Display for WorkerMtlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "worker mTLS I/O error: {err}"),
            Self::Svid(err) => write!(f, "worker mTLS SVID error: {err}"),
            Self::Transport(err) => write!(f, "worker mTLS transport error: {err}"),
            Self::TrustDomainMismatch { expected, actual } => write!(
                f,
                "worker mTLS trust domain mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::RegionMismatch { expected, actual } => write!(
                f,
                "worker mTLS region mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::InvalidPeerRole { spiffe_uri, source } => write!(
                f,
                "worker mTLS invalid peer role for '{spiffe_uri}': {source}"
            ),
            Self::UnauthorizedPeer { peer, expected } => write!(
                f,
                "worker mTLS unauthorized peer '{peer}': expected {expected}"
            ),
            Self::EmptyAllowedRoles => write!(
                f,
                "worker mTLS configuration must allow at least one peer role"
            ),
        }
    }
}

impl std::error::Error for WorkerMtlsError {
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

impl From<io::Error> for WorkerMtlsError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<SvidError> for WorkerMtlsError {
    fn from(err: SvidError) -> Self {
        Self::Svid(err)
    }
}

impl From<MtlsTransportError> for WorkerMtlsError {
    fn from(err: MtlsTransportError) -> Self {
        Self::Transport(err)
    }
}

fn map_service_error(err: ServiceMtlsError, expected: &'static str) -> WorkerMtlsError {
    match err {
        ServiceMtlsError::Io(e) => WorkerMtlsError::Io(e),
        ServiceMtlsError::Svid(e) => WorkerMtlsError::Svid(e),
        ServiceMtlsError::Transport(e) => WorkerMtlsError::Transport(e),
        ServiceMtlsError::Pem(e) => WorkerMtlsError::Io(io::Error::other(e.to_string())),
        ServiceMtlsError::TrustDomainMismatch { expected, actual } => {
            WorkerMtlsError::TrustDomainMismatch { expected, actual }
        }
        ServiceMtlsError::RegionMismatch { expected, actual } => {
            WorkerMtlsError::RegionMismatch { expected, actual }
        }
        ServiceMtlsError::InvalidPeerRole(source) => WorkerMtlsError::InvalidPeerRole {
            spiffe_uri: String::new(),
            source,
        },
        ServiceMtlsError::UnauthorizedRole { peer, .. } => {
            WorkerMtlsError::UnauthorizedPeer { peer, expected }
        }
        ServiceMtlsError::PeerRejected(peer) => {
            WorkerMtlsError::UnauthorizedPeer { peer, expected }
        }
        ServiceMtlsError::EmptyAllowedRoles => WorkerMtlsError::EmptyAllowedRoles,
    }
}

/// Configuration for [`WorkerMtlsListener`].
#[derive(Clone, Debug)]
pub struct WorkerMtlsConfig {
    /// Expected SPIFFE trust domain (for example `"rvisor.internal"`).
    pub trust_domain: String,
    /// Expected worker region (for example `"us-west"`).
    pub region: String,
    /// Allowed peer SPIFFE roles (defaults to [`DEFAULT_CONTROL_PEER_ROLES`]).
    pub allowed_roles: Vec<SvidRoleKind>,
    /// Hot-swappable leaf X.509-SVID store presented by this worker.
    pub resolver: Arc<RotatingSvidStore>,
    /// Live trust bundle store used to verify peer certificate chains.
    pub trust_bundle: TrustBundleStore,
    /// Optional read/write timeout applied during the TLS 1.3 handshake.
    pub handshake_timeout: Option<Duration>,
    /// Leaf rotation schedule used by [`WorkerMtlsListener::spawn_rotation_worker`].
    pub rotation_schedule: LeafRotationSchedule,
}

impl WorkerMtlsConfig {
    /// Creates a new worker mTLS listener configuration allowing
    /// `[Scheduler, Api, Edge, Worker]` peers in `(trust_domain, region)`.
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            region: region.into(),
            allowed_roles: DEFAULT_CONTROL_PEER_ROLES.to_vec(),
            resolver,
            trust_bundle,
            handshake_timeout: Some(DEFAULT_WORKER_MTLS_TIMEOUT),
            rotation_schedule: LeafRotationSchedule::default(),
        }
    }

    /// Replaces the allowed peer role set.
    pub fn with_allowed_roles(mut self, roles: impl IntoIterator<Item = SvidRoleKind>) -> Self {
        self.allowed_roles = roles.into_iter().collect();
        self
    }

    /// Overrides the TLS 1.3 handshake timeout (`None` disables the timeout).
    pub const fn with_handshake_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Overrides the [`LeafRotationSchedule`] used for background leaf renewal.
    pub const fn with_rotation_schedule(mut self, schedule: LeafRotationSchedule) -> Self {
        self.rotation_schedule = schedule;
        self
    }

    fn into_service_config(self) -> ServiceMtlsServerConfig {
        ServiceMtlsServerConfig::new(
            self.trust_domain,
            self.region,
            self.allowed_roles,
            self.resolver,
            self.trust_bundle,
        )
        .with_handshake_timeout(self.handshake_timeout)
        .with_rotation_schedule(self.rotation_schedule)
    }
}

/// Server-side mTLS 1.3 listener for `rvisor-worker`, delegating to [`ServiceMtlsListener`].
pub struct WorkerMtlsListener {
    inner: ServiceMtlsListener,
    trust_domain: String,
    region: String,
    allowed_roles: Vec<SvidRoleKind>,
    rotation_schedule: LeafRotationSchedule,
    clock_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for WorkerMtlsListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerMtlsListener")
            .field("local_addr", &self.inner.local_addr().ok())
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("allowed_roles", &self.allowed_roles)
            .finish_non_exhaustive()
    }
}

impl WorkerMtlsListener {
    /// Binds a TCP listener on `addr` and wraps it with mTLS 1.3 authentication.
    pub fn bind(addr: SocketAddr, config: WorkerMtlsConfig) -> Result<Self, WorkerMtlsError> {
        let listener = TcpListener::bind(addr)?;
        Self::from_listener(listener, config)
    }

    /// Wraps an already-bound [`TcpListener`] with mTLS 1.3 authentication.
    pub fn from_listener(
        listener: TcpListener,
        config: WorkerMtlsConfig,
    ) -> Result<Self, WorkerMtlsError> {
        if config.region.trim().is_empty() {
            return Err(WorkerMtlsError::RegionMismatch {
                expected: "<non-empty region>".to_owned(),
                actual: config.region,
            });
        }
        let trust_domain = config.trust_domain.clone();
        let region = config.region.clone();
        let allowed_roles = config.allowed_roles.clone();
        let rotation_schedule = config.rotation_schedule;
        let inner = ServiceMtlsListener::from_listener(listener, config.into_service_config())
            .map_err(|e| map_service_error(e, "control-plane peer"))?;
        Ok(Self {
            inner,
            trust_domain,
            region,
            allowed_roles,
            rotation_schedule,
            clock_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Returns the local socket address of the underlying [`TcpListener`].
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    /// Returns the shared hot-swappable [`RotatingSvidStore`].
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        self.inner.resolver()
    }

    /// Returns the shared live [`TrustBundleStore`].
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        self.inner.trust_bundle()
    }

    /// Returns the configured SPIFFE trust domain.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Returns the configured worker region.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Returns the configured allowed peer role list.
    pub fn allowed_roles(&self) -> &[SvidRoleKind] {
        &self.allowed_roles
    }

    /// Returns the configured [`LeafRotationSchedule`].
    pub const fn rotation_schedule(&self) -> LeafRotationSchedule {
        self.rotation_schedule
    }

    /// Returns the total number of completed leaf SVID rotations applied to this listener.
    pub fn leaf_rotations(&self) -> u64 {
        self.inner.leaf_rotations() + self.clock_rotations.load(Ordering::Acquire)
    }

    /// Accepts one inbound TLS 1.3 mTLS connection and verifies the peer SPIFFE role is an
    /// authorized control-plane caller (`Scheduler`, `Api`, `Edge`, or `Worker` by default).
    pub fn accept_control_peer(&self) -> Result<(MtlsServerStream, SvidId), WorkerMtlsError> {
        let (stream, peer) = self.inner.accept().map_err(|e| {
            map_service_error(e, "control-plane peer (scheduler, api, edge, or worker)")
        })?;
        Ok((stream, peer.spiffe_id))
    }

    /// Accepts one inbound TLS 1.3 mTLS connection and verifies the peer SPIFFE role is
    /// [`SvidRoleKind::Scheduler`].
    pub fn accept_scheduler(&self) -> Result<(MtlsServerStream, SvidId), WorkerMtlsError> {
        let (stream, peer) = self
            .inner
            .accept()
            .map_err(|e| map_service_error(e, "scheduler"))?;
        check_peer_roles(&peer, &[SvidRoleKind::Scheduler], "scheduler")?;
        Ok((stream, peer.spiffe_id))
    }

    /// Accepts one inbound TLS 1.3 mTLS connection and verifies the peer SPIFFE role is
    /// [`SvidRoleKind::Api`] or [`SvidRoleKind::Edge`].
    pub fn accept_api_or_edge(&self) -> Result<(MtlsServerStream, SvidId), WorkerMtlsError> {
        let (stream, peer) = self
            .inner
            .accept()
            .map_err(|e| map_service_error(e, "api or edge"))?;
        check_peer_roles(
            &peer,
            &[SvidRoleKind::Api, SvidRoleKind::Edge],
            "api or edge",
        )?;
        Ok((stream, peer.spiffe_id))
    }

    /// Performs the TLS 1.3 mTLS handshake and peer SPIFFE authorization on an already-accepted
    /// [`TcpStream`], verifying the peer matches this listener's configured `allowed_roles`.
    pub fn accept_control_stream(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsServerStream, SvidId), WorkerMtlsError> {
        let (stream, peer) = self.inner.accept_stream(tcp).map_err(|e| {
            map_service_error(e, "control-plane peer (scheduler, api, edge, or worker)")
        })?;
        Ok((stream, peer.spiffe_id))
    }

    /// Atomically swaps the worker's active leaf X.509-SVID for all future inbound connections.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), WorkerMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(WorkerMtlsError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: new_leaf.svid_id.trust_domain.clone(),
            });
        }
        self.inner
            .install_leaf(new_leaf)
            .map_err(|e| map_service_error(e, "worker"))
    }

    /// Spawns a background [`SvidRotationWorker`] renewing `initial_leaf` on [`Self::rotation_schedule`].
    pub fn spawn_rotation_worker<F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, WorkerMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        Ok(self
            .inner
            .spawn_rotation_worker(initial_leaf, interval, issue_fn)?)
    }

    /// Spawns a background [`SvidRotationWorker`] using an explicit clock closure (for deterministic tests).
    pub fn spawn_rotation_worker_with_clock<C, F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        clock_fn: C,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, WorkerMtlsError>
    where
        C: FnMut() -> i64 + Send + 'static,
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        spawn_clocked_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(self.inner.resolver()),
            Arc::clone(&self.clock_rotations),
            clock_fn,
            issue_fn,
        )
    }
}

/// Client-side mTLS 1.3 connector for `rvisor-worker`, delegating to [`ServiceMtlsConnector`].
#[derive(Clone)]
pub struct WorkerMtlsConnector {
    scheduler: ServiceMtlsConnector,
    membership: ServiceMtlsConnector,
    log: ServiceMtlsConnector,
    worker: ServiceMtlsConnector,
    trust_domain: String,
    region: String,
    rotation_schedule: LeafRotationSchedule,
    clock_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for WorkerMtlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerMtlsConnector")
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

impl WorkerMtlsConnector {
    /// Creates a new worker mTLS connector targeting control-plane services and peer workers
    /// in `(trust_domain, region)`.
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Result<Self, WorkerMtlsError> {
        let trust_domain = trust_domain.into();
        let region = region.into();
        if region.trim().is_empty() {
            return Err(WorkerMtlsError::RegionMismatch {
                expected: "<non-empty region>".to_owned(),
                actual: region,
            });
        }
        let build = |role: SvidRoleKind, label: &'static str| {
            ServiceMtlsConnector::new(ServiceMtlsClientConfig::new(
                &trust_domain,
                Some(region.clone()),
                vec![role],
                Arc::clone(&resolver),
                trust_bundle.clone(),
            ))
            .map_err(|e| map_service_error(e, label))
        };
        Ok(Self {
            scheduler: build(SvidRoleKind::Scheduler, "scheduler")?,
            membership: build(SvidRoleKind::Membership, "membership")?,
            log: build(SvidRoleKind::Log, "log")?,
            worker: build(SvidRoleKind::Worker, "worker")?,
            trust_domain,
            region,
            rotation_schedule: LeafRotationSchedule::default(),
            clock_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Overrides the TCP connect/handshake timeout on all outbound role connectors.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.scheduler = self.scheduler.with_timeout(timeout);
        self.membership = self.membership.with_timeout(timeout);
        self.log = self.log.with_timeout(timeout);
        self.worker = self.worker.with_timeout(timeout);
        self
    }

    /// Overrides the TLS 1.3 handshake timeout on all outbound role connectors.
    pub fn with_handshake_timeout(self, timeout: Duration) -> Self {
        self.with_connect_timeout(timeout)
    }

    /// Overrides the [`LeafRotationSchedule`] used for background leaf renewal.
    pub const fn with_rotation_schedule(mut self, schedule: LeafRotationSchedule) -> Self {
        self.rotation_schedule = schedule;
        self
    }

    /// Returns the shared hot-swappable [`RotatingSvidStore`].
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        self.scheduler.resolver()
    }

    /// Returns the shared live [`TrustBundleStore`].
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        self.scheduler.trust_bundle()
    }

    /// Returns the configured SPIFFE trust domain.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Returns the configured worker region.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Returns the configured [`LeafRotationSchedule`].
    pub const fn rotation_schedule(&self) -> LeafRotationSchedule {
        self.rotation_schedule
    }

    /// Returns the total number of completed leaf SVID rotations applied via this connector.
    pub fn leaf_rotations(&self) -> u64 {
        self.scheduler.leaf_rotations() + self.clock_rotations.load(Ordering::Acquire)
    }

    /// Dials a regional scheduler at `addr` over mTLS 1.3.
    pub fn connect_scheduler(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, SvidId), WorkerMtlsError> {
        connect_role(&self.scheduler, addr, server_name, "scheduler")
    }

    /// Dials a regional membership server at `addr` over mTLS 1.3.
    pub fn connect_membership(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, SvidId), WorkerMtlsError> {
        connect_role(&self.membership, addr, server_name, "membership")
    }

    /// Dials a regional log shard at `addr` over mTLS 1.3.
    pub fn connect_log(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, SvidId), WorkerMtlsError> {
        connect_role(&self.log, addr, server_name, "log")
    }

    /// Dials a peer worker at `addr` over mTLS 1.3.
    pub fn connect_worker(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, SvidId), WorkerMtlsError> {
        connect_role(&self.worker, addr, server_name, "worker")
    }

    /// Atomically swaps the worker's active leaf X.509-SVID for all future outbound connections.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), WorkerMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(WorkerMtlsError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: new_leaf.svid_id.trust_domain.clone(),
            });
        }
        self.scheduler
            .install_leaf(new_leaf)
            .map_err(|e| map_service_error(e, "worker"))
    }

    /// Spawns a background [`SvidRotationWorker`] renewing the worker's leaf SVID.
    pub fn spawn_rotation_worker<F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, WorkerMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        self.spawn_rotation_worker_with_clock(
            interval,
            initial_leaf,
            rvisor_infra_svid::now_unix_secs,
            issue_fn,
        )
    }

    /// Spawns a background [`SvidRotationWorker`] using an explicit clock closure (for deterministic tests).
    pub fn spawn_rotation_worker_with_clock<C, F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        clock_fn: C,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, WorkerMtlsError>
    where
        C: FnMut() -> i64 + Send + 'static,
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        spawn_clocked_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(self.scheduler.resolver()),
            Arc::clone(&self.clock_rotations),
            clock_fn,
            issue_fn,
        )
    }
}

fn connect_role(
    connector: &ServiceMtlsConnector,
    addr: SocketAddr,
    server_name: &str,
    expected_label: &'static str,
) -> Result<(MtlsClientStream, SvidId), WorkerMtlsError> {
    let (stream, peer) = connector
        .clone()
        .with_server_name(server_name)
        .connect(addr)
        .map_err(|e| map_service_error(e, expected_label))?;
    Ok((stream, peer.spiffe_id))
}

fn check_peer_roles(
    peer: &VerifiedPeer,
    allowed: &[SvidRoleKind],
    expected: &'static str,
) -> Result<(), WorkerMtlsError> {
    if !allowed.contains(&peer.role_kind) {
        return Err(WorkerMtlsError::UnauthorizedPeer {
            peer: peer.spiffe_uri.clone(),
            expected,
        });
    }
    Ok(())
}

fn spawn_clocked_rotation<C, F>(
    interval: Duration,
    schedule: LeafRotationSchedule,
    mut current_leaf: LeafSvid,
    resolver: Arc<RotatingSvidStore>,
    counter: Arc<AtomicU64>,
    mut clock_fn: C,
    mut issue_fn: F,
) -> Result<SvidRotationWorker, WorkerMtlsError>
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
