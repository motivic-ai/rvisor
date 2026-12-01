//! Mutual TLS 1.3 transport and SPIFFE peer authorization for `rvisor-infra-log`.
//!
//! Wraps [`rvisor_infra_svid::transport`] (`MtlsTcpAcceptor`, `MtlsTcpConnector`,
//! `LeafRotationSchedule`, `SvidRotationWorker`) with log-specific SPIFFE identity
//! verification:
//! - Enforces trust domain, region, and allowed [`LogPeerRole`] sets at the TLS 1.3
//!   handshake via [`PeerPolicy::roles_in_region`].
//! - Performs post-handshake [`verify_log_peer`] validation to extract typed
//!   [`VerifiedLogPeer`] metadata and enforce exact shard matching for `Log` peers
//!   when `expected_shard` is configured (preventing cross-shard Raft replication
//!   spoofing).
//! - Supports zero-downtime Loop 2 leaf SVID rotation via [`RotatingSvidStore`] and
//!   [`SvidRotationWorker`] without restarting listeners or dropping open streams.

use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_infra_svid::{
    LeafRotationSchedule, LeafSvid, MtlsClientStream, MtlsServerStream, MtlsTcpAcceptor,
    MtlsTcpConnector, MtlsTransportError, PeerPolicy, RotatingSvidStore, SvidError, SvidId,
    SvidRole, SvidRoleKind, SvidRotationWorker, TrustBundleStore, build_mtls_client_config,
    build_mtls_server_config, now_unix_secs,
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
    /// Expected region for all connecting peers.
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
        Ok(PeerPolicy::roles_in_region(
            &self.trust_domain,
            &self.region,
            self.allowed_roles.iter().map(|r| r.to_svid_role_kind()),
        ))
    }
}

/// Server-side mTLS 1.3 TCP listener for `rvisor-infra-log`.
///
/// Enforces [`PeerPolicy::roles_in_region`] during the TLS 1.3 handshake and runs
/// [`verify_log_peer`] post-handshake to enforce shard isolation for `Log` peers
/// and produce [`VerifiedLogPeer`] metadata.
pub struct LogMtlsListener {
    listener: TcpListener,
    acceptor: MtlsTcpAcceptor,
    config: LogMtlsConfig,
    leaf_rotations: Arc<AtomicU64>,
}

impl fmt::Debug for LogMtlsListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogMtlsListener")
            .field("local_addr", &self.listener.local_addr().ok())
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
        let policy = config.peer_policy()?;
        let server_cfg = build_mtls_server_config(
            Arc::clone(&config.resolver),
            config.trust_bundle.clone(),
            policy,
        )?;
        let acceptor =
            MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(config.handshake_timeout);
        Ok(Self {
            listener,
            acceptor,
            config,
            leaf_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Returns the bound local socket address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Returns a shared reference to the underlying [`TcpListener`].
    pub fn tcp_listener(&self) -> &TcpListener {
        &self.listener
    }

    /// Returns a shared reference to the listener's [`LogMtlsConfig`].
    pub fn config(&self) -> &LogMtlsConfig {
        &self.config
    }

    /// Returns the hot-swappable leaf SVID resolver backing this listener.
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        &self.config.resolver
    }

    /// Returns the live trust bundle store backing this listener.
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        &self.config.trust_bundle
    }

    /// Accepts a single incoming TCP connection, performs the mTLS 1.3 handshake,
    /// verifies the peer identity (including shard match for `Log` peers), and returns
    /// the authenticated stream, peer metadata, and remote socket address.
    pub fn accept(&self) -> Result<(MtlsServerStream, VerifiedLogPeer, SocketAddr), LogMtlsError> {
        let (tcp, addr) = self.listener.accept()?;
        let (stream, peer) = self.accept_stream(tcp)?;
        Ok((stream, peer, addr))
    }

    /// Performs the mTLS 1.3 handshake and [`verify_log_peer`] check on an
    /// already-accepted [`TcpStream`].
    pub fn accept_stream(
        &self,
        stream: TcpStream,
    ) -> Result<(MtlsServerStream, VerifiedLogPeer), LogMtlsError> {
        let tls = self.acceptor.accept(stream)?;
        let verified = verify_log_peer(
            tls.peer_svid(),
            &self.config.trust_domain,
            &self.config.region,
            self.config.expected_shard.as_deref(),
            &self.config.allowed_roles,
        )?;
        Ok((tls, verified))
    }

    /// Atomically installs a newly issued leaf SVID for all subsequent handshakes
    /// without interrupting existing connections.
    pub fn rotate_leaf(&self, next_leaf: &LeafSvid) -> Result<(), LogMtlsError> {
        self.config.resolver.update(next_leaf)?;
        self.leaf_rotations.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Returns the number of successful leaf SVID rotations performed on this listener.
    pub fn leaf_rotations(&self) -> u64 {
        self.leaf_rotations.load(Ordering::Acquire)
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
        self.spawn_rotation_worker_with_clock(initial_leaf, check_interval, now_unix_secs, issue_fn)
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
            Arc::clone(&self.config.resolver),
            Arc::clone(&self.leaf_rotations),
            initial_leaf,
            check_interval,
            clock,
            issue_fn,
        )
    }
}

