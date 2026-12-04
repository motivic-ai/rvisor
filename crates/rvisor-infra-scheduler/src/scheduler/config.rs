//! Scheduler configuration, log modes, and placement/cancellation outcome types.

use std::fmt;
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_infra_log::{SharedShardLog, SyncMode};
use rvisor_infra_membership::MembershipMtlsConnector;
use rvisor_protocol::{
    CreateMode, JobCreateRequest, JobKind, JobRuntime, LeaderTerm, ShardId, WorkerId,
};

use crate::admission_policy::{WorkerCatalogSnapshot, WorkerJoinAdmissionPolicy};
use crate::billing::QuotaBillingEnforcer;
use crate::blackout::RegionBlackoutCoordinator;
use crate::constraint_hooks::{ProductionPlacementConfig, build_production_placement_chain};
use crate::hook_chain::{BurstPlacementContext, HookChainHandle};
use crate::mtls::SchedulerMtlsConfig;

use super::{
    DEFAULT_ALL_EXCLUDED_TIMEOUT_MS, DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS,
    DEFAULT_EXCLUSION_MAX_BACKOFF_MS, DEFAULT_FENCE_MARGIN_MS, DEFAULT_LEASE_DURATION_MS,
    DEFAULT_MAX_CONNECTIONS, DEFAULT_TELEMETRY_INTERVAL_MS, LogMtlsConnector,
    MAX_LEASE_DURATION_MS,
};

/// Backing request-log mode for [`SchedulerServer`].
#[derive(Clone)]
pub enum LogMode {
    /// Colocated durable [`ShardLog`] opened in `state_dir`.
    ///
    /// Multiplexes both worker (`"RVSP"`) and log client (`"RVSC"`) connections on
    /// the scheduler's `--listen` address.
    Embedded {
        state_dir: PathBuf,
        shard_id: ShardId,
        leader_term: LeaderTerm,
        sync_mode: SyncMode,
    },
    /// Colocated in-memory [`ShardLog`] (useful for unit and integration tests).
    EmbeddedInMemory {
        shard_id: ShardId,
        leader_term: LeaderTerm,
    },
    /// Colocated externally constructed [`SharedShardLog`].
    EmbeddedShared(SharedShardLog),
    /// Standalone external `rvisor-infra-log` server reached over TCP (`"RVSC"`).
    Remote { addr: String },
}

impl fmt::Debug for LogMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Embedded {
                state_dir,
                shard_id,
                leader_term,
                sync_mode,
            } => f
                .debug_struct("Embedded")
                .field("state_dir", state_dir)
                .field("shard_id", shard_id)
                .field("leader_term", leader_term)
                .field("sync_mode", sync_mode)
                .finish(),
            Self::EmbeddedInMemory {
                shard_id,
                leader_term,
            } => f
                .debug_struct("EmbeddedInMemory")
                .field("shard_id", shard_id)
                .field("leader_term", leader_term)
                .finish(),
            Self::EmbeddedShared(_) => f.write_str("EmbeddedShared(<SharedShardLog>)"),
            Self::Remote { addr } => f.debug_struct("Remote").field("addr", addr).finish(),
        }
    }
}

