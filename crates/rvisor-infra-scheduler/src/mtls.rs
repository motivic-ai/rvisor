//! Synchronous mTLS 1.3 transport wiring for `rvisor-infra-scheduler`.
//!
//! Wraps [`rvisor_infra_svid::MtlsTcpAcceptor`], [`rvisor_infra_svid::MtlsTcpConnector`],
//! [`rvisor_infra_svid::LeafRotationSchedule`], and [`rvisor_infra_svid::SvidRotationWorker`]
//! to authenticate worker and control-plane peers via canonical SPIFFE X.509-SVIDs before
//! handing streams off to the scheduler protocol layer.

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

/// Default TCP connect and TLS 1.3 handshake timeout applied by scheduler mTLS wrappers.
pub const DEFAULT_SCHEDULER_MTLS_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Loop 2 leaf rotation schedule used by [`SchedulerMtlsListener::spawn_rotation_worker`].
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

    /// Builds the [`MtlsTcpAcceptor`] enforcing this configuration's trust bundle and peer policy.
    pub fn build_acceptor(&self) -> Result<MtlsTcpAcceptor, SchedulerMtlsError> {
        if self.allowed_roles.is_empty() {
            return Err(SchedulerMtlsError::EmptyAllowedRoles);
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

/// Server-side mTLS 1.3 listener for `rvisor-infra-scheduler`.
///
/// Wraps a bound [`TcpListener`] and [`MtlsTcpAcceptor`], enforces SPIFFE trust domain,
/// region, and role authorization on every accepted connection, and supports zero-downtime
/// hot leaf certificate rotation.
pub struct SchedulerMtlsListener {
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

impl fmt::Debug for SchedulerMtlsListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchedulerMtlsListener")
            .field("local_addr", &self.listener.local_addr().ok())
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
        self.leaf_rotations.load(Ordering::Acquire)
    }

    /// Accepts one inbound TCP connection, performs the TLS 1.3 mTLS handshake, and verifies
    /// the peer's SPIFFE identity against trust domain, region, and allowed roles.
    pub fn accept(&self) -> Result<(MtlsServerStream, VerifiedWorkerPeer), SchedulerMtlsError> {
        let (tcp, _peer_addr) = self.listener.accept()?;
        self.accept_stream(tcp)
    }

    /// Performs the TLS 1.3 mTLS handshake and peer SPIFFE authorization on an already-accepted
    /// [`TcpStream`].
    pub fn accept_stream(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsServerStream, VerifiedWorkerPeer), SchedulerMtlsError> {
        let stream = self.acceptor.accept(tcp)?;
        let peer = verify_accepted_peer(
            stream.peer_svid(),
            &self.trust_domain,
            &self.region,
            &self.allowed_roles,
        )?;
        Ok((stream, peer))
    }

    /// Atomically swaps the server's active leaf X.509-SVID for all future connections.
    ///
    /// Already-established [`MtlsServerStream`] connections continue exchanging bytes without
    /// interruption.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), SchedulerMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(SchedulerMtlsError::TrustDomainMismatch {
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
    ) -> Result<SvidRotationWorker, SchedulerMtlsError>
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
    ) -> Result<SvidRotationWorker, SchedulerMtlsError>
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

/// Client-side mTLS 1.3 connector for a worker dialing `rvisor-infra-scheduler`.
///
/// Enforces that the remote server presents a valid [`SvidRoleKind::Scheduler`] X.509-SVID
/// matching the configured trust domain and region before returning the authenticated stream.
#[derive(Clone)]
pub struct WorkerMtlsConnector {
    connector: MtlsTcpConnector,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    trust_domain: String,
    region: String,
    rotation_schedule: LeafRotationSchedule,
}