/// Outbound mTLS 1.3 TCP connector targeting a `rvisor-infra-log` server.
///
/// Enforces that the remote server presents a valid `SvidRole::Log` X.509-SVID in the
/// configured `(trust_domain, region)` and, when `expected_shard` is `Some`, matching
/// that exact shard before returning `(MtlsClientStream, VerifiedLogPeer)`.
#[derive(Clone)]
pub struct LogMtlsConnector {
    connector: MtlsTcpConnector,
    trust_domain: String,
    region: String,
    expected_shard: Option<String>,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    rotation_schedule: LeafRotationSchedule,
    leaf_rotations: Arc<AtomicU64>,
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
        let policy = PeerPolicy::roles_in_region(&trust_domain, &region, [SvidRoleKind::Log]);
        let client_cfg =
            build_mtls_client_config(Arc::clone(&resolver), trust_bundle.clone(), policy)?;
        let connector = MtlsTcpConnector::new(client_cfg)
            .with_connect_timeout(DEFAULT_HANDSHAKE_TIMEOUT)
            .with_handshake_timeout(DEFAULT_HANDSHAKE_TIMEOUT);
        Ok(Self {
            connector,
            trust_domain,
            region,
            expected_shard,
            resolver,
            trust_bundle,
            rotation_schedule: LeafRotationSchedule::default(),
            leaf_rotations: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Configures the TCP connect timeout used by [`Self::connect`].
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connector = self.connector.with_connect_timeout(timeout);
        self
    }

    /// Configures the TLS 1.3 handshake timeout.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.connector = self.connector.with_handshake_timeout(timeout);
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
        &self.resolver
    }

    /// Returns the live trust bundle store backing this connector.
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        &self.trust_bundle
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
        let stream = self.connector.connect(addr, server_name)?;
        let verified = self.verify_server_peer(stream.peer_svid())?;
        Ok((stream, verified))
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
        let tls = self.connector.wrap(stream, server_name)?;
        let verified = self.verify_server_peer(tls.peer_svid())?;
        Ok((tls, verified))
    }

    fn verify_server_peer(&self, peer_svid: &SvidId) -> Result<VerifiedLogPeer, LogMtlsError> {
        verify_log_peer(
            peer_svid,
            &self.trust_domain,
            &self.region,
            self.expected_shard.as_deref(),
            &[LogPeerRole::Log],
        )
    }

    /// Atomically installs a newly issued leaf SVID for all subsequent outbound handshakes
    /// without interrupting existing connections.
    pub fn rotate_leaf(&self, next_leaf: &LeafSvid) -> Result<(), LogMtlsError> {
        self.resolver.update(next_leaf)?;
        self.leaf_rotations.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Returns the number of successful leaf SVID rotations performed on this connector.
    pub fn leaf_rotations(&self) -> u64 {
        self.leaf_rotations.load(Ordering::Acquire)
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
            Arc::clone(&self.resolver),
            Arc::clone(&self.leaf_rotations),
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