/// Configuration for [`SchedulerServer::start`].
#[derive(Clone)]
pub struct SchedulerConfig {
    /// TCP bind address (`host:port`, supports `127.0.0.1:0` for ephemeral port).
    pub listen: String,
    /// Embedded or standalone request log backing store.
    pub log_mode: LogMode,
    /// Monotonic worker lease duration in milliseconds.
    pub lease_duration_ms: u64,
    /// Monotonic fence margin in milliseconds (must be strictly less than `lease_duration_ms`).
    pub fence_margin_ms: u64,
    /// Telemetry reporting cadence advertised in [`JoinResponse`].
    pub telemetry_interval_ms: u32,
    /// Upper bound on concurrent inbound TCP connections.
    pub max_connections: usize,
    /// Explicit floor on the number of schedulers placing onto the same fleet; each gives waiting
    /// batch jobs at most `1/effective_shards` of the fleet headroom.
    pub batch_room_shards: u16,
    /// Optional membership `"RVMB"` TCP replica addresses used to discover the active
    /// request-log shard count for batch fleet headroom division.
    pub membership_addrs: Vec<SocketAddr>,
    /// Optional canonical region name for this scheduler (used for blackout gating and locality).
    pub region: Option<String>,
    /// Initial backoff in milliseconds when a worker transiently refuses a job (e.g. `NoCapacity`).
    pub exclusion_initial_backoff_ms: u64,
    /// Maximum exponential backoff in milliseconds for a transient worker exclusion.
    pub exclusion_max_backoff_ms: u64,
    /// Upper bound in milliseconds on how long a job may wait while every live worker is
    /// excluded before failing cleanly with an exit record.
    pub all_excluded_timeout_ms: u64,
    /// Cluster dataplane tunnel key issued to every joining worker (`None` draws a fresh
    /// 32-byte key from `/dev/urandom` at startup; must not be all zeros).
    pub tunnel_key: Option<[u8; 32]>,
    /// Optional server-side SPIFFE X.509-SVID mTLS 1.3 configuration for `--listen`.
    /// When `Some`, all inbound worker connections must authenticate via mTLS 1.3.
    pub mtls: Option<SchedulerMtlsConfig>,
    /// Optional outbound mTLS 1.3 connector for `LogMode::Remote` (`--log`).
    pub log_mtls: Option<LogMtlsConnector>,
    /// Optional outbound mTLS 1.3 connector for `--membership-addr` shard discovery.
    pub membership_mtls: Option<MembershipMtlsConnector>,
    /// Optional hot-swappable Netfilter-style [`HookChainHandle`] evaluated during placement
    /// (integrating `bursting`, `constraint_hooks`, and `admission_policy` hooks).
    pub placement_hook_chain: Option<HookChainHandle<BurstPlacementContext, Option<WorkerId>>>,
    /// Optional cross-region [`RegionBlackoutCoordinator`] fed by membership region status
    /// updates to cordon new placements and plan failovers during regional blackouts.
    pub blackout_coordinator: Option<RegionBlackoutCoordinator>,
    /// Optional [`WorkerJoinAdmissionPolicy`] verifying joining worker SVIDs and AMI hardware.
    pub admission_policy: Option<Arc<WorkerJoinAdmissionPolicy>>,
    /// Optional live [`WorkerCatalogSnapshot`] shared with [`crate::admission_policy::AmiCatalogFilterHook`].
    pub worker_catalog: Option<Arc<WorkerCatalogSnapshot>>,
    /// Optional live heartbeat-driven [`QuotaBillingEnforcer`] (`#2903`).
    pub billing: Option<Arc<QuotaBillingEnforcer>>,
}

impl fmt::Debug for SchedulerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchedulerConfig")
            .field("listen", &self.listen)
            .field("log_mode", &self.log_mode)
            .field("lease_duration_ms", &self.lease_duration_ms)
            .field("fence_margin_ms", &self.fence_margin_ms)
            .field("telemetry_interval_ms", &self.telemetry_interval_ms)
            .field("max_connections", &self.max_connections)
            .field("batch_room_shards", &self.batch_room_shards)
            .field("membership_addrs", &self.membership_addrs)
            .field("region", &self.region)
            .field(
                "exclusion_initial_backoff_ms",
                &self.exclusion_initial_backoff_ms,
            )
            .field("exclusion_max_backoff_ms", &self.exclusion_max_backoff_ms)
            .field("all_excluded_timeout_ms", &self.all_excluded_timeout_ms)
            .field(
                "tunnel_key",
                &self.tunnel_key.as_ref().map(|_| "<redacted>"),
            )
            .field("mtls", &self.mtls.is_some())
            .field("log_mtls", &self.log_mtls.is_some())
            .field("membership_mtls", &self.membership_mtls.is_some())
            .field("placement_hook_chain", &self.placement_hook_chain.is_some())
            .field("blackout_coordinator", &self.blackout_coordinator.is_some())
            .field("admission_policy", &self.admission_policy.is_some())
            .field("worker_catalog", &self.worker_catalog.is_some())
            .field("billing", &self.billing.is_some())
            .finish()
    }
}

