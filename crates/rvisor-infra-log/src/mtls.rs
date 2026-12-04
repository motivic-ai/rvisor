//! Mutual TLS 1.3 transport and SPIFFE peer authorization for `rvisor-infra-log`.
//!
//! Wraps [`rvisor_infra_svid::service`] (`ServiceMtlsListener`, `ServiceMtlsConnector`,
//! `ServiceMtlsServerConfig`, `ServiceMtlsClientConfig`, `VerifiedPeer`) with log-specific
//! SPIFFE identity verification:
//! - Enforces trust domain, fail-closed non-empty region, and allowed [`LogPeerRole`] sets
//!   at the TLS 1.3 handshake via [`PeerPolicy::roles_in_region`].
//! - Performs post-handshake peer validation to extract typed [`VerifiedLogPeer`] metadata
//!   and enforce exact shard matching for `Log` peers when `expected_shard` is configured
//!   (preventing cross-shard Raft replication spoofing).
//! - Supports zero-downtime Loop 2 leaf SVID rotation via [`RotatingSvidStore`] and
//!   [`SvidRotationWorker`] with custom [`LeafRotationSchedule`] without restarting listeners
//!   or dropping open streams.

use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_infra_svid::service::{
    ServiceMtlsClientConfig, ServiceMtlsConnector, ServiceMtlsError, ServiceMtlsListener,
    ServiceMtlsServerConfig, VerifiedPeer,
};
use rvisor_infra_svid::{
    LeafRotationSchedule, LeafSvid, MtlsClientStream, MtlsServerStream, MtlsTransportError,
    PeerPolicy, RotatingSvidStore, SvidError, SvidId, SvidRole, SvidRoleKind, SvidRotationWorker,
    TrustBundleStore, now_unix_secs,
};

/// Default timeout applied during synchronous TLS 1.3 mTLS handshakes.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Canonical TLS SNI server name used when connecting to a `rvisor-infra-log` server by IP address.
pub const DEFAULT_LOG_TLS_SERVER_NAME: &str = "log.rvisor.internal";

/// Authorized peer roles that may connect to a log shard listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogPeerRole {
    /// Replicated log peer (`region/<r>/log/<shard>/<node>`).
    Log,
    /// Control-plane scheduler (`region/<r>/scheduler/<id>`).
    Scheduler,
    /// Control-plane API server (`region/<r>/api/<id>`).
    Api,
    /// Control-plane autoscaler (`region/<r>/autoscaler/<id>`).
    Autoscaler,
    /// Control-plane membership node (`region/<r>/membership/<node>`).
    Membership,
    /// Regional worker node (`region/<r>/worker/<id>`).
    Worker,
}

impl LogPeerRole {
    /// Returns all peer roles permitted to talk to a log shard (control plane + workers).
    pub fn all() -> Vec<Self> {
        vec![
            Self::Log,
            Self::Scheduler,
            Self::Api,
            Self::Autoscaler,
            Self::Membership,
            Self::Worker,
        ]
    }

    /// Returns control-plane peer roles only (excludes workers).
    pub fn control_plane() -> Vec<Self> {
        vec![
            Self::Log,
            Self::Scheduler,
            Self::Api,
            Self::Autoscaler,
            Self::Membership,
        ]
    }

    /// Returns only Raft replication peer roles (`Log`).
    pub fn raft_peers_only() -> Vec<Self> {
        vec![Self::Log]
    }

    /// Converts this log peer role into the corresponding [`SvidRoleKind`].
    pub const fn to_svid_role_kind(self) -> SvidRoleKind {
        match self {
            Self::Log => SvidRoleKind::Log,
            Self::Scheduler => SvidRoleKind::Scheduler,
            Self::Api => SvidRoleKind::Api,
            Self::Autoscaler => SvidRoleKind::Autoscaler,
            Self::Membership => SvidRoleKind::Membership,
            Self::Worker => SvidRoleKind::Worker,
        }
    }

