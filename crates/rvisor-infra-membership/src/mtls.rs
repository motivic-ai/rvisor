//! Synchronous mTLS 1.3 transport wiring for `rvisor-infra-membership`.
//!
//! Thin membership-typed adapter over [`rvisor_infra_svid::service::ServiceMtlsListener`] and
//! [`rvisor_infra_svid::service::ServiceMtlsConnector`], authenticating inbound and outbound
//! membership connections via canonical SPIFFE X.509-SVIDs.

use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_infra_log::raft::RaftPeerMtlsConfig;
use rvisor_infra_svid::service::{
    DEFAULT_SERVICE_MTLS_TIMEOUT, ServiceMtlsClientConfig, ServiceMtlsConnector, ServiceMtlsError,
    ServiceMtlsListener, ServiceMtlsServerConfig, VerifiedPeer,
};
use rvisor_infra_svid::{
    LeafRotationSchedule, LeafSvid, MtlsClientStream, MtlsServerStream, MtlsTcpAcceptor,
    MtlsTcpConnector, MtlsTransportError, PeerPolicy, RotatingSvidStore, SvidError, SvidId,
    SvidRoleKind, SvidRotationWorker, TrustBundleStore, build_mtls_client_config,
    build_mtls_server_config, now_unix_secs,
};

/// Default TCP connect and TLS 1.3 handshake timeout applied by membership mTLS wrappers.
pub const DEFAULT_MEMBERSHIP_MTLS_TIMEOUT: Duration = DEFAULT_SERVICE_MTLS_TIMEOUT;

/// Canonical TLS SNI server name used when dialing `rvisor-infra-membership` servers by
/// IP/`SocketAddr`.
pub const DEFAULT_MEMBERSHIP_TLS_SERVER_NAME: &str = "membership.rvisor.internal";

/// Canonical peer roles authorized to connect to a membership server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MembershipPeerRole {
    /// Another membership replica (`region/<r>/membership/<node>`).
    Membership,
    /// A regional scheduler (`region/<r>/scheduler/<id>`).
    Scheduler,
    /// A regional autoscaler (`region/<r>/autoscaler/<id>`).
    Autoscaler,
    /// A regional API server (`region/<r>/api/<id>`).
    Api,
    /// A compute worker (`region/<r>/worker/<id>`).
    Worker,
}

impl MembershipPeerRole {
    /// Returns all five canonical membership peer roles.
    pub const fn all() -> [Self; 5] {
        [
            Self::Membership,
            Self::Scheduler,
            Self::Autoscaler,
            Self::Api,
            Self::Worker,
        ]
    }

    /// Returns the four control-plane membership peer roles (excluding workers).
    pub const fn control_plane() -> [Self; 4] {
        [
            Self::Membership,
            Self::Scheduler,
            Self::Autoscaler,
            Self::Api,
        ]
    }

    /// Converts this role into its corresponding [`SvidRoleKind`].
    pub const fn to_svid_role_kind(self) -> SvidRoleKind {
        match self {
            Self::Membership => SvidRoleKind::Membership,
            Self::Scheduler => SvidRoleKind::Scheduler,
            Self::Autoscaler => SvidRoleKind::Autoscaler,
            Self::Api => SvidRoleKind::Api,
            Self::Worker => SvidRoleKind::Worker,
        }
    }

    /// Converts an [`SvidRoleKind`] into a [`MembershipPeerRole`] if it is one of the five
    /// canonical membership peer roles.
    pub const fn from_svid_role_kind(kind: SvidRoleKind) -> Option<Self> {
        match kind {
            SvidRoleKind::Membership => Some(Self::Membership),
            SvidRoleKind::Scheduler => Some(Self::Scheduler),
            SvidRoleKind::Autoscaler => Some(Self::Autoscaler),
            SvidRoleKind::Api => Some(Self::Api),
            SvidRoleKind::Worker => Some(Self::Worker),
            SvidRoleKind::Switch | SvidRoleKind::Edge | SvidRoleKind::Log => None,
        }
    }
}

