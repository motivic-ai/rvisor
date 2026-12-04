//! Core `rvisor-infra-scheduler` v0 server, 1-RTT worker join, multiplexed
//! `"RVSP"` / `"RVSC"` listener, built-in placement loop, refusal retry,
//! asynchronous readiness, safe `CancelRequest` re-placement, and exit acks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::panic::Location;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::rpc::{CONTROL_FRAME_MAGIC, WorkerSummary};
use rvisor_infra_log::{
    LogMtlsConnector, ReadyReport, ShardLog, ShardLogConfig, SharedShardLog, SyncMode,
    handle_control_stream, handle_control_stream_mtls, stage_trace, validate_exit_result_for,
};
use rvisor_infra_membership::MembershipMtlsConnector;
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, CancelRequest, CancelResponse, CancelStatus, CreateMode,
    DrainRequest, DrainResponse, ExitReason, ExitRecord, ExitReport, FRAME_MAGIC, FrameHeader,
    HostProbe, JobCreateRequest, JobId, JobKind, JobLimits, JobRuntime, JobTier, JoinResponse,
    LeaderTerm, LeaseRenewRequest, LeaseRenewResponse, LeaseTerm, PlacementEpoch, PlacementRecord,
    RECORD_VERSION, ReadyOutcome, RefusalReason, RequestId, SPAWN_BARE_PROTOCOL_VERSION,
    ShapeClassId, ShardId, SpawnAdmitReply, SpawnBatch, SpawnItem, SpawnMode, SpawnReadyEvent,
    SpawnSource, TerminateRequest, TerminateResponse, WorkerId, WorkerMessage, format_worker_id,
    negotiate_protocol_version,
};

use crate::batch::{
    BatchBacklog, DEFAULT_MEMBERSHIP_SHARD_PROBE_LIMIT, DEFAULT_MEMBERSHIP_SHARD_REFRESH_INTERVAL,
    DEFAULT_MEMBERSHIP_SHARD_RPC_TIMEOUT, FleetRoom, batch_promote_at,
    discover_membership_shard_count_with_mtls, effective_batch_room_shards,
};
use crate::diagnostics::{Diagnostics, write_lines};
use crate::log_handle::{
    ExitAppendResult, ExitWrite, LogHandle, PlacementAppendResult, RemoteLogHandle,
};
use crate::membership_bridge::{
    MembershipBridgeConfig, MembershipBridgeHandle, MembershipBridgeStats, MembershipWorkerBridge,
    MembershipWorkerSink,
};
use crate::mtls::{SchedulerMtlsConfig, SchedulerMtlsListener};
use crate::plugin::{
    BatchDecisionTrace, BatchPlacementRequest, BatchPlacementResult, PluginError, PluginHost,
    PluginHostConfig, RecordedBatch, ShadowDiffReport, ShadowMetrics,
};
use crate::reservations::{
    ReservationTracker, ShardWatermark, TelemetryReconcileOutcome, WorkerReservedTotals,
    WorkerTelemetryBatch,
};
use crate::table::{
    DEFAULT_JOIN_SHAPE_CLASS, WorkerHostMeta, WorkerLocality, WorkerRow, WorkerTable,
};
use crate::wire::{
    ACTIVE_FRAME_DEADLINE, HANDSHAKE_TIMEOUT, WorkerIo, WorkerOutbound, decode_worker_payload,
    read_leading_magic, read_worker_frame_after_magic_deadline, read_worker_payload_polling,
    write_worker_frame_sync,
};
use rvisor_infra_svid::SvidRoleKind;

/// Default monotonic worker lease duration (30 seconds).
pub const DEFAULT_LEASE_DURATION_MS: u64 = 30_000;

/// Maximum permitted monotonic worker lease duration (365 days), ensuring
/// `Instant::now().checked_add(...)` never overflows into an unbounded lease.
pub const MAX_LEASE_DURATION_MS: u64 = 365 * 24 * 3600 * 1000;

/// Default monotonic worker fence margin (5 seconds, strictly shorter than lease).
pub const DEFAULT_FENCE_MARGIN_MS: u64 = 5_000;

/// Default worker telemetry cadence advertised in [`JoinResponse`].
pub const DEFAULT_TELEMETRY_INTERVAL_MS: u32 = 5_000;

/// Default upper bound on concurrent accepted TCP connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

/// Maximum number of [`SpawnItem`]s packed into a single [`SpawnBatch`] frame
/// so large backlogs never exceed [`rvisor_protocol::MAX_FRAME_PAYLOAD_LEN`].
pub const MAX_SPAWN_BATCH_ITEMS: usize = 1024;
/// Maximum outstanding exits and terminate replies per session.
const MAX_EXIT_BATCH: usize = if cfg!(test) { 8 } else { 1024 };
/// The frame types a session reads past without finishing its submitted exits. `WorkerMessage`
/// keeps its wire numbers private; a test compares these with encoded frames.
const EXIT_REPORT: u16 = 12;
const TERMINATE_RESPONSE: u16 = 9;

const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(5);
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const EMBEDDED_POLL_WAIT_MS: u64 = 500;
const REMOTE_POLL_WAIT_MS: u64 = 50;
const MAX_REMEMBERED_IDENTITIES: usize = 16_384;
/// The bytes of worker frames that may wait for session threads, over every connection the
/// scheduler accepts: a connection's share is this over `max_connections`, 16 MiB at the
/// default. While a worker's queued frames fit its share its reader goes on reading, so a
/// renewal does not wait for the session thread through a burst of reports that long. An empty
/// queue takes one frame larger than the share, so a connection holds at most the larger of
/// its share and one frame.
const SESSION_BACKLOG_TOTAL_BYTES: usize = 4 << 30;
/// A wait this long on the path of a lease renewal is logged. A worker renews half way through
/// its lease, so a few of these in a row are a worker that fences itself.
const SLOW_RENEWAL_PATH: Duration = Duration::from_secs(1);
/// Maximum number of refused job entries retained for [`SchedulerServer::refused_job_reason`]
/// lookups so long-lived schedulers never grow memory unboundedly on repeated invalid creates.
pub const MAX_REFUSED_JOBS_HISTORY: usize = 16_384;
const INITIAL_RETRY_BACKOFF_MS: u64 = 10;
/// Pause after a batch fill that placed nothing, so an unplaceable backlog head is not offered
/// to the plugin on every pass.
const BATCH_FILL_BACKOFF: Duration = Duration::from_millis(100);
const MAX_RETRY_BACKOFF_MS: u64 = 1_000;
/// Maximum number of scheduler-written exits queued for log retry (`Issue #523`).
const MAX_PENDING_EXITS: usize = 16_384;
/// Default initial backoff for a transient worker exclusion (250 ms, `Issue #521`).
const DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS: u64 = 250;
/// Default maximum backoff for a transient worker exclusion (5 s, `Issue #521`).
const DEFAULT_EXCLUSION_MAX_BACKOFF_MS: u64 = 5_000;
/// Default upper bound on waiting while every live worker is excluded (30 s, `Issue #521`).
const DEFAULT_ALL_EXCLUDED_TIMEOUT_MS: u64 = 30_000;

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
    /// Optional C0 membership `"RVMB"` TCP replica addresses used to discover the active
    /// request-log shard count for batch fleet headroom division.
    pub membership_addrs: Vec<SocketAddr>,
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
            .finish()
    }
}

impl SchedulerConfig {
    /// Create a default configuration using a colocated durable [`ShardLog`] in `state_dir`.
    pub fn embedded(listen: impl Into<String>, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            listen: listen.into(),
            log_mode: LogMode::Embedded {
                state_dir: state_dir.into(),
                shard_id: 0,
                leader_term: LeaderTerm(1),
                sync_mode: SyncMode::Always,
            },
            lease_duration_ms: DEFAULT_LEASE_DURATION_MS,
            fence_margin_ms: DEFAULT_FENCE_MARGIN_MS,
            telemetry_interval_ms: DEFAULT_TELEMETRY_INTERVAL_MS,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            batch_room_shards: 1,
            membership_addrs: Vec::new(),
            exclusion_initial_backoff_ms: DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS,
            exclusion_max_backoff_ms: DEFAULT_EXCLUSION_MAX_BACKOFF_MS,
            all_excluded_timeout_ms: DEFAULT_ALL_EXCLUDED_TIMEOUT_MS,
            tunnel_key: None,
            mtls: None,
            log_mtls: None,
            membership_mtls: None,
        }
    }

    /// Create a default configuration using a colocated in-memory [`ShardLog`].
    pub fn embedded_in_memory(listen: impl Into<String>) -> Self {
        Self {
            listen: listen.into(),
            log_mode: LogMode::EmbeddedInMemory {
                shard_id: 0,
                leader_term: LeaderTerm(1),
            },
            lease_duration_ms: DEFAULT_LEASE_DURATION_MS,
            fence_margin_ms: DEFAULT_FENCE_MARGIN_MS,
            telemetry_interval_ms: DEFAULT_TELEMETRY_INTERVAL_MS,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            batch_room_shards: 1,
            membership_addrs: Vec::new(),
            exclusion_initial_backoff_ms: DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS,
            exclusion_max_backoff_ms: DEFAULT_EXCLUSION_MAX_BACKOFF_MS,
            all_excluded_timeout_ms: DEFAULT_ALL_EXCLUDED_TIMEOUT_MS,
            tunnel_key: None,
            mtls: None,
            log_mtls: None,
            membership_mtls: None,
        }
    }

    /// Create a default configuration connecting to a standalone `rvisor-infra-log` server.
    pub fn remote(listen: impl Into<String>, log_addr: impl Into<String>) -> Self {
        Self {
            listen: listen.into(),
            log_mode: LogMode::Remote {
                addr: log_addr.into(),
            },
            lease_duration_ms: DEFAULT_LEASE_DURATION_MS,
            fence_margin_ms: DEFAULT_FENCE_MARGIN_MS,
            telemetry_interval_ms: DEFAULT_TELEMETRY_INTERVAL_MS,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            batch_room_shards: 1,
            membership_addrs: Vec::new(),
            exclusion_initial_backoff_ms: DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS,
            exclusion_max_backoff_ms: DEFAULT_EXCLUSION_MAX_BACKOFF_MS,
            all_excluded_timeout_ms: DEFAULT_ALL_EXCLUDED_TIMEOUT_MS,
            tunnel_key: None,
            mtls: None,
            log_mtls: None,
            membership_mtls: None,
        }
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
fn validate_create_request_for_placement(req: &JobCreateRequest) -> Result<(), SpawnBuildError> {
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

struct SlotState<T> {
    value: Option<T>,
    disconnected: bool,
}

struct ReplySlot<T> {
    state: Mutex<SlotState<T>>,
    cv: Condvar,
}

impl<T> ReplySlot<T> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SlotState {
                value: None,
                disconnected: false,
            }),
            cv: Condvar::new(),
        })
    }

    fn deliver(&self, value: T) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.value = Some(value);
        self.cv.notify_all();
    }

    fn disconnect(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.disconnected = true;
        self.cv.notify_all();
    }

    fn wait_until(&self, deadline: Instant, stop: &AtomicBool) -> Option<T> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(val) = guard.value.take() {
                return Some(val);
            }
            if guard.disconnected || stop.load(Ordering::Acquire) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            let (next, _) = self
                .cv
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }
}

struct PendingCancel {
    request_id: RequestId,
    attempt: Attempt,
    slot: Arc<ReplySlot<CancelStatus>>,
}

type RpcWaiterKey = (WorkerId, LeaseTerm, u64);

struct WorkerEntry {
    worker_id: WorkerId,
    identity: String,
    listen_addr: String,
    tunnel_addr: String,
    probe: HostProbe,
    shape_class: ShapeClassId,
    locality: WorkerLocality,
    lease_term: LeaseTerm,
    lease_expires_at: Instant,
    lease_reap_signaled: bool,
    draining: bool,
    /// Per-connection wire frame sequence number of the latest accepted `LeaseRenewRequest`.
    /// A `TelemetryBatch` read from the wire before that sequence must not overwrite `draining`.
    last_renew_frame_seq: u64,
    outbound: Arc<WorkerOutbound>,
}