impl SchedulerConfig {
    /// Create a default configuration using a colocated durable [`ShardLog`] in `state_dir`.
    pub fn embedded(listen: impl Into<String>, state_dir: impl Into<PathBuf>) -> Self {
        Self::with_log_mode(
            listen,
            LogMode::Embedded {
                state_dir: state_dir.into(),
                shard_id: 0,
                leader_term: LeaderTerm(1),
                sync_mode: SyncMode::Always,
            },
        )
    }

    /// Create a default configuration using a colocated in-memory [`ShardLog`].
    pub fn embedded_in_memory(listen: impl Into<String>) -> Self {
        Self::with_log_mode(
            listen,
            LogMode::EmbeddedInMemory {
                shard_id: 0,
                leader_term: LeaderTerm(1),
            },
        )
    }

    /// Create a default configuration connecting to a standalone `rvisor-infra-log` server.
    pub fn remote(listen: impl Into<String>, log_addr: impl Into<String>) -> Self {
        Self::with_log_mode(
            listen,
            LogMode::Remote {
                addr: log_addr.into(),
            },
        )
    }

    fn with_log_mode(listen: impl Into<String>, log_mode: LogMode) -> Self {
        Self {
            listen: listen.into(),
            log_mode,
            lease_duration_ms: DEFAULT_LEASE_DURATION_MS,
            fence_margin_ms: DEFAULT_FENCE_MARGIN_MS,
            telemetry_interval_ms: DEFAULT_TELEMETRY_INTERVAL_MS,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            batch_room_shards: 1,
            membership_addrs: Vec::new(),
            region: None,
            exclusion_initial_backoff_ms: DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS,
            exclusion_max_backoff_ms: DEFAULT_EXCLUSION_MAX_BACKOFF_MS,
            all_excluded_timeout_ms: DEFAULT_ALL_EXCLUDED_TIMEOUT_MS,
            tunnel_key: None,
            mtls: None,
            log_mtls: None,
            membership_mtls: None,
            placement_hook_chain: None,
            blackout_coordinator: None,
            admission_policy: None,
            worker_catalog: None,
            billing: None,
        }
    }

    /// Set the canonical region name for this scheduler instance.
    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// Attach a hot-swappable placement [`HookChainHandle`].
    pub fn with_placement_hook_chain(
        mut self,
        chain: HookChainHandle<BurstPlacementContext, Option<WorkerId>>,
    ) -> Self {
        self.placement_hook_chain = Some(chain);
        self
    }

    /// Build and attach the production placement [`HookChainHandle`] combining
    /// AMI rollout version, sensitive NUMA pool, GPU affinity scarcity, region locality,
    /// and machine performance tier hooks.
    pub fn with_production_placement_chain(mut self, config: ProductionPlacementConfig) -> Self {
        let chain = build_production_placement_chain(config);
        self.placement_hook_chain = Some(HookChainHandle::new(chain));
        self
    }

    /// Attach a [`RegionBlackoutCoordinator`] for regional placement cordoning and failover planning.
    pub fn with_blackout_coordinator(mut self, coordinator: RegionBlackoutCoordinator) -> Self {
        self.blackout_coordinator = Some(coordinator);
        self
    }

    /// Attach a [`WorkerJoinAdmissionPolicy`] for SVID + AMI hardware admission verification.
    pub fn with_admission_policy(mut self, policy: Arc<WorkerJoinAdmissionPolicy>) -> Self {
        self.admission_policy = Some(policy);
        self
    }

    /// Attach a [`WorkerCatalogSnapshot`] shared with [`crate::admission_policy::AmiCatalogFilterHook`].
    pub fn with_worker_catalog(mut self, catalog: Arc<WorkerCatalogSnapshot>) -> Self {
        self.worker_catalog = Some(catalog);
        self
    }