/// Errors returned by [`MembershipMtlsListener`] and [`MembershipMtlsConnector`].
#[derive(Debug)]
pub enum MembershipMtlsError {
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
        allowed: Vec<MembershipPeerRole>,
    },
    /// Listener configuration specified an empty allowed-role set.
    EmptyAllowedRoles,
}

impl fmt::Display for MembershipMtlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "membership mTLS I/O error: {err}"),
            Self::Svid(err) => write!(f, "membership mTLS SVID error: {err}"),
            Self::Transport(err) => write!(f, "membership mTLS transport error: {err}"),
            Self::TrustDomainMismatch { expected, actual } => write!(
                f,
                "membership mTLS trust domain mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::RegionMismatch { expected, actual } => write!(
                f,
                "membership mTLS region mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::InvalidPeerRole { spiffe_uri, source } => write!(
                f,
                "membership mTLS invalid peer role for '{spiffe_uri}': {source}"
            ),
            Self::UnauthorizedRole {
                spiffe_uri,
                actual,
                allowed,
            } => write!(
                f,
                "membership mTLS unauthorized peer '{spiffe_uri}': role {actual:?} not in {allowed:?}"
            ),
            Self::EmptyAllowedRoles => write!(
                f,
                "membership mTLS configuration must allow at least one peer role"
            ),
        }
    }
}

impl std::error::Error for MembershipMtlsError {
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

impl From<io::Error> for MembershipMtlsError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<SvidError> for MembershipMtlsError {
    fn from(err: SvidError) -> Self {
        Self::Svid(err)
    }
}

impl From<MtlsTransportError> for MembershipMtlsError {
    fn from(err: MtlsTransportError) -> Self {
        Self::Transport(err)
    }
}

fn validate_non_empty_region(region: &str) -> Result<(), MembershipMtlsError> {
    if region.trim().is_empty() {
        return Err(MembershipMtlsError::RegionMismatch {
            expected: "<non-empty region>".to_owned(),
            actual: region.to_owned(),
        });
    }
    Ok(())
}

fn map_service_error(
    err: ServiceMtlsError,
    allowed_roles: &[MembershipPeerRole],
) -> MembershipMtlsError {
    match err {
        ServiceMtlsError::Io(e) => MembershipMtlsError::Io(e),
        ServiceMtlsError::Svid(e) => MembershipMtlsError::Svid(e),
        ServiceMtlsError::Transport(e) => MembershipMtlsError::Transport(e),
        ServiceMtlsError::Pem(e) => MembershipMtlsError::Io(io::Error::other(e.to_string())),
        ServiceMtlsError::TrustDomainMismatch { expected, actual } => {
            MembershipMtlsError::TrustDomainMismatch { expected, actual }
        }
        ServiceMtlsError::RegionMismatch { expected, actual } => {
            MembershipMtlsError::RegionMismatch { expected, actual }
        }
        ServiceMtlsError::InvalidPeerRole(source) => MembershipMtlsError::InvalidPeerRole {
            spiffe_uri: String::new(),
            source,
        },
        ServiceMtlsError::UnauthorizedRole { peer, role } => {
            MembershipMtlsError::UnauthorizedRole {
                spiffe_uri: peer,
                actual: role,
                allowed: allowed_roles.to_vec(),
            }
        }
        ServiceMtlsError::PeerRejected(reason) => {
            MembershipMtlsError::Io(io::Error::new(io::ErrorKind::PermissionDenied, reason))
        }
        ServiceMtlsError::EmptyAllowedRoles => MembershipMtlsError::EmptyAllowedRoles,
    }
}

/// Authenticated peer identity extracted from an mTLS 1.3 membership connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedMembershipPeer {
    /// Parsed canonical SPIFFE identity.
    pub spiffe_id: SvidId,
    /// Canonical `spiffe://<trust_domain>/<path>` URI string.
    pub spiffe_uri: String,
    /// Verified canonical membership peer role.
    pub role: MembershipPeerRole,
    /// Instance or node identifier extracted from the canonical SPIFFE path.
    pub peer_id: String,
    /// Verified region from the peer's SPIFFE identity.
    pub region: String,
    /// Verified SPIFFE trust domain.
    pub trust_domain: String,
}