impl WorkerEntry {
    fn to_summary(&self, table: &WorkerTable, reservations: &ReservationTracker) -> WorkerSummary {
        let (base_cpu, base_mem, base_active, draining) =
            if let Some(row) = table.row_by_id(self.worker_id) {
                (
                    row.free_cpu_millis,
                    row.free_memory_mib,
                    row.active_jobs,
                    row.is_draining(),
                )
            } else {
                (
                    self.probe.total_cpu_millis,
                    self.probe.total_memory_mib,
                    0,
                    self.draining,
                )
            };
        let (free_cpu, free_mem, active_jobs) =
            reservations.apply_to_capacity(self.worker_id, base_cpu, base_mem, base_active);
        WorkerSummary {
            worker_id: self.worker_id,
            identity: self.identity.clone(),
            listen_addr: self.listen_addr.clone(),
            tunnel_addr: self.tunnel_addr.clone(),
            arch: self.probe.arch,
            lease_term: self.lease_term,
            total_cpu_millis: self.probe.total_cpu_millis,
            free_cpu_millis: free_cpu,
            total_memory_mib: self.probe.total_memory_mib,
            free_memory_mib: free_mem,
            reclaimable: self.probe.reclaimable,
            draining,
            active_jobs,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum JobPhase {
    Pending,
    Placed,
}

#[derive(Clone, Debug)]
struct ActivePlacement {
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    leader_term: LeaderTerm,
    attempt: Attempt,
    epoch: PlacementEpoch,
    reserved: bool,
    reservation_seq: Option<u64>,
    /// `true` while `append_placement` is in flight so `cancel_placement` waits
    /// until the commit finishes before deciding whether to cancel or re-place.
    committing: bool,
    admitted: bool,
    ready: bool,
    control_endpoint: Option<String>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ExclusionKind {
    /// Transient capacity refusal (`NoCapacity`); cleared early when fresh telemetry
    /// reports sufficient free capacity for the job, or when `expires_at` elapses.
    NoCapacity,
    /// Permanent spec refusal (`InvalidSpec`); never cleared by capacity telemetry and never
    /// expires. Terminal once every live worker has refused with `InvalidSpec`.
    InvalidSpec,
    /// Other transient refusal (`Draining`, `StaleLeaseTerm`, `StaleLeaderTerm`,
    /// or `UnsupportedBuild`); expires after exponential backoff `expires_at`.
    Transient,
}

#[derive(Copy, Clone, Debug)]
struct ExclusionEntry {
    kind: ExclusionKind,
    /// `None` for permanent exclusions (`InvalidSpec`); `Some(instant)` for expiring exclusions.
    expires_at: Option<Instant>,
    /// Number of consecutive exclusions recorded for this worker (for exponential backoff).
    strikes: u32,
}

impl ExclusionEntry {
    fn is_active(&self, now: Instant) -> bool {
        self.expires_at.is_none_or(|exp| now < exp)
    }
}

#[derive(Clone, Debug)]
struct PendingExit {
    record: ExitRecord,
    ready_failure_message: Option<String>,
    ready_reported: bool,
    retry_after: Instant,
    attempts: u32,
}

struct TrackedJob {
    create_log_index: u64,
    request: JobCreateRequest,
    next_attempt: u32,
    next_epoch: PlacementEpoch,
    excluded_workers: HashMap<WorkerId, ExclusionEntry>,
    /// When this job first observed every live worker actively excluded.
    all_excluded_since: Option<Instant>,
    /// Most recent committed placement `(worker_id, attempt, epoch)` in the request log,
    /// retained while `Pending` after a refusal/cancel so an all-excluded timeout exit
    /// can target the log's current placement.
    last_committed_placement: Option<(WorkerId, Attempt, PlacementEpoch)>,
    phase: JobPhase,
    queued: bool,
    /// `true` once a scheduler-initiated terminal exit is in flight or queued for retry.
    exiting: bool,
    retry_after: Option<Instant>,
    consecutive_failures: u32,
    active_placement: Option<ActivePlacement>,
    batch_promote_at: Option<Instant>,
}

struct DispatchItem {
    job_id: JobId,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    leader_term: LeaderTerm,
    outbound: Arc<WorkerOutbound>,
    placement_record: PlacementRecord,
    spawn_item: SpawnItem,
}

struct DisconnectedRpcs {
    cancels: Vec<Arc<ReplySlot<CancelStatus>>>,
    drains: Vec<Arc<ReplySlot<DrainResponse>>>,
    terminates: Vec<Arc<ReplySlot<TerminateResponse>>>,
}

impl DisconnectedRpcs {
    fn notify_all(self) {
        for slot in self.cancels {
            slot.disconnect();
        }
        for slot in self.drains {
            slot.disconnect();
        }
        for slot in self.terminates {
            slot.disconnect();
        }
    }
}

#[cfg(test)]
#[derive(Debug)]
enum PlacementEvent {
    Pass,
    WaitReturned((Instant, &'static Location<'static>), bool),
}

struct SchedulerState {
    diagnostics: Diagnostics,
    leader_term: LeaderTerm,
    shutdown: bool,
    workers: HashMap<WorkerId, WorkerEntry>,
    /// Lease term of each worker's most recent session, kept after it ends.
    latest_session: HashMap<WorkerId, LeaseTerm>,
    worker_table: WorkerTable,
    reservations: ReservationTracker,
    placement_seed: u64,
    identity_to_worker_id: HashMap<String, WorkerId>,
    jobs: HashMap<JobId, TrackedJob>,
    refused_jobs: HashMap<JobId, (u64, RefusalKind)>,
    refused_job_order: VecDeque<JobId>,
    pending_queue: VecDeque<JobId>,
    #[cfg(test)]
    pause_dispatches: Option<mpsc::Receiver<()>>,
    #[cfg(test)]
    placement_events: Option<mpsc::Sender<PlacementEvent>>,
    /// When and where this state was last locked, for a lease renewal that had to wait for it.
    taken: (Instant, &'static Location<'static>),
    batch_backlog: BatchBacklog,
    batch_room_shards: u16,
    batch_fill_after: Option<Instant>,
    pending_cancels: HashMap<RpcWaiterKey, PendingCancel>,
    pending_drains: HashMap<RpcWaiterKey, Arc<ReplySlot<DrainResponse>>>,
    pending_terminates: HashMap<RpcWaiterKey, Arc<ReplySlot<TerminateResponse>>>,
    session_leases: HashMap<(WorkerId, LeaseTerm), Instant>,
    exclusion_initial_backoff_ms: u64,
    exclusion_max_backoff_ms: u64,
    all_excluded_timeout_ms: u64,
    exits_in_flight: HashSet<JobId>,
    pending_exits: HashMap<(JobId, PlacementEpoch), PendingExit>,
    pending_exit_order: VecDeque<(JobId, PlacementEpoch)>,
}

impl SchedulerState {
    fn new(shard_id: ShardId, initial_leader_term: LeaderTerm, diagnostics: Diagnostics) -> Self {
        Self {
            diagnostics,
            leader_term: initial_leader_term,
            shutdown: false,
            workers: HashMap::new(),
            latest_session: HashMap::new(),
            worker_table: WorkerTable::new(),
            reservations: ReservationTracker::new(shard_id),
            placement_seed: 0,
            identity_to_worker_id: HashMap::new(),
            jobs: HashMap::new(),
            refused_jobs: HashMap::new(),
            refused_job_order: VecDeque::new(),
            pending_queue: VecDeque::new(),
            #[cfg(test)]
            pause_dispatches: None,
            #[cfg(test)]
            placement_events: None,
            taken: (Instant::now(), Location::caller()),
            batch_backlog: BatchBacklog::new(),
            batch_room_shards: 1,
            batch_fill_after: None,
            pending_cancels: HashMap::new(),
            pending_drains: HashMap::new(),
            pending_terminates: HashMap::new(),
            session_leases: HashMap::new(),
            exclusion_initial_backoff_ms: DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS,
            exclusion_max_backoff_ms: DEFAULT_EXCLUSION_MAX_BACKOFF_MS,
            all_excluded_timeout_ms: DEFAULT_ALL_EXCLUDED_TIMEOUT_MS,
            exits_in_flight: HashSet::new(),
            pending_exits: HashMap::new(),
            pending_exit_order: VecDeque::new(),
        }
    }

    /// Record a worker exclusion on `job_id` with exponential backoff for transient refusals
    /// or permanent exclusion for `InvalidSpec`.
    fn exclude_worker_for_job(
        &mut self,
        job_id: JobId,
        worker_id: WorkerId,
        kind: ExclusionKind,
        now: Instant,
    ) {
        let initial_ms = self.exclusion_initial_backoff_ms;
        let max_ms = self.exclusion_max_backoff_ms;
        let all_live_excluded = {
            let Some(job) = self.jobs.get_mut(&job_id) else {
                return;
            };
            let prev = job.excluded_workers.get(&worker_id).copied();
            let entry = if kind == ExclusionKind::InvalidSpec
                || prev.is_some_and(|e| e.kind == ExclusionKind::InvalidSpec)
            {
                ExclusionEntry {
                    kind: ExclusionKind::InvalidSpec,
                    expires_at: None,
                    strikes: prev.map_or(1, |e| e.strikes.saturating_add(1)),
                }
            } else {
                let strikes = prev.map_or(1, |e| e.strikes.saturating_add(1));
                let shift = strikes.saturating_sub(1).min(10);
                let backoff_ms = initial_ms.saturating_mul(1u64 << shift).min(max_ms);
                ExclusionEntry {
                    kind,
                    expires_at: Some(now + Duration::from_millis(backoff_ms)),
                    strikes,
                }
            };
            job.excluded_workers.insert(worker_id, entry);
            !self.workers.is_empty()
                && self.workers.keys().all(|wid| {
                    job.excluded_workers
                        .get(wid)
                        .is_some_and(|e| e.is_active(now))
                })
        };
        if all_live_excluded && let Some(job) = self.jobs.get_mut(&job_id) {
            job.all_excluded_since.get_or_insert(now);
        }
    }

    /// Queue a scheduler-written exit for bounded retry on the log poller's cadence (`Issue #523`).
    fn enqueue_pending_exit(
        &mut self,
        record: ExitRecord,
        ready_failure_message: Option<String>,
        ready_reported: bool,
        now: Instant,
    ) {
        let key = (record.job_id, record.epoch);
        let attempts = self
            .pending_exits
            .get(&key)
            .map_or(1, |e| e.attempts.saturating_add(1));
        let retry_after = now + compute_retry_backoff(attempts);
        let newly_inserted = self
            .pending_exits
            .insert(
                key,
                PendingExit {
                    record,
                    ready_failure_message,
                    ready_reported,
                    retry_after,
                    attempts,
                },
            )
            .is_none();
        if newly_inserted {
            self.pending_exit_order.push_back(key);
        }
        while self.pending_exits.len() > MAX_PENDING_EXITS {
            let Some(oldest) = self.pending_exit_order.pop_front() else {
                break;
            };
            self.pending_exits.remove(&oldest);
        }
    }

    fn remove_pending_exit(&mut self, job_id: JobId, epoch: PlacementEpoch) {
        self.pending_exits.remove(&(job_id, epoch));
        if self.pending_exit_order.len() > self.pending_exits.len().saturating_mul(2).max(64) {
            self.pending_exit_order
                .retain(|k| self.pending_exits.contains_key(k));
        }
    }

    fn prune_superseded_pending_exits(&mut self, job_id: JobId, min_live_epoch: PlacementEpoch) {
        self.pending_exits
            .retain(|&(jid, ep), _| jid != job_id || ep >= min_live_epoch);
    }

    fn earliest_pending_exit_retry(&self) -> Option<Instant> {
        self.pending_exits
            .values()
            .filter(|e| !self.exits_in_flight.contains(&e.record.job_id))
            .map(|e| e.retry_after)
            .min()
    }

    /// When the lease of session `(worker_id, lease_term)` ends; `None` once it has.
    fn session_lease_expires_at(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Option<Instant> {
        self.session_leases.get(&(worker_id, lease_term)).copied()
    }

    fn extend_session_lease(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        expires_at: Instant,
    ) {
        let entry = self
            .session_leases
            .entry((worker_id, lease_term))
            .or_insert(expires_at);
        *entry = (*entry).max(expires_at);
    }

    /// Record a permanently refused job in the bounded FIFO refusal history
    /// (separate from live `self.jobs`), returning `true` if this `(job_id, create_log_index)`
    /// was newly refused (and `false` if already recorded at `>= create_log_index`).
    fn record_refused_job(
        &mut self,
        job_id: JobId,
        create_log_index: u64,
        reason: RefusalKind,
    ) -> bool {
        if let Some(&(prev_idx, _)) = self.refused_jobs.get(&job_id)
            && create_log_index <= prev_idx
        {
            return false;
        }
        self.jobs.remove(&job_id);
        let newly_inserted = self
            .refused_jobs
            .insert(job_id, (create_log_index, reason))
            .is_none();
        if newly_inserted {
            self.refused_job_order.push_back(job_id);
        }
        while self.refused_jobs.len() > MAX_REFUSED_JOBS_HISTORY {
            let Some(oldest) = self.refused_job_order.pop_front() else {
                break;
            };
            self.refused_jobs.remove(&oldest);
        }
        true
    }

    fn worker_summary(&self, worker_id: WorkerId) -> Option<WorkerSummary> {
        self.workers
            .get(&worker_id)
            .map(|w| w.to_summary(&self.worker_table, &self.reservations))
    }

    fn enqueue_pending_back(&mut self, job_id: JobId) {
        self.enqueue_pending(job_id, false);
    }

    fn enqueue_pending_front(&mut self, job_id: JobId) {
        self.enqueue_pending(job_id, true);
    }

    fn enqueue_pending(&mut self, job_id: JobId, front: bool) {
        let Some(job) = self.jobs.get_mut(&job_id) else {
            return;
        };
        if job.phase != JobPhase::Pending || job.queued || job.exiting {
            return;
        }
        job.queued = true;
        match job.batch_promote_at {
            Some(at) => {
                self.batch_backlog.insert(at, job_id);
            }
            None if front => self.pending_queue.push_front(job_id),
            None => self.pending_queue.push_back(job_id),
        }
    }

    fn candidate(&self, job_id: JobId, job: &TrackedJob, now: Instant) -> Option<CandidateJob> {
        let mut excluded: Vec<WorkerId> = job
            .excluded_workers
            .iter()
            .filter_map(|(&wid, entry)| entry.is_active(now).then_some(wid))
            .collect();
        // A worker whose session predates `SpawnSource::Bare` cannot be sent one.
        if job.request.kind != JobKind::ImageBuild && job.request.runtime == JobRuntime::Bare {
            excluded.extend(
                self.workers
                    .values()
                    .filter(|w| w.outbound.protocol_version() < SPAWN_BARE_PROTOCOL_VERSION)
                    .map(|w| w.worker_id),
            );
        }
        CandidateJob::new(job_id, job, excluded)
    }

    fn promote_due_batch_jobs(&mut self, now: Instant) {
        while let Some((at, job_id)) = self.batch_backlog.pop_due(now) {
            if let Some(job) = self.jobs.get_mut(&job_id)
                && job.phase == JobPhase::Pending
                && job.batch_promote_at == Some(at)
            {
                job.batch_promote_at = None;
                self.pending_queue.push_back(job_id);
            }
        }
    }

    fn batch_fill_due(&self, now: Instant) -> bool {
        !self.batch_backlog.is_empty() && self.batch_fill_after.is_none_or(|at| now >= at)
    }

    /// One window of waiting batch jobs, cut to this shard's share of the fleet's room above
    /// [`crate::BATCH_FLEET_HEADROOM_PERCENT`].
    fn batch_fill_candidates(&mut self, membership_shards: u16, now: Instant) -> Vec<CandidateJob> {
        let mut room = FleetRoom::measure(
            &self.worker_table,
            &self.reservations,
            self.batch_room_shards.max(membership_shards),
        );
        if room == FleetRoom::default() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (at, job_id) in self.batch_backlog.window(MAX_SPAWN_BATCH_ITEMS) {
            if self.exits_in_flight.contains(&job_id) {
                continue;
            }
            let Some(job) = self.jobs.get(&job_id) else {
                self.batch_backlog.remove(at, job_id);
                continue;
            };
            if job.phase != JobPhase::Pending || job.exiting || job.batch_promote_at != Some(at) {
                self.batch_backlog.remove(at, job_id);
                continue;
            }
            if job.retry_after.is_some_and(|r| now < r) {
                continue;
            }
            let Some(cand) = self.candidate(job_id, job, now) else {
                continue;
            };
            if room.take(job.request.cpu_millis, job.request.memory_mib) {
                out.push(cand);
            }
        }
        out
    }

    /// Release an unreflected shard reservation from `worker_id` regardless of whether
    /// the worker rejoined with a newer `LeaseTerm`.
    fn release_active_reservation(
        &mut self,
        worker_id: WorkerId,
        reservation_seq: Option<u64>,
        job_id: JobId,
    ) -> Option<WorkerSummary> {
        let released = match reservation_seq {
            Some(seq) => self.reservations.release_by_seq(worker_id, seq),
            None => false,
        };
        if !released {
            let _ = self.reservations.release_by_job(worker_id, job_id);
        }
        self.worker_summary(worker_id)
    }

    fn drain_rpcs_for_session(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> DisconnectedRpcs {
        let cancel_keys: Vec<RpcWaiterKey> = self
            .pending_cancels
            .keys()
            .copied()
            .filter(|(wid, lt, _)| *wid == worker_id && *lt == lease_term)
            .collect();
        let cancels = cancel_keys
            .into_iter()
            .filter_map(|k| self.pending_cancels.remove(&k).map(|p| p.slot))
            .collect();

        let drain_keys: Vec<RpcWaiterKey> = self
            .pending_drains
            .keys()
            .copied()
            .filter(|(wid, lt, _)| *wid == worker_id && *lt == lease_term)
            .collect();
        let drains = drain_keys
            .into_iter()
            .filter_map(|k| self.pending_drains.remove(&k))
            .collect();

        let term_keys: Vec<RpcWaiterKey> = self
            .pending_terminates
            .keys()
            .copied()
            .filter(|(wid, lt, _)| *wid == worker_id && *lt == lease_term)
            .collect();
        let terminates = term_keys
            .into_iter()
            .filter_map(|k| self.pending_terminates.remove(&k))
            .collect();

        DisconnectedRpcs {
            cancels,
            drains,
            terminates,
        }
    }

    fn prune_inactive_identities_if_needed(&mut self) {
        if self.identity_to_worker_id.len() <= MAX_REMEMBERED_IDENTITIES {
            return;
        }
        let active_ids: HashSet<WorkerId> = self.workers.keys().copied().collect();
        self.identity_to_worker_id
            .retain(|_, wid| active_ids.contains(wid));
    }

    /// Walk `pending_queue` once in bounded Wasm batches (`<= MAX_SPAWN_BATCH_ITEMS`),
    /// run the active WebAssembly plugin (with Repo Rule 6 built-in stage validation &
    /// deterministic fallback), record watermarked shard reservations, and prepare dispatches.
    /// Batch jobs due at `now` join the queue first; when nothing else is left waiting, one
    /// window of waiting batch jobs is offered within the fleet's room.
    ///
    /// Returns `(dispatches, earliest_retry_after, timed_out_exits)`. Jobs waiting for workers or
    /// in backoff stay in `pending_queue` without head-of-line blocking later jobs.
    fn prepare_dispatches(
        &mut self,
        plugin_host: &PluginHost,
        unsupported_kind_refusals: &AtomicU64,
        membership_shards: u16,
        now: Instant,
    ) -> (
        Vec<DispatchItem>,
        Option<Instant>,
        Vec<(ExitRecord, String)>,
    ) {
        #[cfg(test)]
        if let Some(events) = &self.placement_events {
            let _ = events.send(PlacementEvent::Pass);
        }
        #[cfg(test)]
        if let Some(pause) = self.pause_dispatches.take() {
            let _ = pause.recv_timeout(SLOW_RENEWAL_PATH);
        }
        self.promote_due_batch_jobs(now);
        let queue_len = self.pending_queue.len();
        if (queue_len == 0 && self.batch_backlog.is_empty()) || self.workers.is_empty() {
            return (Vec::new(), None, Vec::new());
        }

        let mut ready_jobs: Vec<CandidateJob> = Vec::with_capacity(queue_len);
        let mut earliest_retry: Option<Instant> = None;
        let mut timed_out_exits: Vec<(ExitRecord, String)> = Vec::new();
        let all_excluded_timeout = Duration::from_millis(self.all_excluded_timeout_ms);

        for _ in 0..queue_len {
            let Some(job_id) = self.pending_queue.pop_front() else {
                break;
            };
            if self.exits_in_flight.contains(&job_id) {
                self.pending_queue.push_back(job_id);
                continue;
            }
            let Some(job) = self
                .jobs
                .get(&job_id)
                .filter(|j| j.phase == JobPhase::Pending && !j.exiting)
            else {
                if let Some(j) = self.jobs.get_mut(&job_id) {
                    j.queued = false;
                }
                continue;
            };
            let (req_validation, retry_after) = (
                validate_create_request_for_placement(&job.request),
                job.retry_after,
            );

            // Defense-in-depth exhaustive JobKind + create-request check before batch placement.
            if let Err(err) = req_validation {
                let create_log_index = self.jobs.remove(&job_id).map_or(0, |j| j.create_log_index);
                let refusal = RefusalKind::from_spawn_error(err);
                if self.record_refused_job(job_id, create_log_index, refusal) {
                    let count = if matches!(err, SpawnBuildError::UnsupportedJobKind(_)) {
                        unsupported_kind_refusals
                            .fetch_add(1, Ordering::Relaxed)
                            .saturating_add(1)
                    } else {
                        unsupported_kind_refusals.load(Ordering::Relaxed)
                    };
                    self.diagnostics.send(format!(
                        "rvisor-infra-scheduler: refusing job {} in placement queue: {err} (total_unsupported_kind_refusals={count})",
                        job_id
                    ));
                }
                continue;
            }

            // Check expiring worker exclusions and bounded all-workers-excluded wait (`Issue #521`).
            let has_unexcluded_worker = self
                .workers
                .keys()
                .any(|wid| !job.excluded_workers.contains_key(wid));
            let all_live_excluded = self.workers.keys().all(|wid| {
                job.excluded_workers
                    .get(wid)
                    .is_some_and(|e| e.is_active(now))
            });
            let earliest_excl_expiry = self
                .workers
                .keys()
                .filter_map(|wid| job.excluded_workers.get(wid))
                .filter_map(|e| e.expires_at.filter(|&exp| now < exp))
                .min();

            let timed_out_exit = {
                let job = self.jobs.get_mut(&job_id).expect("checked above");
                if has_unexcluded_worker {
                    job.all_excluded_since = None;
                } else if all_live_excluded {
                    job.all_excluded_since.get_or_insert(now);
                }
                if let Some(since) = job.all_excluded_since {
                    let deadline = since + all_excluded_timeout;
                    if now >= deadline {
                        if let Some((wid, attempt, epoch)) = job.last_committed_placement {
                            job.exiting = true;
                            job.queued = false;
                            Some((
                                ExitRecord {
                                    record_version: RECORD_VERSION,
                                    job_id,
                                    reason: ExitReason::Failed,
                                    worker_id: wid,
                                    epoch,
                                    attempt,
                                    exit_code: -1,
                                    exited_at_unix_ms: unix_ms(),
                                    cpu_usec_total: 0,
                                    mem_byte_ms_total: 0,
                                },
                                format!(
                                    "all live workers remained excluded for {}ms",
                                    self.all_excluded_timeout_ms
                                ),
                            ))
                        } else {
                            None
                        }
                    } else {
                        earliest_retry = Some(earliest_retry.map_or(deadline, |e| e.min(deadline)));
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(exit_pair) = timed_out_exit {
                timed_out_exits.push(exit_pair);
                continue;
            }
            if all_live_excluded {
                if let Some(exp) = earliest_excl_expiry {
                    earliest_retry = Some(earliest_retry.map_or(exp, |e| e.min(exp)));
                }
                self.pending_queue.push_back(job_id);
                continue;
            }

            if let Some(retry_at) = retry_after
                && now < retry_at
            {
                earliest_retry = Some(earliest_retry.map_or(retry_at, |e| e.min(retry_at)));
                self.pending_queue.push_back(job_id);
                continue;
            }

            let job = self.jobs.get(&job_id).expect("checked above");
            // Refuse to wrap or saturate Attempt / PlacementEpoch counters.
            let Some(cand) = self.candidate(job_id, job, now) else {
                if let Some(j) = self.jobs.get_mut(&job_id) {
                    j.queued = false;
                }
                continue;
            };
            ready_jobs.push(cand);
        }

        if ready_jobs.is_empty() && !self.batch_fill_due(now) {
            return (Vec::new(), earliest_retry, timed_out_exits);
        }

        self.worker_table.refresh_host_eligibility(now);
        self.worker_table.sync_soa_bytes();

        let mut dispatches = Vec::new();
        let refreshed_gpus = self.refresh_gpu_jobs(&ready_jobs);
        for chunk in ready_jobs.chunks(MAX_SPAWN_BATCH_ITEMS) {
            self.place_candidates(
                chunk,
                plugin_host,
                unsupported_kind_refusals,
                now,
                &mut dispatches,
            );
        }
        // Batch fill runs after the ordinary pass has offered every ready job, and only when that
        // pass dispatched nothing, so it takes nothing a waiting job could have used this pass.
        if dispatches.is_empty() && self.batch_fill_due(now) {
            let fill = self.batch_fill_candidates(membership_shards, now);
            if !refreshed_gpus {
                self.refresh_gpu_jobs(&fill);
            }
            self.place_candidates(
                &fill,
                plugin_host,
                unsupported_kind_refusals,
                now,
                &mut dispatches,
            );
            if dispatches.is_empty() {
                self.batch_fill_after = Some(now + BATCH_FILL_BACKOFF);
            } else {
                self.batch_fill_after = None;
                self.batch_backlog.rewind();
            }
        }

        (dispatches, earliest_retry, timed_out_exits)
    }

    fn refresh_gpu_jobs(&mut self, candidates: &[CandidateJob]) -> bool {
        if !candidates.iter().any(|c| c.request.gpu_count > 0) {
            return false;
        }
        self.worker_table.gpu_jobs.clear();
        for job in self.jobs.values() {
            if job.request.gpu_count > 0
                && let Some(active) = &job.active_placement
            {
                self.worker_table
                    .gpu_jobs
                    .entry(active.worker_id)
                    .or_default()
                    .push((job.request.gpu_kind, job.request.gpu_count));
            }
        }
        true
    }

    fn place_candidates(
        &mut self,
        chunk: &[CandidateJob],
        plugin_host: &PluginHost,
        unsupported_kind_refusals: &AtomicU64,
        now: Instant,
        dispatches: &mut Vec<DispatchItem>,
    ) {
        if chunk.is_empty() {
            return;
        }
        let leader_term = self.leader_term;
        let batch_reqs: Vec<BatchPlacementRequest> =
            chunk.iter().map(|c| c.batch_req.clone()).collect();
        let result = plugin_host.place_batch(
            &self.worker_table,
            &self.reservations,
            &batch_reqs,
            self.placement_seed,
            now,
        );

        for (cand, decision) in chunk.iter().zip(result.decisions) {
            let target = decision.worker_id.and_then(|worker_id| {
                let worker = self.workers.get(&worker_id)?;
                // Membership can advertise a replacement before its spawn session connects.
                if crate::stages::check_runtime(
                    cand.request.runtime,
                    worker.probe.vivid,
                    worker.probe.vivid_partial_restore,
                )
                .is_err()
                {
                    self.exclude_worker_for_job(
                        cand.job_id,
                        worker_id,
                        ExclusionKind::Transient,
                        now,
                    );
                    return None;
                }
                Some((worker_id, worker.lease_term, Arc::clone(&worker.outbound)))
            });
            let Some((worker_id, lease_term, outbound)) = target else {
                // Keep in queue for future worker joins or capacity releases without
                // stalling later items (e.g., Spot jobs behind a waiting on-demand job).
                // A waiting batch job stays in the backlog instead.
                if self
                    .jobs
                    .get(&cand.job_id)
                    .is_some_and(|j| j.batch_promote_at.is_none())
                {
                    self.pending_queue.push_back(cand.job_id);
                }
                continue;
            };

            let attempt = Attempt(cand.next_attempt);
            let epoch = cand.next_epoch;
            // Construct and validate SpawnItem BEFORE recording any worker reservation
            // or mutating job state so unsupported/invalid requests never reserve capacity.
            let spawn_item = match build_spawn_item(cand.job_id, &cand.request, attempt, epoch) {
                Ok(item) => item,
                Err(err) => {
                    let create_log_index = self
                        .jobs
                        .remove(&cand.job_id)
                        .map_or(0, |j| j.create_log_index);
                    let refusal = RefusalKind::from_spawn_error(err);
                    if self.record_refused_job(cand.job_id, create_log_index, refusal) {
                        let count = if matches!(err, SpawnBuildError::UnsupportedJobKind(_)) {
                            unsupported_kind_refusals
                                .fetch_add(1, Ordering::Relaxed)
                                .saturating_add(1)
                        } else {
                            unsupported_kind_refusals.load(Ordering::Relaxed)
                        };
                        self.diagnostics.send(format!(
                            "rvisor-infra-scheduler: refusing job {} in dispatch build: {err} (total_unsupported_kind_refusals={count})",
                            cand.job_id
                        ));
                    }
                    continue;
                }
            };

            let limits = JobLimits {
                cpu_millis: cand.request.cpu_millis,
                memory_mib: cand.request.memory_mib,
            };
            if cand.request.gpu_count > 0 {
                self.worker_table
                    .gpu_jobs
                    .entry(worker_id)
                    .or_default()
                    .push((cand.request.gpu_kind, cand.request.gpu_count));
            }
            let res_seq = self.reservations.record(
                worker_id,
                cand.job_id,
                limits.cpu_millis,
                limits.memory_mib,
            );

            let job = self.jobs.get_mut(&cand.job_id).expect("tracked job exists");
            if let Some(at) = job.batch_promote_at {
                self.batch_backlog.remove(at, cand.job_id);
            }
            job.next_attempt = cand.following_attempt;
            job.next_epoch = PlacementEpoch(cand.following_epoch);
            job.queued = false;
            job.retry_after = None;
            job.phase = JobPhase::Placed;
            job.active_placement = Some(ActivePlacement {
                worker_id,
                lease_term,
                leader_term,
                attempt,
                epoch,
                reserved: true,
                reservation_seq: Some(res_seq),
                committing: true,
                admitted: false,
                ready: false,
                control_endpoint: None,
            });

            let placement_record = PlacementRecord::assigned(
                cand.job_id,
                worker_id,
                attempt,
                epoch,
                // Keep the unset marker for an invalid id from outside log admission.
                cand.job_id.private_network_id().unwrap_or(0),
                0,
                unix_now_ms(),
            );

            dispatches.push(DispatchItem {
                job_id: cand.job_id,
                worker_id,
                lease_term,
                leader_term,
                outbound,
                placement_record,
                spawn_item,
            });
        }
    }
}

struct CandidateJob {
    job_id: JobId,
    request: JobCreateRequest,
    next_attempt: u32,
    following_attempt: u32,
    next_epoch: PlacementEpoch,
    following_epoch: u64,
    batch_req: BatchPlacementRequest,
}

impl CandidateJob {
    fn new(job_id: JobId, job: &TrackedJob, excluded: Vec<WorkerId>) -> Option<Self> {
        Some(Self {
            job_id,
            request: job.request,
            next_attempt: job.next_attempt,
            following_attempt: job.next_attempt.checked_add(1)?,
            next_epoch: job.next_epoch,
            following_epoch: job.next_epoch.0.checked_add(1)?,
            batch_req: BatchPlacementRequest::new(job_id, job.request).with_excluded(excluded),
        })
    }
}

struct SchedulerShared {
    diagnostics: Diagnostics,
    #[cfg(test)]
    stall_started: Option<mpsc::Sender<Instant>>,
    #[cfg(test)]
    before_session_decode: Option<Box<dyn Fn(u64) + Send + Sync>>,
    #[cfg(test)]
    cancel_wait_deadline: Option<Box<dyn Fn(Instant) -> Instant + Send + Sync>>,
    #[cfg(test)]
    pipeline_event: Option<Box<dyn Fn(PipelineEvent) + Send + Sync>>,
    #[cfg(test)]
    fail_finisher_start: bool,
    serial_exits: AtomicBool,
    lease_duration_ms: u64,
    fence_margin_ms: u64,
    telemetry_interval_ms: u32,
    max_connections: usize,
    session_backlog_bytes: usize,
    tunnel_key: [u8; 32],
    log: LogHandle,
    plugin_host: PluginHost,
    state: Mutex<SchedulerState>,
    placement_cv: Condvar,
    commit_cv: Condvar,
    lease_cv: Condvar,
    stop: AtomicBool,
    next_worker_id: AtomicU64,
    next_lease_term: AtomicU64,
    next_corr_id: AtomicU64,
    next_sock_id: AtomicU64,
    unsupported_kind_refusals: AtomicU64,
    membership_shard_count: AtomicU16,
    open_sockets: Mutex<HashMap<u64, TcpStream>>,
    active_connections: Arc<(Mutex<usize>, Condvar)>,
}

impl SchedulerShared {
    #[track_caller]
    fn lock_state(&self) -> MutexGuard<'_, SchedulerState> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.taken = (Instant::now(), Location::caller());
        state
    }

    #[track_caller]
    fn after_exits<'a>(
        &self,
        mut state: MutexGuard<'a, SchedulerState>,
        blocked: impl Fn(&SchedulerState) -> Option<JobId>,
    ) -> MutexGuard<'a, SchedulerState> {
        while !state.shutdown
            && !state.exits_in_flight.is_empty()
            && let Some(_id) = blocked(&state)
        {
            #[cfg(test)]
            self.pipeline_event(PipelineEvent::Fenced(_id));
            state = self
                .commit_cv
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
            state.taken = (Instant::now(), Location::caller());
        }
        state
    }

    fn after_exit<'a>(
        &self,
        state: MutexGuard<'a, SchedulerState>,
        job: JobId,
    ) -> MutexGuard<'a, SchedulerState> {
        self.after_exits(state, |s| s.exits_in_flight.contains(&job).then_some(job))
    }

    fn after_worker_exits(
        &self,
        worker: WorkerId,
        lease_matches: impl Fn(LeaseTerm) -> bool,
    ) -> MutexGuard<'_, SchedulerState> {
        self.after_exits(self.lock_state(), |s| {
            s.exits_in_flight.iter().copied().find(|id| {
                s.jobs
                    .get(id)
                    .and_then(|j| j.active_placement.as_ref())
                    .is_some_and(|a| a.worker_id == worker && lease_matches(a.lease_term))
            })
        })
    }

    fn report_slow_placement(&self, (held, dispatches, pending): (Duration, usize, usize)) {
        self.diagnostics.send(format!(
            "rvisor-infra-scheduler: a placement pass held the scheduler's state for {held:?} ({dispatches} dispatches, {pending} jobs pending)"
        ));
    }

    fn next_correlation_id(&self) -> u64 {
        self.next_corr_id.fetch_add(1, Ordering::Relaxed)
    }

    fn is_shutdown(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn execute_dispatches(&self, dispatches: Vec<DispatchItem>) {
        // Group committed SpawnItems by (worker_id, lease_term, leader_term) so
        // multiple placements onto the same worker ship in bounded SpawnBatch chunks.
        struct WorkerBatch {
            worker_id: WorkerId,
            lease_term: LeaseTerm,
            leader_term: LeaderTerm,
            outbound: Arc<WorkerOutbound>,
            items: Vec<SpawnItem>,
        }

        let mut batches: Vec<WorkerBatch> = Vec::new();
        let mut updated_workers: HashSet<WorkerId> = HashSet::new();

        // Pre-commit re-validation: verify under one state lock pass that each dispatch is
        // still the active committing placement and the target worker's lease is live.
        let mut valid_dispatches: Vec<DispatchItem> = Vec::with_capacity(dispatches.len());
        let mut rollback_summaries: Vec<WorkerSummary> = Vec::new();
        {
            let mut state = self.lock_state();
            if state.shutdown {
                return;
            }
            let now = Instant::now();
            let mut any_rolled_back = false;
            for dispatch in dispatches {
                let attempt = dispatch.placement_record.attempt;
                let epoch = dispatch.placement_record.epoch;
                let ok = !state.shutdown
                    && state.jobs.get(&dispatch.job_id).is_some_and(|j| {
                        j.active_placement.as_ref().is_some_and(|a| {
                            a.committing
                                && a.worker_id == dispatch.worker_id
                                && a.lease_term == dispatch.lease_term
                                && a.attempt == attempt
                                && a.epoch == epoch
                        })
                    })
                    && state.workers.get(&dispatch.worker_id).is_some_and(|w| {
                        w.lease_term == dispatch.lease_term
                            && !w.draining
                            && now < w.lease_expires_at
                    });
                if ok {
                    valid_dispatches.push(dispatch);
                } else {
                    if let Some(s) = rollback_failed_commit_locked(
                        &mut state,
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.lease_term,
                        attempt,
                        epoch,
                        RollbackAction::RestoreWithoutBackoff,
                    ) {
                        rollback_summaries.push(s);
                    }
                    any_rolled_back = true;
                }
            }
            if any_rolled_back {
                self.commit_cv.notify_all();
                if !state.shutdown {
                    self.placement_cv.notify_all();
                }
            }
        }
        for s in rollback_summaries {
            let _ = self.log.register_worker(s);
        }
        if valid_dispatches.is_empty() {
            return;
        }

        let placement_inputs: Vec<(LeaderTerm, PlacementRecord)> = valid_dispatches
            .iter()
            .map(|d| (d.leader_term, d.placement_record))
            .collect();
        let mut placement_results = self.log.append_placements(placement_inputs).into_iter();

        for dispatch in valid_dispatches {
            let append_res = placement_results.next().unwrap_or_else(|| {
                PlacementAppendResult::Error("missing placement append result".into())
            });
            let attempt = dispatch.placement_record.attempt;
            let epoch = dispatch.placement_record.epoch;

            match append_res {
                PlacementAppendResult::Committed(outcome) => {
                    stage_trace::emit("placed", dispatch.job_id);
                    let should_send = {
                        let mut state = self.lock_state();
                        if state.shutdown {
                            return;
                        }
                        let now = Instant::now();
                        let mut send = false;
                        if let Some(job) = state.jobs.get_mut(&dispatch.job_id)
                            && let Some(active) = job.active_placement.as_mut()
                            && active.worker_id == dispatch.worker_id
                            && active.lease_term == dispatch.lease_term
                            && active.attempt == attempt
                            && active.epoch == epoch
                        {
                            active.committing = false;
                            job.last_committed_placement =
                                Some((dispatch.worker_id, attempt, epoch));
                            if outcome.next_epoch > job.next_epoch {
                                job.next_epoch = outcome.next_epoch;
                            }
                            job.consecutive_failures = 0;
                            job.retry_after = None;
                            send = !state.shutdown
                                && state.workers.get(&dispatch.worker_id).is_some_and(|w| {
                                    w.lease_term == dispatch.lease_term && now < w.lease_expires_at
                                });
                        }
                        state.prune_superseded_pending_exits(dispatch.job_id, epoch);
                        self.commit_cv.notify_all();
                        send
                    };

                    updated_workers.insert(dispatch.worker_id);
                    if should_send {
                        if let Some(existing) = batches.iter_mut().find(|b| {
                            b.worker_id == dispatch.worker_id
                                && b.lease_term == dispatch.lease_term
                                && b.leader_term == dispatch.leader_term
                        }) {
                            existing.items.push(dispatch.spawn_item);
                        } else {
                            batches.push(WorkerBatch {
                                worker_id: dispatch.worker_id,
                                lease_term: dispatch.lease_term,
                                leader_term: dispatch.leader_term,
                                outbound: dispatch.outbound,
                                items: vec![dispatch.spawn_item],
                            });
                        }
                    }
                }
                PlacementAppendResult::JobNotLive(_) => {
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.lease_term,
                        attempt,
                        epoch,
                        RollbackAction::EvictJob,
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
                PlacementAppendResult::LeaderTermMismatch(_) => {
                    // Refresh authoritative leader_term unconditionally (fixes both
                    // StaleLeaderTerm AND FutureLeaderTerm) before re-queueing with backoff.
                    let refreshed = self.log.ping().ok().map(|(_, term, _)| term);
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.lease_term,
                        attempt,
                        epoch,
                        RollbackAction::RefreshLeaderTermAndBackoff(refreshed),
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
                PlacementAppendResult::StaleEpoch { expected_min, .. } => {
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.lease_term,
                        attempt,
                        epoch,
                        RollbackAction::AdvanceEpochAndBackoff(expected_min),
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
                PlacementAppendResult::Error(_) => {
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.lease_term,
                        attempt,
                        epoch,
                        RollbackAction::RestoreAndBackoff,
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
            }
        }

        // Refresh worker directory capacity for workers that received committed placements.
        if !updated_workers.is_empty() && !self.is_shutdown() {
            let summaries: Vec<WorkerSummary> = {
                let state = self.lock_state();
                updated_workers
                    .into_iter()
                    .filter_map(|wid| state.worker_summary(wid))
                    .collect()
            };
            for summary in summaries {
                let _ = self.log.register_worker(summary);
            }
        }

        // Enqueue SpawnBatch frames in bounded chunks (`<= MAX_SPAWN_BATCH_ITEMS`) on
        // each worker's non-blocking outbound queue, re-checking live lease and active
        // placement immediately before sending.
        for batch in batches {
            let live_items: Vec<SpawnItem> = {
                let state = self.lock_state();
                let now = Instant::now();
                let worker_live = !state.shutdown
                    && state.workers.get(&batch.worker_id).is_some_and(|w| {
                        w.lease_term == batch.lease_term && now < w.lease_expires_at
                    });
                if !worker_live {
                    Vec::new()
                } else {
                    batch
                        .items
                        .into_iter()
                        .filter(|item| {
                            state.jobs.get(&item.job_id).is_some_and(|j| {
                                j.active_placement.as_ref().is_some_and(|a| {
                                    a.worker_id == batch.worker_id
                                        && a.lease_term == batch.lease_term
                                        && a.attempt == item.attempt
                                        && a.epoch == item.epoch
                                })
                            })
                        })
                        .collect()
                }
            };

            for chunk in live_items.chunks(MAX_SPAWN_BATCH_ITEMS) {
                let msg = WorkerMessage::SpawnBatch(SpawnBatch {
                    leader_term: batch.leader_term,
                    lease_term: batch.lease_term,
                    items: chunk.to_vec(),
                });
                let corr = self.next_correlation_id();
                if batch.outbound.enqueue(&msg, corr).is_err() {
                    // Per safe re-placement rules, do NOT immediately re-place while the
                    // worker's monotonic lease is still live; outbound is already shut down.
                    break;
                }
                for item in chunk {
                    stage_trace::emit("pushed", item.job_id);
                }
            }
        }
    }

    fn rollback_failed_commit(
        &self,
        job_id: JobId,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        attempt: Attempt,
        epoch: PlacementEpoch,
        action: RollbackAction,
    ) -> Option<WorkerSummary> {
        let mut state = self.lock_state();
        if state.shutdown {
            return None;
        }
        let summary = rollback_failed_commit_locked(
            &mut state, job_id, worker_id, lease_term, attempt, epoch, action,
        );
        self.commit_cv.notify_all();
        if !state.shutdown {
            self.placement_cv.notify_all();
        }
        summary
    }
}

enum RollbackAction {
    EvictJob,
    RestoreWithoutBackoff,
    RestoreAndBackoff,
    RefreshLeaderTermAndBackoff(Option<LeaderTerm>),
    AdvanceEpochAndBackoff(Option<PlacementEpoch>),
}

fn rollback_failed_commit_locked(
    state: &mut SchedulerState,
    job_id: JobId,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    attempt: Attempt,
    epoch: PlacementEpoch,
    action: RollbackAction,
) -> Option<WorkerSummary> {
    if let RollbackAction::RefreshLeaderTermAndBackoff(Some(term)) = action {
        state.leader_term = term;
    }

    let matches = state.jobs.get(&job_id).is_some_and(|job| {
        job.active_placement.as_ref().is_some_and(|a| {
            a.worker_id == worker_id
                && a.lease_term == lease_term
                && a.attempt == attempt
                && a.epoch == epoch
        })
    });
    if !matches {
        return None;
    }

    let release_res = match action {
        RollbackAction::EvictJob => {
            let removed = state.jobs.remove(&job_id).expect("checked above");
            removed
                .active_placement
                .and_then(|a| a.reserved.then_some(a.reservation_seq))
        }
        RollbackAction::RestoreWithoutBackoff => {
            let job = state.jobs.get_mut(&job_id).expect("checked above");
            let active = job.active_placement.take().expect("checked above");
            restore_uncommitted_counters(job, attempt, epoch, true);
            job.phase = JobPhase::Pending;
            active.reserved.then_some(active.reservation_seq)
        }
        RollbackAction::RestoreAndBackoff | RollbackAction::RefreshLeaderTermAndBackoff(_) => {
            let job = state.jobs.get_mut(&job_id).expect("checked above");
            let active = job.active_placement.take().expect("checked above");
            restore_uncommitted_counters(job, attempt, epoch, true);
            apply_retry_backoff(job);
            job.phase = JobPhase::Pending;
            active.reserved.then_some(active.reservation_seq)
        }
        RollbackAction::AdvanceEpochAndBackoff(expected_min) => {
            let job = state.jobs.get_mut(&job_id).expect("checked above");
            let active = job.active_placement.take().expect("checked above");
            restore_uncommitted_counters(job, attempt, epoch, false);
            if let Some(min_epoch) = expected_min
                && min_epoch > job.next_epoch
            {
                job.next_epoch = min_epoch;
            }
            apply_retry_backoff(job);
            job.phase = JobPhase::Pending;
            active.reserved.then_some(active.reservation_seq)
        }
    };

    let summary = release_res
        .and_then(|res_seq| state.release_active_reservation(worker_id, res_seq, job_id));
    if !matches!(action, RollbackAction::EvictJob) {
        state.enqueue_pending_back(job_id);
    }
    summary
}

fn restore_uncommitted_counters(
    job: &mut TrackedJob,
    attempt: Attempt,
    epoch: PlacementEpoch,
    restore_epoch: bool,
) {
    if job.next_attempt == attempt.0.saturating_add(1) {
        job.next_attempt = attempt.0;
    }
    if restore_epoch && job.next_epoch.0 == epoch.0.saturating_add(1) {
        job.next_epoch = epoch;
    }
}

fn compute_retry_backoff(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(10);
    let ms = INITIAL_RETRY_BACKOFF_MS
        .saturating_mul(1u64 << shift)
        .min(MAX_RETRY_BACKOFF_MS);
    Duration::from_millis(ms)
}

fn apply_retry_backoff(job: &mut TrackedJob) {
    job.consecutive_failures = job.consecutive_failures.saturating_add(1);
    job.retry_after = Some(Instant::now() + compute_retry_backoff(job.consecutive_failures));
}

struct ConnSlotGuard {
    active_connections: Arc<(Mutex<usize>, Condvar)>,
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.active_connections;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        cv.notify_all();
    }
}

struct SocketRegistryGuard {
    sock_id: u64,
    shared: Arc<SchedulerShared>,
}

impl Drop for SocketRegistryGuard {
    fn drop(&mut self) {
        let mut sockets = self
            .shared
            .open_sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sockets.remove(&self.sock_id);
    }
}

/// Running `rvisor-infra-scheduler` v0 server with clean RAII shutdown.
pub struct SchedulerServer {
    addr: SocketAddr,
    shared: Arc<SchedulerShared>,
    diagnostic_thread: Option<JoinHandle<()>>,
    accept_thread: Option<JoinHandle<()>>,
    poller_thread: Option<JoinHandle<()>>,
    placer_thread: Option<JoinHandle<()>>,
    lease_reaper_thread: Option<JoinHandle<()>>,
    shard_discovery_thread: Option<JoinHandle<()>>,
    membership_bridge: Mutex<Option<MembershipBridgeHandle>>,
}

struct SchedulerBridgeSink {
    shared: Arc<SchedulerShared>,
}

impl MembershipWorkerSink for SchedulerBridgeSink {
    fn with_tables(&self, f: &mut dyn FnMut(&mut WorkerTable, &mut ReservationTracker)) {
        let mut state = self.shared.lock_state();
        let state_ref = &mut *state;
        f(&mut state_ref.worker_table, &mut state_ref.reservations);
    }

    fn on_worker_synced(
        &self,
        record: &rvisor_infra_membership::WorkerRecord,
        locality: WorkerLocality,
        lease_expires_at: Instant,
    ) {
        let mut state = self.shared.lock_state();
        if let Some(worker) = state.workers.get_mut(&record.worker_id)
            && worker.lease_term <= record.lease_term
        {
            worker.locality = locality;
            if record.status.is_draining() {
                worker.draining = true;
            }
            if !worker.lease_reap_signaled && lease_expires_at > worker.lease_expires_at {
                worker.lease_expires_at = lease_expires_at;
                let lease_term = worker.lease_term;
                state.extend_session_lease(record.worker_id, lease_term, lease_expires_at);
            }
        }
    }

    fn on_worker_draining(&self, worker_id: WorkerId, lease_term: LeaseTerm) {
        let mut state = self.shared.lock_state();
        if let Some(worker) = state.workers.get_mut(&worker_id)
            && worker.lease_term <= lease_term
        {
            worker.draining = true;
        }
    }

    fn on_worker_departed(&self, worker_id: WorkerId, lease_term: LeaseTerm) {
        let (removed, old_outbound, rpcs) = {
            let mut state = self.shared.lock_state();
            if state
                .workers
                .get(&worker_id)
                .is_some_and(|w| w.lease_term <= lease_term)
            {
                let entry = state.workers.remove(&worker_id).expect("checked above");
                let rpcs = state.drain_rpcs_for_session(worker_id, entry.lease_term);
                let session = (entry.lease_term, entry.lease_expires_at);
                (Some(session), Some(entry.outbound), Some(rpcs))
            } else {
                (None, None, None)
            }
        };
        if let Some(outbound) = old_outbound {
            outbound.shutdown();
        }
        if let Some(rpcs) = rpcs {
            rpcs.notify_all();
        }
        if let Some((session_term, lease_expires_at)) = removed
            && !self.shared.is_shutdown()
        {
            let _ = self.shared.log.unregister_worker(worker_id);
            arm_departure_sweep(&self.shared, worker_id, session_term, lease_expires_at);
        }
    }

    fn notify_change(&self) {
        self.shared.placement_cv.notify_all();
    }
}

impl SchedulerServer {
    /// Start the scheduler server, binding `--listen` and launching the accept,
    /// log-poller, and placement threads.
    pub fn start(config: SchedulerConfig) -> io::Result<Self> {
        config.validate()?;
        let tunnel_key = match config.tunnel_key {
            Some(key) => key,
            None => generate_tunnel_key()?,
        };

        let (log_handle, shard_id, initial_leader_term) = match config.log_mode {
            LogMode::Embedded {
                state_dir,
                shard_id,
                leader_term,
                sync_mode,
            } => {
                let mut log_cfg = ShardLogConfig::persistent(state_dir, shard_id, leader_term);
                log_cfg.sync_mode = sync_mode;
                let shard_log = ShardLog::open_with_config(log_cfg)
                    .map_err(|e| io::Error::other(format!("failed to open shard log: {e}")))?;
                let shared_log = SharedShardLog::new(shard_log);
                let (sid, term, _) = shared_log.ping();
                (LogHandle::embedded_log(shared_log), sid, term)
            }
            LogMode::EmbeddedInMemory {
                shard_id,
                leader_term,
            } => {
                let shard_log = ShardLog::in_memory(shard_id, leader_term);
                let shared_log = SharedShardLog::new(shard_log);
                let (sid, term, _) = shared_log.ping();
                (LogHandle::embedded_log(shared_log), sid, term)
            }
            LogMode::EmbeddedShared(shared_log) => {
                let (sid, term, _) = shared_log.ping();
                (LogHandle::embedded_log(shared_log), sid, term)
            }
            LogMode::Remote { addr } => {
                let (remote, (sid, term, _)) = if let Some(log_mtls) = config.log_mtls {
                    RemoteLogHandle::connect_with_mtls(&addr, log_mtls)?
                } else {
                    RemoteLogHandle::connect(&addr)?
                };
                (LogHandle::remote(remote), sid, term)
            }
        };

        let plugin_host = PluginHost::with_builtin_spread(PluginHostConfig::default())
            .map_err(|e| io::Error::other(format!("failed to initialize Wasm plugin host: {e}")))?;

        let listener = bind_tcp_fast(&config.listen)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let accept_listener = if let Some(mtls_cfg) = config.mtls {
            let mtls_listener =
                SchedulerMtlsListener::from_listener(listener, mtls_cfg).map_err(|e| {
                    io::Error::other(format!("failed to initialize scheduler mTLS listener: {e}"))
                })?;
            AcceptListener::Mtls(Arc::new(mtls_listener))
        } else {
            AcceptListener::Plain(listener)
        };

        let membership_addrs = config.membership_addrs;
        let membership_mtls = config.membership_mtls;
        let probe_limit = DEFAULT_MEMBERSHIP_SHARD_PROBE_LIMIT.max(shard_id.saturating_add(1));
        let mut preferred_leader = 0usize;
        let initial_membership_shards = if membership_addrs.is_empty() {
            0
        } else {
            discover_membership_shard_count_with_mtls(
                &membership_addrs,
                &mut preferred_leader,
                DEFAULT_MEMBERSHIP_SHARD_RPC_TIMEOUT,
                probe_limit,
                membership_mtls.as_ref(),
            )
            .unwrap_or(0)
        };

        let (diagnostics, lines) = Diagnostics::channel();
        let log_handle = log_handle.with_diagnostics(diagnostics.clone());
        let mut initial_state = SchedulerState {
            batch_room_shards: config.batch_room_shards.max(1),
            exclusion_initial_backoff_ms: config.exclusion_initial_backoff_ms,
            exclusion_max_backoff_ms: config.exclusion_max_backoff_ms,
            all_excluded_timeout_ms: config.all_excluded_timeout_ms,
            ..SchedulerState::new(shard_id, initial_leader_term, diagnostics.clone())
        };

        // Reload worker identities and currently `Placed`/`Running` jobs from the log so a
        // restarted scheduler tracks active placements and sweeps departed workers (`Issue #520`).
        let mut max_worker_id: WorkerId = 0;
        let mut reloaded_workers: HashSet<WorkerId> = HashSet::new();
        let startup_lease_deadline =
            Instant::now().checked_add(Duration::from_millis(config.lease_duration_ms));

        if let Ok(existing_workers) = log_handle.list_workers() {
            for w in existing_workers {
                max_worker_id = max_worker_id.max(w.worker_id);
                if !w.identity.is_empty() {
                    initial_state
                        .identity_to_worker_id
                        .insert(w.identity, w.worker_id);
                }
            }
        }
        if let Ok(placed_jobs) = log_handle.list_placed_jobs() {
            for snap in placed_jobs {
                if validate_create_request_for_placement(&snap.request).is_err() {
                    continue;
                }
                let p = snap.placement;
                max_worker_id = max_worker_id.max(p.worker_id);
                reloaded_workers.insert(p.worker_id);
                if let Some(dl) = startup_lease_deadline {
                    initial_state.extend_session_lease(p.worker_id, LeaseTerm(0), dl);
                }
                initial_state.jobs.insert(
                    snap.job_id,
                    TrackedJob {
                        create_log_index: 0,
                        request: snap.request,
                        next_attempt: p.attempt.0.saturating_add(1),
                        next_epoch: PlacementEpoch(p.epoch.0.saturating_add(1)),
                        excluded_workers: HashMap::new(),
                        all_excluded_since: None,
                        last_committed_placement: Some((p.worker_id, p.attempt, p.epoch)),
                        phase: JobPhase::Placed,
                        queued: false,
                        exiting: false,
                        retry_after: None,
                        consecutive_failures: 0,
                        active_placement: Some(ActivePlacement {
                            worker_id: p.worker_id,
                            lease_term: LeaseTerm(0),
                            leader_term: initial_leader_term,
                            attempt: p.attempt,
                            epoch: p.epoch,
                            reserved: false,
                            reservation_seq: None,
                            committing: false,
                            admitted: true,
                            ready: snap.ready,
                            control_endpoint: (!snap.control_endpoint.is_empty())
                                .then_some(snap.control_endpoint),
                        }),
                        batch_promote_at: None,
                    },
                );
            }
        }

        let dropped = Arc::clone(&diagnostics.dropped);
        let shared = Arc::new(SchedulerShared {
            diagnostics,
            #[cfg(test)]
            stall_started: None,
            #[cfg(test)]
            before_session_decode: None,
            #[cfg(test)]
            cancel_wait_deadline: None,
            #[cfg(test)]
            pipeline_event: None,
            #[cfg(test)]
            fail_finisher_start: false,
            serial_exits: AtomicBool::new(false),
            lease_duration_ms: config.lease_duration_ms,
            fence_margin_ms: config.fence_margin_ms,
            telemetry_interval_ms: config.telemetry_interval_ms,
            max_connections: config.max_connections,
            session_backlog_bytes: SESSION_BACKLOG_TOTAL_BYTES / config.max_connections,
            tunnel_key,
            log: log_handle,
            plugin_host,
            state: Mutex::new(initial_state),
            placement_cv: Condvar::new(),
            commit_cv: Condvar::new(),
            lease_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            next_worker_id: AtomicU64::new(max_worker_id.saturating_add(1).max(1)),
            next_lease_term: AtomicU64::new(1),
            next_corr_id: AtomicU64::new(1),
            next_sock_id: AtomicU64::new(1),
            unsupported_kind_refusals: AtomicU64::new(0),
            membership_shard_count: AtomicU16::new(initial_membership_shards),
            open_sockets: Mutex::new(HashMap::new()),
            active_connections: Arc::new((Mutex::new(0usize), Condvar::new())),
        });

        if let Some(deadline) = startup_lease_deadline {
            for wid in reloaded_workers {
                arm_departure_sweep(&shared, wid, LeaseTerm(0), deadline);
            }
        }

        let poller_shared = Arc::clone(&shared);
        let poller_thread = thread::Builder::new()
            .name("rvisor-sched-poller".into())
            .spawn(move || run_log_poller(poller_shared))?;

        let placer_shared = Arc::clone(&shared);
        let placer_thread = match thread::Builder::new()
            .name("rvisor-sched-placer".into())
            .spawn(move || run_placement_loop(placer_shared))
        {
            Ok(h) => h,
            Err(err) => {
                stop_shared(&shared);
                let _ = poller_thread.join();
                return Err(err);
            }
        };

        let accept_shared = Arc::clone(&shared);
        let accept_thread = match thread::Builder::new()
            .name("rvisor-sched-accept".into())
            .spawn(move || run_accept_loop(accept_listener, accept_shared))
        {
            Ok(h) => h,
            Err(err) => {
                stop_shared(&shared);
                let _ = poller_thread.join();
                let _ = placer_thread.join();
                return Err(err);
            }
        };

        let lease_reaper_shared = Arc::clone(&shared);
        let lease_reaper_thread = match thread::Builder::new()
            .name("rvisor-sched-lease-reaper".into())
            .spawn(move || run_lease_reaper(lease_reaper_shared))
        {
            Ok(h) => h,
            Err(err) => {
                stop_shared(&shared);
                let _ = accept_thread.join();
                let _ = poller_thread.join();
                let _ = placer_thread.join();
                return Err(err);
            }
        };

        let shard_discovery_thread = if membership_addrs.is_empty() {
            None
        } else {
            let discovery_shared = Arc::clone(&shared);
            match thread::Builder::new()
                .name("rvisor-sched-shard-discovery".into())
                .spawn(move || {
                    run_membership_shard_discovery(
                        discovery_shared,
                        membership_addrs,
                        membership_mtls,
                        preferred_leader,
                        probe_limit,
                    )
                }) {
                Ok(h) => Some(h),
                Err(err) => {
                    stop_shared(&shared);
                    let _ = accept_thread.join();
                    let _ = lease_reaper_thread.join();
                    let _ = poller_thread.join();
                    let _ = placer_thread.join();
                    return Err(err);
                }
            }
        };

        let mut server = Self {
            diagnostic_thread: None,
            addr: local_addr,
            shared,
            accept_thread: Some(accept_thread),
            poller_thread: Some(poller_thread),
            placer_thread: Some(placer_thread),
            lease_reaper_thread: Some(lease_reaper_thread),
            shard_discovery_thread,
            membership_bridge: Mutex::new(None),
        };
        server.diagnostic_thread = Some(
            thread::Builder::new()
                .name("rvisor-sched-diagnostics".into())
                .spawn(move || write_lines(lines, &dropped, |line| io::stderr().write_fmt(line)))?,
        );
        Ok(server)
    }

    /// Return the bound TCP listener address (resolved when bound to port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Select serial exit handling for benchmark sessions started after this call.
    #[doc(hidden)]
    pub fn set_serial_exits(&self, serial: bool) {
        self.shared.serial_exits.store(serial, Ordering::Release);
    }

    /// Access the colocated [`SharedShardLog`] when running in embedded log mode.
    pub fn shared_log(&self) -> Option<&SharedShardLog> {
        self.shared.log.embedded()
    }

    /// Return the current number of active connected workers in the worker table.
    pub fn worker_count(&self) -> usize {
        self.shared.lock_state().workers.len()
    }

    /// Return summaries of all currently connected workers sorted by [`WorkerId`].
    pub fn workers(&self) -> Vec<WorkerSummary> {
        let state = self.shared.lock_state();
        let mut list: Vec<WorkerSummary> = state
            .workers
            .values()
            .map(|w| w.to_summary(&state.worker_table, &state.reservations))
            .collect();
        list.sort_unstable_by_key(|w| w.worker_id);
        list
    }

    /// Snapshot all 64-byte columnar [`WorkerRow`] entries sorted by `worker_id`.
    pub fn worker_table_rows(&self) -> Vec<WorkerRow> {
        self.shared.lock_state().worker_table.rows_sorted()
    }

    /// Return the current number of workers in the columnar [`WorkerTable`].
    pub fn worker_table_len(&self) -> usize {
        self.shared.lock_state().worker_table.len()
    }

    /// Look up one 64-byte [`WorkerRow`] in the columnar [`WorkerTable`].
    pub fn worker_table_row(&self, worker_id: WorkerId) -> Option<WorkerRow> {
        self.shared.lock_state().worker_table.row_by_id(worker_id)
    }

    /// Return the interned [`rvisor_protocol::GpuSlotClass`] inventory advertised by `worker_id`.
    pub fn worker_gpu_classes(&self, worker_id: WorkerId) -> Vec<rvisor_protocol::GpuSlotClass> {
        self.shared
            .lock_state()
            .worker_table
            .worker_gpu_classes(worker_id)
    }

    /// Return all worker IDs in the columnar [`WorkerTable`] matching `req`.
    pub fn filter_workers_by_gpu_requirement(
        &self,
        req: &crate::gpu_class::GpuClassRequirement,
    ) -> Vec<WorkerId> {
        self.shared
            .lock_state()
            .worker_table
            .filter_workers_by_gpu_requirement(req)
    }

    /// Evaluate a batch of placement requests against this scheduler's live columnar
    /// [`WorkerTable`], active [`ReservationTracker`], and live WebAssembly [`PluginHost`].
    pub fn place_batch(&self, requests: &[BatchPlacementRequest]) -> BatchPlacementResult {
        let mut state = self.shared.lock_state();
        let now = Instant::now();
        state.worker_table.refresh_host_eligibility(now);
        state.worker_table.sync_soa_bytes();
        let seed = state.placement_seed;
        self.shared.plugin_host.place_batch(
            &state.worker_table,
            &state.reservations,
            requests,
            seed,
            now,
        )
    }

    /// Batch jobs waiting for room, with their wall-clock start deadlines from the create record.
    pub fn deferred_batch_jobs(&self) -> Vec<(JobId, u64)> {
        let state = self.shared.lock_state();
        state
            .batch_backlog
            .iter()
            .filter_map(|(at, job_id)| {
                let job = state.jobs.get(&job_id)?;
                (job.phase == JobPhase::Pending && job.batch_promote_at == Some(at))
                    .then_some((job_id, job.request.batch_start_deadline_unix_ms))
            })
            .collect()
    }

    /// Record an unreflected pending placement reservation against `worker_id`,
    /// returning the assigned monotonic shard sequence number.
    pub fn record_reservation(
        &self,
        worker_id: WorkerId,
        job_id: JobId,
        cpu_millis: u32,
        memory_mib: u32,
    ) -> u64 {
        self.shared
            .lock_state()
            .reservations
            .record(worker_id, job_id, cpu_millis, memory_mib)
    }

    /// Return the aggregated unreflected reservations currently held for `worker_id`.
    pub fn reservation_totals(&self, worker_id: WorkerId) -> WorkerReservedTotals {
        self.shared.lock_state().reservations.totals_for(worker_id)
    }

    /// Return the total count of unreflected reservations across all workers.
    pub fn total_reservations(&self) -> usize {
        self.shared.lock_state().reservations.total_count()
    }

    /// Return the cumulative count of ingested jobs refused because their
    /// [`JobKind`] is unsupported by this scheduler (e.g. `JobKind::ImageBuild`).
    pub fn unsupported_kind_refusals(&self) -> u64 {
        self.shared
            .unsupported_kind_refusals
            .load(Ordering::Acquire)
    }

    /// Return the permanent refusal reason for `job_id`, if this scheduler
    /// explicitly refused it without placing or enqueueing it (retained up to
    /// [`MAX_REFUSED_JOBS_HISTORY`] entries in FIFO order).
    pub fn refused_job_reason(&self, job_id: JobId) -> Option<RefusalKind> {
        let state = self.shared.lock_state();
        state.refused_jobs.get(&job_id).map(|&(_, reason)| reason)
    }

    /// Attach a live [`MembershipWorkerBridge`] keeping this scheduler's columnar
    /// [`WorkerTable`] and [`ReservationTracker`] synchronized with C0 membership.
    ///
    /// Replaces and cleanly shuts down any previously attached bridge. The attached
    /// bridge is shut down and joined automatically when [`Self::shutdown`] or `Drop` runs.
    pub fn attach_membership_bridge(&self, config: MembershipBridgeConfig) -> io::Result<()> {
        let sink = SchedulerBridgeSink {
            shared: Arc::clone(&self.shared),
        };
        let handle = MembershipWorkerBridge::spawn(config, sink)?;
        let prev = self
            .membership_bridge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(handle);
        if let Some(old) = prev {
            old.shutdown();
        }
        Ok(())
    }

    /// Snapshot statistics for the currently attached membership bridge, if any.
    pub fn membership_bridge_stats(&self) -> Option<MembershipBridgeStats> {
        self.membership_bridge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(MembershipBridgeHandle::stats)
    }

    /// Return the effective shard divisor currently applied to batch fleet headroom
    /// (`max(batch_room_shards, membership_shards, telemetry_shards, 1)`).
    pub fn effective_batch_room_shards(&self) -> u16 {
        let mut state = self.shared.lock_state();
        state.worker_table.refresh_host_eligibility(Instant::now());
        let membership = self.shared.membership_shard_count.load(Ordering::Acquire);
        let telemetry = state
            .reservations
            .telemetry_shard_count(&state.worker_table);
        effective_batch_room_shards(state.batch_room_shards, membership, telemetry)
    }

    /// Update a connected worker's shape class and `(region, az, vpc)` locality metadata.
    pub fn set_worker_metadata(
        &self,
        worker_id: WorkerId,
        shape_class: ShapeClassId,
        locality: WorkerLocality,
    ) -> bool {
        let mut state = self.shared.lock_state();
        if let Some(worker) = state.workers.get_mut(&worker_id) {
            worker.shape_class = shape_class;
            worker.locality = locality;
        }
        let updated = state
            .worker_table
            .set_metadata(worker_id, shape_class, locality);
        if updated {
            self.shared.placement_cv.notify_all();
        }
        updated
    }

    /// Apply a worker telemetry batch, updating the columnar worker table, reconciling
    /// ONLY reservations with `shard_seq <= last_applied_sequence`, clearing transient
    /// `NoCapacity` exclusions when capacity frees up (`Issue #521`), and reconciling
    /// stale prior-term placements when a rejoined worker reports zero active jobs (`Issue #520`).
    pub fn apply_telemetry(&self, batch: WorkerTelemetryBatch) -> TelemetryReconcileOutcome {
        apply_telemetry_internal(&self.shared, batch, 0, None)
    }

    /// Reconcile a live worker's reported active `(job_id, epoch)` set against this
    /// scheduler's tracked prior-term placements (`active.lease_term < lease_term`).
    ///
    /// - Placements present in `active_jobs` are updated to `lease_term` and remain tracked
    ///   (so `terminate_job` and later departure sweeps work).
    /// - Prior-term placements absent from `active_jobs` (e.g. worker rejoined after losing
    ///   its journal) are ended cleanly via the exit-retry queue (`Issue #520` + `#523`).
    ///
    /// Returns the number of stranded prior-term placements scheduled for exit.
    pub fn reconcile_worker_jobs(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        active_jobs: &[(JobId, PlacementEpoch)],
    ) -> usize {
        let active_set: HashSet<(JobId, PlacementEpoch)> = active_jobs.iter().copied().collect();
        let stale_exits = {
            let mut state = self
                .shared
                .after_worker_exits(worker_id, |term| term < lease_term);
            if state.shutdown
                || !state
                    .workers
                    .get(&worker_id)
                    .is_some_and(|w| w.lease_term == lease_term)
            {
                return 0;
            }
            let mut exits = Vec::new();
            for (&job_id, job) in state.jobs.iter_mut() {
                if job.exiting {
                    continue;
                }
                let Some(a) = job.active_placement.as_mut() else {
                    continue;
                };
                if a.worker_id != worker_id || a.lease_term >= lease_term || a.committing {
                    continue;
                }
                if active_set.contains(&(job_id, a.epoch)) {
                    a.lease_term = lease_term;
                } else {
                    let reason = if a.ready {
                        ExitReason::Killed
                    } else {
                        ExitReason::Failed
                    };
                    let rec = placement_exit(job_id, a, reason);
                    let msg = (reason == ExitReason::Failed).then(|| {
                        format!(
                            "worker {} rejoined under lease {} without job {}",
                            format_worker_id(worker_id),
                            lease_term.0,
                            job_id
                        )
                    });
                    job.exiting = true;
                    exits.push((rec, msg));
                }
            }
            claim_scheduler_exits(&self.shared, &mut state, exits)
        };

        let count = stale_exits.len();
        for (flight, rec, msg) in stale_exits {
            commit_exit(flight, rec, msg, false);
        }
        count
    }

    /// Atomically swap the active placement plugin to raw `.wasm` bytes (zero downtime).
    pub fn swap_plugin_bytes(
        &self,
        name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<u64, PluginError> {
        self.shared.plugin_host.swap_plugin_bytes(name, wasm_bytes)
    }

    /// Atomically swap the active placement plugin to the built-in compiled `pack.wasm` policy.
    pub fn swap_builtin_pack(&self) -> Result<u64, PluginError> {
        self.shared.plugin_host.swap_builtin_pack()
    }

    /// Atomically swap the active placement plugin to the built-in compiled `spread.wasm` policy.
    pub fn swap_builtin_spread(&self) -> Result<u64, PluginError> {
        self.shared.plugin_host.swap_builtin_spread()
    }

    /// Return the active plugin's `(name, version)`.
    pub fn active_plugin_info(&self) -> Option<(String, u64)> {
        self.shared.plugin_host.active_plugin_info()
    }

    /// Install a candidate shadow plugin running in parallel without affecting live placements.
    pub fn set_shadow_plugin_bytes(
        &self,
        name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<(), PluginError> {
        self.shared
            .plugin_host
            .set_shadow_plugin_bytes(name, wasm_bytes)
    }

    /// Detach any active shadow plugin.
    pub fn clear_shadow_plugin(&self) {
        self.shared.plugin_host.clear_shadow_plugin();
    }

    /// Wait for all queued shadow evaluations to finish.
    pub fn flush_shadow(&self) {
        self.shared.plugin_host.flush_shadow();
    }

    /// Read cumulative shadow-mode agreement and fallback metrics.
    pub fn shadow_metrics(&self) -> ShadowMetrics {
        self.shared.plugin_host.shadow_metrics()
    }

    /// Drain completed shadow diff reports.
    pub fn take_shadow_reports(&self) -> Vec<ShadowDiffReport> {
        self.shared.plugin_host.take_shadow_reports()
    }

    /// Enable or disable deterministic batch recording for offline replay.
    pub fn set_recording_enabled(&self, enabled: bool) {
        self.shared.plugin_host.set_recording_enabled(enabled);
    }

    /// Snapshot retained [`RecordedBatch`]es.
    pub fn recorded_batches(&self) -> Vec<RecordedBatch> {
        self.shared.plugin_host.recorded_batches()
    }

    /// Return retained recent [`BatchDecisionTrace`]s.
    pub fn recent_traces(&self) -> Vec<BatchDecisionTrace> {
        self.shared.plugin_host.recent_traces()
    }

    /// Set the deterministic tie-breaking `seed` used for placement batches (`0` = lowest worker ID).
    pub fn set_placement_seed(&self, seed: u64) {
        self.shared.lock_state().placement_seed = seed;
    }

    /// Access the underlying [`PluginHost`].
    pub fn plugin_host(&self) -> &PluginHost {
        &self.shared.plugin_host
    }

    /// Look up the current live [`PlacementRecord`] for `job_id` in the backing log.
    pub fn placement(&self, job_id: JobId) -> Result<Option<PlacementRecord>, String> {
        self.shared.log.placement(job_id)
    }

    /// Safely attempt to cancel a job's active placement before re-placement.
    ///
    /// Waits for any in-flight `append_placement` commit to settle first, sends
    /// [`WorkerMessage::CancelRequest`] to the currently assigned worker, and
    /// NEVER re-places a non-refused job unless:
    /// - The worker confirms [`CancelStatus::Cancelled`], OR
    /// - The worker's monotonic lease has expired (`Instant::now() >= lease_expires_at`).
    pub fn cancel_placement(
        &self,
        job_id: JobId,
        timeout: Duration,
    ) -> Result<CancelPlacementOutcome, String> {
        let call_deadline = Instant::now() + timeout;

        enum CancelPlan {
            LeaseAlreadyExpired {
                worker_id: WorkerId,
                lease_term: LeaseTerm,
                attempt: Attempt,
                epoch: PlacementEpoch,
            },
            DisconnectedLeaseLive {
                worker_id: WorkerId,
                lease_term: LeaseTerm,
                attempt: Attempt,
                epoch: PlacementEpoch,
                lease_expires_at: Instant,
            },
            SendCancel {
                worker_id: WorkerId,
                lease_term: LeaseTerm,
                attempt: Attempt,
                epoch: PlacementEpoch,
                lease_expires_at: Instant,
                corr: u64,
                outbound: Arc<WorkerOutbound>,
                req: CancelRequest,
                slot: Arc<ReplySlot<CancelStatus>>,
            },
        }

        let plan = {
            let mut state = self.shared.lock_state();
            // Gate behind any in-flight `append_placement` so we never race between
            // `prepare_dispatches` and `execute_dispatches`.
            loop {
                state = self.shared.after_exit(state, job_id);
                if state.shutdown {
                    return Ok(CancelPlacementOutcome::TimedOutLeaseLive);
                }
                let is_committing = state
                    .jobs
                    .get(&job_id)
                    .and_then(|j| j.active_placement.as_ref())
                    .is_some_and(|a| a.committing);
                if !is_committing {
                    break;
                }
                let now = Instant::now();
                if now >= call_deadline {
                    return Ok(CancelPlacementOutcome::TimedOutLeaseLive);
                }
                let (next, _) = self
                    .shared
                    .commit_cv
                    .wait_timeout(state, call_deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                state = next;
                state.taken = (Instant::now(), Location::caller());
            }

            let now = Instant::now();
            let leader_term = state.leader_term;
            let Some(job) = state.jobs.get(&job_id) else {
                return Ok(CancelPlacementOutcome::NotPlaced);
            };
            let Some(active) = job.active_placement.clone() else {
                return Ok(CancelPlacementOutcome::NotPlaced);
            };
            let request_id = job.request.request_id;
            let deadline_unix_ms = job.request.deadline_unix_ms;

            let lease_expires_at = state
                .session_lease_expires_at(active.worker_id, active.lease_term)
                .unwrap_or(now);
            if now >= lease_expires_at {
                CancelPlan::LeaseAlreadyExpired {
                    worker_id: active.worker_id,
                    lease_term: active.lease_term,
                    attempt: active.attempt,
                    epoch: active.epoch,
                }
            } else if let Some(worker) = state
                .workers
                .get(&active.worker_id)
                .filter(|w| w.lease_term == active.lease_term)
            {
                let outbound = Arc::clone(&worker.outbound);
                let corr = self.shared.next_correlation_id();
                let slot = ReplySlot::new();
                state.pending_cancels.insert(
                    (active.worker_id, active.lease_term, corr),
                    PendingCancel {
                        request_id,
                        attempt: active.attempt,
                        slot: Arc::clone(&slot),
                    },
                );
                CancelPlan::SendCancel {
                    worker_id: active.worker_id,
                    lease_term: active.lease_term,
                    attempt: active.attempt,
                    epoch: active.epoch,
                    lease_expires_at,
                    corr,
                    outbound,
                    req: CancelRequest {
                        leader_term,
                        lease_term: active.lease_term,
                        request_id,
                        attempt: active.attempt,
                        deadline_unix_ms,
                    },
                    slot,
                }
            } else {
                CancelPlan::DisconnectedLeaseLive {
                    worker_id: active.worker_id,
                    lease_term: active.lease_term,
                    attempt: active.attempt,
                    epoch: active.epoch,
                    lease_expires_at,
                }
            }
        };

        match plan {
            CancelPlan::LeaseAlreadyExpired {
                worker_id,
                lease_term,
                attempt,
                epoch,
            } => Ok(self.requeue_after_cancel_or_expiry(
                job_id,
                worker_id,
                lease_term,
                attempt,
                epoch,
                CancelPlacementOutcome::LeaseExpiredAndRequeued,
            )),
            CancelPlan::DisconnectedLeaseLive {
                worker_id,
                lease_term,
                attempt,
                epoch,
                lease_expires_at,
            } => {
                // Worker is gone, but its monotonic lease is still live. Wait up to
                // `min(call_deadline, lease_expires_at)` before deciding.
                wait_until_deadline_or_stop(call_deadline.min(lease_expires_at), &self.shared.stop);
                if Instant::now() >= lease_expires_at {
                    Ok(self.requeue_after_cancel_or_expiry(
                        job_id,
                        worker_id,
                        lease_term,
                        attempt,
                        epoch,
                        CancelPlacementOutcome::LeaseExpiredAndRequeued,
                    ))
                } else {
                    Ok(CancelPlacementOutcome::TimedOutLeaseLive)
                }
            }
            CancelPlan::SendCancel {
                worker_id,
                lease_term,
                attempt,
                epoch,
                lease_expires_at,
                corr,
                outbound,
                req,
                slot,
            } => {
                let send_ok = outbound
                    .enqueue(&WorkerMessage::CancelRequest(req), corr)
                    .is_ok();

                #[cfg(test)]
                let lease_expires_at =
                    if send_ok && let Some(hook) = &self.shared.cancel_wait_deadline {
                        hook(lease_expires_at)
                    } else {
                        lease_expires_at
                    };
                let wait_deadline = call_deadline.min(lease_expires_at);
                let status = if send_ok {
                    slot.wait_until(wait_deadline, &self.shared.stop)
                } else {
                    None
                };

                {
                    let mut state = self.shared.lock_state();
                    state.pending_cancels.remove(&(worker_id, lease_term, corr));
                }

                // If send failed or worker disconnected before `wait_deadline`, honor
                // `min(call_deadline, lease_expires_at)` so a lease expiring within the
                // caller's timeout still fences cleanly.
                if status.is_none() && !self.shared.is_shutdown() {
                    wait_until_deadline_or_stop(wait_deadline, &self.shared.stop);
                }

                match status {
                    Some(CancelStatus::Cancelled) => Ok(self.requeue_after_cancel_or_expiry(
                        job_id,
                        worker_id,
                        lease_term,
                        attempt,
                        epoch,
                        CancelPlacementOutcome::CancelledAndRequeued,
                    )),
                    Some(CancelStatus::Running) => Ok(CancelPlacementOutcome::AlreadyRunning),
                    Some(CancelStatus::Exited) => Ok(CancelPlacementOutcome::AlreadyExited),
                    None => {
                        if Instant::now() >= lease_expires_at {
                            Ok(self.requeue_after_cancel_or_expiry(
                                job_id,
                                worker_id,
                                lease_term,
                                attempt,
                                epoch,
                                CancelPlacementOutcome::LeaseExpiredAndRequeued,
                            ))
                        } else {
                            Ok(CancelPlacementOutcome::TimedOutLeaseLive)
                        }
                    }
                }
            }
        }
    }

    fn requeue_after_cancel_or_expiry(
        &self,
        job_id: JobId,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        attempt: Attempt,
        epoch: PlacementEpoch,
        outcome: CancelPlacementOutcome,
    ) -> CancelPlacementOutcome {
        let (requeued, summary) = {
            let mut state = self.shared.after_exit(self.shared.lock_state(), job_id);
            if state.shutdown {
                return CancelPlacementOutcome::TimedOutLeaseLive;
            }
            if outcome == CancelPlacementOutcome::LeaseExpiredAndRequeued
                && state
                    .session_lease_expires_at(worker_id, lease_term)
                    .is_some_and(|at| Instant::now() < at)
            {
                return CancelPlacementOutcome::TimedOutLeaseLive;
            }
            let release_res = {
                let Some(job) = state.jobs.get_mut(&job_id) else {
                    return CancelPlacementOutcome::NotPlaced;
                };
                let matches = job.active_placement.as_ref().is_some_and(|a| {
                    a.worker_id == worker_id
                        && a.lease_term == lease_term
                        && a.attempt == attempt
                        && a.epoch == epoch
                        && !a.committing
                });
                if !matches {
                    return CancelPlacementOutcome::NotPlaced;
                }
                let active = job.active_placement.take().expect("checked above");
                job.phase = JobPhase::Pending;
                job.retry_after = None;
                active.reserved.then_some(active.reservation_seq)
            };

            state.exclude_worker_for_job(
                job_id,
                worker_id,
                ExclusionKind::Transient,
                Instant::now(),
            );
            let summary = release_res
                .and_then(|res_seq| state.release_active_reservation(worker_id, res_seq, job_id));
            state.enqueue_pending_front(job_id);
            self.shared.placement_cv.notify_all();
            (true, summary)
        };

        if let Some(s) = summary {
            let _ = self.shared.log.register_worker(s);
        }
        if requeued {
            outcome
        } else {
            CancelPlacementOutcome::NotPlaced
        }
    }

    /// Cordon a worker locally, send [`WorkerMessage::DrainRequest`], and wait for
    /// [`DrainResponse`] up to `timeout`.
    pub fn drain_worker(
        &self,
        worker_id: WorkerId,
        deadline_ms: u64,
        timeout: Duration,
    ) -> Result<Option<DrainResponse>, String> {
        let corr = self.shared.next_correlation_id();
        let (outbound, lease_term, summary, slot) = {
            let mut state = self.shared.lock_state();
            let (outbound, lease_term) = {
                let Some(worker) = state.workers.get_mut(&worker_id) else {
                    return Ok(None);
                };
                worker.draining = true;
                (Arc::clone(&worker.outbound), worker.lease_term)
            };
            state.worker_table.set_draining(worker_id, true);
            let summary = state
                .worker_summary(worker_id)
                .expect("worker exists above");
            let slot = ReplySlot::new();
            state
                .pending_drains
                .insert((worker_id, lease_term, corr), Arc::clone(&slot));
            (outbound, lease_term, summary, slot)
        };

        let _ = self.shared.log.register_worker(summary);
        let send_res = outbound.enqueue(
            &WorkerMessage::DrainRequest(DrainRequest {
                lease_term,
                deadline_ms,
            }),
            corr,
        );
        let resp = if send_res.is_ok() {
            slot.wait_until(Instant::now() + timeout, &self.shared.stop)
        } else {
            None
        };
        {
            let mut state = self.shared.lock_state();
            state.pending_drains.remove(&(worker_id, lease_term, corr));
        }
        Ok(resp)
    }

    /// Forward a [`TerminateRequest`] for `job_id` to its currently hosting worker.
    ///
    /// Supports workers that rejoined with a newer `LeaseTerm` (re-attached live wardens)
    /// by addressing the worker with its current `LeaseTerm`.
    pub fn terminate_job(
        &self,
        job_id: JobId,
        grace_ms: u32,
        timeout: Duration,
    ) -> Result<Option<TerminateResponse>, String> {
        let corr = self.shared.next_correlation_id();
        let (worker_id, worker_lease_term, outbound, req, slot) = {
            let mut state = self.shared.after_exit(self.shared.lock_state(), job_id);
            if state.shutdown {
                return Ok(None);
            }
            let leader_term = state.leader_term;
            let Some(active) = state
                .jobs
                .get(&job_id)
                .and_then(|j| j.active_placement.clone())
            else {
                return Ok(None);
            };
            let Some(worker) = state
                .workers
                .get(&active.worker_id)
                .filter(|w| w.lease_term >= active.lease_term)
            else {
                return Ok(None);
            };
            let outbound = Arc::clone(&worker.outbound);
            let current_lease_term = worker.lease_term;
            let slot = ReplySlot::new();
            state.pending_terminates.insert(
                (active.worker_id, current_lease_term, corr),
                Arc::clone(&slot),
            );
            (
                active.worker_id,
                current_lease_term,
                outbound,
                TerminateRequest {
                    leader_term,
                    lease_term: current_lease_term,
                    job_id,
                    epoch: active.epoch,
                    grace_ms,
                },
                slot,
            )
        };

        let send_res = outbound.enqueue(&WorkerMessage::TerminateRequest(req), corr);
        let resp = if send_res.is_ok() {
            slot.wait_until(Instant::now() + timeout, &self.shared.stop)
        } else {
            None
        };
        {
            let mut state = self.shared.lock_state();
            state
                .pending_terminates
                .remove(&(worker_id, worker_lease_term, corr));
        }
        Ok(resp)
    }

    /// Stop accepting connections, shut down any attached membership bridge, close
    /// all open sockets (pre-handshake, `"RVSC"`, and `"RVSP"`), wake all background
    /// threads, and join cleanly. Idempotent.
    pub fn shutdown(&mut self) {
        // Signal shared stop and abort any blocked log RPCs BEFORE joining the
        // membership bridge so an in-flight `on_worker_departed` callback calling
        // `unregister_worker` cannot stall shutdown.
        stop_shared(&self.shared);
        if let Some(bridge) = self
            .membership_bridge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            bridge.shutdown();
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.poller_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.placer_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.lease_reaper_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.shard_discovery_thread.take() {
            let _ = handle.join();
        }

        let (lock, cv) = &*self.shared.active_connections;
        let deadline = Instant::now() + SHUTDOWN_JOIN_TIMEOUT;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_count, wait_res) = cv
                .wait_timeout(count, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            count = next_count;
            if wait_res.timed_out() {
                break;
            }
        }
        drop(count);
        if let Some(handle) = self.diagnostic_thread.take() {
            self.shared.diagnostics.stop();
            let _ = handle.join();
        }
    }
}

impl Drop for SchedulerServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn wait_until_deadline_or_stop(deadline: Instant, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(10)),
        );
    }
}

fn run_membership_shard_discovery(
    shared: Arc<SchedulerShared>,
    addrs: Vec<SocketAddr>,
    membership_mtls: Option<MembershipMtlsConnector>,
    mut preferred_leader: usize,
    probe_limit: u16,
) {
    while !shared.is_shutdown() {
        wait_until_deadline_or_stop(
            Instant::now() + DEFAULT_MEMBERSHIP_SHARD_REFRESH_INTERVAL,
            &shared.stop,
        );
        if shared.is_shutdown() {
            break;
        }
        if let Some(count) = discover_membership_shard_count_with_mtls(
            &addrs,
            &mut preferred_leader,
            DEFAULT_MEMBERSHIP_SHARD_RPC_TIMEOUT,
            probe_limit,
            membership_mtls.as_ref(),
        ) {
            let prev = shared.membership_shard_count.swap(count, Ordering::AcqRel);
            if prev != count {
                shared.placement_cv.notify_all();
            }
        }
    }
}

fn stop_shared(shared: &SchedulerShared) {
    shared.stop.store(true, Ordering::Release);
    shared.log.signal_shutdown();

    let (outbounds, rpcs) = {
        let mut state = shared.lock_state();
        state.shutdown = true;
        let outbounds: Vec<Arc<WorkerOutbound>> = state
            .workers
            .values()
            .map(|w| Arc::clone(&w.outbound))
            .collect();
        let cancels: Vec<Arc<ReplySlot<CancelStatus>>> = state
            .pending_cancels
            .values()
            .map(|p| Arc::clone(&p.slot))
            .collect();
        let drains: Vec<Arc<ReplySlot<DrainResponse>>> =
            state.pending_drains.values().cloned().collect();
        let terminates: Vec<Arc<ReplySlot<TerminateResponse>>> =
            state.pending_terminates.values().cloned().collect();
        (
            outbounds,
            DisconnectedRpcs {
                cancels,
                drains,
                terminates,
            },
        )
    };

    shared.placement_cv.notify_all();
    shared.commit_cv.notify_all();
    shared.lease_cv.notify_all();
    for outbound in outbounds {
        outbound.shutdown();
    }

    // Shut down EVERY open accepted socket (pre-handshake silent peers, RVSC clients,
    // and RVSP worker sessions) so connection threads exit promptly without hanging.
    let sockets: Vec<TcpStream> = {
        let guard = shared
            .open_sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.values().filter_map(|s| s.try_clone().ok()).collect()
    };
    for sock in sockets {
        let _ = sock.shutdown(Shutdown::Both);
    }

    rpcs.notify_all();
}

/// Closes connected worker sessions once their monotonic lease lapses so the normal
/// end-of-session path (`retire_worker_session` + `arm_departure_sweep`) retires them
/// and ends their placements promptly even when the peer leaves the TCP socket open.
fn run_lease_reaper(shared: Arc<SchedulerShared>) {
    loop {
        let to_close: Vec<Arc<WorkerOutbound>> = {
            let mut state = shared.lock_state();
            loop {
                if state.shutdown || shared.is_shutdown() {
                    return;
                }
                let now = Instant::now();
                let mut expired = Vec::new();
                let mut earliest: Option<Instant> = None;
                for worker in state.workers.values_mut() {
                    if worker.lease_reap_signaled {
                        continue;
                    }
                    if now >= worker.lease_expires_at {
                        worker.lease_reap_signaled = true;
                        expired.push(Arc::clone(&worker.outbound));
                    } else {
                        earliest = Some(match earliest {
                            Some(cur) => cur.min(worker.lease_expires_at),
                            None => worker.lease_expires_at,
                        });
                    }
                }
                if !expired.is_empty() {
                    break expired;
                }
                match earliest {
                    None => {
                        state = shared
                            .lease_cv
                            .wait(state)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    Some(deadline) => {
                        let wait = deadline.saturating_duration_since(now);
                        let (next_state, _) = shared
                            .lease_cv
                            .wait_timeout(state, wait)
                            .unwrap_or_else(|e| e.into_inner());
                        state = next_state;
                    }
                }
            }
        };
        for outbound in to_close {
            outbound.shutdown();
        }
    }
}

enum AcceptListener {
    Plain(TcpListener),
    Mtls(Arc<SchedulerMtlsListener>),
}

impl AcceptListener {
    fn tcp_listener(&self) -> &TcpListener {
        match self {
            Self::Plain(listener) => listener,
            Self::Mtls(mtls) => mtls.listener(),
        }
    }

    fn mtls(&self) -> Option<Arc<SchedulerMtlsListener>> {
        match self {
            Self::Plain(_) => None,
            Self::Mtls(mtls) => Some(Arc::clone(mtls)),
        }
    }
}

fn run_accept_loop(listener: AcceptListener, shared: Arc<SchedulerShared>) {
    while !shared.is_shutdown() {
        match listener.tcp_listener().accept() {
            Ok((stream, _peer)) => {
                if shared.is_shutdown() {
                    break;
                }
                let (lock, _) = &*shared.active_connections;
                let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *count >= shared.max_connections {
                    drop(count);
                    drop(stream);
                    continue;
                }
                *count += 1;
                drop(count);

                let conn_shared = Arc::clone(&shared);
                let conn_slots = Arc::clone(&shared.active_connections);
                let conn_mtls = listener.mtls();
                let spawn_res = thread::Builder::new()
                    .name("rvisor-sched-conn".into())
                    .spawn(move || {
                        let _slot = ConnSlotGuard {
                            active_connections: conn_slots,
                        };
                        handle_accepted_stream_with_mtls(stream, conn_mtls, conn_shared);
                    });
                if spawn_res.is_err() {
                    let (lock, cv) = &*shared.active_connections;
                    let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *count = count.saturating_sub(1);
                    cv.notify_all();
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_SLEEP);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                if shared.is_shutdown() {
                    break;
                }
                thread::sleep(ACCEPT_POLL_SLEEP);
            }
        }
    }
}

#[cfg(test)]
fn handle_accepted_stream(tcp: TcpStream, shared: Arc<SchedulerShared>) {
    handle_accepted_stream_with_mtls(tcp, None, shared);
}

fn handle_accepted_stream_with_mtls(
    tcp: TcpStream,
    mtls: Option<Arc<SchedulerMtlsListener>>,
    shared: Arc<SchedulerShared>,
) {
    if tcp.set_nonblocking(false).is_err() {
        return;
    }
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_write_timeout(Some(ACTIVE_FRAME_DEADLINE));

    // Register socket immediately so `stop_shared()` can shut down silent or stalled
    // pre-handshake (including TLS 1.3 handshake) and RVSC peers cleanly.
    let sock_id = shared.next_sock_id.fetch_add(1, Ordering::Relaxed);
    let Ok(reg_clone) = tcp.try_clone() else {
        return;
    };
    {
        let mut sockets = shared
            .open_sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sockets.insert(sock_id, reg_clone);
    }
    let _sock_guard = SocketRegistryGuard {
        sock_id,
        shared: Arc::clone(&shared),
    };

    if shared.is_shutdown() {
        return;
    }

    let (mut stream, verified_peer) = match mtls {
        Some(ref mtls_listener) => match mtls_listener.accept_stream(tcp) {
            Ok((tls_stream, peer)) => (WorkerIo::Mtls(Box::new(tls_stream)), Some(peer)),
            Err(_) => return,
        },
        None => (WorkerIo::Plain(tcp), None),
    };

    if shared.is_shutdown() {
        return;
    }

    let handshake_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let Ok(Some(magic)) = read_leading_magic(&mut stream, &shared.stop, Some(handshake_deadline))
    else {
        return;
    };

    if magic == FRAME_MAGIC {
        if let Some(peer) = &verified_peer
            && peer.role != SvidRoleKind::Worker
        {
            return;
        }
        handle_worker_connection(stream, shared, handshake_deadline);
    } else if magic == CONTROL_FRAME_MAGIC
        && let Some(shared_log) = shared.log.embedded()
    {
        if let Some(peer) = &verified_peer
            && !matches!(
                peer.role,
                SvidRoleKind::Api
                    | SvidRoleKind::Scheduler
                    | SvidRoleKind::Autoscaler
                    | SvidRoleKind::Log
            )
        {
            return;
        }
        match stream {
            WorkerIo::Plain(plain_tcp) => {
                let _ = handle_control_stream(plain_tcp, true, shared_log);
            }
            WorkerIo::Mtls(tls_stream) => {
                let _ = handle_control_stream_mtls(*tls_stream, true, shared_log);
            }
        }
    }
    // In standalone `--log` mode or on unrecognized magic, drop stream cleanly.
}

/// A worker frame as it waits for its session thread: its per-connection wire sequence number
/// paired with undecoded wire bytes, so that what it holds is its wire bytes and not whatever
/// those decode to.
type QueuedFrame = (u64, FrameHeader, Vec<u8>);

fn queued_bytes(payload: &Vec<u8>) -> usize {
    size_of::<QueuedFrame>() + payload.capacity()
}

/// The bytes of one worker's frames that wait for its session thread. The frames are in an
/// unbounded channel, which allocates as it fills; `budget` is its bound, but for one frame
/// larger than it in an empty queue.
struct SessionBacklog {
    budget: usize,
    bytes: Mutex<usize>,
    room: Condvar,
}

impl SessionBacklog {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            bytes: Mutex::new(0),
            room: Condvar::new(),
        }
    }

    /// Counts a frame that fits the budget, or that is alone in the queue.
    fn count(&self, bytes: &mut usize, frame: usize) -> bool {
        let room = *bytes == 0 || bytes.saturating_add(frame) <= self.budget;
        if room {
            *bytes += frame;
        }
        room
    }

    fn try_add(&self, frame: usize) -> bool {
        self.count(
            &mut self.bytes.lock().unwrap_or_else(|e| e.into_inner()),
            frame,
        )
    }

    /// Waits for room and counts the frame; false, with nothing counted, once `go_on` is.
    fn add(&self, frame: usize, go_on: impl Fn() -> bool) -> bool {
        let mut bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        while !self.count(&mut bytes, frame) {
            if !go_on() {
                return false;
            }
            bytes = self
                .room
                .wait_timeout(bytes, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    fn remove(&self, frame: usize) {
        *self.bytes.lock().unwrap_or_else(|e| e.into_inner()) -= frame;
        self.room.notify_one();
    }
}

fn next_session_frame(
    rx: &mpsc::Receiver<QueuedFrame>,
    backlog: &SessionBacklog,
) -> Option<QueuedFrame> {
    let (frame_seq, hdr, payload) = rx.recv().ok()?;
    backlog.remove(queued_bytes(&payload));
    Some((frame_seq, hdr, payload))
}

/// What one worker's reader has waited for room in a full session backlog since the last
/// renewal it read: a steadily full backlog slows the reader to the session thread's pace
/// without any one hand-off being slow.
#[derive(Default)]
struct BacklogWait {
    waited: Duration,
    frames: u64,
}

impl BacklogWait {
    fn add(&mut self, waited: Duration) {
        self.waited += waited;
        self.frames += 1;
    }

    /// At a renewal: the frames and the wait to report, if any. The sum starts again.
    fn take(&mut self) -> Option<(u64, Duration)> {
        let Self { waited, frames } = std::mem::take(self);
        (waited >= SLOW_RENEWAL_PATH).then_some((frames, waited))
    }
}

fn handle_worker_connection(
    mut stream: WorkerIo,
    shared: Arc<SchedulerShared>,
    handshake_deadline: Instant,
) {
    // 1. First frame after `b"RVSP"` MUST be `WorkerMessage::JoinRequest` within handshake deadline.
    let Ok((hdr, WorkerMessage::JoinRequest(join_req))) = read_worker_frame_after_magic_deadline(
        &mut stream,
        FRAME_MAGIC,
        handshake_deadline,
        &shared.stop,
    ) else {
        return;
    };

    // 2. Negotiate protocol version; reject incompatible workers cleanly without registering.
    let Some(negotiated_version) =
        negotiate_protocol_version(join_req.min_protocol_version, join_req.max_protocol_version)
    else {
        return;
    };

    // 2b. Validate tunnel_addr before registering: non-empty values must parse as a socket
    //     address with a non-unspecified IP and a non-zero port so peers can send traffic to it.
    if let Err(msg) = rvisor_infra_membership::validate_tunnel_addr(&join_req.tunnel_addr) {
        shared.diagnostics.send(format!(
            "rvisor-infra-scheduler: refusing worker join (identity={:?}): {msg}",
            join_req.identity
        ));
        return;
    }

    // 3. Check shutdown & assign unique non-zero WorkerId + strictly monotonic LeaseTerm
    //    WITHOUT publishing to `state.workers` or evicting any older connection yet.
    let (worker_id, lease_term, lease_expires_at) = {
        let mut state = shared.lock_state();
        if state.shutdown || shared.is_shutdown() {
            return;
        }
        let wid = if !join_req.identity.is_empty() {
            if let Some(&existing_wid) = state.identity_to_worker_id.get(&join_req.identity) {
                existing_wid
            } else {
                let fresh = shared.next_worker_id.fetch_add(1, Ordering::Relaxed);
                state.prune_inactive_identities_if_needed();
                state
                    .identity_to_worker_id
                    .insert(join_req.identity.clone(), fresh);
                fresh
            }
        } else {
            shared.next_worker_id.fetch_add(1, Ordering::Relaxed)
        };
        let lt = LeaseTerm(shared.next_lease_term.fetch_add(1, Ordering::Relaxed));
        let Some(expires_at) =
            Instant::now().checked_add(Duration::from_millis(shared.lease_duration_ms))
        else {
            return;
        };
        (wid, lt, expires_at)
    };

    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: negotiated_version,
        worker_id,
        lease_term,
        lease_duration_ms: shared.lease_duration_ms,
        fence_margin_ms: shared.fence_margin_ms,
        tunnel_key: shared.tunnel_key,
        telemetry_interval_ms: shared.telemetry_interval_ms,
    });

    // 5. Write `JoinResponse` directly BEFORE inserting into `state.workers` or evicting
    //    any existing worker connection. If the write fails, neither `state.workers` nor
    //    the log directory is touched.
    if write_worker_frame_sync(
        &mut stream,
        negotiated_version,
        &join_resp,
        hdr.correlation_id,
        HANDSHAKE_TIMEOUT,
    )
    .is_err()
    {
        return;
    }

    let Ok((mut read_half, write_half)) = stream.into_split() else {
        return;
    };
    let Ok((outbound, writer_handle)) = WorkerOutbound::spawn_io_with_diagnostics(
        write_half,
        negotiated_version,
        Some(shared.diagnostics.clone()),
    ) else {
        return;
    };

    // 6. Atomically insert into `state.workers` ONLY if no newer `LeaseTerm` beat us,
    //    computing live reserved usage INSIDE the mutex right at insertion time.
    let (committed, initial_summary, superseded) = {
        let mut state = shared.lock_state();
        if state.shutdown || shared.is_shutdown() {
            (false, None, None)
        } else if state
            .workers
            .get(&worker_id)
            .is_some_and(|existing| existing.lease_term >= lease_term)
        {
            // Stale out-of-order concurrent join: reject without displacing newer session.
            (false, None, None)
        } else {
            let prev_meta = state
                .workers
                .get(&worker_id)
                .map(|w| (w.shape_class, w.locality));
            let shape_class = prev_meta.map_or(DEFAULT_JOIN_SHAPE_CLASS, |(sc, _)| sc);
            let locality = prev_meta
                .map(|(_, loc)| loc)
                .or_else(|| state.worker_table.locality_of(worker_id))
                .unwrap_or_default();
            let row = WorkerRow::from_probe(
                worker_id,
                lease_term,
                shape_class,
                locality,
                &join_req.probe,
            );
            let host_meta = WorkerHostMeta::from_probe(&join_req.probe, lease_expires_at);
            state.worker_table.upsert(row, host_meta);
            state.worker_table.set_worker_gpu_classes(
                worker_id,
                join_req.probe.gpu_count,
                &join_req.probe.gpu_classes,
            );
            state.reservations.advance_lease_term(worker_id, lease_term);
            let now = Instant::now();
            state.session_leases.retain(|_, at| now < *at);
            state.extend_session_lease(worker_id, lease_term, lease_expires_at);

            let entry = WorkerEntry {
                worker_id,
                identity: join_req.identity,
                listen_addr: join_req.listen_addr,
                tunnel_addr: join_req.tunnel_addr,
                probe: join_req.probe,
                shape_class,
                locality,
                lease_term,
                lease_expires_at,
                lease_reap_signaled: false,
                draining: false,
                last_renew_frame_seq: 0,
                outbound: Arc::clone(&outbound),
            };
            let summary = entry.to_summary(&state.worker_table, &state.reservations);
            let latest = state.latest_session.entry(worker_id).or_insert(lease_term);
            *latest = (*latest).max(lease_term);
            let superseded = if let Some(old) = state.workers.insert(worker_id, entry) {
                let rpcs = state.drain_rpcs_for_session(worker_id, old.lease_term);
                Some((old.outbound, rpcs))
            } else {
                None
            };
            shared.lease_cv.notify_one();
            (true, Some(summary), superseded)
        }
    };

    if !committed {
        outbound.shutdown();
        let _ = writer_handle.join();
        return;
    }

    if let Some((old_outbound, old_rpcs)) = superseded {
        old_outbound.shutdown();
        old_rpcs.notify_all();
    }

    if let Some(summary) = initial_summary {
        let _ = shared.log.register_worker(summary);
    }

    // Wake placement loop immediately so queued pending creates place onto this worker
    // in microseconds (never waiting for periodic telemetry).
    shared.placement_cv.notify_all();

    // 7. Persistent reader loop: renewals are answered here, every other frame goes in order to a
    //    session thread, so a renewal never waits behind the log appends those frames cause.
    let (tx, rx) = mpsc::channel::<QueuedFrame>();
    let backlog = Arc::new(SessionBacklog::new(shared.session_backlog_bytes));
    let session = {
        let shared = Arc::clone(&shared);
        let outbound = Arc::clone(&outbound);
        let backlog = Arc::clone(&backlog);
        thread::Builder::new()
            .name("rvisor-sched-session".into())
            .spawn(move || {
                let pipeline = ExitPipeline::default();
                let serial = shared.serial_exits.load(Ordering::Acquire);
                thread::scope(|scope| {
                    let finish = || {
                        let _close = ClosePipeline(&pipeline);
                        // Wake an idle reader too if waiting or finishing panics.
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            pipeline.finish(&shared, &outbound, worker_id, lease_term);
                        }));
                        if let Err(panic) = result {
                            outbound.shutdown();
                            let queued = {
                                let mut state = pipeline.state.lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                state.closed = true;
                                std::mem::take(&mut state.queued)
                            };
                            drop(queued);
                            std::panic::resume_unwind(panic);
                        }
                    };
                    let start = || {
                        thread::Builder::new()
                            .name("rvisor-sched-exit".into())
                            .spawn_scoped(scope, finish)
                    };
                    #[cfg(test)]
                    let start = || {
                        if shared.fail_finisher_start {
                            Err(io::Error::other("injected thread creation failure"))
                        } else {
                            start()
                        }
                    };
                    if let Err(err) = start() {
                        shared.diagnostics.send(format!(
                            "rvisor-infra-scheduler: cannot start exit finisher for worker {worker_id}: {err}"
                        ));
                        outbound.shutdown();
                        return;
                    }
                    let _close = ClosePipeline(&pipeline);
                    while pipeline.until(&shared, |s| s.outstanding < MAX_EXIT_BATCH)
                        && let Some((frame_seq, hdr, payload)) = next_session_frame(&rx, &backlog)
                    {
                        if !matches!(hdr.msg_type, EXIT_REPORT | TERMINATE_RESPONSE)
                            && !pipeline.until(&shared, |s| s.outstanding == 0)
                        {
                            break;
                        }
                        let corr = hdr.correlation_id;
                        #[cfg(test)]
                        if let Some(hook) = &shared.before_session_decode {
                            hook(corr);
                        }
                        let Ok(msg) = decode_worker_payload(&hdr, &payload) else {
                            continue;
                        };
                        drop(payload);
                        match msg {
                            WorkerMessage::ExitReport(report) => {
                                if report.record.worker_id != worker_id {
                                    continue;
                                }
                                let id = report.record.job_id;
                                let mut state = shared.after_exit(shared.lock_state(), id);
                                if state.exits_in_flight.contains(&id) {
                                    break;
                                }
                                let flight = submit_exit(&shared, &mut state, id);
                                drop(state);
                                if let Some((rec, result)) = exit_to_commit(&flight, report) {
                                    let write = flight.write(rec, result);
                                    if !pipeline.push(SessionItem::Exit(corr, rec, write, flight)) {
                                        break;
                                    }
                                    if (rec.reason == ExitReason::Moved || serial)
                                        && !pipeline.until(&shared, |s| s.outstanding == 0)
                                    {
                                        break;
                                    }
                                }
                            }
                            WorkerMessage::TerminateResponse(resp) => {
                                if !pipeline.push(SessionItem::Reply(corr, resp)) {
                                    handle_terminate_response(
                                        &shared, worker_id, lease_term, corr, resp,
                                    );
                                }
                            }
                            msg => handle_worker_message(
                                &shared,
                                worker_id,
                                lease_term,
                                corr,
                                frame_seq,
                                msg,
                            ),
                        }
                    }
                });
            })
    };
    let session = session.ok();
    let budget = backlog.budget;
    let mut backlog_wait = BacklogWait::default();
    let mut frame_seq: u64 = 0;
    while let Some(session) = &session
        && !shared.is_shutdown()
    {
        let Ok(Some((hdr, payload))) = read_worker_payload_polling(&mut read_half, &shared.stop)
        else {
            break;
        };
        // Decoded here too, so a frame that does not decode ends the connection as it arrives.
        let Ok(msg) = decode_worker_payload(&hdr, &payload) else {
            break;
        };
        frame_seq = frame_seq.saturating_add(1);
        if let WorkerMessage::LeaseRenewRequest(req) = msg {
            let corr = hdr.correlation_id;
            handle_lease_renew_request(
                &shared, worker_id, lease_term, frame_seq, &outbound, corr, req,
            );
            if let Some((frames, waited)) = backlog_wait.take() {
                shared.diagnostics.send(format!(
                    "rvisor-infra-scheduler: worker {worker_id}: a lease renewal was read after {frames} frames ahead of it waited {waited:?} in all for room in its full session backlog of {budget} bytes"
                ));
            }
            continue;
        }
        drop(msg);
        // A full backlog stops this thread, and no other reads this worker's renewals.
        let frame = queued_bytes(&payload);
        let full_since = (!backlog.try_add(frame)).then(Instant::now);
        if full_since.is_some() {
            #[cfg(test)]
            if let (Some(started), Some(full_since)) = (&shared.stall_started, full_since) {
                let _ = started.send(full_since);
            }
            let session_runs = || !shared.is_shutdown() && !session.is_finished();
            if !backlog.add(frame, session_runs) {
                break;
            }
        }
        if tx.send((frame_seq, hdr, payload)).is_err() {
            break;
        }
        if let Some(full_since) = full_since {
            let waited = full_since.elapsed();
            backlog_wait.add(waited);
            if waited >= SLOW_RENEWAL_PATH {
                shared.diagnostics.send(format!(
                    "rvisor-infra-scheduler: worker {worker_id}: handing a frame to its full session backlog of {budget} bytes took {waited:?}; no lease renewal was read meanwhile"
                ));
            }
        }
    }

    // Stop placing on this session before its queued frames drain; their RPC waiters fail after.
    let retired = retire_worker_session(&shared, worker_id, lease_term);
    if retired.is_some() && !shared.is_shutdown() {
        let _ = shared.log.unregister_worker(worker_id);
    }
    outbound.shutdown();
    drop(tx);
    let session = session.map(JoinHandle::join);
    let _ = writer_handle.join();
    cleanup_worker_disconnect(&shared, worker_id, lease_term);
    // Armed at the lease as last renewed, once the queued frames (exit reports among them) have
    // been handled, so every placement on this session still reaches a terminal record.
    if let Some(lease_expires_at) = retired
        && !shared.is_shutdown()
    {
        arm_departure_sweep(&shared, worker_id, lease_term, lease_expires_at);
    }
    if let Some(Err(panic)) = session {
        std::panic::resume_unwind(panic);
    }
}

/// Removes `(worker_id, lease_term)` from the worker set if it is still the current session,
/// returning when that session's lease ends (renewals included); `None` if it was not current.
fn retire_worker_session(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
) -> Option<Instant> {
    let mut state = shared.lock_state();
    if state
        .workers
        .get(&worker_id)
        .is_some_and(|w| w.lease_term == lease_term)
    {
        state.worker_table.remove(worker_id);
        state.workers.remove(&worker_id).map(|w| w.lease_expires_at)
    } else {
        None
    }
}

/// Once the session's lease has lapsed, the worker has fenced itself: end its placements,
/// unless a later session has joined since (it keeps them, and its own lapse sweeps them).
fn arm_departure_sweep(
    shared: &Arc<SchedulerShared>,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    lease_expires_at: Instant,
) {
    let scheduler = Arc::clone(shared);
    let sweep = move || {
        wait_until_deadline_or_stop(lease_expires_at, &scheduler.stop);
        let later_session = scheduler
            .lock_state()
            .latest_session
            .get(&worker_id)
            .is_some_and(|&t| t > lease_term);
        if !later_session && !scheduler.is_shutdown() {
            finish_departed_placements(&scheduler, worker_id, lease_term);
        }
    };
    if let Err(err) = thread::Builder::new()
        .name("departure-sweep".into())
        .spawn(sweep)
    {
        shared.diagnostics.send(format!(
            "rvisor-infra-scheduler: cannot arm departure sweep for worker {}: {err}",
            format_worker_id(worker_id)
        ));
    }
}

fn handle_worker_message(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    corr: u64,
    frame_seq: u64,
    msg: WorkerMessage,
) {
    match msg {
        WorkerMessage::SpawnAdmitReply(reply) => {
            handle_spawn_admit_reply(shared, worker_id, lease_term, reply);
        }
        WorkerMessage::SpawnReadyEvent(ev) => {
            handle_spawn_ready_event(shared, worker_id, lease_term, ev);
        }
        WorkerMessage::CancelResponse(resp) => {
            handle_cancel_response(shared, worker_id, lease_term, corr, resp);
        }
        WorkerMessage::DrainResponse(resp) => {
            handle_drain_response(shared, worker_id, lease_term, corr, resp);
        }
        WorkerMessage::TerminateResponse(resp) => {
            handle_terminate_response(shared, worker_id, lease_term, corr, resp);
        }
        WorkerMessage::TelemetryBatch(tb)
            if tb.worker_id == worker_id && tb.lease_term == lease_term =>
        {
            let batch = WorkerTelemetryBatch {
                worker_id,
                lease_term,
                telemetry_seq: 0,
                observed_at_ms: unix_now_ms(),
                free_cpu_millis: tb.free_cpu_millis,
                free_memory_mib: tb.free_memory_mib,
                active_jobs: tb.active_jobs,
                draining: tb.draining,
                reclaim_notice_ms: if tb.reclaim_notice_received {
                    u32::try_from(tb.reclaim_deadline_ms).unwrap_or(u32::MAX)
                } else {
                    0
                },
                shard_watermarks: tb
                    .watermarks
                    .into_iter()
                    .map(|w| ShardWatermark {
                        shard_id: w.shard_id,
                        last_applied_sequence: w.last_applied_sequence,
                    })
                    .collect(),
            };
            let _ = apply_telemetry_internal(shared, batch, tb.pending_exits, Some(frame_seq));
        }
        _ => {
            // Ignore unexpected message directions on an established worker session.
        }
    }
}

fn apply_telemetry_internal(
    shared: &SchedulerShared,
    batch: WorkerTelemetryBatch,
    pending_exits_count: u32,
    frame_seq: Option<u64>,
) -> TelemetryReconcileOutcome {
    let (outcome, updated_summary, stale_exits) = {
        let reconcile_prior = batch.active_jobs == 0 && pending_exits_count == 0;
        let mut state = if reconcile_prior {
            shared.after_worker_exits(batch.worker_id, |term| term < batch.lease_term)
        } else {
            shared.lock_state()
        };
        if state.shutdown {
            return TelemetryReconcileOutcome::IgnoredStaleLease;
        }
        let Some(current_lt) = state.workers.get(&batch.worker_id).map(|w| w.lease_term) else {
            return TelemetryReconcileOutcome::IgnoredStaleLease;
        };
        let outcome = state.reservations.reconcile_telemetry(&batch, current_lt);
        if matches!(outcome, TelemetryReconcileOutcome::Applied { .. }) {
            let effective_draining = if let Some(w) = state.workers.get_mut(&batch.worker_id) {
                if frame_seq.is_some_and(|seq| seq < w.last_renew_frame_seq) {
                    w.draining
                } else {
                    w.draining = batch.draining;
                    batch.draining
                }
            } else {
                batch.draining
            };
            state.worker_table.apply_telemetry_snapshot(
                batch.worker_id,
                batch.observed_at_ms,
                batch.free_cpu_millis,
                batch.free_memory_mib,
                batch.active_jobs,
                effective_draining,
                batch.reclaim_notice_ms,
            );

            // Clear transient `NoCapacity` exclusions early when fresh telemetry shows
            // sufficient free capacity for the job (`Issue #521`). Never clear `InvalidSpec`.
            if !effective_draining {
                let (free_cpu, free_mem, _) = state.reservations.apply_to_capacity(
                    batch.worker_id,
                    batch.free_cpu_millis,
                    batch.free_memory_mib,
                    batch.active_jobs,
                );
                for job in state.jobs.values_mut() {
                    if job.phase != JobPhase::Pending || job.exiting {
                        continue;
                    }
                    if job
                        .excluded_workers
                        .get(&batch.worker_id)
                        .is_some_and(|e| e.kind == ExclusionKind::NoCapacity)
                        && free_cpu >= job.request.cpu_millis
                        && free_mem >= job.request.memory_mib
                    {
                        job.excluded_workers.remove(&batch.worker_id);
                        job.all_excluded_since = None;
                    }
                }
            }

            // Reconcile prior-term placements when a rejoined worker reports zero active jobs
            // and zero pending exits (e.g. lost journal after restart, `Issue #520`).
            let mut exits = Vec::new();
            if reconcile_prior {
                for (&job_id, job) in state.jobs.iter_mut() {
                    if job.exiting {
                        continue;
                    }
                    let Some(a) = job.active_placement.as_ref() else {
                        continue;
                    };
                    if a.worker_id == batch.worker_id
                        && a.lease_term < batch.lease_term
                        && !a.committing
                    {
                        let reason = if a.ready {
                            ExitReason::Killed
                        } else {
                            ExitReason::Failed
                        };
                        let rec = placement_exit(job_id, a, reason);
                        let msg = (reason == ExitReason::Failed).then(|| {
                            format!(
                                "worker {} rejoined under lease {} with zero active jobs",
                                format_worker_id(batch.worker_id),
                                batch.lease_term.0
                            )
                        });
                        job.exiting = true;
                        exits.push((rec, msg));
                    }
                }
            }

            let summary = state.worker_summary(batch.worker_id);
            shared.placement_cv.notify_all();
            (
                outcome,
                summary,
                claim_scheduler_exits(shared, &mut state, exits),
            )
        } else {
            (outcome, None, Vec::new())
        }
    };
    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
    for (flight, rec, msg) in stale_exits {
        commit_exit(flight, rec, msg, false);
    }
    outcome
}

/// Renews only the live lease of this session's current term, and never one that has lapsed here.
///
/// The worker counts its new lease from the moment it sent this request and fences
/// `fence_margin_ms` before it ends; the scheduler counts from the later moment it handles the
/// request and frees the lease only after the full `lease_duration_ms`, so the scheduler's view
/// always ends after the worker has fenced, never before.
fn handle_lease_renew_request(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    frame_seq: u64,
    outbound: &WorkerOutbound,
    correlation_id: u64,
    req: LeaseRenewRequest,
) {
    let asked = Instant::now();
    #[cfg(test)]
    if let Some(started) = &shared.stall_started {
        let _ = started.send(asked);
    }
    let slow_wait;
    let renewed = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let waited = now.duration_since(asked);
        slow_wait = (waited >= SLOW_RENEWAL_PATH).then(|| {
            let (since, site) = state.taken;
            (waited, now.duration_since(since), site)
        });
        state.taken = (now, Location::caller());
        let expires_at = now.checked_add(Duration::from_millis(shared.lease_duration_ms));
        let worker = state.workers.get_mut(&worker_id).filter(|w| {
            req.worker_id == worker_id
                && req.current_lease_term == lease_term
                && w.lease_term == lease_term
                && !w.lease_reap_signaled
                && now < w.lease_expires_at
        });
        match (worker, expires_at) {
            (Some(worker), Some(expires_at)) => {
                worker.lease_expires_at = expires_at;
                worker.last_renew_frame_seq = frame_seq;
                let draining_changed = worker.draining != req.draining;
                worker.draining = req.draining;
                state
                    .worker_table
                    .set_lease_expires_at(worker_id, expires_at);
                state.extend_session_lease(worker_id, lease_term, expires_at);
                if draining_changed {
                    state.worker_table.set_draining(worker_id, req.draining);
                    if !req.draining {
                        shared.placement_cv.notify_all();
                    }
                }
                Some(
                    draining_changed
                        .then(|| state.worker_summary(worker_id))
                        .flatten(),
                )
            }
            _ => None,
        }
    };
    let reply = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
        worker_id: req.worker_id,
        lease_term,
        lease_duration_ms: shared.lease_duration_ms,
        fence_margin_ms: shared.fence_margin_ms,
        accepted: renewed.is_some(),
    });
    let _ = outbound.enqueue_urgent(&reply, correlation_id);
    if let Some((waited, age, site)) = slow_wait {
        shared.diagnostics.send(format!(
            "rvisor-infra-scheduler: worker {worker_id}: a lease renewal waited {waited:?} for the scheduler's state; its last recorded acquisition was {age:?} earlier at {site}"
        ));
    }
    if let Some(Some(summary)) = renewed {
        let _ = shared.log.register_worker(summary);
    }
}