    /// Attach a live heartbeat-driven [`QuotaBillingEnforcer`] (`#2903`).
    pub fn with_billing(mut self, billing: Arc<QuotaBillingEnforcer>) -> Self {
        self.billing = Some(billing);
        self
    }

    /// Validate lease, fence margin, and concurrency bounds.
    pub fn validate(&self) -> io::Result<()> {
        if self.lease_duration_ms == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "lease_duration_ms must be > 0",
            ));
        }
        if self.lease_duration_ms > MAX_LEASE_DURATION_MS
            || Instant::now()
                .checked_add(Duration::from_millis(self.lease_duration_ms))
                .is_none()
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "lease_duration_ms ({}) exceeds maximum ({MAX_LEASE_DURATION_MS})",
                    self.lease_duration_ms
                ),
            ));
        }
        if self.fence_margin_ms >= self.lease_duration_ms {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "fence_margin_ms ({}) must be strictly less than lease_duration_ms ({})",
                    self.fence_margin_ms, self.lease_duration_ms
                ),
            ));
        }
        if self.max_connections == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "max_connections must be > 0",
            ));
        }
        if self.exclusion_initial_backoff_ms == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "exclusion_initial_backoff_ms must be > 0",
            ));
        }
        if self.exclusion_max_backoff_ms < self.exclusion_initial_backoff_ms {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "exclusion_max_backoff_ms ({}) must be >= exclusion_initial_backoff_ms ({})",
                    self.exclusion_max_backoff_ms, self.exclusion_initial_backoff_ms
                ),
            ));
        }
        if self.all_excluded_timeout_ms == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "all_excluded_timeout_ms must be > 0",
            ));
        }
        if self.tunnel_key == Some([0u8; 32]) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "tunnel_key must not be all zeros",
            ));
        }
        Ok(())
    }
}

/// Error returned when a [`JobCreateRequest`] carries a [`JobKind`] that this
/// scheduler explicitly refuses to place.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct UnsupportedJobKind {
    pub kind: JobKind,
}

impl UnsupportedJobKind {
    /// Construct an [`UnsupportedJobKind`] error naming `kind`.
    pub const fn new(kind: JobKind) -> Self {
        Self { kind }
    }

    /// Canonical qualified variant name of the refused [`JobKind`].
    pub const fn kind_name(self) -> &'static str {
        match self.kind {
            JobKind::Sandbox => "JobKind::Sandbox",
            JobKind::ImageBuild => "JobKind::ImageBuild",
            JobKind::Function => "JobKind::Function",
            JobKind::Workflow => "JobKind::Workflow",
        }
    }
}

impl fmt::Display for UnsupportedJobKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unsupported job kind {}: scheduler only places JobKind::Sandbox, JobKind::Function, and JobKind::ImageBuild",
            self.kind_name()
        )
    }
}

impl std::error::Error for UnsupportedJobKind {}

/// Named error returned when a [`JobCreateRequest`] cannot be converted into a
/// worker [`SpawnItem`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SpawnBuildError {
    /// Job carried a [`JobKind`] that this scheduler refuses to place.
    UnsupportedJobKind(UnsupportedJobKind),
    /// `JobKind::ImageBuild` create record carried no spec digest (`[0; 32]`).
    ImageBuildMissingSpec,
    /// `JobKind::ImageBuild` create record requested a mode other than `CreateMode::Create`.
    ImageBuildNonFreshMode(CreateMode),
    /// `JobKind::ImageBuild` create record carried a non-zero `manifest_digest`.
    ImageBuildManifestNotAllowed,
    /// Job carried a [`JobRuntime`] unsupported for its job kind.
    UnsupportedRuntime(JobRuntime),
}

