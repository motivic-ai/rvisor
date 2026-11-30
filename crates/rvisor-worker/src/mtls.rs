//! Synchronous mTLS 1.3 transport wiring for `rvisor-worker`.
//!
//! Wraps [`rvisor_infra_svid::MtlsTcpAcceptor`], [`rvisor_infra_svid::MtlsTcpConnector`],
//! [`rvisor_infra_svid::LeafRotationSchedule`], and [`rvisor_infra_svid::SvidRotationWorker`]
//! to authenticate inbound control-plane / peer-worker RPC connections and outbound connections
//! to the scheduler, membership, log, and peer workers using canonical SPIFFE X.509-SVIDs.

use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_infra_svid::{
    LeafRotationSchedule, LeafSvid, MtlsClientStream, MtlsServerStream, MtlsTcpAcceptor,
    MtlsTcpConnector, MtlsTransportError, PeerPolicy, RotatingSvidStore, SvidError, SvidId,
    SvidRoleKind, SvidRotationWorker, TrustBundleStore, build_mtls_client_config,
    build_mtls_server_config, now_unix_secs,
};

/// Default TCP connect and TLS 1.3 handshake timeout applied by worker mTLS wrappers.
pub const DEFAULT_WORKER_MTLS_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Loop 2 leaf rotation schedule used by [`WorkerMtlsListener::spawn_rotation_worker`].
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

    /// Builds the [`MtlsTcpAcceptor`] enforcing this configuration's trust bundle and peer policy.
    pub fn build_acceptor(&self) -> Result<MtlsTcpAcceptor, WorkerMtlsError> {
        if self.allowed_roles.is_empty() {
            return Err(WorkerMtlsError::EmptyAllowedRoles);
        }
        let policy = PeerPolicy::roles_in_region(
            self.trust_domain.clone(),
            self.region.clone(),
            self.allowed_roles.iter().copied(),
        );
        let server_cfg = build_mtls_server_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            policy,
        )?;
        let mut acceptor = MtlsTcpAcceptor::new(server_cfg);
        if let Some(timeout) = self.handshake_timeout {
            acceptor = acceptor.with_handshake_timeout(timeout);
        }
        Ok(acceptor)
    }
}

/// Server-side mTLS 1.3 listener for `rvisor-worker`.
///
/// Wraps a bound [`TcpListener`] and [`MtlsTcpAcceptor`], enforces SPIFFE trust domain,
/// region, and role authorization on every accepted connection, and supports zero-downtime
/// hot leaf certificate rotation via [`RotatingSvidStore`] and [`SvidRotationWorker`].
pub struct WorkerMtlsListener {
    listener: TcpListener,
    acceptor: MtlsTcpAcceptor,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: String,
    region: String,
    allowed_roles: Vec<SvidRoleKind>,
    rotation_schedule: LeafRotationSchedule,
    leaf_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for WorkerMtlsListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerMtlsListener")
            .field("local_addr", &self.listener.local_addr().ok())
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
        let acceptor = config.build_acceptor()?;
        Ok(Self {
            listener,
            acceptor,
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

    /// Returns a reference to the underlying [`MtlsTcpAcceptor`].
    pub fn acceptor(&self) -> &MtlsTcpAcceptor {
        &self.acceptor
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
        self.leaf_rotations.load(Ordering::Acquire)
    }

    /// Accepts one inbound TLS 1.3 mTLS connection and verifies the peer SPIFFE role is an
    /// authorized control-plane caller (`Scheduler`, `Api`, `Edge`, or `Worker` by default).
    pub fn accept_control_peer(&self) -> Result<(MtlsServerStream, SvidId), WorkerMtlsError> {
        let (tcp, _peer_addr) = self.listener.accept()?;
        self.accept_stream_for_roles(
            tcp,
            &self.allowed_roles,
            "control-plane peer (scheduler, api, edge, or worker)",
        )
    }

    /// Accepts one inbound TLS 1.3 mTLS connection and verifies the peer SPIFFE role is
    /// [`SvidRoleKind::Scheduler`].
    pub fn accept_scheduler(&self) -> Result<(MtlsServerStream, SvidId), WorkerMtlsError> {
        let (tcp, _peer_addr) = self.listener.accept()?;
        self.accept_stream_for_roles(tcp, &[SvidRoleKind::Scheduler], "scheduler")
    }

    /// Accepts one inbound TLS 1.3 mTLS connection and verifies the peer SPIFFE role is
    /// [`SvidRoleKind::Api`] or [`SvidRoleKind::Edge`].
    pub fn accept_api_or_edge(&self) -> Result<(MtlsServerStream, SvidId), WorkerMtlsError> {
        let (tcp, _peer_addr) = self.listener.accept()?;
        self.accept_stream_for_roles(tcp, &[SvidRoleKind::Api, SvidRoleKind::Edge], "api or edge")
    }

    /// Performs the TLS 1.3 mTLS handshake and peer SPIFFE authorization on an already-accepted
    /// [`TcpStream`], verifying the peer matches this listener's configured `allowed_roles`.
    pub fn accept_control_stream(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsServerStream, SvidId), WorkerMtlsError> {
        self.accept_stream_for_roles(
            tcp,
            &self.allowed_roles,
            "control-plane peer (scheduler, api, edge, or worker)",
        )
    }

    fn accept_stream_for_roles(
        &self,
        tcp: TcpStream,
        allowed: &[SvidRoleKind],
        expected_label: &'static str,
    ) -> Result<(MtlsServerStream, SvidId), WorkerMtlsError> {
        let stream = self.acceptor.accept(tcp)?;
        let peer_svid = verify_peer_roles(
            stream.peer_svid(),
            &self.trust_domain,
            &self.region,
            allowed,
            expected_label,
        )?;
        Ok((stream, peer_svid))
    }

    /// Atomically swaps the worker's active leaf X.509-SVID for all future inbound connections.
    ///
    /// Already-established [`MtlsServerStream`] connections continue exchanging bytes without
    /// interruption.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), WorkerMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(WorkerMtlsError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: new_leaf.svid_id.trust_domain.clone(),
            });
        }
        self.resolver.update(new_leaf)?;
        self.leaf_rotations.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Spawns a background [`SvidRotationWorker`] that checks [`Self::rotation_schedule`] every
    /// `interval` and atomically rotates `initial_leaf` into the listener's [`RotatingSvidStore`].
    pub fn spawn_rotation_worker<F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, WorkerMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        spawn_scheduled_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(&self.resolver),
            Some(Arc::clone(&self.leaf_rotations)),
            now_unix_secs,
            issue_fn,
        )
    }

    /// Spawns a background [`SvidRotationWorker`] using an explicit clock closure (useful for
    /// deterministic rotation tests).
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
        spawn_scheduled_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(&self.resolver),
            Some(Arc::clone(&self.leaf_rotations)),
            clock_fn,
            issue_fn,
        )
    }
}