fn cleanup_worker_disconnect(shared: &SchedulerShared, worker_id: WorkerId, lease_term: LeaseTerm) {
    // Always fail pending RPCs bound to THIS `(worker_id, lease_term)` session,
    // even if a newer re-join has already superseded `state.workers[worker_id]`.
    let rpcs = shared
        .lock_state()
        .drain_rpcs_for_session(worker_id, lease_term);
    rpcs.notify_all();
}

fn handle_spawn_admit_reply(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    reply: SpawnAdmitReply,
) {
    let mut updated_summary: Option<WorkerSummary> = None;
    let mut stale_leader_ctx: Option<(LeaderTerm, u64)> = None;
    let mut refused_for_good = None;

    {
        let mut state = shared.after_exit(shared.lock_state(), reply.job_id);
        if state.shutdown {
            return;
        }
        let others: Vec<WorkerId> = match reply.decision {
            AdmitDecision::Refused(RefusalReason::InvalidSpec) => state
                .workers
                .keys()
                .copied()
                .filter(|&w| w != worker_id)
                .collect(),
            _ => Vec::new(),
        };
        let Some(job) = state.jobs.get_mut(&reply.job_id) else {
            return;
        };
        if job.request.request_id != reply.request_id {
            return;
        }
        let matches = job.active_placement.as_ref().is_some_and(|a| {
            a.worker_id == worker_id
                && a.lease_term == lease_term
                && a.attempt == reply.attempt
                && !a.committing
        });
        if !matches {
            return;
        }

        match reply.decision {
            AdmitDecision::Admitted => {
                if let Some(active) = job.active_placement.as_mut() {
                    active.admitted = true;
                }
                job.all_excluded_since = None;
                job.excluded_workers.clear();
            }
            // No worker will start it: every live worker has refused its spec (a worker also
            // says `InvalidSpec` for a local read error), or the worker tombstoned the placement
            // (expired request, cancelled, or terminated before spawn arrived — issue #522).
            AdmitDecision::Refused(reason)
                if (reason == RefusalReason::InvalidSpec
                    && others.iter().all(|w| {
                        job.excluded_workers
                            .get(w)
                            .is_some_and(|e| e.kind == ExclusionKind::InvalidSpec)
                    }))
                    || reason == RefusalReason::Tombstoned =>
            {
                if !job.exiting
                    && let Some(a) = job
                        .active_placement
                        .as_ref()
                        .filter(|a| !a.admitted && !a.ready)
                {
                    let exit_reason = if reason == RefusalReason::Tombstoned
                        && job.request.deadline_unix_ms > unix_ms()
                    {
                        ExitReason::Killed
                    } else {
                        ExitReason::Failed
                    };
                    let rec = placement_exit(reply.job_id, a, exit_reason);
                    job.exiting = true;
                    refused_for_good =
                        Some((submit_exit(shared, &mut state, rec.job_id), rec, reason));
                }
            }
            AdmitDecision::Refused(reason) => {
                // Safe re-placement invariant: NEVER re-place an already-admitted or
                // ready job on a duplicate/buggy Refused frame!
                if job.exiting
                    || job
                        .active_placement
                        .as_ref()
                        .is_some_and(|a| a.admitted || a.ready)
                {
                    return;
                }

                let active = job.active_placement.take().expect("checked above");
                let create_log_index = job.create_log_index;
                job.phase = JobPhase::Pending;

                if reason != RefusalReason::StaleLeaderTerm {
                    job.retry_after = None;
                }

                let excl_kind = match reason {
                    RefusalReason::NoCapacity => Some(ExclusionKind::NoCapacity),
                    RefusalReason::InvalidSpec => Some(ExclusionKind::InvalidSpec),
                    RefusalReason::StaleLeaderTerm => None,
                    RefusalReason::Draining
                    | RefusalReason::StaleLeaseTerm
                    | RefusalReason::Tombstoned
                    | RefusalReason::UnsupportedBuild => Some(ExclusionKind::Transient),
                };
                if let Some(kind) = excl_kind {
                    state.exclude_worker_for_job(reply.job_id, worker_id, kind, Instant::now());
                }

                // Release capacity regardless of whether the worker rejoined with a
                // newer lease_term (live usage carried over on re-join).
                if active.reserved {
                    updated_summary = state.release_active_reservation(
                        worker_id,
                        active.reservation_seq,
                        reply.job_id,
                    );
                }

                // Only apply session-specific draining/expiry flags if `lease_term` still matches.
                let mut session_matched = false;
                if let Some(worker) = state
                    .workers
                    .get_mut(&worker_id)
                    .filter(|w| w.lease_term == lease_term)
                {
                    if reason == RefusalReason::Draining {
                        worker.draining = true;
                        session_matched = true;
                    }
                    if reason == RefusalReason::StaleLeaseTerm {
                        worker.lease_expires_at = Instant::now();
                        session_matched = true;
                    }
                }
                if session_matched {
                    if reason == RefusalReason::Draining {
                        state.worker_table.set_draining(worker_id, true);
                    }
                    if reason == RefusalReason::StaleLeaseTerm {
                        state
                            .worker_table
                            .set_lease_expires_at(worker_id, Instant::now());
                    }
                    updated_summary = state.worker_summary(worker_id);
                }

                if reason == RefusalReason::StaleLeaderTerm {
                    // Defer re-enqueue until `log.ping()` refreshes `leader_term` so we
                    // never amplify WAL placements against a worker ahead of the log term.
                    stale_leader_ctx = Some((active.leader_term, create_log_index));
                } else {
                    state.enqueue_pending_front(reply.job_id);
                    shared.placement_cv.notify_all();
                }
                shared.commit_cv.notify_all();
            }
        }
    }

    if let Some((flight, rec, reason)) = refused_for_good {
        let msg = format!(
            "worker {} refused the spawn: {reason:?}",
            format_worker_id(worker_id)
        );
        commit_exit(flight, rec, Some(msg), false);
        return;
    }

    if let Some((refused_leader_term, create_log_index)) = stale_leader_ctx {
        let ping_res = shared.log.ping();
        let mut state = shared.lock_state();
        if state.shutdown {
            return;
        }
        let mut advanced_term = false;
        if let Ok((_, log_term, _)) = ping_res {
            state.leader_term = log_term;
            advanced_term = log_term > refused_leader_term;
        }
        if let Some(job) = state.jobs.get_mut(&reply.job_id)
            && job.create_log_index == create_log_index
            && job.phase == JobPhase::Pending
        {
            if advanced_term {
                job.retry_after = None;
                state.enqueue_pending_front(reply.job_id);
            } else {
                // Log did not advance past the term the worker rejected; exclude this
                // worker and apply backoff so we do not loop committing WAL records.
                apply_retry_backoff(job);
                state.exclude_worker_for_job(
                    reply.job_id,
                    worker_id,
                    ExclusionKind::Transient,
                    Instant::now(),
                );
                state.enqueue_pending_back(reply.job_id);
            }
            shared.placement_cv.notify_all();
        }
    }

    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
}