    /// Converts an [`SvidRoleKind`] into a [`LogPeerRole`], returning `None` for roles
    /// that are never valid log peers (such as `Switch` or `Edge`).
    pub const fn from_svid_role_kind(kind: SvidRoleKind) -> Option<Self> {
        match kind {
            SvidRoleKind::Log => Some(Self::Log),
            SvidRoleKind::Scheduler => Some(Self::Scheduler),
            SvidRoleKind::Api => Some(Self::Api),
            SvidRoleKind::Autoscaler => Some(Self::Autoscaler),
            SvidRoleKind::Membership => Some(Self::Membership),
            SvidRoleKind::Worker => Some(Self::Worker),
            SvidRoleKind::Switch | SvidRoleKind::Edge => None,
        }
    }
}

impl fmt::Display for LogPeerRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Log => f.write_str("log"),
            Self::Scheduler => f.write_str("scheduler"),
            Self::Api => f.write_str("api"),
            Self::Autoscaler => f.write_str("autoscaler"),
            Self::Membership => f.write_str("membership"),
            Self::Worker => f.write_str("worker"),
        }
    }
}

/// Errors returned by [`LogMtlsListener`], [`LogMtlsConnector`], and [`verify_log_peer`].
#[derive(Debug)]
pub enum LogMtlsError {
    /// Underlying TCP or OS I/O error.
    Io(io::Error),
    /// SPIFFE identity, certificate, or TLS configuration error.
    Svid(SvidError),
    /// Lower-level mTLS 1.3 handshake or transport error.
    Transport(MtlsTransportError),
    /// Authenticated peer belongs to a different SPIFFE trust domain.
    TrustDomainMismatch {
        /// Expected SPIFFE trust domain.
        expected: String,
        /// Actual SPIFFE trust domain presented by the peer.
        actual: String,
    },
    /// Authenticated peer belongs to a different region.
    RegionMismatch {
        /// Expected region name.
        expected: String,
        /// Actual region encoded in the peer's SPIFFE path.
        actual: String,
    },
    /// Authenticated `Log` peer belongs to a different shard than configured.
    ShardMismatch {
        /// Expected log shard identifier.
        expected: String,
        /// Actual shard identifier encoded in the peer's SPIFFE path.
        actual: String,
    },
    /// Peer SPIFFE path could not be parsed into a valid [`LogPeerRole`].
    InvalidPeerRole {
        /// Peer SPIFFE URI.
        spiffe_uri: String,
        /// Diagnostic reason.
        reason: String,
    },
    /// Peer role is a valid [`LogPeerRole`] but is not in the configured allowlist.
    UnauthorizedRole {
        /// Peer SPIFFE URI.
        spiffe_uri: String,
        /// Peer's parsed role.
        role: LogPeerRole,
    },
    /// Listener configuration specified an empty `allowed_roles` list.
    EmptyAllowedRoles,
}

impl fmt::Display for LogMtlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "log mTLS I/O error: {err}"),
            Self::Svid(err) => write!(f, "log mTLS SVID error: {err}"),
            Self::Transport(err) => write!(f, "log mTLS transport error: {err}"),
            Self::TrustDomainMismatch { expected, actual } => write!(
                f,
                "log mTLS trust domain mismatch: expected {expected:?}, got {actual:?}"
            ),
            Self::RegionMismatch { expected, actual } => write!(
                f,
                "log mTLS region mismatch: expected {expected:?}, got {actual:?}"
            ),
            Self::ShardMismatch { expected, actual } => write!(
                f,
                "log mTLS shard mismatch: expected {expected:?}, got {actual:?}"
            ),
            Self::InvalidPeerRole { spiffe_uri, reason } => {
                write!(f, "invalid log peer role for {spiffe_uri}: {reason}")
            }
            Self::UnauthorizedRole { spiffe_uri, role } => {
                write!(f, "unauthorized log peer role {role} for {spiffe_uri}")
            }
            Self::EmptyAllowedRoles => {
                write!(
                    f,
                    "log mTLS configuration must specify at least one allowed role"
                )
            }
        }
    }
}

impl std::error::Error for LogMtlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Svid(err) => Some(err),
            Self::Transport(err) => Some(err),
            Self::TrustDomainMismatch { .. }
            | Self::RegionMismatch { .. }
            | Self::ShardMismatch { .. }
            | Self::InvalidPeerRole { .. }
            | Self::UnauthorizedRole { .. }
            | Self::EmptyAllowedRoles => None,
        }
    }
}