/// Client-side mTLS 1.3 connector for `rvisor-worker` dialing control-plane services and peer
/// workers.
///
/// Maintains role-scoped [`MtlsTcpConnector`] instances sharing a single hot-swappable
/// [`RotatingSvidStore`] and [`TrustBundleStore`], so Loop 2 leaf SVID rotations apply
/// atomically to every subsequent outbound connection without rebuilding the connector.
#[derive(Clone)]
pub struct WorkerMtlsConnector {
    scheduler_connector: MtlsTcpConnector,
    membership_connector: MtlsTcpConnector,
    log_connector: MtlsTcpConnector,
    worker_connector: MtlsTcpConnector,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: String,
    region: String,
    rotation_schedule: LeafRotationSchedule,
    leaf_rotations: Arc<AtomicU64>,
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

        let scheduler_connector = build_role_connector(
            &trust_domain,
            &region,
            SvidRoleKind::Scheduler,
            &resolver,
            &trust_bundle,
        )?;
        let membership_connector = build_role_connector(
            &trust_domain,
            &region,
            SvidRoleKind::Membership,
            &resolver,
            &trust_bundle,
        )?;
        let log_connector = build_role_connector(
            &trust_domain,
            &region,
            SvidRoleKind::Log,
            &resolver,
            &trust_bundle,
        )?;
        let worker_connector = build_role_connector(
            &trust_domain,
            &region,
            SvidRoleKind::Worker,
            &resolver,
            &trust_bundle,
        )?;

        Ok(Self {
            scheduler_connector,
            membership_connector,
            log_connector,
            worker_connector,
            resolver,
            trust_bundle,
            trust_domain,
            region,
            rotation_schedule: LeafRotationSchedule::default(),
            leaf_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Overrides the TCP connect timeout on all outbound role connectors.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.scheduler_connector = self.scheduler_connector.with_connect_timeout(timeout);
        self.membership_connector = self.membership_connector.with_connect_timeout(timeout);
        self.log_connector = self.log_connector.with_connect_timeout(timeout);
        self.worker_connector = self.worker_connector.with_connect_timeout(timeout);
        self
    }

    /// Overrides the TLS 1.3 handshake timeout on all outbound role connectors.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.scheduler_connector = self.scheduler_connector.with_handshake_timeout(timeout);
        self.membership_connector = self.membership_connector.with_handshake_timeout(timeout);
        self.log_connector = self.log_connector.with_handshake_timeout(timeout);
        self.worker_connector = self.worker_connector.with_handshake_timeout(timeout);
        self
    }

    /// Overrides the [`LeafRotationSchedule`] used for background leaf renewal.
    pub const fn with_rotation_schedule(mut self, schedule: LeafRotationSchedule) -> Self {
        self.rotation_schedule = schedule;
        self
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
        self.leaf_rotations.load(Ordering::Acquire)
    }

    /// Dials a regional scheduler at `addr` over mTLS 1.3 and verifies its SPIFFE role is
    /// [`SvidRoleKind::Scheduler`].
    pub fn connect_scheduler(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, SvidId), WorkerMtlsError> {
        self.connect_with_role(
            &self.scheduler_connector,
            addr,
            server_name,
            SvidRoleKind::Scheduler,
            "scheduler",
        )
    }