fn handle_spawn_ready_event(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    ev: SpawnReadyEvent,
) {
    let (report, updated_summary) = {
        let mut state = shared.lock_state();
        if state.shutdown {
            return;
        }
        let Some(job) = state.jobs.get_mut(&ev.job_id) else {
            return;
        };
        if job.request.request_id != ev.request_id {
            return;
        }
        let matches = job.active_placement.as_ref().is_some_and(|a| {
            a.worker_id == worker_id
                && a.lease_term == lease_term
                && a.attempt == ev.attempt
                && a.epoch == ev.epoch
                && !a.committing
        });
        if !matches {
            // Ignore stale readiness events from superseded attempts, epochs, or leases.
            return;
        }

        match ev.outcome {
            ReadyOutcome::Ready { control_endpoint } => {
                if let Some(active) = job.active_placement.as_mut() {
                    active.admitted = true;
                    active.ready = true;
                    active.control_endpoint = Some(control_endpoint.clone());
                }
                job.all_excluded_since = None;
                job.excluded_workers.clear();
                (
                    ReadyReport {
                        job_id: ev.job_id,
                        attempt: ev.attempt,
                        epoch: ev.epoch,
                        ready: true,
                        control_endpoint,
                        error_code: 0,
                        error_message: String::new(),
                    },
                    None,
                )
            }
            ReadyOutcome::Failed { code, message } => {
                let release_res = job.active_placement.as_mut().and_then(|active| {
                    if active.reserved {
                        active.reserved = false;
                        Some(active.reservation_seq)
                    } else {
                        None
                    }
                });
                let summary = release_res.and_then(|res_seq| {
                    state.release_active_reservation(worker_id, res_seq, ev.job_id)
                });
                if summary.is_some() {
                    shared.placement_cv.notify_all();
                }
                (
                    ReadyReport {
                        job_id: ev.job_id,
                        attempt: ev.attempt,
                        epoch: ev.epoch,
                        ready: false,
                        control_endpoint: String::new(),
                        error_code: code,
                        error_message: message,
                    },
                    summary,
                )
            }
        }
    };

    let (job_id, ready) = (report.job_id, report.ready);
    if shared.log.report_ready(report).is_ok() && ready {
        stage_trace::emit("ready_committed", job_id);
    }
    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
}