impl From<io::Error> for LogMtlsError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<SvidError> for LogMtlsError {
    fn from(err: SvidError) -> Self {
        Self::Svid(err)
    }
}

impl From<MtlsTransportError> for LogMtlsError {
    fn from(err: MtlsTransportError) -> Self {
        Self::Transport(err)
    }
}

/// Verified identity metadata extracted from an authenticated mTLS peer's X.509-SVID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedLogPeer {
    /// Parsed SPIFFE identity.
    pub spiffe_id: SvidId,
    /// Canonical `spiffe://<trust_domain>/<path>` URI.
    pub spiffe_uri: String,
    /// Authorized role of the peer.
    pub role: LogPeerRole,
    /// Workload or node identifier from the SPIFFE path (`node` for `Log`/`Membership`,
    /// `id` for `Scheduler`/`Api`/`Autoscaler`/`Worker`).
    pub peer_id: String,
    /// Log shard identifier, populated when `role == LogPeerRole::Log`.
    pub shard: Option<String>,
    /// Region from the SPIFFE path.
    pub region: String,
    /// SPIFFE trust domain.
    pub trust_domain: String,
}

fn require_non_empty_region(region: &str) -> Result<(), LogMtlsError> {
    if region.is_empty() {
        return Err(LogMtlsError::Svid(SvidError::TlsConfig(
            "log mTLS region must not be empty".to_owned(),
        )));
    }
    Ok(())
}

fn shard_validator(
    expected_shard: String,
) -> impl Fn(&VerifiedPeer) -> Result<(), String> + Send + Sync + 'static {
    move |peer: &VerifiedPeer| {
        if peer.role_kind == SvidRoleKind::Log {
            let actual = peer.shard().unwrap_or("");
            if actual != expected_shard {
                return Err(actual.to_owned());
            }
        }
        Ok(())
    }
}

fn verified_log_peer_from_service(peer: VerifiedPeer) -> Result<VerifiedLogPeer, LogMtlsError> {
    let Some(role) = LogPeerRole::from_svid_role_kind(peer.role_kind) else {
        return Err(LogMtlsError::InvalidPeerRole {
            spiffe_uri: peer.spiffe_uri,
            reason: format!("role {:?} is not permitted for log peers", peer.role_kind),
        });
    };
    let shard = peer.shard().map(str::to_owned);
    let trust_domain = peer.spiffe_id.trust_domain.clone();
    Ok(VerifiedLogPeer {
        spiffe_id: peer.spiffe_id,
        spiffe_uri: peer.spiffe_uri,
        role,
        peer_id: peer.peer_id,
        shard,
        region: peer.region,
        trust_domain,
    })
}

fn map_service_error(err: ServiceMtlsError, expected_shard: Option<&str>) -> LogMtlsError {
    match err {
        ServiceMtlsError::Io(e) => LogMtlsError::Io(e),
        ServiceMtlsError::Svid(e) => LogMtlsError::Svid(e),
        ServiceMtlsError::Transport(e) => LogMtlsError::Transport(e),
        ServiceMtlsError::Pem(e) => LogMtlsError::Io(io::Error::other(e.to_string())),
        ServiceMtlsError::TrustDomainMismatch { expected, actual } => {
            LogMtlsError::TrustDomainMismatch { expected, actual }
        }
        ServiceMtlsError::RegionMismatch { expected, actual } => {
            LogMtlsError::RegionMismatch { expected, actual }
        }
        ServiceMtlsError::InvalidPeerRole(e) => LogMtlsError::InvalidPeerRole {
            spiffe_uri: String::new(),
            reason: e.to_string(),
        },
        ServiceMtlsError::UnauthorizedRole { peer, role } => {
            match LogPeerRole::from_svid_role_kind(role) {
                Some(role) => LogMtlsError::UnauthorizedRole {
                    spiffe_uri: peer,
                    role,
                },
                None => LogMtlsError::InvalidPeerRole {
                    spiffe_uri: peer,
                    reason: format!("role {role:?} is not permitted for log peers"),
                },
            }
        }
        ServiceMtlsError::PeerRejected(actual) => LogMtlsError::ShardMismatch {
            expected: expected_shard.unwrap_or_default().to_owned(),
            actual,
        },
        ServiceMtlsError::EmptyAllowedRoles => LogMtlsError::EmptyAllowedRoles,
    }
}