    /// Dials a regional membership server at `addr` over mTLS 1.3 and verifies its SPIFFE role
    /// is [`SvidRoleKind::Membership`].
    pub fn connect_membership(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, SvidId), WorkerMtlsError> {
        self.connect_with_role(
            &self.membership_connector,
            addr,
            server_name,
            SvidRoleKind::Membership,
            "membership",
        )
    }

    /// Dials a regional log shard at `addr` over mTLS 1.3 and verifies its SPIFFE role is
    /// [`SvidRoleKind::Log`].
    pub fn connect_log(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, SvidId), WorkerMtlsError> {
        self.connect_with_role(
            &self.log_connector,
            addr,
            server_name,
            SvidRoleKind::Log,
            "log",
        )
    }

    /// Dials a peer worker at `addr` over mTLS 1.3 (e.g., for live move / handover) and
    /// verifies its SPIFFE role is [`SvidRoleKind::Worker`].
    pub fn connect_worker(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, SvidId), WorkerMtlsError> {
        self.connect_with_role(
            &self.worker_connector,
            addr,
            server_name,
            SvidRoleKind::Worker,
            "worker",
        )
    }

    fn connect_with_role(
        &self,
        connector: &MtlsTcpConnector,
        addr: SocketAddr,
        server_name: &str,
        expected_role: SvidRoleKind,
        expected_label: &'static str,
    ) -> Result<(MtlsClientStream, SvidId), WorkerMtlsError> {
        let stream = connector.connect(addr, server_name)?;
        let peer_svid = verify_peer_roles(
            stream.peer_svid(),
            &self.trust_domain,
            &self.region,
            &[expected_role],
            expected_label,
        )?;
        Ok((stream, peer_svid))
    }

    /// Atomically swaps the worker's active leaf X.509-SVID for all future outbound connections.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), WorkerMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(WorkerMtlsError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: new_leaf.svid_id.trust_domain.clone(),
            });
        }
        self.resolver.update(new_leaf)?;
        self.leaf_rotations.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Spawns a background [`SvidRotationWorker`] renewing the worker's leaf SVID into the
    /// connector's [`RotatingSvidStore`].
    pub fn spawn_rotation_worker<F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, WorkerMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        spawn_scheduled_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(&self.resolver),
            Some(Arc::clone(&self.leaf_rotations)),
            now_unix_secs,
            issue_fn,
        )
    }

    /// Spawns a background [`SvidRotationWorker`] using an explicit clock closure (useful for
    /// deterministic rotation tests).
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
        spawn_scheduled_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(&self.resolver),
            Some(Arc::clone(&self.leaf_rotations)),
            clock_fn,
            issue_fn,
        )
    }
}

fn build_role_connector(
    trust_domain: &str,
    region: &str,
    target_role: SvidRoleKind,
    resolver: &Arc<RotatingSvidStore>,
    trust_bundle: &TrustBundleStore,
) -> Result<MtlsTcpConnector, WorkerMtlsError> {
    let policy =
        PeerPolicy::roles_in_region(trust_domain.to_owned(), region.to_owned(), [target_role]);
    let client_cfg = build_mtls_client_config(Arc::clone(resolver), trust_bundle.clone(), policy)?;
    Ok(MtlsTcpConnector::new(client_cfg)
        .with_connect_timeout(DEFAULT_WORKER_MTLS_TIMEOUT)
        .with_handshake_timeout(DEFAULT_WORKER_MTLS_TIMEOUT))
}

fn spawn_scheduled_rotation<C, F>(
    interval: Duration,
    schedule: LeafRotationSchedule,
    mut current_leaf: LeafSvid,
    resolver: Arc<RotatingSvidStore>,
    counter: Option<Arc<AtomicU64>>,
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
            && let Some(ref c) = counter
        {
            c.fetch_add(1, Ordering::AcqRel);
        }
    })?;
    Ok(worker)
}

fn verify_peer_roles(
    peer: &SvidId,
    expected_trust_domain: &str,
    expected_region: &str,
    allowed_roles: &[SvidRoleKind],
    expected_label: &'static str,
) -> Result<SvidId, WorkerMtlsError> {
    if peer.trust_domain != expected_trust_domain {
        return Err(WorkerMtlsError::TrustDomainMismatch {
            expected: expected_trust_domain.to_owned(),
            actual: peer.trust_domain.clone(),
        });
    }
    let spiffe_uri = peer.to_spiffe_uri();
    let role = peer
        .role()
        .map_err(|source| WorkerMtlsError::InvalidPeerRole {
            spiffe_uri: spiffe_uri.clone(),
            source,
        })?;
    if role.region() != expected_region {
        return Err(WorkerMtlsError::RegionMismatch {
            expected: expected_region.to_owned(),
            actual: role.region().to_owned(),
        });
    }
    if !allowed_roles.contains(&role.kind()) {
        return Err(WorkerMtlsError::UnauthorizedPeer {
            peer: spiffe_uri,
            expected: expected_label,
        });
    }
    Ok(peer.clone())
}