enum SessionItem<'a> {
    Exit(u64, ExitRecord, ExitWrite<'a>, ExitFlight<'a>),
    Reply(u64, TerminateResponse),
}

#[derive(Default)]
struct PipelineState<'a> {
    queued: Vec<SessionItem<'a>>,
    // Includes the finisher's take until its last ack has been enqueued.
    outstanding: usize,
    closed: bool,
}

#[derive(Default)]
struct ExitPipeline<'a> {
    state: Mutex<PipelineState<'a>>,
    changed: Condvar,
}

struct ClosePipeline<'p, 'a>(&'p ExitPipeline<'a>);

impl Drop for ClosePipeline<'_, '_> {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed = true;
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum PipelineEvent {
    Blocked(usize),
    Fenced(JobId),
    Skipped(JobId),
    BeforeWait(u64),
    BeforeAcks(u64),
}

#[cfg(test)]
impl SchedulerShared {
    fn pipeline_event(&self, event: PipelineEvent) {
        if let Some(hook) = &self.pipeline_event {
            hook(event);
        }
    }
}

impl<'a> ExitPipeline<'a> {
    fn until(&self, _shared: &SchedulerShared, ready: impl Fn(&PipelineState<'a>) -> bool) -> bool {
        let state = self.state.lock().unwrap();
        let state = self
            .changed
            .wait_while(state, |s| {
                let blocked = !s.closed && !ready(s);
                #[cfg(test)]
                if blocked {
                    _shared.pipeline_event(PipelineEvent::Blocked(s.outstanding));
                }
                blocked
            })
            .unwrap();
        !state.closed
    }

    fn push(&self, item: SessionItem<'a>) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closed || (matches!(&item, SessionItem::Reply(..)) && state.outstanding == 0) {
            return false;
        }
        state.outstanding += 1;
        state.queued.push(item);
        self.changed.notify_one();
        true
    }