fn verified_peer_to_membership(
    peer: VerifiedPeer,
    allowed_roles: &[MembershipPeerRole],
) -> Result<VerifiedMembershipPeer, MembershipMtlsError> {
    let role = MembershipPeerRole::from_svid_role_kind(peer.role_kind)
        .filter(|role| allowed_roles.contains(role))
        .ok_or_else(|| MembershipMtlsError::UnauthorizedRole {
            spiffe_uri: peer.spiffe_uri.clone(),
            actual: peer.role_kind,
            allowed: allowed_roles.to_vec(),
        })?;
    let trust_domain = peer.spiffe_id.trust_domain.clone();
    Ok(VerifiedMembershipPeer {
        spiffe_id: peer.spiffe_id,
        spiffe_uri: peer.spiffe_uri,
        role,
        peer_id: peer.peer_id,
        region: peer.region,
        trust_domain,
    })
}

/// Configuration for [`MembershipMtlsListener`].
#[derive(Clone, Debug)]
pub struct MembershipMtlsConfig {
    /// Expected SPIFFE trust domain.
    pub trust_domain: String,
    /// Expected region.
    pub region: String,
    /// Explicit allowlist of [`MembershipPeerRole`]s permitted to connect.
    pub allowed_roles: Vec<MembershipPeerRole>,
    /// Hot-swappable leaf X.509-SVID store presented by the membership server.
    pub resolver: Arc<RotatingSvidStore>,
    /// Live trust bundle store used to verify peer certificate chains.
    pub trust_bundle: TrustBundleStore,
    /// Optional read/write timeout applied during the TLS 1.3 handshake.
    pub handshake_timeout: Option<Duration>,
    /// Loop 2 leaf rotation schedule used by [`MembershipMtlsListener::spawn_rotation_worker`].
    pub rotation_schedule: LeafRotationSchedule,
}

impl MembershipMtlsConfig {
    /// Creates a new membership mTLS listener configuration allowing all five canonical
    /// [`MembershipPeerRole`]s in `(trust_domain, region)`.
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            region: region.into(),
            allowed_roles: MembershipPeerRole::all().to_vec(),
            resolver,
            trust_bundle,
            handshake_timeout: Some(DEFAULT_MEMBERSHIP_MTLS_TIMEOUT),
            rotation_schedule: LeafRotationSchedule::default(),
        }
    }

    /// Creates a membership mTLS listener configuration sharing a live
    /// [`RotatingSvidStore`] and [`TrustBundleStore`] (for example managed by
    /// [`rvisor_infra_svid::PemSvidReloader`]) so hot-reloaded leaves and trust anchors take
    /// effect immediately on all future inbound connections.
    pub fn from_rotating_stores(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self::new(trust_domain, region, resolver, trust_bundle)
    }

    /// Replaces the allowed peer role set with an explicit allowlist.
    pub fn with_allowed_roles(
        mut self,
        roles: impl IntoIterator<Item = MembershipPeerRole>,
    ) -> Self {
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

    fn to_service_config(&self) -> ServiceMtlsServerConfig {
        ServiceMtlsServerConfig::new(
            self.trust_domain.clone(),
            self.region.clone(),
            self.allowed_roles
                .iter()
                .map(|r| r.to_svid_role_kind())
                .collect(),
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
        )
        .with_handshake_timeout(self.handshake_timeout)
        .with_rotation_schedule(self.rotation_schedule)
    }

    /// Builds the [`MtlsTcpAcceptor`] enforcing this configuration's trust bundle and peer policy.
    pub fn build_acceptor(&self) -> Result<MtlsTcpAcceptor, MembershipMtlsError> {
        validate_non_empty_region(&self.region)?;
        if self.allowed_roles.is_empty() {
            return Err(MembershipMtlsError::EmptyAllowedRoles);
        }
        let policy = PeerPolicy::roles_in_region(
            self.trust_domain.clone(),
            self.region.clone(),
            self.allowed_roles.iter().map(|r| r.to_svid_role_kind()),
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

    /// Builds a [`RaftPeerMtlsConfig`] for inter-replica Raft peer traffic using the same
    /// shared [`RotatingSvidStore`] and [`TrustBundleStore`], restricting both inbound and
    /// outbound Raft peers to canonical `Membership` SVIDs in `(trust_domain, region)`.
    pub fn build_raft_peer_mtls(&self) -> Result<RaftPeerMtlsConfig, MembershipMtlsError> {
        validate_non_empty_region(&self.region)?;
        let policy = PeerPolicy::roles_in_region(
            self.trust_domain.clone(),
            self.region.clone(),
            [SvidRoleKind::Membership],
        );
        let server_cfg = build_mtls_server_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            policy.clone(),
        )?;
        let client_cfg = build_mtls_client_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            policy,
        )?;
        let timeout = self
            .handshake_timeout
            .unwrap_or(DEFAULT_MEMBERSHIP_MTLS_TIMEOUT);
        let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(timeout);
        let connector = MtlsTcpConnector::new(client_cfg)
            .with_connect_timeout(timeout)
            .with_handshake_timeout(timeout);

        let trust_domain = self.trust_domain.clone();
        let region = self.region.clone();
        Ok(
            RaftPeerMtlsConfig::new(acceptor, connector, DEFAULT_MEMBERSHIP_TLS_SERVER_NAME)
                .with_peer_verifier(move |peer_svid| {
                    verify_membership_peer(
                        peer_svid,
                        &trust_domain,
                        &region,
                        &[MembershipPeerRole::Membership],
                    )
                    .map(|_| ())
                    .map_err(|err| err.to_string())
                }),
        )
    }
}

