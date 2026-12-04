//! Synchronous mTLS 1.3 transport wiring for `rvisor-infra-scheduler`.
//!
//! Thin scheduler-typed adapter over [`rvisor_infra_svid::service::ServiceMtlsListener`] and
//! [`rvisor_infra_svid::service::ServiceMtlsConnector`], authenticating worker and control-plane
//! peers via canonical SPIFFE X.509-SVIDs before handing streams to the scheduler protocol layer.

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
    RotatingSvidStore, SvidError, SvidId, SvidRole, SvidRoleKind, SvidRotationWorker,
    TrustBundleStore,
};

/// Default TCP connect and TLS 1.3 handshake timeout applied by scheduler mTLS wrappers.
pub const DEFAULT_SCHEDULER_MTLS_TIMEOUT: Duration = DEFAULT_SERVICE_MTLS_TIMEOUT;

/// Errors returned by [`SchedulerMtlsListener`] and [`WorkerMtlsConnector`].
#[derive(Debug)]
pub enum SchedulerMtlsError {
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
    UnauthorizedRole {
        spiffe_uri: String,
        actual: SvidRoleKind,
        allowed: Vec<SvidRoleKind>,
    },
    /// Listener configuration specified an empty allowed-role set.
    EmptyAllowedRoles,
}

impl fmt::Display for SchedulerMtlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "scheduler mTLS I/O error: {err}"),
            Self::Svid(err) => write!(f, "scheduler mTLS SVID error: {err}"),
            Self::Transport(err) => write!(f, "scheduler mTLS transport error: {err}"),
            Self::TrustDomainMismatch { expected, actual } => write!(
                f,
                "scheduler mTLS trust domain mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::RegionMismatch { expected, actual } => write!(
                f,
                "scheduler mTLS region mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::InvalidPeerRole { spiffe_uri, source } => {
                write!(
                    f,
                    "scheduler mTLS invalid peer role for '{spiffe_uri}': {source}"
                )
            }
            Self::UnauthorizedRole {
                spiffe_uri,
                actual,
                allowed,
            } => write!(
                f,
                "scheduler mTLS unauthorized peer '{spiffe_uri}': role {actual:?} not in {allowed:?}"
            ),
            Self::EmptyAllowedRoles => {
                write!(
                    f,
                    "scheduler mTLS configuration must allow at least one peer role"
                )
            }
        }
    }
}

impl std::error::Error for SchedulerMtlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Svid(err) => Some(err),
            Self::Transport(err) => Some(err),
            Self::InvalidPeerRole { source, .. } => Some(source),
            Self::TrustDomainMismatch { .. }
            | Self::RegionMismatch { .. }
            | Self::UnauthorizedRole { .. }
            | Self::EmptyAllowedRoles => None,
        }
    }
}

impl From<io::Error> for SchedulerMtlsError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<SvidError> for SchedulerMtlsError {
    fn from(err: SvidError) -> Self {
        Self::Svid(err)
    }
}

impl From<MtlsTransportError> for SchedulerMtlsError {
    fn from(err: MtlsTransportError) -> Self {
        Self::Transport(err)
    }
}

fn map_service_error(err: ServiceMtlsError, allowed_roles: &[SvidRoleKind]) -> SchedulerMtlsError {
    match err {
        ServiceMtlsError::Io(e) => SchedulerMtlsError::Io(e),
        ServiceMtlsError::Svid(e) => SchedulerMtlsError::Svid(e),
        ServiceMtlsError::Transport(e) => SchedulerMtlsError::Transport(e),
        ServiceMtlsError::Pem(e) => SchedulerMtlsError::Io(io::Error::other(e.to_string())),
        ServiceMtlsError::TrustDomainMismatch { expected, actual } => {
            SchedulerMtlsError::TrustDomainMismatch { expected, actual }
        }
        ServiceMtlsError::RegionMismatch { expected, actual } => {
            SchedulerMtlsError::RegionMismatch { expected, actual }
        }
        ServiceMtlsError::InvalidPeerRole(source) => SchedulerMtlsError::InvalidPeerRole {
            spiffe_uri: String::new(),
            source,
        },
        ServiceMtlsError::UnauthorizedRole { peer, role } => SchedulerMtlsError::UnauthorizedRole {
            spiffe_uri: peer,
            actual: role,
            allowed: allowed_roles.to_vec(),
        },
        ServiceMtlsError::PeerRejected(reason) => {
            SchedulerMtlsError::Io(io::Error::new(io::ErrorKind::PermissionDenied, reason))
        }
        ServiceMtlsError::EmptyAllowedRoles => SchedulerMtlsError::EmptyAllowedRoles,
    }
}