    fn finish(
        &self,
        shared: &SchedulerShared,
        outbound: &WorkerOutbound,
        worker: WorkerId,
        lease: LeaseTerm,
    ) {
        let mut items = Vec::new();
        loop {
            let state = self.state.lock().unwrap();
            let mut state = self
                .changed
                .wait_while(state, |s| s.queued.is_empty() && !s.closed)
                .unwrap();
            if state.queued.is_empty() {
                return;
            }
            std::mem::swap(&mut items, &mut state.queued);
            drop(state);
            let n = items.len();
            finish_session_items(shared, outbound, worker, lease, &mut items);
            self.state.lock().unwrap().outstanding -= n;
            self.changed.notify_all();
        }
    }
}

fn finish_session_items(
    shared: &SchedulerShared,
    outbound: &WorkerOutbound,
    worker: WorkerId,
    lease: LeaseTerm,
    items: &mut Vec<SessionItem<'_>>,
) {
    let exits = items
        .iter()
        .filter(|item| matches!(item, SessionItem::Exit(..)))
        .count();
    let mut wait = ExitWrite::waiter(exits);
    let mut acks = Vec::new();
    let enqueue = |acks: &mut Vec<(WorkerMessage, u64)>| {
        #[cfg(test)]
        if let Some((_, corr)) = acks.first() {
            shared.pipeline_event(PipelineEvent::BeforeAcks(*corr));
        }
        let _ = outbound.enqueue_all(acks);
        acks.clear();
    };
    for item in items.drain(..) {
        match item {
            SessionItem::Exit(corr, rec, write, flight) => {
                #[cfg(test)]
                shared.pipeline_event(PipelineEvent::BeforeWait(corr));
                if finish_exit(flight, rec, wait(write), None) {
                    acks.push((
                        WorkerMessage::ExitAck {
                            job_id: rec.job_id,
                            attempt: rec.attempt,
                            epoch: rec.epoch,
                        },
                        corr,
                    ));
                }
            }
            SessionItem::Reply(corr, resp) => {
                enqueue(&mut acks);
                handle_terminate_response(shared, worker, lease, corr, resp);
            }
        }
    }
    enqueue(&mut acks);
}

/// The record and result to commit for a worker's exit report, if any.
fn exit_to_commit(
    flight: &ExitFlight<'_>,
    report: ExitReport,
) -> Option<(ExitRecord, Option<BlobId>)> {
    let shared = flight.shared;
    let mut rec = report.record;
    let mut result = (!report.result.is_zero()).then_some(report.result);

    // An image build and a Vivid job are never moved; record a `Moved` report for one as
    // `Failed` with exit code `-1` and no result so it commits, releases capacity, and acks.
    if rec.reason == ExitReason::Moved {
        let (kind, runtime) = match flight.tracked {
            Some(pair) => pair,
            None => match shared.log.query_job(rec.job_id) {
                Ok(status) => {
                    let request = status.create_request?;
                    (request.kind, request.runtime)
                }
                Err(err) => {
                    shared.diagnostics.send(format!(
                        "rvisor-infra-scheduler: failed to look up moved job {}: {err}",
                        rec.job_id
                    ));
                    return None;
                }
            },
        };
        if kind == JobKind::ImageBuild || runtime == JobRuntime::Vivid {
            shared.diagnostics.send(format!(
                "rvisor-infra-scheduler: recording ExitReason::Moved as Failed for non-checkpointable job {} from worker {}",
                rec.job_id,
                format_worker_id(rec.worker_id)
            ));
            rec.reason = ExitReason::Failed;
            rec.exit_code = -1;
            result = None;
        }
    }

    Some((rec, result))
}

struct ExitFlight<'a> {
    shared: &'a SchedulerShared,
    job: JobId,
    term: LeaderTerm,
    tracked: Option<(JobKind, JobRuntime)>,
}