/// Validates an authenticated peer's [`SvidId`] against the expected trust domain,
/// region, optional shard constraint (for `Log` peers), and allowed role list.
pub fn verify_log_peer(
    svid: &SvidId,
    expected_trust_domain: &str,
    expected_region: &str,
    expected_shard: Option<&str>,
    allowed_roles: &[LogPeerRole],
) -> Result<VerifiedLogPeer, LogMtlsError> {
    if allowed_roles.is_empty() {
        return Err(LogMtlsError::EmptyAllowedRoles);
    }

    if svid.trust_domain != expected_trust_domain {
        return Err(LogMtlsError::TrustDomainMismatch {
            expected: expected_trust_domain.to_owned(),
            actual: svid.trust_domain.clone(),
        });
    }

    let spiffe_uri = svid.to_spiffe_uri();
    let svid_role = svid.role().map_err(|err| LogMtlsError::InvalidPeerRole {
        spiffe_uri: spiffe_uri.clone(),
        reason: err.to_string(),
    })?;

    let (role, region, peer_id, shard) = match svid_role {
        SvidRole::Log {
            region,
            shard,
            node,
        } => (LogPeerRole::Log, region, node, Some(shard)),
        SvidRole::Scheduler { region, id } => (LogPeerRole::Scheduler, region, id, None),
        SvidRole::Api { region, id } => (LogPeerRole::Api, region, id, None),
        SvidRole::Autoscaler { region, id } => (LogPeerRole::Autoscaler, region, id, None),
        SvidRole::Membership { region, node } => (LogPeerRole::Membership, region, node, None),
        SvidRole::Worker { region, id } => (LogPeerRole::Worker, region, id, None),
        other => {
            return Err(LogMtlsError::InvalidPeerRole {
                spiffe_uri,
                reason: format!("role {:?} is not permitted for log peers", other.kind()),
            });
        }
    };

    if region != expected_region {
        return Err(LogMtlsError::RegionMismatch {
            expected: expected_region.to_owned(),
            actual: region,
        });
    }

    if !allowed_roles.contains(&role) {
        return Err(LogMtlsError::UnauthorizedRole { spiffe_uri, role });
    }

    if role == LogPeerRole::Log
        && let Some(required_shard) = expected_shard
    {
        let actual_shard = shard.as_deref().unwrap_or("");
        if actual_shard != required_shard {
            return Err(LogMtlsError::ShardMismatch {
                expected: required_shard.to_owned(),
                actual: actual_shard.to_owned(),
            });
        }
    }

    Ok(VerifiedLogPeer {
        spiffe_id: svid.clone(),
        spiffe_uri,
        role,
        peer_id,
        shard,
        region,
        trust_domain: svid.trust_domain.clone(),
    })
}

/// Configuration for [`LogMtlsListener`].
#[derive(Debug, Clone)]
pub struct LogMtlsConfig {
    /// Expected SPIFFE trust domain for all connecting peers.
    pub trust_domain: String,
    /// Expected region for all connecting peers (must be non-empty).
    pub region: String,
    /// Optional shard constraint: when `Some(s)`, any connecting `Log` peer MUST
    /// belong to shard `s` (preventing cross-shard Raft replication spoofing).
    pub expected_shard: Option<String>,
    /// Peer roles allowed to connect to this listener.
    pub allowed_roles: Vec<LogPeerRole>,
    /// Hot-swappable local leaf SVID resolver.
    pub resolver: Arc<RotatingSvidStore>,
    /// Live trust bundle store used to verify peer X.509-SVID chains.
    pub trust_bundle: TrustBundleStore,
    /// Timeout applied during each TLS 1.3 handshake.
    pub handshake_timeout: Duration,
    /// Renewal schedule used by background leaf rotation workers.
    pub rotation_schedule: LeafRotationSchedule,
}