impl fmt::Debug for WorkerMtlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerMtlsConnector")
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("connector", &self.connector)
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
        let policy = PeerPolicy::roles_in_region(
            trust_domain.clone(),
            region.clone(),
            [SvidRoleKind::Scheduler],
        );
        let client_cfg =
            build_mtls_client_config(Arc::clone(&resolver), trust_bundle.clone(), policy)?;
        let connector = MtlsTcpConnector::new(client_cfg)
            .with_connect_timeout(DEFAULT_SCHEDULER_MTLS_TIMEOUT)
            .with_handshake_timeout(DEFAULT_SCHEDULER_MTLS_TIMEOUT);
        Ok(Self {
            connector,
            resolver,
            trust_bundle,
            trust_domain,
            region,
            rotation_schedule: LeafRotationSchedule::default(),
        })
    }

    /// Overrides the TCP connect timeout.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connector = self.connector.with_connect_timeout(timeout);
        self
    }

    /// Overrides the TLS 1.3 handshake timeout.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.connector = self.connector.with_handshake_timeout(timeout);
        self
    }

    /// Overrides the [`LeafRotationSchedule`] used for background leaf renewal.
    pub const fn with_rotation_schedule(mut self, schedule: LeafRotationSchedule) -> Self {
        self.rotation_schedule = schedule;
        self
    }

    /// Returns a reference to the underlying [`MtlsTcpConnector`].
    pub fn connector(&self) -> &MtlsTcpConnector {
        &self.connector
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
        let stream = self.connector.connect(addr, &self.trust_domain)?;
        let peer = verify_scheduler_server(stream.peer_svid(), &self.trust_domain, &self.region)?;
        Ok((stream, peer))
    }

    /// Wraps an already-connected [`TcpStream`] in TLS 1.3 mTLS and verifies the scheduler's
    /// SPIFFE identity.
    pub fn wrap(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsClientStream, VerifiedSchedulerPeer), SchedulerMtlsError> {
        let stream = self.connector.wrap(tcp, &self.trust_domain)?;
        let peer = verify_scheduler_server(stream.peer_svid(), &self.trust_domain, &self.region)?;
        Ok((stream, peer))
    }

    /// Atomically swaps the worker's active leaf X.509-SVID for all future outbound connections.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), SchedulerMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(SchedulerMtlsError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: new_leaf.svid_id.trust_domain.clone(),
            });
        }
        self.resolver.update(new_leaf)?;
        Ok(())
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
        spawn_scheduled_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(&self.resolver),
            None,
            now_unix_secs,
            issue_fn,
        )
    }
}

fn spawn_scheduled_rotation<C, F>(
    interval: Duration,
    schedule: LeafRotationSchedule,
    mut current_leaf: LeafSvid,
    resolver: Arc<RotatingSvidStore>,
    counter: Option<Arc<AtomicU64>>,
    mut clock_fn: C,
    mut issue_fn: F,
) -> Result<SvidRotationWorker, SchedulerMtlsError>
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

fn extract_node_id(role: &SvidRole) -> String {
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

fn verify_accepted_peer(
    peer: &SvidId,
    expected_trust_domain: &str,
    expected_region: &str,
    allowed_roles: &[SvidRoleKind],
) -> Result<VerifiedWorkerPeer, SchedulerMtlsError> {
    if peer.trust_domain != expected_trust_domain {
        return Err(SchedulerMtlsError::TrustDomainMismatch {
            expected: expected_trust_domain.to_owned(),
            actual: peer.trust_domain.clone(),
        });
    }
    let spiffe_uri = peer.to_spiffe_uri();
    let role = peer
        .role()
        .map_err(|source| SchedulerMtlsError::InvalidPeerRole {
            spiffe_uri: spiffe_uri.clone(),
            source,
        })?;
    if role.region() != expected_region {
        return Err(SchedulerMtlsError::RegionMismatch {
            expected: expected_region.to_owned(),
            actual: role.region().to_owned(),
        });
    }
    let kind = role.kind();
    if !allowed_roles.contains(&kind) {
        return Err(SchedulerMtlsError::UnauthorizedRole {
            spiffe_uri,
            actual: kind,
            allowed: allowed_roles.to_vec(),
        });
    }
    Ok(VerifiedWorkerPeer {
        spiffe_id: peer.clone(),
        spiffe_uri,
        node_id: extract_node_id(&role),
        region: role.region().to_owned(),
        trust_domain: peer.trust_domain.clone(),
        role: kind,
    })
}

fn verify_scheduler_server(
    peer: &SvidId,
    expected_trust_domain: &str,
    expected_region: &str,
) -> Result<VerifiedSchedulerPeer, SchedulerMtlsError> {
    if peer.trust_domain != expected_trust_domain {
        return Err(SchedulerMtlsError::TrustDomainMismatch {
            expected: expected_trust_domain.to_owned(),
            actual: peer.trust_domain.clone(),
        });
    }
    let spiffe_uri = peer.to_spiffe_uri();
    let role = peer
        .role()
        .map_err(|source| SchedulerMtlsError::InvalidPeerRole {
            spiffe_uri: spiffe_uri.clone(),
            source,
        })?;
    match role {
        SvidRole::Scheduler { region, id } => {
            if region != expected_region {
                return Err(SchedulerMtlsError::RegionMismatch {
                    expected: expected_region.to_owned(),
                    actual: region,
                });
            }
            Ok(VerifiedSchedulerPeer {
                spiffe_id: peer.clone(),
                spiffe_uri,
                scheduler_id: id,
                region,
                trust_domain: peer.trust_domain.clone(),
            })
        }
        other => Err(SchedulerMtlsError::UnauthorizedRole {
            spiffe_uri,
            actual: other.kind(),
            allowed: vec![SvidRoleKind::Scheduler],
        }),
    }
}