impl Drop for ExitFlight<'_> {
    fn drop(&mut self) {
        let mut state = self.shared.lock_state();
        state.exits_in_flight.remove(&self.job);
        self.shared.commit_cv.notify_all();
        if !state.shutdown
            && state
                .jobs
                .get(&self.job)
                .is_some_and(|j| j.phase == JobPhase::Pending)
        {
            self.shared.placement_cv.notify_all();
        }
    }
}

fn submit_exit<'a>(
    shared: &'a SchedulerShared,
    state: &mut SchedulerState,
    job: JobId,
) -> ExitFlight<'a> {
    let inserted = state.exits_in_flight.insert(job);
    debug_assert!(inserted, "duplicate exit in flight for {job}");
    ExitFlight {
        shared,
        job,
        term: state.leader_term,
        tracked: state
            .jobs
            .get(&job)
            .map(|j| (j.request.kind, j.request.runtime)),
    }
}

impl<'a> ExitFlight<'a> {
    fn write(&self, rec: ExitRecord, result: Option<BlobId>) -> ExitWrite<'a> {
        let shared = self.shared;
        let kind = self.tracked.map(|(kind, _)| kind);
        let result = if let Some(kind) = kind
            && kind != JobKind::ImageBuild
        {
            match validate_exit_result_for(kind, rec.reason, result) {
                Ok(()) => result,
                Err(reason) => {
                    shared.diagnostics.send(format!(
                        "rvisor-infra-scheduler: dropping unusable exit result for {} ({}): appending exit without result",
                        rec.job_id, reason
                    ));
                    None
                }
            }
        } else {
            result
        };

        shared.log.submit_exit(self.term, rec, result)
    }
}

/// Applies the log's answer to one exit to the scheduler's state. Returns whether the worker
/// may retire the exit from its outbox.
fn finish_exit(
    flight: ExitFlight<'_>,
    rec: ExitRecord,
    append_res: ExitAppendResult,
    retry: Option<(Option<String>, bool)>,
) -> bool {
    let shared = flight.shared;
    let (should_ack, updated_summary) = match append_res {
        ExitAppendResult::Recorded { log_index, .. } => {
            stage_trace::emit("exit_committed", rec.job_id);
            let summary = {
                let mut state = shared.lock_state();
                state.remove_pending_exit(rec.job_id, rec.epoch);
                let mut released: Option<(WorkerId, Option<u64>)> = None;
                let should_remove = state.jobs.get(&rec.job_id).is_some_and(|job| {
                    let placement_matches = job.active_placement.as_ref().is_some_and(|a| {
                        a.worker_id == rec.worker_id
                            && a.attempt == rec.attempt
                            && a.epoch == rec.epoch
                    });
                    // Only touch/evict `job` if this exit matches the tracked active
                    // placement OR has a strictly newer `log_index` than the tracked
                    // incarnation (never clobber a newer `CreateMode::Resume`!).
                    placement_matches || log_index > job.create_log_index
                });

                if should_remove && let Some(removed) = state.jobs.remove(&rec.job_id) {
                    if let Some(active) = removed.active_placement
                        && active.reserved
                    {
                        released = Some((active.worker_id, active.reservation_seq));
                    }
                    shared.commit_cv.notify_all();
                }

                let summary = released.and_then(|(wid, res_seq)| {
                    state.release_active_reservation(wid, res_seq, rec.job_id)
                });
                if summary.is_some() {
                    shared.placement_cv.notify_all();
                }
                summary
            };
            (true, summary)
        }
        ExitAppendResult::Deduplicated { .. } => {
            // Only evict/release if the exact exited placement is somehow still tracked;
            // never double-free and never clobber a newer resumed incarnation.
            let summary = {
                let mut state = shared.lock_state();
                state.remove_pending_exit(rec.job_id, rec.epoch);
                let matches = state.jobs.get(&rec.job_id).is_some_and(|job| {
                    job.active_placement.as_ref().is_some_and(|a| {
                        a.worker_id == rec.worker_id
                            && a.attempt == rec.attempt
                            && a.epoch == rec.epoch
                    }) || job.last_committed_placement
                        == Some((rec.worker_id, rec.attempt, rec.epoch))
                });
                if matches && let Some(removed) = state.jobs.remove(&rec.job_id) {
                    shared.commit_cv.notify_all();
                    let summary = removed.active_placement.and_then(|a| {
                        a.reserved
                            .then_some((a.worker_id, a.reservation_seq))
                            .and_then(|(wid, res_seq)| {
                                state.release_active_reservation(wid, res_seq, rec.job_id)
                            })
                    });
                    if summary.is_some() {
                        shared.placement_cv.notify_all();
                    }
                    summary
                } else {
                    None
                }
            };
            (true, summary)
        }
        ExitAppendResult::NonTerminalMoved { .. } => {
            let summary = {
                let mut state = shared.lock_state();
                let release_res = state.jobs.get_mut(&rec.job_id).and_then(|job| {
                    job.active_placement.as_mut().and_then(|a| {
                        if a.worker_id == rec.worker_id
                            && a.attempt == rec.attempt
                            && a.epoch == rec.epoch
                            && a.reserved
                        {
                            a.reserved = false;
                            Some(a.reservation_seq)
                        } else {
                            None
                        }
                    })
                });
                let summary = release_res.and_then(|res_seq| {
                    state.release_active_reservation(rec.worker_id, res_seq, rec.job_id)
                });
                if summary.is_some() {
                    shared.placement_cv.notify_all();
                }
                summary
            };
            (true, summary)
        }
        ExitAppendResult::StalePlacement => {
            // Obsolete attempt/epoch: ack so worker retires its outbox entry cleanly without
            // disturbing newer live placements. If this was a scheduler-initiated exit for the
            // exact placement still marked `exiting`, clean up its tracked entry and reservation.
            let summary = {
                let mut state = shared.lock_state();
                state.remove_pending_exit(rec.job_id, rec.epoch);
                let evict_exiting = state.jobs.get(&rec.job_id).is_some_and(|job| {
                    job.exiting
                        && (job.active_placement.as_ref().is_some_and(|a| {
                            a.worker_id == rec.worker_id
                                && a.attempt == rec.attempt
                                && a.epoch == rec.epoch
                        }) || job.last_committed_placement
                            == Some((rec.worker_id, rec.attempt, rec.epoch)))
                });
                if evict_exiting && let Some(removed) = state.jobs.remove(&rec.job_id) {
                    shared.commit_cv.notify_all();
                    let summary = removed.active_placement.and_then(|a| {
                        a.reserved
                            .then_some((a.worker_id, a.reservation_seq))
                            .and_then(|(wid, res_seq)| {
                                state.release_active_reservation(wid, res_seq, rec.job_id)
                            })
                    });
                    if summary.is_some() {
                        shared.placement_cv.notify_all();
                    }
                    summary
                } else {
                    None
                }
            };
            (true, summary)
        }
        ExitAppendResult::StaleLeaderTerm => {
            if let Ok((_, term, _)) = shared.log.ping() {
                let mut state = shared.lock_state();
                state.leader_term = term;
            }
            (false, None)
        }
        ExitAppendResult::Error(_) => (false, None),
    };

    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
    if !should_ack
        && !shared.is_shutdown()
        && let Some((message, reported)) = retry
    {
        shared
            .lock_state()
            .enqueue_pending_exit(rec, message, reported, Instant::now());
    }
    drop(flight);
    should_ack
}

fn claim_scheduler_exits<'a>(
    shared: &'a SchedulerShared,
    state: &mut SchedulerState,
    exits: impl IntoIterator<Item = (ExitRecord, Option<String>)>,
) -> Vec<(ExitFlight<'a>, ExitRecord, Option<String>)> {
    exits
        .into_iter()
        .map(|(rec, msg)| (submit_exit(shared, state, rec.job_id), rec, msg))
        .collect()
}

fn commit_exit(flight: ExitFlight<'_>, rec: ExitRecord, message: Option<String>, reported: bool) {
    let shared = flight.shared;
    let ready_reported = if !reported && let Some(ref message) = message {
        let report = ReadyReport {
            job_id: rec.job_id,
            attempt: rec.attempt,
            epoch: rec.epoch,
            ready: false,
            control_endpoint: String::new(),
            error_code: rec.exit_code,
            error_message: message.clone(),
        };
        shared.log.report_ready(report).is_ok()
    } else {
        true
    };

    let answer = flight.write(rec, None).wait();
    finish_exit(flight, rec, answer, Some((message, ready_reported)));
}

fn retry_pending_exits(shared: &SchedulerShared) {
    let keys: Vec<_> = shared.lock_state().pending_exits.keys().copied().collect();
    let now = Instant::now();
    for key @ (job_id, epoch) in keys {
        let (flight, entry) = {
            let mut state = shared.lock_state();
            if state.shutdown {
                return;
            }
            if state.exits_in_flight.contains(&job_id) {
                #[cfg(test)]
                shared.pipeline_event(PipelineEvent::Skipped(job_id));
                continue;
            }
            if state.jobs.get(&job_id).is_some_and(|job| {
                job.active_placement
                    .as_ref()
                    .is_some_and(|a| a.epoch > epoch)
                    || job
                        .last_committed_placement
                        .is_some_and(|(_, _, e)| e > epoch)
            }) {
                state.remove_pending_exit(job_id, epoch);
                continue;
            }
            let Some(entry) = state
                .pending_exits
                .get(&key)
                .filter(|e| e.retry_after <= now)
                .cloned()
            else {
                continue;
            };
            (submit_exit(shared, &mut state, job_id), entry)
        };
        commit_exit(
            flight,
            entry.record,
            entry.ready_failure_message,
            entry.ready_reported,
        );
    }
}

fn placement_exit(job_id: JobId, a: &ActivePlacement, reason: ExitReason) -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason,
        worker_id: a.worker_id,
        epoch: a.epoch,
        attempt: a.attempt,
        exit_code: -1,
        exited_at_unix_ms: unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// End every placement still on `worker_id` at or before `lease_term`, whose lease has lapsed
/// so it has fenced itself: `Killed` once running, `Failed` before.
fn finish_departed_placements(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
) {
    let exits = {
        let mut state = shared.after_worker_exits(worker_id, |term| term <= lease_term);
        if state.shutdown
            || state
                .latest_session
                .get(&worker_id)
                .is_some_and(|&term| term > lease_term)
        {
            return;
        }
        let mut out = Vec::new();
        for (&job_id, job) in state.jobs.iter_mut() {
            if job.exiting {
                continue;
            }
            let Some(a) = job.active_placement.as_ref() else {
                continue;
            };
            if a.worker_id == worker_id && a.lease_term <= lease_term && !a.committing {
                let reason = if a.ready {
                    ExitReason::Killed
                } else {
                    ExitReason::Failed
                };
                let msg = (reason == ExitReason::Failed).then(|| {
                    format!(
                        "worker {} departed before the spawn finished",
                        format_worker_id(worker_id)
                    )
                });
                out.push((placement_exit(job_id, a, reason), msg));
                job.exiting = true;
            }
        }
        claim_scheduler_exits(shared, &mut state, out)
    };
    for (flight, rec, msg) in exits {
        commit_exit(flight, rec, msg, false);
    }
}

fn handle_cancel_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    correlation_id: u64,
    resp: CancelResponse,
) {
    let slots: Vec<Arc<ReplySlot<CancelStatus>>> = {
        let state = shared.lock_state();
        if let Some(pending) = state
            .pending_cancels
            .get(&(worker_id, lease_term, correlation_id))
            && pending.request_id == resp.request_id
            && pending.attempt == resp.attempt
        {
            vec![Arc::clone(&pending.slot)]
        } else {
            // Fallback for mocks that do not echo correlation_id: match strictly on
            // `(worker_id, lease_term, request_id, attempt)`.
            state
                .pending_cancels
                .iter()
                .filter(|((wid, lt, _), pending)| {
                    *wid == worker_id
                        && *lt == lease_term
                        && pending.request_id == resp.request_id
                        && pending.attempt == resp.attempt
                })
                .map(|(_, pending)| Arc::clone(&pending.slot))
                .collect()
        }
    };
    for slot in slots {
        slot.deliver(resp.status);
    }
}

fn handle_drain_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    correlation_id: u64,
    resp: DrainResponse,
) {
    let (slot, summary) = {
        let mut state = shared.lock_state();
        let summary = if resp.accepted {
            let matched = state
                .workers
                .get_mut(&worker_id)
                .filter(|w| w.lease_term == lease_term)
                .map(|w| {
                    w.draining = true;
                })
                .is_some();
            if matched {
                state.worker_table.set_draining(worker_id, true);
                state.worker_summary(worker_id)
            } else {
                None
            }
        } else {
            None
        };
        let slot = state
            .pending_drains
            .get(&(worker_id, lease_term, correlation_id))
            .cloned();
        (slot, summary)
    };
    if let Some(summary) = summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
    if let Some(slot) = slot {
        slot.deliver(resp);
    }
}

fn handle_terminate_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    correlation_id: u64,
    resp: TerminateResponse,
) {
    let slot = {
        let state = shared.lock_state();
        state
            .pending_terminates
            .get(&(worker_id, lease_term, correlation_id))
            .cloned()
    };
    if let Some(slot) = slot {
        slot.deliver(resp);
    }
}

fn run_log_poller(shared: Arc<SchedulerShared>) {
    let mut after_log_index: u64 = 0;
    // Re-read skipped creates from the log once their exits finish. A later poll may
    // already have consumed unrelated creates, or the skipped job may no longer be pending.
    let mut deferred_creates = HashMap::<JobId, u64>::new();
    let poll_wait_ms = if shared.log.is_embedded() {
        EMBEDDED_POLL_WAIT_MS
    } else {
        REMOTE_POLL_WAIT_MS
    };

    while !shared.is_shutdown() {
        let effective_wait_ms = {
            let state = shared.lock_state();
            deferred_creates.retain(|job, index| {
                if state.exits_in_flight.contains(job) {
                    true
                } else {
                    after_log_index = after_log_index.min(index.saturating_sub(1));
                    false
                }
            });
            match state.earliest_pending_exit_retry() {
                Some(at) => {
                    let now = Instant::now();
                    if now >= at {
                        0
                    } else {
                        let rem = u64::try_from(at.saturating_duration_since(now).as_millis())
                            .unwrap_or(poll_wait_ms)
                            .clamp(1, 50);
                        poll_wait_ms.min(rem)
                    }
                }
                None => poll_wait_ms,
            }
        };

        match shared
            .log
            .poll_pending_creates(after_log_index, effective_wait_ms)
        {
            Ok(batch) => {
                if batch.log_index > after_log_index {
                    after_log_index = batch.log_index;
                }
                let (woke, updated_summaries) = {
                    let mut state = shared.lock_state();
                    let mut woke = false;
                    let mut summaries = Vec::new();
                    if batch.leader_term != state.leader_term {
                        state.leader_term = batch.leader_term;
                        woke = true;
                    }
                    let (now, now_unix_ms) = (Instant::now(), unix_now_ms());
                    for item in batch.items {
                        if state.exits_in_flight.contains(&item.job_id) {
                            deferred_creates
                                .entry(item.job_id)
                                .and_modify(|i| *i = (*i).min(item.log_index))
                                .or_insert(item.log_index);
                            continue;
                        }
                        let should_insert = match state.jobs.get(&item.job_id) {
                            Some(existing) => item.log_index > existing.create_log_index,
                            None => match state.refused_jobs.get(&item.job_id) {
                                Some(&(refused_idx, _)) => item.log_index > refused_idx,
                                None => true,
                            },
                        };
                        if !should_insert {
                            continue;
                        }
                        // If a newer resumed incarnation arrives before the previous
                        // incarnation's exit cleared `state.jobs`, release any reserved
                        // capacity from the overwritten placement so it never leaks.
                        if let Some(prev) = state.jobs.remove(&item.job_id) {
                            if let Some(active) = prev.active_placement
                                && active.reserved
                                && let Some(s) = state.release_active_reservation(
                                    active.worker_id,
                                    active.reservation_seq,
                                    item.job_id,
                                )
                            {
                                summaries.push(s);
                            }
                            shared.commit_cv.notify_all();
                        }
                        let next_epoch = item.next_epoch.max(PlacementEpoch(1));
                        state.prune_superseded_pending_exits(item.job_id, next_epoch);
                        // Exhaustive match on `JobKind` (no wildcard arm): future variants
                        // fail to compile until explicitly handled.
                        match item.request.kind {
                            JobKind::Sandbox | JobKind::Function | JobKind::ImageBuild => {
                                if let Err(err) =
                                    validate_create_request_for_placement(&item.request)
                                {
                                    if state.record_refused_job(
                                        item.job_id,
                                        item.log_index,
                                        RefusalKind::from_spawn_error(err),
                                    ) {
                                        shared.diagnostics.send(format!(
                                            "rvisor-infra-scheduler: refusing job {} at log_index {}: {err}",
                                            item.job_id, item.log_index
                                        ));
                                    }
                                } else {
                                    stage_trace::emit("sched_seen", item.job_id);
                                    let batch_promote_at = match item.request.flags.tier() {
                                        Ok(JobTier::Batch) => Some(batch_promote_at(
                                            item.request.batch_start_deadline_unix_ms,
                                            now_unix_ms,
                                            now,
                                        )),
                                        Ok(JobTier::OnDemand | JobTier::Spot) | Err(_) => None,
                                    };
                                    state.refused_jobs.remove(&item.job_id);
                                    state.jobs.insert(
                                        item.job_id,
                                        TrackedJob {
                                            create_log_index: item.log_index,
                                            request: item.request,
                                            next_attempt: 1,
                                            next_epoch,
                                            excluded_workers: HashMap::new(),
                                            all_excluded_since: None,
                                            last_committed_placement: None,
                                            phase: JobPhase::Pending,
                                            queued: false,
                                            exiting: false,
                                            retry_after: None,
                                            consecutive_failures: 0,
                                            active_placement: None,
                                            batch_promote_at,
                                        },
                                    );
                                    state.enqueue_pending_back(item.job_id);
                                    woke = true;
                                }
                            }
                            kind @ JobKind::Workflow => {
                                let err = UnsupportedJobKind::new(kind);
                                if state.record_refused_job(
                                    item.job_id,
                                    item.log_index,
                                    RefusalKind::UnsupportedJobKind(kind),
                                ) {
                                    let count = shared
                                        .unsupported_kind_refusals
                                        .fetch_add(1, Ordering::Relaxed)
                                        .saturating_add(1);
                                    shared.diagnostics.send(format!(
                                        "rvisor-infra-scheduler: refusing job {} at log_index {}: {err} (total_refusals={count})",
                                        item.job_id, item.log_index
                                    ));
                                }
                            }
                        }
                    }
                    (woke, summaries)
                };
                if !shared.is_shutdown() {
                    for summary in updated_summaries {
                        let _ = shared.log.register_worker(summary);
                    }
                }
                if woke {
                    shared.placement_cv.notify_all();
                }
            }
            Err(_) => {
                if shared.is_shutdown() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }

        if !shared.is_shutdown() {
            retry_pending_exits(&shared);
        }
    }
}

fn run_placement_loop(shared: Arc<SchedulerShared>) {
    loop {
        let (dispatches, timed_out_exits, slow) = {
            let mut state = shared.lock_state();
            loop {
                if state.shutdown {
                    return;
                }
                let now = Instant::now();
                let membership_shards = shared.membership_shard_count.load(Ordering::Acquire);
                let (dispatches, earliest_retry, timed_out_exits) = state.prepare_dispatches(
                    &shared.plugin_host,
                    &shared.unsupported_kind_refusals,
                    membership_shards,
                    now,
                );
                let held = now.elapsed();
                let slow = (held >= SLOW_RENEWAL_PATH)
                    .then(|| (held, dispatches.len(), state.pending_queue.len()));
                if !dispatches.is_empty() || !timed_out_exits.is_empty() {
                    let exits = timed_out_exits
                        .into_iter()
                        .map(|(rec, message)| (rec, Some(message)));
                    break (
                        dispatches,
                        claim_scheduler_exits(&shared, &mut state, exits),
                        slow,
                    );
                }
                let mut wait = if let Some(retry_at) = earliest_retry {
                    retry_at
                        .saturating_duration_since(now)
                        .clamp(Duration::from_millis(1), Duration::from_millis(200))
                } else if state.pending_queue.is_empty() {
                    Duration::from_millis(200)
                } else {
                    Duration::from_millis(50)
                };
                if let Some(at) = state.batch_backlog.next_promotion() {
                    wait = wait.min(
                        at.saturating_duration_since(now)
                            .max(Duration::from_millis(1)),
                    );
                }
                let (next, _timeout) = shared
                    .placement_cv
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|e| e.into_inner());
                state = next;
                let acquired = (Instant::now(), Location::caller());
                state.taken = acquired;
                #[cfg(test)]
                if let Some(events) = &state.placement_events {
                    let _ =
                        events.send(PlacementEvent::WaitReturned(acquired, _timeout.timed_out()));
                }
                if slow.is_some() {
                    break (dispatches, Vec::new(), slow);
                }
            }
        };
        if let Some(slow) = slow {
            shared.report_slow_placement(slow);
        }

        for (flight, rec, msg) in timed_out_exits {
            commit_exit(flight, rec, msg, false);
        }
        if !dispatches.is_empty() {
            shared.execute_dispatches(dispatches);
        }
    }
}