/// Authenticated peer identity extracted from an accepted mTLS 1.3 connection on
/// [`SchedulerMtlsListener`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedWorkerPeer {
    /// Parsed canonical SPIFFE identity.
    pub spiffe_id: SvidId,
    /// Canonical `spiffe://<trust_domain>/<path>` URI string.
    pub spiffe_uri: String,
    /// Node or instance identifier segment extracted from the canonical SPIFFE role path.
    pub node_id: String,
    /// Verified region from the peer's SPIFFE identity.
    pub region: String,
    /// Verified SPIFFE trust domain.
    pub trust_domain: String,
    /// Authenticated canonical role kind (by default [`SvidRoleKind::Worker`]).
    pub role: SvidRoleKind,
}

impl From<VerifiedPeer> for VerifiedWorkerPeer {
    fn from(peer: VerifiedPeer) -> Self {
        let node_id = match &peer.role {
            SvidRole::Log { shard, node, .. } => format!("{shard}/{node}"),
            _ => peer.peer_id,
        };
        let trust_domain = peer.spiffe_id.trust_domain.clone();
        Self {
            spiffe_id: peer.spiffe_id,
            spiffe_uri: peer.spiffe_uri,
            node_id,
            region: peer.region,
            trust_domain,
            role: peer.role_kind,
        }
    }
}

/// Authenticated scheduler server identity verified by [`WorkerMtlsConnector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSchedulerPeer {
    /// Parsed canonical SPIFFE identity.
    pub spiffe_id: SvidId,
    /// Canonical `spiffe://<trust_domain>/<path>` URI string.
    pub spiffe_uri: String,
    /// Scheduler instance identifier extracted from `region/<r>/scheduler/<id>`.
    pub scheduler_id: String,
    /// Verified region from the scheduler's SPIFFE identity.
    pub region: String,
    /// Verified SPIFFE trust domain.
    pub trust_domain: String,
}

impl From<VerifiedPeer> for VerifiedSchedulerPeer {
    fn from(peer: VerifiedPeer) -> Self {
        let trust_domain = peer.spiffe_id.trust_domain.clone();
        Self {
            spiffe_id: peer.spiffe_id,
            spiffe_uri: peer.spiffe_uri,
            scheduler_id: peer.peer_id,
            region: peer.region,
            trust_domain,
        }
    }
}

/// Configuration for [`SchedulerMtlsListener`].
#[derive(Clone, Debug)]
pub struct SchedulerMtlsConfig {
    /// Expected SPIFFE trust domain (for example `"rvisor.internal"`).
    pub trust_domain: String,
    /// Expected scheduling region (for example `"us-west"`).
    pub region: String,
    /// Allowed peer SPIFFE roles (defaults to `[SvidRoleKind::Worker]`).
    pub allowed_roles: Vec<SvidRoleKind>,
    /// Hot-swappable leaf X.509-SVID store presented by the scheduler server.
    pub resolver: Arc<RotatingSvidStore>,
    /// Live trust bundle store used to verify peer certificate chains.
    pub trust_bundle: TrustBundleStore,
    /// Optional read/write timeout applied during the TLS 1.3 handshake.
    pub handshake_timeout: Option<Duration>,
    /// Leaf rotation schedule used by [`SchedulerMtlsListener::spawn_rotation_worker`].
    pub rotation_schedule: LeafRotationSchedule,
}