impl LogMtlsConfig {
    /// Creates a new configuration allowing all [`LogPeerRole::all`] roles in
    /// `(trust_domain, region)` with default handshake timeout and rotation schedule.
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self::from_rotating_stores(trust_domain, region, resolver, trust_bundle)
    }

    /// Creates a new configuration backed by shared rotating SVID and trust-bundle stores
    /// (for example, the stores owned by [`rvisor_infra_svid::PemSvidReloader`]).
    pub fn from_rotating_stores(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            region: region.into(),
            expected_shard: None,
            allowed_roles: LogPeerRole::all(),
            resolver,
            trust_bundle,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            rotation_schedule: LeafRotationSchedule::default(),
        }
    }

    /// Requires any connecting `Log` peer to belong to `shard`.
    pub fn with_expected_shard(mut self, shard: impl Into<String>) -> Self {
        self.expected_shard = Some(shard.into());
        self
    }

    /// Sets the list of allowed [`LogPeerRole`]s.
    pub fn with_allowed_roles(mut self, allowed_roles: Vec<LogPeerRole>) -> Self {
        self.allowed_roles = allowed_roles;
        self
    }

    /// Sets the TLS 1.3 handshake timeout.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Sets the [`LeafRotationSchedule`] used when spawning rotation workers.
    pub fn with_rotation_schedule(mut self, schedule: LeafRotationSchedule) -> Self {
        self.rotation_schedule = schedule;
        self
    }

    /// Builds the TLS-level [`PeerPolicy`] enforced during client certificate verification.
    pub fn peer_policy(&self) -> Result<PeerPolicy, LogMtlsError> {
        if self.allowed_roles.is_empty() {
            return Err(LogMtlsError::EmptyAllowedRoles);
        }
        require_non_empty_region(&self.region)?;
        Ok(PeerPolicy::roles_in_region(
            &self.trust_domain,
            &self.region,
            self.allowed_roles.iter().map(|r| r.to_svid_role_kind()),
        ))
    }
}

/// Server-side mTLS 1.3 TCP listener for `rvisor-infra-log`.
///
/// Backed by [`ServiceMtlsListener`]: enforces [`PeerPolicy::roles_in_region`] during the
/// TLS 1.3 handshake, validates shard isolation for `Log` peers post-handshake, and produces
/// [`VerifiedLogPeer`] metadata.
pub struct LogMtlsListener {
    tcp_listener: TcpListener,
    inner: ServiceMtlsListener,
    config: LogMtlsConfig,
    extra_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for LogMtlsListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogMtlsListener")
            .field("local_addr", &self.tcp_listener.local_addr().ok())
            .field("trust_domain", &self.config.trust_domain)
            .field("region", &self.config.region)
            .field("expected_shard", &self.config.expected_shard)
            .field("allowed_roles", &self.config.allowed_roles)
            .field("leaf_rotations", &self.leaf_rotations())
            .finish()
    }
}

impl LogMtlsListener {
    /// Binds a new TCP listener on `addr` and wraps it with mTLS 1.3 verification.
    pub fn bind(addr: impl ToSocketAddrs, config: LogMtlsConfig) -> Result<Self, LogMtlsError> {
        let listener = TcpListener::bind(addr)?;
        Self::from_tcp_listener(listener, config)
    }