impl fmt::Display for SpawnBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedJobKind(err) => write!(f, "{err}"),
            Self::ImageBuildMissingSpec => {
                write!(f, "JobKind::ImageBuild requires a non-zero spec_digest")
            }
            Self::ImageBuildNonFreshMode(mode) => write!(
                f,
                "JobKind::ImageBuild requires CreateMode::Create (fresh start), got {mode:?}"
            ),
            Self::ImageBuildManifestNotAllowed => {
                write!(
                    f,
                    "JobKind::ImageBuild cannot carry a manifest_digest (builds are never resumed or moved)"
                )
            }
            Self::UnsupportedRuntime(runtime) => write!(
                f,
                "unsupported runtime `{}` for this job kind",
                runtime.as_str()
            ),
        }
    }
}

impl std::error::Error for SpawnBuildError {}

/// Permanent refusal reason recorded for a job ingested by [`SchedulerServer`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RefusalKind {
    /// Job carried a [`JobKind`] that this scheduler refuses to place (e.g., `JobKind::Workflow`).
    UnsupportedJobKind(JobKind),
    /// Job create request violated placement invariants for its [`JobKind`].
    InvalidJobRequest(SpawnBuildError),
}

impl RefusalKind {
    /// Map a [`SpawnBuildError`] into its corresponding [`RefusalKind`].
    pub const fn from_spawn_error(err: SpawnBuildError) -> Self {
        match err {
            SpawnBuildError::UnsupportedJobKind(u) => Self::UnsupportedJobKind(u.kind),
            other => Self::InvalidJobRequest(other),
        }
    }
}

impl fmt::Display for RefusalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedJobKind(kind) => write!(f, "{}", UnsupportedJobKind::new(*kind)),
            Self::InvalidJobRequest(err) => write!(f, "{err}"),
        }
    }
}

/// Validate that `kind` is supported for placement by this scheduler.
///
/// Uses an exhaustive `match` with no wildcard arm so adding any future
/// [`JobKind`] variant fails to compile until explicitly handled.
pub const fn validate_schedulable_kind(kind: JobKind) -> Result<(), UnsupportedJobKind> {
    match kind {
        JobKind::Sandbox | JobKind::Function | JobKind::ImageBuild => Ok(()),
        JobKind::Workflow => Err(UnsupportedJobKind::new(kind)),
    }
}

/// Validate that `req` can be scheduled and converted into a worker [`SpawnItem`].
pub(super) fn validate_create_request_for_placement(
    req: &JobCreateRequest,
) -> Result<(), SpawnBuildError> {
    validate_schedulable_kind(req.kind).map_err(SpawnBuildError::UnsupportedJobKind)?;
    if !crate::stages::supports_runtime(req) {
        return Err(SpawnBuildError::UnsupportedRuntime(req.runtime));
    }
    if req.kind == JobKind::ImageBuild {
        if req.spec_digest == [0u8; 32] {
            return Err(SpawnBuildError::ImageBuildMissingSpec);
        }
        if req.flags.mode() != CreateMode::Create {
            return Err(SpawnBuildError::ImageBuildNonFreshMode(req.flags.mode()));
        }
        if req.manifest_digest != [0u8; 32] {
            return Err(SpawnBuildError::ImageBuildManifestNotAllowed);
        }
    }
    Ok(())
}

/// Outcome of [`SchedulerServer::cancel_placement`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CancelPlacementOutcome {
    /// Worker confirmed [`CancelStatus::Cancelled`] (installing a tombstone);
    /// the job was safely re-queued for placement excluding the cancelled worker.
    CancelledAndRequeued,
    /// The old worker's monotonic lease had expired (`Instant::now() >= lease_expires_at`),
    /// so the job was safely fenced and re-queued for placement excluding that worker.
    LeaseExpiredAndRequeued,
    /// Worker answered [`CancelStatus::Running`] while its lease is still live;
    /// the job MUST NOT be re-placed.
    AlreadyRunning,
    /// Worker answered [`CancelStatus::Exited`]; the job already exited and MUST NOT be re-placed.
    AlreadyExited,
    /// No active placement exists for this `JobId` (pending, unknown, or already exited).
    NotPlaced,
    /// Timed out waiting for a [`CancelResponse`] while the old worker's lease is still live;
    /// the job MUST NOT be re-placed until cancelled or the monotonic lease expires.
    TimedOutLeaseLive,
}