impl SchedulerMtlsConfig {
    /// Creates a new scheduler mTLS listener configuration allowing only
    /// [`SvidRoleKind::Worker`] peers in `(trust_domain, region)`.
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            region: region.into(),
            allowed_roles: vec![SvidRoleKind::Worker],
            resolver,
            trust_bundle,
            handshake_timeout: Some(DEFAULT_SCHEDULER_MTLS_TIMEOUT),
            rotation_schedule: LeafRotationSchedule::default(),
        }
    }

    /// Replaces the allowed peer role set.
    pub fn with_allowed_roles(mut self, roles: impl IntoIterator<Item = SvidRoleKind>) -> Self {
        self.allowed_roles = roles.into_iter().collect();
        self
    }

    /// Appends an additional allowed peer role (for example control-plane peers such as
    /// [`SvidRoleKind::Api`] or [`SvidRoleKind::Autoscaler`]).
    pub fn with_additional_role(mut self, role: SvidRoleKind) -> Self {
        if !self.allowed_roles.contains(&role) {
            self.allowed_roles.push(role);
        }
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

    fn to_service_config(&self) -> ServiceMtlsServerConfig {
        ServiceMtlsServerConfig::new(
            self.trust_domain.clone(),
            self.region.clone(),
            self.allowed_roles.clone(),
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
        )
        .with_handshake_timeout(self.handshake_timeout)
        .with_rotation_schedule(self.rotation_schedule)
    }
}

/// Server-side mTLS 1.3 listener for `rvisor-infra-scheduler`, backed by [`ServiceMtlsListener`].
pub struct SchedulerMtlsListener {
    inner: ServiceMtlsListener,
    tcp: TcpListener,
    trust_domain: String,
    region: String,
    allowed_roles: Vec<SvidRoleKind>,
    rotation_schedule: LeafRotationSchedule,
    clock_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for SchedulerMtlsListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchedulerMtlsListener")
            .field("local_addr", &self.inner.local_addr().ok())
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("allowed_roles", &self.allowed_roles)
            .finish_non_exhaustive()
    }
}

impl SchedulerMtlsListener {
    /// Binds a TCP listener on `addr` and wraps it with mTLS 1.3 authentication.
    pub fn bind(addr: SocketAddr, config: SchedulerMtlsConfig) -> Result<Self, SchedulerMtlsError> {
        let listener = TcpListener::bind(addr)?;
        Self::from_listener(listener, config)
    }

    /// Wraps an already-bound [`TcpListener`] with mTLS 1.3 authentication.
    pub fn from_listener(
        listener: TcpListener,
        config: SchedulerMtlsConfig,
    ) -> Result<Self, SchedulerMtlsError> {
        let tcp = listener.try_clone()?;
        let service_cfg = config.to_service_config();
        let inner = ServiceMtlsListener::from_listener(listener, service_cfg)
            .map_err(|e| map_service_error(e, &config.allowed_roles))?;
        Ok(Self {
            inner,
            tcp,
            trust_domain: config.trust_domain,
            region: config.region,
            allowed_roles: config.allowed_roles,
            rotation_schedule: config.rotation_schedule,
            clock_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Returns the local socket address of the underlying [`TcpListener`].
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    /// Returns a reference to the underlying [`TcpListener`].
    pub fn listener(&self) -> &TcpListener {
        &self.tcp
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

    /// Returns the configured scheduling region.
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
        self.inner
            .leaf_rotations()
            .saturating_add(self.clock_rotations.load(Ordering::Acquire))
    }

    /// Accepts one inbound TCP connection, performs the TLS 1.3 mTLS handshake, and verifies
    /// the peer's SPIFFE identity against trust domain, region, and allowed roles.
    pub fn accept(&self) -> Result<(MtlsServerStream, VerifiedWorkerPeer), SchedulerMtlsError> {
        let (stream, peer) = self
            .inner
            .accept()
            .map_err(|e| map_service_error(e, &self.allowed_roles))?;
        Ok((stream, peer.into()))
    }

    /// Performs the TLS 1.3 mTLS handshake and peer SPIFFE authorization on an already-accepted
    /// [`TcpStream`].
    pub fn accept_stream(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsServerStream, VerifiedWorkerPeer), SchedulerMtlsError> {
        let (stream, peer) = self
            .inner
            .accept_stream(tcp)
            .map_err(|e| map_service_error(e, &self.allowed_roles))?;
        Ok((stream, peer.into()))
    }

    /// Atomically swaps the server's active leaf X.509-SVID for all future connections.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), SchedulerMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(SchedulerMtlsError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: new_leaf.svid_id.trust_domain.clone(),
            });
        }
        self.inner
            .install_leaf(new_leaf)
            .map_err(|e| map_service_error(e, &self.allowed_roles))
    }

    /// Spawns a background [`SvidRotationWorker`] that checks [`Self::rotation_schedule`] every
    /// `interval` and atomically rotates `initial_leaf` into the listener's [`RotatingSvidStore`].
    pub fn spawn_rotation_worker<F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, SchedulerMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        Ok(self
            .inner
            .spawn_rotation_worker(initial_leaf, interval, issue_fn)?)
    }

    /// Spawns a background [`SvidRotationWorker`] using an explicit clock closure (useful for
    /// deterministic rotation tests).
    pub fn spawn_rotation_worker_with_clock<C, F>(
        &self,
        interval: Duration,
        mut initial_leaf: LeafSvid,
        mut clock_fn: C,
        mut issue_fn: F,
    ) -> Result<SvidRotationWorker, SchedulerMtlsError>
    where
        C: FnMut() -> i64 + Send + 'static,
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        let resolver = Arc::clone(self.inner.resolver());
        let schedule = self.rotation_schedule;
        let counter = Arc::clone(&self.clock_rotations);
        Ok(SvidRotationWorker::spawn(interval, move || {
            let now = clock_fn();
            if let Ok(true) =
                schedule.maybe_rotate_leaf(&mut initial_leaf, &resolver, now, &mut issue_fn)
            {
                counter.fetch_add(1, Ordering::AcqRel);
            }
        })?)
    }
}