    /// Wraps an already-bound [`TcpListener`] with mTLS 1.3 verification.
    pub fn from_tcp_listener(
        listener: TcpListener,
        config: LogMtlsConfig,
    ) -> Result<Self, LogMtlsError> {
        if config.allowed_roles.is_empty() {
            return Err(LogMtlsError::EmptyAllowedRoles);
        }
        // Fail closed: ServiceMtlsListener treats empty region as wildcard, which log mTLS forbids.
        require_non_empty_region(&config.region)?;

        let tcp_listener = listener.try_clone()?;
        let allowed_roles: Vec<SvidRoleKind> = config
            .allowed_roles
            .iter()
            .map(|r| r.to_svid_role_kind())
            .collect();
        let mut service_cfg = ServiceMtlsServerConfig::new(
            config.trust_domain.clone(),
            config.region.clone(),
            allowed_roles,
            Arc::clone(&config.resolver),
            config.trust_bundle.clone(),
        )
        .with_handshake_timeout(Some(config.handshake_timeout))
        .with_rotation_schedule(config.rotation_schedule);
        if let Some(ref shard) = config.expected_shard {
            service_cfg = service_cfg.with_peer_validator(shard_validator(shard.clone()));
        }

        let inner = ServiceMtlsListener::from_listener(listener, service_cfg)
            .map_err(|err| map_service_error(err, config.expected_shard.as_deref()))?;
        Ok(Self {
            tcp_listener,
            inner,
            config,
            extra_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Returns the bound local socket address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    /// Returns a shared reference to the underlying [`TcpListener`].
    pub fn tcp_listener(&self) -> &TcpListener {
        &self.tcp_listener
    }

    /// Returns a shared reference to the listener's [`LogMtlsConfig`].
    pub fn config(&self) -> &LogMtlsConfig {
        &self.config
    }

    /// Returns the hot-swappable leaf SVID resolver backing this listener.
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        self.inner.resolver()
    }

    /// Returns the live trust bundle store backing this listener.
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        self.inner.trust_bundle()
    }

    /// Accepts a single incoming TCP connection, performs the mTLS 1.3 handshake,
    /// verifies the peer identity (including shard match for `Log` peers), and returns
    /// the authenticated stream, peer metadata, and remote socket address.
    pub fn accept(&self) -> Result<(MtlsServerStream, VerifiedLogPeer, SocketAddr), LogMtlsError> {
        let (tcp, addr) = self.tcp_listener.accept()?;
        let (stream, peer) = self.accept_stream(tcp)?;
        Ok((stream, peer, addr))
    }

    /// Performs the mTLS 1.3 handshake and peer authorization on an already-accepted
    /// [`TcpStream`].
    pub fn accept_stream(
        &self,
        stream: TcpStream,
    ) -> Result<(MtlsServerStream, VerifiedLogPeer), LogMtlsError> {
        let (tls, peer) = self
            .inner
            .accept_stream(stream)
            .map_err(|err| map_service_error(err, self.config.expected_shard.as_deref()))?;
        let verified = verified_log_peer_from_service(peer)?;
        Ok((tls, verified))
    }

    /// Atomically installs a newly issued leaf SVID for all subsequent handshakes
    /// without interrupting existing connections.
    pub fn rotate_leaf(&self, next_leaf: &LeafSvid) -> Result<(), LogMtlsError> {
        self.inner
            .install_leaf(next_leaf)
            .map_err(|err| map_service_error(err, self.config.expected_shard.as_deref()))
    }

    /// Returns the number of successful leaf SVID rotations performed on this listener.
    pub fn leaf_rotations(&self) -> u64 {
        self.inner.leaf_rotations() + self.extra_rotations.load(Ordering::Acquire)
    }

    /// Spawns a background [`SvidRotationWorker`] using wall-clock UTC time
    /// ([`now_unix_secs`]) and this listener's [`LeafRotationSchedule`].
    pub fn spawn_rotation_worker<F>(
        &self,
        initial_leaf: LeafSvid,
        check_interval: Duration,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, LogMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        self.inner
            .spawn_rotation_worker(initial_leaf, check_interval, issue_fn)
            .map_err(LogMtlsError::Io)
    }

    /// Spawns a background [`SvidRotationWorker`] using a custom `clock` closure
    /// (useful for deterministic testing) and this listener's [`LeafRotationSchedule`].
    pub fn spawn_rotation_worker_with_clock<C, F>(
        &self,
        initial_leaf: LeafSvid,
        check_interval: Duration,
        clock: C,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, LogMtlsError>
    where
        C: FnMut() -> i64 + Send + 'static,
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        spawn_leaf_rotation_worker(
            self.config.rotation_schedule,
            Arc::clone(self.inner.resolver()),
            Arc::clone(&self.extra_rotations),
            initial_leaf,
            check_interval,
            clock,
            issue_fn,
        )
    }
}

/// Outbound mTLS 1.3 TCP connector targeting a `rvisor-infra-log` server.
///
/// Backed by [`ServiceMtlsConnector`]: enforces that the remote server presents a valid
/// `SvidRole::Log` X.509-SVID in the configured `(trust_domain, region)` and, when
/// `expected_shard` is `Some`, matching that exact shard before returning
/// `(MtlsClientStream, VerifiedLogPeer)`.
#[derive(Clone)]
pub struct LogMtlsConnector {
    inner: ServiceMtlsConnector,
    trust_domain: String,
    region: String,
    expected_shard: Option<String>,
    connect_timeout: Duration,
    handshake_timeout: Duration,
    rotation_schedule: LeafRotationSchedule,
    extra_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for LogMtlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogMtlsConnector")
            .field("trust_domain", &self.trust_domain)
            .field("region", &self.region)
            .field("expected_shard", &self.expected_shard)
            .field("leaf_rotations", &self.leaf_rotations())
            .finish()
    }
}