/// Build a worker [`SpawnItem`] from a [`JobCreateRequest`], refusing any
/// unsupported [`JobKind`] or malformed image build request by name before dispatch.
pub fn build_spawn_item(
    job_id: JobId,
    req: &JobCreateRequest,
    attempt: Attempt,
    epoch: PlacementEpoch,
) -> Result<SpawnItem, SpawnBuildError> {
    validate_create_request_for_placement(req)?;

    let (source, mode) = match req.kind {
        JobKind::ImageBuild => (
            SpawnSource::ImageBuild {
                spec: BlobId::new(req.blob_tag, req.spec_digest),
            },
            SpawnMode::Clone,
        ),
        JobKind::Sandbox | JobKind::Function => {
            let spec_blob = if req.spec_digest != [0u8; 32] {
                BlobId::new(req.blob_tag, req.spec_digest)
            } else {
                BlobId::ZERO
            };
            let source = match req.runtime {
                JobRuntime::Bare => SpawnSource::Bare { spec: spec_blob },
                JobRuntime::Rvisor | JobRuntime::Vivid if req.manifest_digest != [0u8; 32] => {
                    SpawnSource::Manifest {
                        manifest: BlobId::new(req.blob_tag, req.manifest_digest),
                        spec: spec_blob,
                    }
                }
                JobRuntime::Rvisor | JobRuntime::Vivid => SpawnSource::ColdBoot { spec: spec_blob },
            };
            let mode = match req.flags.mode() {
                CreateMode::Create => SpawnMode::Clone,
                CreateMode::Resume => SpawnMode::Resume,
            };
            (source, mode)
        }
        kind @ JobKind::Workflow => {
            return Err(SpawnBuildError::UnsupportedJobKind(
                UnsupportedJobKind::new(kind),
            ));
        }
    };

    Ok(SpawnItem {
        gpu_count: req.gpu_count,
        gpu_kind: req.gpu_kind,
        request_id: req.request_id,
        job_id,
        attempt,
        epoch,
        source,
        mode,
        runtime: req.runtime,
        limits: JobLimits {
            cpu_millis: req.cpu_millis,
            memory_mib: req.memory_mib,
        },
        deadline_unix_ms: req.deadline_unix_ms,
        tenant_id: req.tenant_id,
        environment_id: req.environment_id,
        mesh_ids: req.mesh_ids,
    })
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn bind_tcp_fast(addr: &str) -> io::Result<TcpListener> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        TcpListener::bind(sock)
    } else {
        TcpListener::bind(addr)
    }
}

/// Read 32 bytes of cryptographic entropy from `/dev/urandom`, failing closed
/// if the OS entropy source cannot be opened, read, or returns all zeros.
fn generate_tunnel_key() -> io::Result<[u8; 32]> {
    let mut key = [0u8; 32];
    let mut urandom = File::open("/dev/urandom")?;
    urandom.read_exact(&mut key)?;
    if key == [0u8; 32] {
        return Err(io::Error::other(
            "OS entropy source returned an all-zero tunnel key",
        ));
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_protocol::{
        AffinityHint, BlobClass, BlobTag, CreateFlags, HashAlgorithm, JobTier, PreemptionOutcome,
        RECORD_VERSION,
    };

    fn sample_create_request(kind: JobKind) -> JobCreateRequest {
        JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 42,
            request_id: [0x11; 16],
            manifest_digest: [0u8; 32],
            spec_digest: [0x22; 32],
            cpu_millis: 500,
            memory_mib: 256,
            deadline_unix_ms: 9_000_000_000_000,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
                false,
            ),
            policy_id: 0,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        }
    }

    #[test]
    fn vivid_spawn_preserves_runtime_mode_and_snapshot_source() {
        let mut req = JobCreateRequest {
            runtime: JobRuntime::Vivid,
            ..sample_create_request(JobKind::Sandbox)
        };
        let spec = BlobId::new(req.blob_tag, req.spec_digest);
        let build = |req: &JobCreateRequest| {
            build_spawn_item(JobId::new(0, 8), req, Attempt(1), PlacementEpoch(1))
        };
        for (mode, expected_mode) in [
            (CreateMode::Create, SpawnMode::Clone),
            (CreateMode::Resume, SpawnMode::Resume),
        ] {
            req.flags =
                CreateFlags::new(mode, JobTier::OnDemand, PreemptionOutcome::Terminate, false);
            for digest in [[0; 32], [0x98; 32]] {
                req.manifest_digest = digest;
                let item = build(&req).unwrap();
                assert_eq!(item.runtime, JobRuntime::Vivid);
                assert_eq!(item.mode, expected_mode);
                assert_eq!(
                    item.source,
                    if digest == [0; 32] {
                        SpawnSource::ColdBoot { spec }
                    } else {
                        SpawnSource::Manifest {
                            manifest: BlobId::new(req.blob_tag, digest),
                            spec,
                        }
                    }
                );
            }
        }
        for kind in [JobKind::Function, JobKind::ImageBuild] {
            assert_eq!(
                build(&JobCreateRequest { kind, ..req }),
                Err(SpawnBuildError::UnsupportedRuntime(JobRuntime::Vivid))
            );
        }
    }

    #[test]
    fn build_spawn_item_carries_the_create_requests_tenant() {
        let req = JobCreateRequest {
            tenant_id: 0x7E57,
            ..sample_create_request(JobKind::Sandbox)
        };
        let item = build_spawn_item(JobId::new(0, 1), &req, Attempt(1), PlacementEpoch(1))
            .expect("sandbox spawn item");
        assert_eq!(item.tenant_id, 0x7E57);
    }

    #[test]
    fn validate_schedulable_kind_and_build_spawn_item_admit_image_build_and_refuse_invalid() {
        assert_eq!(validate_schedulable_kind(JobKind::Sandbox), Ok(()));
        assert_eq!(validate_schedulable_kind(JobKind::Function), Ok(()));
        assert_eq!(validate_schedulable_kind(JobKind::ImageBuild), Ok(()));

        let mut sandbox_req = sample_create_request(JobKind::Sandbox);
        sandbox_req.environment_id = 42;
        sandbox_req.mesh_ids = [1u64 << 63 | 10, 1u64 << 63 | 20, 0, 0];
        let item = build_spawn_item(
            JobId::new(0, 1),
            &sandbox_req,
            Attempt(1),
            PlacementEpoch(1),
        )
        .expect("JobKind::Sandbox should build SpawnItem");
        assert_eq!(item.job_id, JobId::new(0, 1));
        assert_eq!(item.runtime, JobRuntime::Rvisor);
        assert_eq!(item.environment_id, 42);
        assert_eq!(item.mesh_ids, [1u64 << 63 | 10, 1u64 << 63 | 20, 0, 0]);

        let fn_req = JobCreateRequest {
            tenant_id: 99,
            spec_digest: [0x55; 32],
            ..sample_create_request(JobKind::Function)
        };
        let fn_item = build_spawn_item(JobId::new(0, 4), &fn_req, Attempt(1), PlacementEpoch(1))
            .expect("JobKind::Function should build SpawnItem");
        assert_eq!(fn_item.job_id, JobId::new(0, 4));
        assert_eq!(fn_item.tenant_id, 99);
        assert_eq!(
            fn_item.source,
            SpawnSource::ColdBoot {
                spec: BlobId::new(fn_req.blob_tag, [0x55; 32]),
            }
        );

        // Valid fresh ImageBuild with spec_digest produces SpawnSource::ImageBuild + Clone.
        let build_req = sample_create_request(JobKind::ImageBuild);
        let build_item =
            build_spawn_item(JobId::new(0, 2), &build_req, Attempt(1), PlacementEpoch(1))
                .expect("valid JobKind::ImageBuild should build SpawnItem");
        assert_eq!(
            build_item.source,
            SpawnSource::ImageBuild {
                spec: BlobId::new(build_req.blob_tag, build_req.spec_digest),
            }
        );
        assert_eq!(build_item.mode, SpawnMode::Clone);
        assert_eq!(build_item.runtime, build_req.runtime);

        // Missing spec_digest fails closed with a named error.
        let missing_spec = JobCreateRequest {
            spec_digest: [0u8; 32],
            ..build_req
        };
        let err = build_spawn_item(
            JobId::new(0, 5),
            &missing_spec,
            Attempt(1),
            PlacementEpoch(1),
        )
        .unwrap_err();
        assert_eq!(err, SpawnBuildError::ImageBuildMissingSpec);
        assert!(err.to_string().contains("spec_digest"));

        // Resume mode fails closed with a named error.
        let resume_build = JobCreateRequest {
            flags: CreateFlags::new(
                CreateMode::Resume,
                JobTier::OnDemand,
                PreemptionOutcome::Terminate,
                false,
            ),
            ..build_req
        };
        let err = build_spawn_item(
            JobId::new(0, 6),
            &resume_build,
            Attempt(1),
            PlacementEpoch(1),
        )
        .unwrap_err();
        assert_eq!(
            err,
            SpawnBuildError::ImageBuildNonFreshMode(CreateMode::Resume)
        );
        assert!(err.to_string().contains("Resume"));

        // Non-zero manifest_digest fails closed with a named error.
        let manifest_build = JobCreateRequest {
            manifest_digest: [0x99; 32],
            ..build_req
        };
        let err = build_spawn_item(
            JobId::new(0, 7),
            &manifest_build,
            Attempt(1),
            PlacementEpoch(1),
        )
        .unwrap_err();
        assert_eq!(err, SpawnBuildError::ImageBuildManifestNotAllowed);
        assert!(err.to_string().contains("manifest_digest"));

        let vivid_req = JobCreateRequest {
            runtime: JobRuntime::Vivid,
            ..sample_create_request(JobKind::Function)
        };
        let err = build_spawn_item(JobId::new(0, 8), &vivid_req, Attempt(1), PlacementEpoch(1))
            .unwrap_err();
        assert_eq!(err, SpawnBuildError::UnsupportedRuntime(JobRuntime::Vivid));
        assert!(err.to_string().contains("`vivid`"));
        assert_eq!(
            RefusalKind::from_spawn_error(err),
            RefusalKind::InvalidJobRequest(err)
        );

        let wf_err = validate_schedulable_kind(JobKind::Workflow).unwrap_err();
        assert_eq!(wf_err.kind_name(), "JobKind::Workflow");
        assert!(wf_err.to_string().contains("JobKind::Workflow"));
        let wf_req = sample_create_request(JobKind::Workflow);
        assert_eq!(
            build_spawn_item(JobId::new(0, 3), &wf_req, Attempt(1), PlacementEpoch(1)),
            Err(SpawnBuildError::UnsupportedJobKind(
                UnsupportedJobKind::new(JobKind::Workflow)
            ))
        );
    }

    #[test]
    fn scheduler_state_refused_jobs_history_is_bounded_and_deduplicates() {
        let mut state = SchedulerState::new(0, LeaderTerm(1), Diagnostics::channel().0);
        let reason = RefusalKind::UnsupportedJobKind(JobKind::Workflow);

        // First refusal recorded; duplicate at same or lower log_index deduplicated.
        assert!(state.record_refused_job(JobId::new(0, 1), 10, reason));
        assert!(!state.record_refused_job(JobId::new(0, 1), 10, reason));
        assert!(!state.record_refused_job(JobId::new(0, 1), 9, reason));
        assert!(state.jobs.is_empty());

        // Fill past MAX_REFUSED_JOBS_HISTORY and confirm bounded map + FIFO eviction.
        let extra = 32usize;
        for seq in 2..=(MAX_REFUSED_JOBS_HISTORY + extra) as u64 {
            assert!(state.record_refused_job(JobId::new(0, seq), seq + 10, reason));
        }
        assert!(state.jobs.is_empty());
        assert_eq!(state.refused_jobs.len(), MAX_REFUSED_JOBS_HISTORY);
        assert_eq!(state.refused_job_order.len(), MAX_REFUSED_JOBS_HISTORY);
        // Oldest entries (1..=extra) evicted; newest retained.
        assert!(!state.refused_jobs.contains_key(&JobId::new(0, 1)));
        assert!(
            !state
                .refused_jobs
                .contains_key(&JobId::new(0, extra as u64))
        );
        assert_eq!(
            state
                .refused_jobs
                .get(&JobId::new(0, (MAX_REFUSED_JOBS_HISTORY + extra) as u64))
                .copied(),
            Some(((MAX_REFUSED_JOBS_HISTORY + extra) as u64 + 10, reason))
        );
    }

    #[test]
    fn scheduler_config_debug_redacts_tunnel_key_and_rejects_all_zeros() {
        let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
        cfg.tunnel_key = Some([0xab; 32]);
        let rendered = format!("{cfg:?}");
        assert!(
            rendered.contains("tunnel_key: Some(\"<redacted>\")"),
            "{rendered}"
        );
        assert!(!rendered.contains("171"), "{rendered}");
        assert!(!rendered.contains("ab"), "{rendered}");
        assert!(cfg.validate().is_ok());

        cfg.tunnel_key = Some([0u8; 32]);
        let err = cfg.validate().expect_err("all-zero tunnel_key must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    fn test_probe() -> HostProbe {
        HostProbe {
            arch: rvisor_protocol::HostArch::Arm64,
            total_cpu_millis: 4000,
            total_memory_mib: 4096,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            has_kvm: false,
            vivid: false,
            vivid_partial_restore: false,
            kernel_major: 6,
            kernel_minor: 10,
            page_size_bytes: 4096,
            user_va_bits: 48,
            cpu_feature_fingerprint: [0x22; 32],
            warden_build_digest: [0x11; 32],
            gpu_classes: Vec::new(),
        }
    }

    fn test_shared(state: SchedulerState, log: LogHandle) -> SchedulerShared {
        let plugin_host =
            PluginHost::with_builtin_spread(PluginHostConfig::default()).expect("plugin host");
        SchedulerShared {
            diagnostics: state.diagnostics.clone(),
            stall_started: None,
            #[cfg(test)]
            before_session_decode: None,
            #[cfg(test)]
            cancel_wait_deadline: None,
            #[cfg(test)]
            pipeline_event: None,
            #[cfg(test)]
            fail_finisher_start: false,
            serial_exits: AtomicBool::new(false),
            lease_duration_ms: 60_000,
            fence_margin_ms: 5_000,
            telemetry_interval_ms: 1_000,
            max_connections: 16,
            session_backlog_bytes: SESSION_BACKLOG_TOTAL_BYTES / DEFAULT_MAX_CONNECTIONS,
            tunnel_key: [0x55; 32],
            log,
            plugin_host,
            state: Mutex::new(state),
            placement_cv: Condvar::new(),
            commit_cv: Condvar::new(),
            lease_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            next_worker_id: AtomicU64::new(2),
            next_lease_term: AtomicU64::new(2),
            next_corr_id: AtomicU64::new(1),
            next_sock_id: AtomicU64::new(1),
            unsupported_kind_refusals: AtomicU64::new(0),
            membership_shard_count: AtomicU16::new(1),
            open_sockets: Mutex::new(HashMap::new()),
            active_connections: Arc::new((Mutex::new(0usize), Condvar::new())),
        }
    }

    mod renewal_stall;

    #[test]
    fn execute_dispatches_rolls_back_missing_tail_results() {
        use rvisor_protocol::PROTOCOL_VERSION;

        let run_case = |max_results: usize| {
            let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
            let mut job_ids = Vec::new();
            for i in 1u8..=3 {
                let req = JobCreateRequest {
                    request_id: [i; 16],
                    cpu_millis: 500,
                    memory_mib: 256,
                    ..sample_create_request(JobKind::Sandbox)
                };
                let outcome = log
                    .append_create(Some(LeaderTerm(1)), req, 100)
                    .expect("append_create");
                job_ids.push((outcome.job_id, outcome.log_index, req));
            }

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback");
            let addr = listener.local_addr().expect("local_addr");
            let client = TcpStream::connect(addr).expect("connect loopback");
            let (_server, _) = listener.accept().expect("accept loopback");
            let (outbound, writer_handle) =
                WorkerOutbound::spawn(client, PROTOCOL_VERSION).expect("spawn outbound");

            let worker_id: WorkerId = 1;
            let lease_term = LeaseTerm(1);
            let now = Instant::now();
            let lease_expires_at = now + Duration::from_secs(60);
            let probe = test_probe();

            let mut state = SchedulerState::new(0, LeaderTerm(1), Diagnostics::channel().0);
            let row = WorkerRow::from_probe(
                worker_id,
                lease_term,
                DEFAULT_JOIN_SHAPE_CLASS,
                WorkerLocality::default(),
                &probe,
            );
            state
                .worker_table
                .upsert(row, WorkerHostMeta::from_probe(&probe, lease_expires_at));
            state.reservations.advance_lease_term(worker_id, lease_term);
            state.extend_session_lease(worker_id, lease_term, lease_expires_at);
            state.workers.insert(
                worker_id,
                WorkerEntry {
                    worker_id,
                    identity: "w1".into(),
                    listen_addr: addr.to_string(),
                    tunnel_addr: String::new(),
                    probe,
                    shape_class: DEFAULT_JOIN_SHAPE_CLASS,
                    locality: WorkerLocality::default(),
                    lease_term,
                    lease_expires_at,
                    lease_reap_signaled: false,
                    draining: false,
                    last_renew_frame_seq: 0,
                    outbound: Arc::clone(&outbound),
                },
            );

            for &(job_id, create_log_index, request) in &job_ids {
                state.jobs.insert(
                    job_id,
                    TrackedJob {
                        create_log_index,
                        request,
                        next_attempt: 1,
                        next_epoch: PlacementEpoch(1),
                        excluded_workers: HashMap::new(),
                        all_excluded_since: None,
                        last_committed_placement: None,
                        phase: JobPhase::Pending,
                        queued: false,
                        exiting: false,
                        retry_after: None,
                        consecutive_failures: 0,
                        active_placement: None,
                        batch_promote_at: None,
                    },
                );
                state.enqueue_pending_back(job_id);
            }

            let shared = test_shared(state, LogHandle::short_placement_batch(log, max_results));

            let (dispatches, _, _) = {
                let mut guard = shared.lock_state();
                guard.prepare_dispatches(
                    &shared.plugin_host,
                    &shared.unsupported_kind_refusals,
                    1,
                    now,
                )
            };
            assert_eq!(dispatches.len(), 3);
            let ordered_ids: Vec<JobId> = dispatches.iter().map(|d| d.job_id).collect();

            // Pre-check: all 3 dispatches reserved capacity and are committing.
            {
                let guard = shared.lock_state();
                assert_eq!(
                    guard
                        .reservations
                        .apply_to_capacity(worker_id, 4000, 4096, 0),
                    (2500, 3328, 3)
                );
                for &jid in &ordered_ids {
                    let active = guard.jobs[&jid].active_placement.as_ref().unwrap();
                    assert!(active.committing);
                }
            }

            shared.execute_dispatches(dispatches);

            {
                let guard = shared.lock_state();
                let committed = max_results.min(ordered_ids.len());
                let expected_cpu = 4000 - (committed as u32) * 500;
                let expected_mem = 4096 - (committed as u32) * 256;
                assert_eq!(
                    guard
                        .reservations
                        .apply_to_capacity(worker_id, 4000, 4096, 0),
                    (expected_cpu, expected_mem, committed as u32),
                    "missing results must release reserved worker capacity (max_results={max_results})"
                );

                for (idx, &jid) in ordered_ids.iter().enumerate() {
                    let job = &guard.jobs[&jid];
                    if idx < committed {
                        assert_eq!(job.phase, JobPhase::Placed);
                        let active = job
                            .active_placement
                            .as_ref()
                            .expect("committed job keeps active placement");
                        assert!(!active.committing);
                    } else {
                        assert_eq!(job.phase, JobPhase::Pending);
                        assert!(
                            job.active_placement.is_none(),
                            "rolled-back job {jid:?} must not remain committing"
                        );
                        assert!(job.queued);
                        assert_eq!(job.consecutive_failures, 1);
                        assert!(job.retry_after.is_some());
                    }
                }
            }

            outbound.shutdown();
            writer_handle.join().expect("join outbound writer");
        };

        // Empty result vector (0 of 3) and truncated result vector (1 of 3).
        run_case(0);
        run_case(1);
    }

    #[test]
    fn validate_tunnel_addr_rejects_unusable_addresses_naming_field() {
        for good in ["", "127.0.0.1:45000", "10.0.0.7:45000", "[fd00::7]:45000"] {
            assert!(
                rvisor_infra_membership::validate_tunnel_addr(good).is_ok(),
                "expected {good:?} to be valid"
            );
        }
        for bad in [
            "not-an-addr",
            "worker.internal:45000",
            "10.0.0.7",
            "0.0.0.0:45000",
            "[::]:45000",
            "[::ffff:0.0.0.0]:45000",
            "10.0.0.7:0",
            "[fd00::7]:0",
        ] {
            let err = rvisor_infra_membership::validate_tunnel_addr(bad)
                .expect_err("unusable tunnel_addr must be refused");
            assert!(
                err.contains("tunnel_addr"),
                "error for {bad:?} must name tunnel_addr, got {err:?}"
            );
        }
    }

    #[test]
    fn untracked_image_build_exit_report_preserves_receipt_embedded() {
        use rvisor_protocol::{
            BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, ExitReport, FrameHeader,
            HashAlgorithm, HostArch, JoinRequest, PROTOCOL_VERSION,
        };
        use std::io::{Read as _, Write as _};

        let read_msg = |stream: &mut TcpStream| -> WorkerMessage {
            let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
            stream.read_exact(&mut hdr_buf).expect("read header");
            let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
            let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
            full.extend_from_slice(&hdr_buf);
            let mut payload = vec![0u8; hdr.payload_len as usize];
            stream.read_exact(&mut payload).expect("read payload");
            full.extend_from_slice(&payload);
            WorkerMessage::decode_frame(&full)
                .expect("decode WorkerMessage")
                .1
        };

        let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
            .expect("start embedded scheduler");
        let shared_log = sched.shared_log().expect("embedded log").clone();

        let mut worker = TcpStream::connect(sched.local_addr()).expect("connect worker");
        worker
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        worker
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("set write timeout");

        let join_req = JoinRequest {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            identity: "embedded-untracked-build".to_string(),
            listen_addr: "127.0.0.1:0".to_string(),
            probe: HostProbe {
                arch: HostArch::Arm64,
                total_cpu_millis: 4000,
                total_memory_mib: 4096,
                reclaimable: false,
                reclaim_notice_ms: 0,
                gpu_count: 0,
                has_kvm: false,
                vivid: false,
                vivid_partial_restore: false,
                kernel_major: 6,
                kernel_minor: 10,
                page_size_bytes: 4096,
                user_va_bits: 48,
                cpu_feature_fingerprint: [0x22; 32],
                warden_build_digest: [0x11; 32],
                gpu_classes: Vec::new(),
            },
            tunnel_addr: String::new(),
        };
        worker
            .write_all(
                &WorkerMessage::JoinRequest(join_req)
                    .encode_frame(1)
                    .expect("encode join"),
            )
            .expect("write join");
        let join = match read_msg(&mut worker) {
            WorkerMessage::JoinResponse(r) => r,
            other => panic!("expected JoinResponse, got {other:?}"),
        };

        let now = unix_now_ms();
        let req = JobCreateRequest {
            request_id: [0xC8; 16],
            deadline_unix_ms: now + 60_000,
            manifest_digest: [0u8; 32],
            spec_digest: [0x42; 32],
            ..sample_create_request(JobKind::ImageBuild)
        };
        let job_id = shared_log
            .append_create(None, req, now)
            .expect("create image build")
            .job_id;

        let item = match read_msg(&mut worker) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch, got {other:?}"),
        };
        assert_eq!(item.job_id, job_id);

        // Simulate the scheduler no longer tracking the live job in its table.
        assert!(sched.shared.lock_state().jobs.remove(&job_id).is_some());

        let receipt = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0xC8; 32],
        );
        worker
            .write_all(
                &WorkerMessage::ExitReport(ExitReport {
                    record: ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id,
                        worker_id: join.worker_id,
                        epoch: item.epoch,
                        attempt: item.attempt,
                        exit_code: 0,
                        reason: ExitReason::Exited,
                        exited_at_unix_ms: now + 100,
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    },
                    lease_term: join.lease_term,
                    result: receipt,
                })
                .encode_frame(2)
                .expect("encode exit report"),
            )
            .expect("write exit report");

        assert_eq!(
            read_msg(&mut worker),
            WorkerMessage::ExitAck {
                job_id,
                attempt: item.attempt,
                epoch: item.epoch,
            }
        );

        let q = shared_log.query_job(job_id);
        assert_eq!(q.state, rvisor_infra_log::JobState::Exited);
        assert_eq!(
            q.result,
            Some(receipt),
            "embedded untracked image-build exit must preserve its receipt"
        );

        drop(worker);
        drop(sched);
    }
}