/// Client-side mTLS 1.3 connector for a worker dialing `rvisor-infra-scheduler`, backed by
/// [`ServiceMtlsConnector`].
#[derive(Clone)]
pub struct WorkerMtlsConnector {
    inner: ServiceMtlsConnector,
    trust_domain: String,
    region: String,
}

impl fmt::Debug for WorkerMtlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerMtlsConnector")
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl WorkerMtlsConnector {
    /// Creates a new worker mTLS connector targeting schedulers in `(trust_domain, region)`.
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Result<Self, SchedulerMtlsError> {
        let trust_domain = trust_domain.into();
        let region = region.into();
        let cfg = ServiceMtlsClientConfig::new(
            trust_domain.clone(),
            Some(region.clone()),
            vec![SvidRoleKind::Scheduler],
            resolver,
            trust_bundle,
        )
        .with_timeout(DEFAULT_SCHEDULER_MTLS_TIMEOUT);
        let inner = ServiceMtlsConnector::new(cfg)
            .map_err(|e| map_service_error(e, &[SvidRoleKind::Scheduler]))?;
        Ok(Self {
            inner,
            trust_domain,
            region,
        })
    }

    /// Overrides the TCP connect timeout.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.with_timeout(timeout);
        self
    }

    /// Overrides the TLS 1.3 handshake timeout.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.with_timeout(timeout);
        self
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

    /// Returns the configured scheduling region.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Dials `addr` over TCP, performs the TLS 1.3 mTLS handshake, and verifies that the server
    /// presents a canonical `Scheduler` SPIFFE identity matching `trust_domain` and `region`.
    pub fn connect(
        &self,
        addr: SocketAddr,
    ) -> Result<(MtlsClientStream, VerifiedSchedulerPeer), SchedulerMtlsError> {
        let (stream, peer) = self
            .inner
            .connect(addr)
            .map_err(|e| map_service_error(e, &[SvidRoleKind::Scheduler]))?;
        Ok((stream, peer.into()))
    }

    /// Wraps an already-connected [`TcpStream`] in TLS 1.3 mTLS and verifies the scheduler's
    /// SPIFFE identity.
    pub fn wrap(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsClientStream, VerifiedSchedulerPeer), SchedulerMtlsError> {
        let (stream, peer) = self
            .inner
            .connect_stream(tcp)
            .map_err(|e| map_service_error(e, &[SvidRoleKind::Scheduler]))?;
        Ok((stream, peer.into()))
    }

    /// Atomically swaps the worker's active leaf X.509-SVID for all future outbound connections.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), SchedulerMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(SchedulerMtlsError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: new_leaf.svid_id.trust_domain.clone(),
            });
        }
        self.inner
            .install_leaf(new_leaf)
            .map_err(|e| map_service_error(e, &[SvidRoleKind::Scheduler]))
    }

    /// Spawns a background [`SvidRotationWorker`] renewing the worker's leaf SVID into the
    /// connector's [`RotatingSvidStore`].
    pub fn spawn_rotation_worker<F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, SchedulerMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        Ok(self
            .inner
            .spawn_rotation_worker(initial_leaf, interval, issue_fn)?)
    }
}