/// Server-side mTLS 1.3 listener for `rvisor-infra-membership`, backed by [`ServiceMtlsListener`].
pub struct MembershipMtlsListener {
    inner: ServiceMtlsListener,
    tcp: TcpListener,
    trust_domain: String,
    region: String,
    allowed_roles: Vec<MembershipPeerRole>,
    rotation_schedule: LeafRotationSchedule,
    clock_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for MembershipMtlsListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MembershipMtlsListener")
            .field("local_addr", &self.inner.local_addr().ok())
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("allowed_roles", &self.allowed_roles)
            .finish_non_exhaustive()
    }
}

impl MembershipMtlsListener {
    /// Binds a TCP listener on `addr` and wraps it with mTLS 1.3 authentication.
    pub fn bind(
        addr: SocketAddr,
        config: MembershipMtlsConfig,
    ) -> Result<Self, MembershipMtlsError> {
        let listener = TcpListener::bind(addr)?;
        Self::from_listener(listener, config)
    }

    /// Wraps an already-bound [`TcpListener`] with mTLS 1.3 authentication.
    pub fn from_listener(
        listener: TcpListener,
        config: MembershipMtlsConfig,
    ) -> Result<Self, MembershipMtlsError> {
        validate_non_empty_region(&config.region)?;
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

    /// Returns the configured region.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Returns the configured allowed peer role list.
    pub fn allowed_roles(&self) -> &[MembershipPeerRole] {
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

    fn finish_accept(
        &self,
        res: Result<(MtlsServerStream, VerifiedPeer), ServiceMtlsError>,
    ) -> Result<(MtlsServerStream, VerifiedMembershipPeer), MembershipMtlsError> {
        let (stream, peer) = res.map_err(|e| map_service_error(e, &self.allowed_roles))?;
        Ok((
            stream,
            verified_peer_to_membership(peer, &self.allowed_roles)?,
        ))
    }

    /// Accepts one inbound TCP connection, completes the TLS 1.3 mTLS handshake, and verifies
    /// the peer's SPIFFE identity against trust domain, region, and `allowed_roles`.
    pub fn accept(
        &self,
    ) -> Result<(MtlsServerStream, VerifiedMembershipPeer), MembershipMtlsError> {
        self.finish_accept(self.inner.accept())
    }

    /// Performs the TLS 1.3 mTLS handshake and peer SPIFFE authorization on an already-accepted
    /// [`TcpStream`].
    pub fn accept_stream(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsServerStream, VerifiedMembershipPeer), MembershipMtlsError> {
        self.finish_accept(self.inner.accept_stream(tcp))
    }

    /// Atomically swaps the server's active leaf X.509-SVID for all future inbound connections.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), MembershipMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(MembershipMtlsError::TrustDomainMismatch {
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
    ) -> Result<SvidRotationWorker, MembershipMtlsError>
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
        initial_leaf: LeafSvid,
        clock_fn: C,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, MembershipMtlsError>
    where
        C: FnMut() -> i64 + Send + 'static,
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        spawn_scheduled_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(self.inner.resolver()),
            Some(Arc::clone(&self.clock_rotations)),
            clock_fn,
            issue_fn,
        )
    }
}