impl LogMtlsConnector {
    /// Creates a new outbound connector targeting a `Log` server in `(trust_domain, region)`
    /// with optional exact `expected_shard` enforcement.
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        expected_shard: Option<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Result<Self, LogMtlsError> {
        Self::from_rotating_stores(trust_domain, region, expected_shard, resolver, trust_bundle)
    }

    /// Creates a new outbound connector backed by shared rotating SVID and trust-bundle stores
    /// (for example, the stores owned by [`rvisor_infra_svid::PemSvidReloader`]).
    pub fn from_rotating_stores(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        expected_shard: Option<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Result<Self, LogMtlsError> {
        let trust_domain = trust_domain.into();
        let region = region.into();
        require_non_empty_region(&region)?;

        let mut client_cfg = ServiceMtlsClientConfig::new(
            trust_domain.clone(),
            Some(region.clone()),
            vec![SvidRoleKind::Log],
            resolver,
            trust_bundle,
        )
        .with_timeout(DEFAULT_HANDSHAKE_TIMEOUT);
        if let Some(ref shard) = expected_shard {
            client_cfg = client_cfg.with_peer_validator(shard_validator(shard.clone()));
        }

        let inner = ServiceMtlsConnector::new(client_cfg)
            .map_err(|err| map_service_error(err, expected_shard.as_deref()))?;
        Ok(Self {
            inner,
            trust_domain,
            region,
            expected_shard,
            connect_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            rotation_schedule: LeafRotationSchedule::default(),
            extra_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Configures the TCP connect timeout used by [`Self::connect`].
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Configures the TLS 1.3 handshake timeout.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self.inner = self.inner.with_timeout(timeout);
        self
    }

    /// Configures the [`LeafRotationSchedule`] used by rotation workers.
    pub fn with_rotation_schedule(mut self, schedule: LeafRotationSchedule) -> Self {
        self.rotation_schedule = schedule;
        self
    }

    /// Returns the expected SPIFFE trust domain of target log servers.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Returns the expected region of target log servers.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Returns the optional required shard of target log servers.
    pub fn expected_shard(&self) -> Option<&str> {
        self.expected_shard.as_deref()
    }

    /// Returns the hot-swappable leaf SVID resolver backing this connector.
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        self.inner.resolver()
    }

    /// Returns the live trust bundle store backing this connector.
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        self.inner.trust_bundle()
    }

    /// Connects to `addr` over TCP, performs the mTLS 1.3 handshake using the configured
    /// trust domain as SNI, and verifies that the server presents a `Log` SVID matching
    /// `(trust_domain, region, expected_shard)`.
    pub fn connect(
        &self,
        addr: SocketAddr,
    ) -> Result<(MtlsClientStream, VerifiedLogPeer), LogMtlsError> {
        self.connect_with_server_name(addr, &self.trust_domain)
    }

    /// Connects to `addr` over TCP, performs the mTLS 1.3 handshake using `server_name` for
    /// SNI (e.g. [`DEFAULT_LOG_TLS_SERVER_NAME`]), and verifies that the server presents a
    /// `Log` SVID matching `(trust_domain, region, expected_shard)`.
    pub fn connect_with_server_name(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<(MtlsClientStream, VerifiedLogPeer), LogMtlsError> {
        let tcp = TcpStream::connect_timeout(&addr, self.connect_timeout)?;
        self.wrap_with_server_name(tcp, server_name)
    }

    /// Wraps an already-connected [`TcpStream`] in a TLS 1.3 mTLS handshake using the
    /// configured trust domain as SNI, and verifies that the server presents a `Log` SVID
    /// matching `(trust_domain, region, expected_shard)`.
    pub fn wrap(
        &self,
        stream: TcpStream,
    ) -> Result<(MtlsClientStream, VerifiedLogPeer), LogMtlsError> {
        self.wrap_with_server_name(stream, &self.trust_domain)
    }

    /// Wraps an already-connected [`TcpStream`] in a TLS 1.3 mTLS handshake using
    /// `server_name` for SNI, and verifies that the server presents a `Log` SVID matching
    /// `(trust_domain, region, expected_shard)`.
    pub fn wrap_with_server_name(
        &self,
        stream: TcpStream,
        server_name: &str,
    ) -> Result<(MtlsClientStream, VerifiedLogPeer), LogMtlsError> {
        let (tls, peer) = self
            .inner
            .clone()
            .with_server_name(server_name)
            .with_timeout(self.handshake_timeout)
            .connect_stream(stream)
            .map_err(|err| map_service_error(err, self.expected_shard.as_deref()))?;
        let verified = verified_log_peer_from_service(peer)?;
        Ok((tls, verified))
    }

    /// Atomically installs a newly issued leaf SVID for all subsequent outbound handshakes
    /// without interrupting existing connections.
    pub fn rotate_leaf(&self, next_leaf: &LeafSvid) -> Result<(), LogMtlsError> {
        self.inner
            .install_leaf(next_leaf)
            .map_err(|err| map_service_error(err, self.expected_shard.as_deref()))
    }

    /// Returns the number of successful leaf SVID rotations performed on this connector.
    pub fn leaf_rotations(&self) -> u64 {
        self.inner.leaf_rotations() + self.extra_rotations.load(Ordering::Acquire)
    }

    /// Spawns a background [`SvidRotationWorker`] using wall-clock UTC time
    /// ([`now_unix_secs`]) and this connector's [`LeafRotationSchedule`].
    pub fn spawn_rotation_worker<F>(
        &self,
        initial_leaf: LeafSvid,
        check_interval: Duration,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, LogMtlsError>
    where
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        self.spawn_rotation_worker_with_clock(initial_leaf, check_interval, now_unix_secs, issue_fn)
    }

    /// Spawns a background [`SvidRotationWorker`] using a custom `clock` closure
    /// (useful for deterministic testing) and this connector's [`LeafRotationSchedule`].
    pub fn spawn_rotation_worker_with_clock<C, F>(
        &self,
        initial_leaf: LeafSvid,
        check_interval: Duration,
        clock: C,
        issue_fn: F,
    ) -> Result<SvidRotationWorker, LogMtlsError>
    where
        C: FnMut() -> i64 + Send + 'static,
        F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
    {
        spawn_leaf_rotation_worker(
            self.rotation_schedule,
            Arc::clone(self.inner.resolver()),
            Arc::clone(&self.extra_rotations),
            initial_leaf,
            check_interval,
            clock,
            issue_fn,
        )
    }
}

fn spawn_leaf_rotation_worker<C, F>(
    schedule: LeafRotationSchedule,
    resolver: Arc<RotatingSvidStore>,
    leaf_rotations: Arc<AtomicU64>,
    mut current_leaf: LeafSvid,
    check_interval: Duration,
    mut clock: C,
    mut issue_fn: F,
) -> Result<SvidRotationWorker, LogMtlsError>
where
    C: FnMut() -> i64 + Send + 'static,
    F: FnMut(i64) -> Result<LeafSvid, SvidError> + Send + 'static,
{
    let worker = SvidRotationWorker::spawn(check_interval, move || {
        let now = clock();
        if let Ok(true) =
            schedule.maybe_rotate_leaf(&mut current_leaf, &resolver, now, &mut issue_fn)
        {
            leaf_rotations.fetch_add(1, Ordering::AcqRel);
        }
    })?;
    Ok(worker)
}