/// Client-side mTLS 1.3 connector dialing a `rvisor-infra-membership` server, backed by
/// [`ServiceMtlsConnector`].
#[derive(Clone)]
pub struct MembershipMtlsConnector {
    inner: ServiceMtlsConnector,
    trust_domain: String,
    region: String,
    rotation_schedule: LeafRotationSchedule,
}

impl fmt::Debug for MembershipMtlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MembershipMtlsConnector")
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl MembershipMtlsConnector {
    /// Creates a new outbound mTLS 1.3 connector targeting membership servers in
    /// `(trust_domain, region)`.
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Result<Self, MembershipMtlsError> {
        let trust_domain = trust_domain.into();
        let region = region.into();
        validate_non_empty_region(&region)?;
        let cfg = ServiceMtlsClientConfig::new(
            trust_domain.clone(),
            Some(region.clone()),
            vec![SvidRoleKind::Membership],
            resolver,
            trust_bundle,
        )
        .with_timeout(DEFAULT_MEMBERSHIP_MTLS_TIMEOUT);
        let inner = ServiceMtlsConnector::new(cfg)
            .map_err(|e| map_service_error(e, &[MembershipPeerRole::Membership]))?;
        Ok(Self {
            inner,
            trust_domain,
            region,
            rotation_schedule: LeafRotationSchedule::default(),
        })
    }

    /// Creates an outbound membership mTLS 1.3 connector sharing a live
    /// [`RotatingSvidStore`] and [`TrustBundleStore`] (for example managed by
    /// [`rvisor_infra_svid::PemSvidReloader`]) so hot-reloaded client leaves and trust anchors
    /// take effect immediately on all future outbound connections.
    pub fn from_rotating_stores(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Result<Self, MembershipMtlsError> {
        Self::new(trust_domain, region, resolver, trust_bundle)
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

    /// Overrides the [`LeafRotationSchedule`] used for background leaf renewal.
    pub const fn with_rotation_schedule(mut self, schedule: LeafRotationSchedule) -> Self {
        self.rotation_schedule = schedule;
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

    /// Returns the configured region.
    pub fn region(&self) -> &str {
        &self.region
    }

    fn finish_connect(
        res: Result<(MtlsClientStream, VerifiedPeer), ServiceMtlsError>,
    ) -> Result<(MtlsClientStream, VerifiedMembershipPeer), MembershipMtlsError> {
        let (stream, peer) =
            res.map_err(|e| map_service_error(e, &[MembershipPeerRole::Membership]))?;
        Ok((
            stream,
            verified_peer_to_membership(peer, &[MembershipPeerRole::Membership])?,
        ))
    }

    /// Dials `addr` over TCP, performs the TLS 1.3 mTLS handshake, and verifies that the remote
    /// server presents a canonical `Membership` SPIFFE identity matching `trust_domain` and
    /// `region`.
    pub fn connect(
        &self,
        addr: SocketAddr,
    ) -> Result<(MtlsClientStream, VerifiedMembershipPeer), MembershipMtlsError> {
        self.connect_with_server_name(addr, &self.trust_domain)
    }

    /// Dials `addr` over TCP with an explicit TLS SNI `server_name`, performs the TLS 1.3 mTLS
    /// handshake, and verifies that the remote server presents a canonical `Membership` SPIFFE
    /// identity matching `trust_domain` and `region`.
    pub fn connect_with_server_name(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, VerifiedMembershipPeer), MembershipMtlsError> {
        Self::finish_connect(
            self.inner
                .clone()
                .with_server_name(server_name)
                .connect(addr),
        )
    }

    /// Dials `addr` over TCP with an explicit TCP connect `timeout` and TLS SNI `server_name`,
    /// performs the TLS 1.3 mTLS handshake, and verifies the membership server's SPIFFE identity.
    pub fn connect_timeout_with_server_name(
        &self,
        addr: SocketAddr,
        timeout: Duration,
        server_name: &str,
    ) -> Result<(MtlsClientStream, VerifiedMembershipPeer), MembershipMtlsError> {
        Self::finish_connect(
            self.inner
                .clone()
                .with_server_name(server_name)
                .connect_timeout(addr, timeout),
        )
    }

    /// Wraps an already-connected [`TcpStream`] in TLS 1.3 mTLS and verifies the membership
    /// server's SPIFFE identity.
    pub fn wrap(
        &self,
        tcp: TcpStream,
    ) -> Result<(MtlsClientStream, VerifiedMembershipPeer), MembershipMtlsError> {
        self.wrap_with_server_name(tcp, &self.trust_domain)
    }

    /// Wraps an already-connected [`TcpStream`] in TLS 1.3 mTLS using an explicit TLS SNI
    /// `server_name` and verifies the membership server's SPIFFE identity.
    pub fn wrap_with_server_name(
        &self,
        tcp: TcpStream,
        server_name: &str,
    ) -> Result<(MtlsClientStream, VerifiedMembershipPeer), MembershipMtlsError> {
        Self::finish_connect(
            self.inner
                .clone()
                .with_server_name(server_name)
                .connect_stream(tcp),
        )
    }

    /// Atomically swaps the client's active leaf X.509-SVID for all future outbound connections.
    pub fn rotate_leaf(&self, new_leaf: &LeafSvid) -> Result<(), MembershipMtlsError> {
        if new_leaf.svid_id.trust_domain != self.trust_domain {
            return Err(MembershipMtlsError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: new_leaf.svid_id.trust_domain.clone(),
            });
        }
        self.inner
            .install_leaf(new_leaf)
            .map_err(|e| map_service_error(e, &[MembershipPeerRole::Membership]))
    }

    /// Spawns a background [`SvidRotationWorker`] renewing the client's leaf SVID into the
    /// connector's [`RotatingSvidStore`].
    pub fn spawn_rotation_worker<F>(
        &self,
        interval: Duration,
        initial_leaf: LeafSvid,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, MembershipMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        spawn_scheduled_rotation(
            interval,
            self.rotation_schedule,
            initial_leaf,
            Arc::clone(self.inner.resolver()),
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
) -> Result<SvidRotationWorker, MembershipMtlsError>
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

pub(crate) fn verify_membership_peer(
    peer: &SvidId,
    expected_trust_domain: &str,
    expected_region: &str,
    allowed_roles: &[MembershipPeerRole],
) -> Result<VerifiedMembershipPeer, MembershipMtlsError> {
    validate_non_empty_region(expected_region)?;
    if peer.trust_domain != expected_trust_domain {
        return Err(MembershipMtlsError::TrustDomainMismatch {
            expected: expected_trust_domain.to_owned(),
            actual: peer.trust_domain.clone(),
        });
    }
    let verified = VerifiedPeer::from_svid(peer.clone()).map_err(|err| match err {
        ServiceMtlsError::InvalidPeerRole(source) => MembershipMtlsError::InvalidPeerRole {
            spiffe_uri: peer.to_spiffe_uri(),
            source,
        },
        other => map_service_error(other, allowed_roles),
    })?;
    if verified.region != expected_region {
        return Err(MembershipMtlsError::RegionMismatch {
            expected: expected_region.to_owned(),
            actual: verified.region,
        });
    }
    verified_peer_to_membership(verified, allowed_roles)
}

#[cfg(test)]
#[path = "mtls_test.rs"]
mod tests;
