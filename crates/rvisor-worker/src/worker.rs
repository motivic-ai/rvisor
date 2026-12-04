#![forbid(unsafe_code)]

//! Core `rvisor-worker` state machine, one-round-trip `join`, batched `spawn`
//! with independent per-item replies, fencing, cancellation tombstones,
//! termination routing, drain handling, and exit outbox delivery.

mod exec;
mod runtime_io;
pub use exec::{EXEC_REPLAY_CACHE_CAPACITY, ExecReplayCache, ExecReplayError};

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_svid::{MtlsClientStream, MtlsServerStream, SvidRoleKind};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, CONSOLE_PROTOCOL_VERSION, CancelRequest,
    CancelResponse, CancelStatus, ConsoleAttachRequest, ConsoleAttachResponse, ConsoleReadRequest,
    ConsoleReadResponse, ConsoleStatus, DEFAULT_FRAME_VERSION, DrainRequest, DrainResponse,
    ExitReason, ExitRecord, ExitReport, HashAlgorithm, HostProbe, JobId, JobLimits, JobRuntime,
    JoinRequest, LeaderTerm, LeaseRenewRequest, LeaseRenewResponse, LeaseTerm,
    MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome,
    ReadyOutcome, RefusalReason, RequestId, SPAWN_TENANT_PROTOCOL_VERSION, SnapshotMode,
    SnapshotParts, SnapshotRequest, SnapshotResponse, SnapshotStatus, SpawnAdmitReply, SpawnBatch,
    SpawnItem, SpawnReadyEvent, SpawnSource, TenantId, TerminateRequest, TerminateResponse,
    TerminateStatus, WorkerId, WorkerMessage, is_supported_version,
};

use crate::bare;
use crate::cgroup::{
    CgroupPolicy, CgroupSeriesFds, CgroupSeriesSample, CgroupV2Hook, SERIES_READ_BUF_LEN,
    detect_delegated_cgroup_root,
};
#[cfg(test)]
use crate::cli::VividConfig;
use crate::cli::WorkerConfig;
use crate::console::{Console, ConsoleHub, RING_BYTES};
use crate::exposure::{
    ExposureConfig, ExposureTracker, SnapshotBackend, SnapshotTask, WardenSnapshotBackend,
    is_not_checkpointable_error, warden_snapshot_timeout,
};
use crate::gpu_broker::{GpuBrokerConfig, GpuBrokerManager};
use crate::hooks::{
    CommandGpuScrubber, DefaultHostGpuHealthChecker, DefaultHostGpuScrubber, GpuCleanupHook,
    GpuCleanupReason, JobLifecycleHook, JobSpawnContext, PersistedGpuScrubAdapter,
    ReadOnlyLocalDirSpecValidator, SnapshotCommitEvent, SnapshotCommittedHook, SpecValidatorHook,
    TlsSignerHook, WorkerHooks,
};
use crate::imds::{ImdsClient, ImdsConfig, ImdsEndpoint, RebalanceNotice, ReclaimNotice};
use crate::job_series::{JobSeriesStore, SeriesRead};
use crate::journal::{
    ActiveSandboxRecord, CompletedOutcome, CompletedRequestRecord, ExitOutboxRecord, JournalData,
    JournalStore, TombstoneRecord, now_unix_ms,
};
use crate::live_upgrade::{HandoverEnvelope, HandoverJobRecord};
use crate::mtls::WorkerMtlsListener;
use crate::net::WorkerNet;
use crate::pager_hook::PagerLifecycleHook;
use crate::peer_auth::{PeerKey, peer_authorized};
use crate::pool::{WardenPool, WardenPoolConfig};
use crate::probe::{ProbeOptions, default_identity, probe_with_gpus};
use crate::supervisor::{
    FreshLaunchSpec, ReattachedWarden, RecoveryOutcome, SandboxControl, TerminateDelivery,
    probe_and_reattach_with_version, spawn_fresh_supervisor, spawn_reattached_supervisor,
};
use crate::telemetry::{
    TelemetrySnapshotInput, WatermarkTracker, WorkerLocality, build_telemetry_batch, remaining_ms,
};
use crate::vivid::Monitor;
use crate::wire::{
    FrameWriter, SharedMtlsReader, SharedMtlsStream, read_worker_frame,
    write_worker_frame_with_version,
};

/// Initial retry cadence for unacknowledged `ExitReport` outbox entries.
const EXIT_OUTBOX_RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// Maximum per-entry backoff cap for unacknowledged `ExitReport` outbox entries.
const EXIT_OUTBOX_MAX_RETRY_INTERVAL: Duration = Duration::from_secs(4);

/// Maximum number of recently exited job epochs retained in memory for
/// `TerminateStatus::AlreadyExited` replies (entries still in `exit_outbox`
/// are never evicted).
const MAX_EXITED_SANDBOXES: usize = 4096;

/// Maximum number of pre-spawn `(JobId, PlacementEpoch)` terminate tombstones
/// retained in memory so a `TerminateRequest` that beats `SpawnBatch` causes
/// the late spawn to be refused with `RefusalReason::Tombstoned` (FIFO-evicted
/// to bound memory against unauthenticated `--listen` peers).
const MAX_TERMINATE_TOMBSTONES: usize = 8192;

/// Output kept in total for exited jobs; the oldest consoles are dropped beyond it.
const EXITED_CONSOLE_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Maximum UTF-8 byte length persisted for a startup-failure message in
/// `completed_requests`.
const MAX_COMPLETED_ERROR_MESSAGE_BYTES: usize = 512;

/// Write timeout applied to the control-plane connection so a stalled peer
/// cannot block shutdown or the outbox flusher indefinitely.
const CP_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of concurrently handled inbound `--listen` peer connections.
const MAX_INBOUND_PEERS: usize = 32;

/// Read/write timeouts applied to accepted inbound `--listen` peer sockets.
const INBOUND_PEER_READ_TIMEOUT: Duration = Duration::from_secs(5);
const INBOUND_PEER_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll interval for the non-blocking inbound listener when idle.
const LISTENER_IDLE_POLL: Duration = Duration::from_millis(10);

/// Maximum number of in-flight `LeaseRenewRequest` timestamps retained for
/// exact `correlation_id -> sent_at` matching.
const MAX_PENDING_LEASE_RENEWS: usize = 32;

/// Maximum number of concurrent `SnapshotRequest` executions permitted off the
/// control-plane read loop.
const MAX_CONCURRENT_SNAPSHOTS: usize = 8;
/// How long a `Stop`/`Move` snapshot waits for the killed sandbox's exit before replying.
const STOP_EXIT_WAIT: Duration = Duration::from_secs(10);
/// How long an inbound `TerminateRequest` that rewrote a pending `Moved` exit in
/// `exit_outbox` waits for the scheduler's `ExitAck` before replying.
const REWRITTEN_EXIT_ACK_WAIT: Duration = Duration::from_secs(2);

/// Default prefix for per-tenant `--data-namespace` passed to `rvisor-warden`.
pub const DEFAULT_DATA_NAMESPACE_PREFIX: &str = "tenant";

/// Maximum byte length for `--data-namespace-prefix` so `"{prefix}-{u64::MAX}"`
/// (with `"-18446744073709551615"` = 21 bytes) never exceeds `rvisor_worker_data::MAX_NAME_LEN`.
pub const MAX_DATA_NAMESPACE_PREFIX_LEN: usize = rvisor_worker_data::MAX_NAME_LEN - 21;

/// Validate a `--data-namespace-prefix` value.
///
/// Must be non-empty, fit within [`MAX_DATA_NAMESPACE_PREFIX_LEN`], and contain only
/// printable ASCII namespace characters (`[A-Za-z0-9._:/-]`), guaranteeing every
/// formatted `"{prefix}-{tenant_id}"` passes `rvisor-warden`'s `--data-namespace`
/// validation (`DataScope` / `MAX_NAME_LEN`, no NUL bytes).
pub fn validate_data_namespace_prefix(prefix: &str) -> Result<(), String> {
    if prefix.is_empty() {
        return Err("`--data-namespace-prefix` must not be empty".into());
    }
    if prefix.len() > MAX_DATA_NAMESPACE_PREFIX_LEN {
        return Err(format!(
            "`--data-namespace-prefix` length {} exceeds maximum {MAX_DATA_NAMESPACE_PREFIX_LEN} bytes",
            prefix.len()
        ));
    }
    if !prefix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'))
    {
        return Err(
            "`--data-namespace-prefix` must contain only ASCII letters, digits, '-', '_', '.', ':', or '/'"
                .into(),
        );
    }
    Ok(())
}

/// Format the per-tenant `--data-namespace` passed to `rvisor-warden`.
///
/// `tenant_id` MUST come from `SpawnItem::tenant_id` (never from the guest spec).
pub fn format_data_namespace(prefix: Option<&str>, tenant_id: TenantId) -> String {
    let prefix = prefix.unwrap_or(DEFAULT_DATA_NAMESPACE_PREFIX);
    format!("{prefix}-{tenant_id}")
}

/// Which data endpoint `rvisor-worker` wires into `rvisor-warden`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WardenDataEndpoint {
    /// Forward `/run/rvisor/data` to an `rvisor-infra-data` host Unix socket (`--data-socket`).
    DataSocket(PathBuf),
    /// Connect `/run/rvisor/data` to a local `WorkerDataDaemon` relay socket (`--data-worker-socket`).
    DataWorkerSocket(PathBuf),
}

/// Validated worker-wide `/run/rvisor/data` configuration for `JobRuntime::Rvisor` sandboxes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenDataConfig {
    pub endpoint: WardenDataEndpoint,
    pub namespace_prefix: String,
}

impl WardenDataConfig {
    /// Validate and construct a [`WardenDataConfig`] from worker CLI/config options.
    ///
    /// Fails closed if both `data_socket` and `data_worker_socket` are set, if a configured
    /// socket path is empty, if `namespace_prefix` is set without a data socket, or if
    /// `namespace_prefix` is invalid. Returns `Ok(None)` when neither socket nor prefix is
    /// configured.
    pub fn from_options(
        data_socket: Option<PathBuf>,
        data_worker_socket: Option<PathBuf>,
        namespace_prefix: Option<String>,
    ) -> Result<Option<Self>, String> {
        if let Some(ref prefix) = namespace_prefix {
            validate_data_namespace_prefix(prefix)?;
        }
        match (data_socket, data_worker_socket) {
            (Some(_), Some(_)) => {
                Err("`--data-socket` and `--data-worker-socket` are mutually exclusive".into())
            }
            (Some(path), None) => {
                if path.as_os_str().is_empty() {
                    return Err("`--data-socket` path must not be empty".into());
                }
                Ok(Some(Self {
                    endpoint: WardenDataEndpoint::DataSocket(path),
                    namespace_prefix: namespace_prefix
                        .unwrap_or_else(|| DEFAULT_DATA_NAMESPACE_PREFIX.to_owned()),
                }))
            }
            (None, Some(path)) => {
                if path.as_os_str().is_empty() {
                    return Err("`--data-worker-socket` path must not be empty".into());
                }
                Ok(Some(Self {
                    endpoint: WardenDataEndpoint::DataWorkerSocket(path),
                    namespace_prefix: namespace_prefix
                        .unwrap_or_else(|| DEFAULT_DATA_NAMESPACE_PREFIX.to_owned()),
                }))
            }
            (None, None) => {
                if namespace_prefix.is_some() {
                    return Err("`--data-namespace-prefix` requires `--data-socket` or \
                         `--data-worker-socket`"
                        .into());
                }
                Ok(None)
            }
        }
    }

    /// Format the per-tenant `--data-namespace` for `tenant_id`.
    pub fn namespace_for_tenant(&self, tenant_id: TenantId) -> String {
        format_data_namespace(Some(&self.namespace_prefix), tenant_id)
    }

    /// Build the exact `rvisor-warden` CLI flags for `tenant_id`.
    pub fn to_warden_args(&self, tenant_id: TenantId) -> Vec<String> {
        let (flag, path) = match &self.endpoint {
            WardenDataEndpoint::DataSocket(p) => ("--data-socket", p),
            WardenDataEndpoint::DataWorkerSocket(p) => ("--data-worker-socket", p),
        };
        vec![
            flag.to_owned(),
            path.to_string_lossy().into_owned(),
            "--data-namespace".to_owned(),
            self.namespace_for_tenant(tenant_id),
        ]
    }
}

/// Build `rvisor-warden` CLI arguments for `/run/rvisor/data` isolation.
///
/// Returns an empty `Vec` when neither `data_socket` nor `data_worker_socket` is set.
/// Rejects mutually exclusive sockets, empty socket paths, and invalid namespace prefixes.
/// `tenant_id` MUST come from `SpawnItem::tenant_id` (never from the guest spec).
pub fn warden_data_args(
    data_socket: Option<&Path>,
    data_worker_socket: Option<&Path>,
    namespace_prefix: Option<&str>,
    tenant_id: TenantId,
) -> Result<Vec<String>, String> {
    let cfg = WardenDataConfig::from_options(
        data_socket.map(Path::to_path_buf),
        data_worker_socket.map(Path::to_path_buf),
        namespace_prefix.map(str::to_owned),
    )?;
    Ok(cfg.map(|c| c.to_warden_args(tenant_id)).unwrap_or_default())
}

/// Wire protocol version used to frame `JoinRequest`.
///
/// Always [`PROTOCOL_VERSION`]; every `JoinRequest` carries `tunnel_addr` and `gpu_classes`.
pub const fn join_request_frame_version(_probe: &HostProbe) -> u16 {
    PROTOCOL_VERSION
}

/// Measured phase timings for the one-round-trip worker `join` path.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct JoinTrace {
    pub probe_us: u64,
    pub bind_us: u64,
    pub connect_us: u64,
    pub join_rtt_us: u64,
    pub total_us: u64,
}

/// Summary of executing spot reclaim drain across all live sandboxes on a worker.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ReclaimDrainReport {
    /// Total number of live sandboxes present when reclaim drain began.
    pub total_jobs: usize,
    /// Sandboxes checkpointed cleanly (`Move`/`Stop`) during reclaim drain.
    pub checkpointed: usize,
    /// Sandboxes terminated immediately because they were non-checkpointable or
    /// had [`PreemptionOutcome::Terminate`].
    pub terminated: usize,
    /// Initially checkpointable sandboxes that fell back to `Terminate` after a
    /// `NotCheckpointable` refusal or snapshot execution failure.
    pub fallback_terminated: usize,
    /// Sandboxes neither checkpointed nor terminated (invariant: always `0`).
    pub unaccounted_jobs: usize,
}

#[derive(Clone, Debug)]
enum RequestOutcome {
    Starting,
    Running {
        job_id: JobId,
        epoch: PlacementEpoch,
        control_endpoint: String,
    },
    Failed {
        job_id: JobId,
        epoch: PlacementEpoch,
        code: i32,
        message: String,
        deadline_unix_ms: u64,
    },
    Exited {
        job_id: JobId,
        epoch: PlacementEpoch,
        deadline_unix_ms: u64,
    },
}

struct ActiveSandboxEntry {
    record: ActiveSandboxRecord,
    control: Arc<SandboxControl>,
    /// `None` for a warden re-attached after a worker restart: its pipes died with
    /// the old worker process.
    console: Option<Arc<Console>>,
    /// Tenant that owns this job, used for fair eviction of exited console rings.
    /// Zero for jobs re-attached after a worker restart (which have `console: None`).
    tenant_id: u64,
    /// Whether this sandbox's current runtime/GPU configuration is eligible for
    /// checkpointing on spot reclaim (`false` for bare jobs, MIG slices, or `/dev/dxg`).
    is_checkpointable: bool,
    /// Whether this sandbox has one or more attached GPUs (`gpu_count > 0` or adopted GPU broker).
    has_gpu: bool,
    /// Total attached GPU device memory (MiB) reported by host inventory (`0` for CPU
    /// sandboxes or when VRAM could not be determined, e.g. adopted/stub brokers).
    gpu_vram_mib: u64,
}

type ExitOutboxKey = (JobId, Attempt, PlacementEpoch);

struct ExitedConsoleEntry {
    epoch: PlacementEpoch,
    tenant_id: u64,
    console: Arc<Console>,
    bytes: usize,
    seq: u64,
}

#[derive(Default)]
struct TenantExitedConsoles {
    bytes: usize,
    count: usize,
    order: VecDeque<(JobId, u64)>,
}

/// Exited-job console output cache bounded by a global byte budget with
/// per-tenant fairness: when over budget, evicts the oldest exited console
/// belonging to the tenant currently holding the most exited bytes (breaking
/// ties by globally oldest entry), so one noisy tenant cannot evict a quiet
/// tenant's exited output.
struct ExitedConsoleCache {
    budget_bytes: usize,
    total_bytes: usize,
    next_seq: u64,
    entries: HashMap<JobId, ExitedConsoleEntry>,
    tenants: HashMap<u64, TenantExitedConsoles>,
}

impl ExitedConsoleCache {
    fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            total_bytes: 0,
            next_seq: 0,
            entries: HashMap::new(),
            tenants: HashMap::new(),
        }
    }

    fn insert(
        &mut self,
        job_id: JobId,
        epoch: PlacementEpoch,
        tenant_id: u64,
        console: Arc<Console>,
    ) {
        self.remove(job_id);
        let bytes = console.held_bytes();
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.total_bytes += bytes;
        self.entries.insert(
            job_id,
            ExitedConsoleEntry {
                epoch,
                tenant_id,
                console,
                bytes,
                seq,
            },
        );
        let tenant = self.tenants.entry(tenant_id).or_default();
        tenant.bytes += bytes;
        tenant.count += 1;
        tenant.order.push_back((job_id, seq));

        while self.total_bytes > self.budget_bytes && self.entries.len() > 1 {
            let Some(victim) = self.pick_eviction_victim(job_id) else {
                break;
            };
            self.remove(victim);
        }
    }

    fn pick_eviction_victim(&self, protect: JobId) -> Option<JobId> {
        let mut best: Option<(usize, std::cmp::Reverse<u64>, JobId)> = None;
        for tenant in self.tenants.values() {
            let oldest = tenant.order.iter().find_map(|&(jid, seq)| {
                (jid != protect && self.entries.get(&jid).is_some_and(|entry| entry.seq == seq))
                    .then_some((jid, seq))
            });
            if let Some((jid, seq)) = oldest {
                let candidate = (tenant.bytes, std::cmp::Reverse(seq), jid);
                if best.is_none_or(|cur| {
                    candidate.0 > cur.0 || (candidate.0 == cur.0 && candidate.1 > cur.1)
                }) {
                    best = Some(candidate);
                }
            }
        }
        best.map(|(_, _, jid)| jid)
    }

    fn remove(&mut self, job_id: JobId) {
        let Some(entry) = self.entries.remove(&job_id) else {
            return;
        };
        self.total_bytes -= entry.bytes;
        if let Some(tenant) = self.tenants.get_mut(&entry.tenant_id) {
            tenant.bytes -= entry.bytes;
            tenant.count -= 1;
            if tenant.count == 0 {
                self.tenants.remove(&entry.tenant_id);
            } else {
                while let Some(&(front_jid, front_seq)) = tenant.order.front() {
                    if self
                        .entries
                        .get(&front_jid)
                        .is_some_and(|e| e.seq == front_seq)
                    {
                        break;
                    }
                    tenant.order.pop_front();
                }
                if tenant.order.len() > tenant.count * 2 + 16 {
                    let entries = &self.entries;
                    tenant
                        .order
                        .retain(|&(jid, seq)| entries.get(&jid).is_some_and(|e| e.seq == seq));
                }
            }
        }
    }

    fn get(&self, job_id: JobId, epoch: PlacementEpoch) -> Option<Arc<Console>> {
        self.entries
            .get(&job_id)
            .filter(|e| e.epoch == epoch)
            .map(|e| Arc::clone(&e.console))
    }
}

struct WorkerState {
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    lease_granted_at: Instant,
    lease_duration_ms: u64,
    fence_margin_ms: u64,
    self_fenced: bool,
    /// Set when a live session self-fences (lease expiry or refused renewal) so the
    /// worker closes the fenced session once every sandbox has exited and rejoins on a
    /// fresh connection with a new lease term. Left `false` when the initial join
    /// itself delivered a zero fenced window so we do not spin against a misconfigured
    /// scheduler.
    rejoin_on_fence: bool,
    pending_lease_renews: VecDeque<(u64, Instant)>,
    last_renew_sent_at: Option<Instant>,
    locality: WorkerLocality,
    total_cpu_millis: u32,
    total_memory_mib: u32,
    used_cpu_millis: u32,
    used_memory_mib: u32,
    draining: bool,
    shutdown: bool,
    drain_deadline: Option<Instant>,
    reclaim_notice_received: bool,
    reclaim_deadline: Option<Instant>,
    rebalance_notice_received: bool,
    highest_leader_term: LeaderTerm,
    tombstones: HashMap<(RequestId, Attempt), u64>,
    terminate_tombstones: HashSet<(JobId, PlacementEpoch)>,
    terminate_tombstone_order: VecDeque<(JobId, PlacementEpoch)>,
    sandboxes: HashMap<JobId, ActiveSandboxEntry>,
    request_index: HashMap<(RequestId, Attempt), RequestOutcome>,
    exited_sandboxes: HashMap<JobId, PlacementEpoch>,
    exited_sandbox_order: VecDeque<JobId>,
    exited_consoles: ExitedConsoleCache,
    exit_outbox: HashMap<ExitOutboxKey, ExitOutboxRecord>,
    /// Minimum `ExitReport` correlation ID required to retire an outbox entry whose
    /// `ExitReason::Moved` was rewritten to `ExitReason::Killed` by a racing terminate,
    /// so an in-flight `ExitAck` for the earlier `Moved` report cannot drop the rewrite.
    rewritten_exit_min_corr: HashMap<ExitOutboxKey, u64>,
    /// Incremented when an explicit flush (drain or reclaim notice) requires all
    /// pending outbox entries to be re-sent immediately regardless of backoff.
    outbox_flush_gen: u64,
    watermarks: WatermarkTracker,
    exposure: ExposureTracker,
}

impl WorkerState {
    fn snapshot_journal(&self) -> JournalData {
        let mut tombstones: Vec<TombstoneRecord> = self
            .tombstones
            .iter()
            .map(
                |(&(request_id, attempt), &deadline_unix_ms)| TombstoneRecord {
                    request_id,
                    attempt,
                    deadline_unix_ms,
                },
            )
            .collect();
        tombstones.sort_by_key(|t| (t.request_id, t.attempt.0));

        let mut active_jobs: Vec<ActiveSandboxRecord> =
            self.sandboxes.values().map(|e| e.record.clone()).collect();
        active_jobs.sort_by_key(|s| s.job_id);

        let mut completed_requests: Vec<CompletedRequestRecord> = self
            .request_index
            .iter()
            .filter_map(|(&(request_id, attempt), outcome)| match outcome {
                RequestOutcome::Starting | RequestOutcome::Running { .. } => None,
                RequestOutcome::Exited {
                    job_id,
                    epoch,
                    deadline_unix_ms,
                } => Some(CompletedRequestRecord {
                    request_id,
                    attempt,
                    job_id: *job_id,
                    epoch: *epoch,
                    deadline_unix_ms: *deadline_unix_ms,
                    outcome: CompletedOutcome::Exited,
                    code: 0,
                    message: String::new(),
                }),
                RequestOutcome::Failed {
                    job_id,
                    epoch,
                    code,
                    message,
                    deadline_unix_ms,
                } => Some(CompletedRequestRecord {
                    request_id,
                    attempt,
                    job_id: *job_id,
                    epoch: *epoch,
                    deadline_unix_ms: *deadline_unix_ms,
                    outcome: CompletedOutcome::Failed,
                    code: *code,
                    message: message.clone(),
                }),
            })
            .collect();
        completed_requests.sort_by_key(|c| (c.request_id, c.attempt.0));

        let mut exit_outbox: Vec<ExitOutboxRecord> = self.exit_outbox.values().copied().collect();
        exit_outbox.sort_by_key(|r| (r.record.job_id, r.record.attempt.0, r.record.epoch.0));

        JournalData {
            highest_leader_term: self.highest_leader_term,
            tombstones,
            active_jobs,
            completed_requests,
            exit_outbox,
        }
    }

    fn prune_expired_entries(&mut self, now_ms: u64) -> bool {
        let tomb_before = self.tombstones.len();
        self.tombstones.retain(|_, deadline| *deadline > now_ms);

        let req_before = self.request_index.len();
        self.request_index.retain(|_, outcome| match outcome {
            RequestOutcome::Starting | RequestOutcome::Running { .. } => true,
            RequestOutcome::Exited {
                deadline_unix_ms, ..
            }
            | RequestOutcome::Failed {
                deadline_unix_ms, ..
            } => *deadline_unix_ms > now_ms,
        });

        self.tombstones.len() != tomb_before || self.request_index.len() != req_before
    }

    fn record_terminate_tombstone(&mut self, job_id: JobId, epoch: PlacementEpoch) {
        let key = (job_id, epoch);
        if self.terminate_tombstones.insert(key) {
            self.terminate_tombstone_order.push_back(key);
            while self.terminate_tombstones.len() > MAX_TERMINATE_TOMBSTONES {
                if let Some(oldest) = self.terminate_tombstone_order.pop_front() {
                    self.terminate_tombstones.remove(&oldest);
                } else {
                    break;
                }
            }
        }
    }

    fn record_exited_sandbox(&mut self, job_id: JobId, epoch: PlacementEpoch) {
        match self.exited_sandboxes.entry(job_id) {
            Entry::Vacant(v) => {
                v.insert(epoch);
                self.exited_sandbox_order.push_back(job_id);
            }
            Entry::Occupied(mut o) => {
                if epoch.0 >= o.get().0 {
                    o.insert(epoch);
                }
            }
        }
        self.trim_exited_sandboxes();
    }

    fn trim_exited_sandboxes(&mut self) {
        let mut remaining = self.exited_sandbox_order.len();
        while self.exited_sandboxes.len() > MAX_EXITED_SANDBOXES && remaining > 0 {
            remaining -= 1;
            let Some(oldest) = self.exited_sandbox_order.pop_front() else {
                break;
            };
            if self.exit_outbox.keys().any(|(jid, _, _)| *jid == oldest) {
                self.exited_sandbox_order.push_back(oldest);
            } else {
                self.exited_sandboxes.remove(&oldest);
                self.drop_exited_console(oldest);
            }
        }
    }

    /// Keep an exited job's output for as long as the job is remembered, within
    /// [`EXITED_CONSOLE_BUDGET_BYTES`] across all exited jobs with per-tenant fairness.
    fn keep_exited_console(
        &mut self,
        job_id: JobId,
        epoch: PlacementEpoch,
        tenant_id: u64,
        console: Arc<Console>,
    ) {
        self.exited_consoles
            .insert(job_id, epoch, tenant_id, console);
    }

    fn drop_exited_console(&mut self, job_id: JobId) {
        self.exited_consoles.remove(job_id);
    }

    /// Check the fence a `TerminateRequest` passes, without advancing any term, and find
    /// the console of `job_id` at `epoch`. Every mismatch is `NotFound`.
    fn console_for(
        &self,
        leader_term: LeaderTerm,
        lease_term: LeaseTerm,
        job_id: JobId,
        epoch: PlacementEpoch,
    ) -> Result<Arc<Console>, ConsoleStatus> {
        if self.self_fenced
            || lease_term != self.lease_term
            || self.lease_expired(Instant::now())
            || leader_term < self.highest_leader_term
        {
            return Err(ConsoleStatus::NotFound);
        }
        if let Some(entry) = self.sandboxes.get(&job_id) {
            if entry.record.epoch != epoch {
                return Err(ConsoleStatus::NotFound);
            }
            return entry.console.clone().ok_or(ConsoleStatus::NoConsole);
        }
        if self.exited_sandboxes.get(&job_id) != Some(&epoch) {
            return Err(ConsoleStatus::NotFound);
        }
        self.exited_consoles
            .get(job_id, epoch)
            .ok_or(ConsoleStatus::NoConsole)
    }

    fn lease_expired(&self, now: Instant) -> bool {
        // When lease_duration_ms <= fence_margin_ms, the fenced window is 0 -> expired.
        if self.lease_duration_ms <= self.fence_margin_ms {
            return true;
        }
        let fenced_window = Duration::from_millis(self.lease_duration_ms - self.fence_margin_ms);
        match self.lease_granted_at.checked_add(fenced_window) {
            Some(fenced_deadline) => now >= fenced_deadline,
            None => now.saturating_duration_since(self.lease_granted_at) >= fenced_window,
        }
    }

    fn fenced_lease_deadline(&self) -> Option<Instant> {
        let fenced_window_ms = self.lease_duration_ms.saturating_sub(self.fence_margin_ms);
        if fenced_window_ms == 0 {
            return Some(self.lease_granted_at);
        }
        self.lease_granted_at
            .checked_add(Duration::from_millis(fenced_window_ms))
    }

    fn push_pending_lease_renew(&mut self, correlation_id: u64, sent_at: Instant) {
        while self.pending_lease_renews.len() >= MAX_PENDING_LEASE_RENEWS {
            self.pending_lease_renews.pop_front();
        }
        self.pending_lease_renews
            .push_back((correlation_id, sent_at));
    }

    fn remaining_fenced_lease_ms(&self, now: Instant) -> u64 {
        let fenced_window_ms = self.lease_duration_ms.saturating_sub(self.fence_margin_ms);
        if fenced_window_ms == 0 {
            return 0;
        }
        let fenced_window = Duration::from_millis(fenced_window_ms);
        let rem = match self.lease_granted_at.checked_add(fenced_window) {
            Some(fenced_deadline) => fenced_deadline.saturating_duration_since(now),
            None => {
                fenced_window.saturating_sub(now.saturating_duration_since(self.lease_granted_at))
            }
        };
        u64::try_from(rem.as_millis()).unwrap_or(u64::MAX)
    }

    fn can_fit(&self, limits: JobLimits) -> bool {
        let Some(next_cpu) = self.used_cpu_millis.checked_add(limits.cpu_millis) else {
            return false;
        };
        let Some(next_mem) = self.used_memory_mib.checked_add(limits.memory_mib) else {
            return false;
        };
        next_cpu <= self.total_cpu_millis && next_mem <= self.total_memory_mib
    }

    fn reserve(&mut self, limits: JobLimits) {
        self.used_cpu_millis = self.used_cpu_millis.saturating_add(limits.cpu_millis);
        self.used_memory_mib = self.used_memory_mib.saturating_add(limits.memory_mib);
    }

    fn release(&mut self, limits: JobLimits) {
        self.used_cpu_millis = self.used_cpu_millis.saturating_sub(limits.cpu_millis);
        self.used_memory_mib = self.used_memory_mib.saturating_sub(limits.memory_mib);
    }
}

#[derive(Default)]
struct TelemetryWake {
    urgent: bool,
    shutdown: bool,
}

#[derive(Default)]
struct LeaseWake {
    updated: bool,
    shutdown: bool,
}

struct WardenRenewJob {
    deadline: Option<Instant>,
    fallback_ms: u64,
    controls: Vec<Arc<SandboxControl>>,
}

#[derive(Default)]
struct WardenRenewQueue {
    latest: Option<WardenRenewJob>,
    shutdown: bool,
}

/// Shared runtime state accessed by the control-plane loop, inbound listener
/// connections, per-sandbox supervisors, exit-outbox flusher, telemetry loop,
/// monotonic lease monitor, warden renewal fan-out worker, IMDS poller, and
/// pre-started warden pool.
pub struct WorkerShared {
    blob_dir: PathBuf,
    warden_bin: PathBuf,
    inherit_warden_stdout: bool,
    consoles: Option<Arc<ConsoleHub>>,
    peer_key: Option<PeerKey>,
    journal: JournalStore,
    negotiated_protocol_version: u16,
    telemetry_interval_ms: u32,
    pool: WardenPool,
    net: Option<WorkerNet>,
    /// Set when this worker advertises the `vivid` runtime.
    vivid: Option<Monitor>,
    data_config: Option<WardenDataConfig>,
    snapshot_backend: Arc<dyn SnapshotBackend>,
    spec_validator: Option<Arc<dyn SpecValidatorHook>>,
    snapshot_committed_hook: Option<Arc<dyn SnapshotCommittedHook>>,
    cgroup_hook: Option<Arc<CgroupV2Hook>>,
    job_series: JobSeriesStore,
    job_lifecycle_hooks: Vec<Arc<dyn JobLifecycleHook>>,
    gpu_broker: Option<Arc<GpuBrokerManager>>,
    hooks: WorkerHooks,
    state: Mutex<WorkerState>,
    outbox_cv: Condvar,
    outbox_ack_cv: Condvar,
    telemetry_mu: Mutex<TelemetryWake>,
    telemetry_cv: Condvar,
    lease_mu: Mutex<LeaseWake>,
    lease_cv: Condvar,
    warden_renew_mu: Mutex<WardenRenewQueue>,
    warden_renew_cv: Condvar,
    shutdown_mu: Mutex<bool>,
    shutdown_cv: Condvar,
    shutdown: AtomicBool,
    active_supervisors: AtomicUsize,
    self_fence_cleanup_active: AtomicUsize,
    session_threads: Mutex<Vec<JoinHandle<()>>>,
    in_flight_snapshots: AtomicUsize,
    in_flight_execs: AtomicUsize,
    exec_replay: Mutex<exec::ExecReplayCache>,
    next_corr_id: AtomicU64,
    next_snapshot_id: AtomicU64,
}

pub(crate) struct ActiveSupervisorGuard(Arc<WorkerShared>);

impl Drop for ActiveSupervisorGuard {
    fn drop(&mut self) {
        self.0.active_supervisors.fetch_sub(1, Ordering::AcqRel);
        self.0.notify_lease_updated();
    }
}

/// Resolves the `ExitReport::result` for an exiting job.
///
const SNAPSHOT_MANIFEST_BLOB_TAG: BlobTag =
    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);

fn is_valid_snapshot_manifest(manifest: BlobId) -> bool {
    manifest.tag == SNAPSHOT_MANIFEST_BLOB_TAG && manifest.digest != [0u8; 32]
}

/// Resolve the [`ExitReport::result`] blob for a completed job.
///
/// - For `JobKind::ImageBuild`: only a successful exit (`Exited` with exit code 0)
///   carries a non-zero result, read from `<job_dir>/result` before the job
///   directory is removed. If that file is missing, unreadable, invalid, or
///   zero, the exit is downgraded to `ExitReason::Failed` (exit code `-1`) with
///   `BlobId::ZERO` so a build never reports success without a durable receipt.
/// - For non-build jobs: a [`ExitReason::Moved`] exit after a committed `Stop`
///   or `Move` snapshot carries that snapshot's manifest blob; any other exit
///   reason (or a `Moved` exit with no committed stop/move behind it) carries
///   [`BlobId::ZERO`].
fn resolve_exit_result(
    is_image_build: bool,
    record: &mut ExitRecord,
    exit_journal_path: &Path,
    stop_manifest: Option<BlobId>,
) -> BlobId {
    if !is_image_build {
        return if record.reason == ExitReason::Moved {
            stop_manifest
                .filter(|m| is_valid_snapshot_manifest(*m))
                .unwrap_or(BlobId::ZERO)
        } else {
            BlobId::ZERO
        };
    }
    if record.reason == ExitReason::Exited && record.exit_code == 0 {
        let job_dir = bare::job_dir(exit_journal_path);
        if let Some(result) = bare::read_result(&job_dir) {
            return result;
        }
        record.reason = ExitReason::Failed;
        record.exit_code = -1;
    }
    BlobId::ZERO
}

impl WorkerShared {
    /// The console thread, absent when wardens inherit the worker's stdout.
    pub(crate) fn consoles(&self) -> Option<&Arc<ConsoleHub>> {
        self.consoles.as_ref()
    }

    pub(crate) fn run_after_spawn_hooks(&self, ctx: &JobSpawnContext) -> io::Result<()> {
        for hook in &self.job_lifecycle_hooks {
            hook.after_spawn(ctx)?;
        }
        if ctx.runtime == JobRuntime::Bare {
            self.job_series
                .register_bare(ctx.job_id, ctx.attempt, ctx.epoch);
        } else if let Some(fds) = self
            .cgroup_hook
            .as_ref()
            .and_then(|hook| hook.guest_cgroup_path(ctx.job_id, ctx.attempt.0, ctx.epoch))
            .and_then(|dir| CgroupSeriesFds::open(&dir))
        {
            self.job_series.register_live_with_fds(
                ctx.job_id,
                ctx.attempt,
                ctx.epoch,
                Arc::new(fds),
            );
        } else {
            self.job_series
                .register_live(ctx.job_id, ctx.attempt, ctx.epoch);
        }
        Ok(())
    }

    /// Register a re-attached live attempt with the series store (starting a
    /// fresh series from re-attach; earlier pre-restart history is not persisted).
    pub(crate) fn register_reattached_job_series(&self, record: &ActiveSandboxRecord) {
        if record.runtime == JobRuntime::Bare {
            self.job_series
                .register_bare(record.job_id, record.attempt, record.epoch);
        } else if let Some(fds) = self
            .cgroup_hook
            .as_ref()
            .and_then(|hook| {
                hook.existing_guest_cgroup_path(record.job_id, record.attempt.0, record.epoch)
            })
            .and_then(|dir| CgroupSeriesFds::open(&dir))
        {
            self.job_series.register_live_with_fds(
                record.job_id,
                record.attempt,
                record.epoch,
                Arc::new(fds),
            );
        } else {
            self.job_series
                .register_live(record.job_id, record.attempt, record.epoch);
        }
    }

    /// Discard a live attempt's series entry and drop its held descriptors
    /// (used before retry cgroup teardown and on re-attach rollback).
    pub(crate) fn discard_job_series(&self, job_id: JobId, attempt: Attempt) {
        self.job_series.discard_live(job_id, attempt);
    }

    /// Read the bounded CPU and memory series for `(job_id, attempt)` within
    /// `[t0_unix_ms, t1_unix_ms]`.
    pub fn read_job_series(
        &self,
        job_id: JobId,
        attempt: Attempt,
        t0_unix_ms: u64,
        t1_unix_ms: u64,
    ) -> SeriesRead {
        self.job_series
            .read(job_id, attempt, t0_unix_ms, t1_unix_ms)
    }

    /// Access the worker's per-attempt CPU and memory series store.
    pub fn job_series(&self) -> &JobSeriesStore {
        &self.job_series
    }

    fn finish_job_series(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        runtime: JobRuntime,
    ) {
        if runtime == JobRuntime::Bare {
            self.job_series.finish_bare(job_id, attempt, epoch);
            return;
        }
        let mut stack_buf = [0u8; SERIES_READ_BUF_LEN];
        let final_sample = self
            .job_series
            .fds_for_live(job_id, attempt)
            .map(|fds| fds.sample_with_buf(false, &mut stack_buf));
        self.job_series
            .finish_attempt(job_id, attempt, epoch, final_sample.as_ref());
    }

    pub(crate) fn run_on_exit_committed_hooks(
        &self,
        job_id: JobId,
        attempt: u32,
        epoch: PlacementEpoch,
    ) {
        for hook in self.job_lifecycle_hooks.iter().rev() {
            if catch_unwind(AssertUnwindSafe(|| {
                hook.on_exit_committed(job_id, attempt, epoch)
            }))
            .is_err()
            {
                eprintln!(
                    "rvisor-worker: job lifecycle hook panicked in on_exit_committed \
                     for job {}/{} attempt {} epoch {}",
                    job_id.shard, job_id.sequence, attempt, epoch.0
                );
            }
        }
    }

    fn inbound_peer_authorized(
        &self,
        peer: Peer,
        peer_addr: Option<SocketAddr>,
        msg: &WorkerMessage,
    ) -> bool {
        match peer {
            Peer::Mtls(role) => match role {
                SvidRoleKind::Api | SvidRoleKind::Scheduler => matches!(
                    msg,
                    WorkerMessage::TerminateRequest(_)
                        | WorkerMessage::AuthenticatedTerminateRequest(_)
                        | WorkerMessage::SnapshotRequest(_)
                        | WorkerMessage::AuthenticatedSnapshotRequest(_)
                        | WorkerMessage::ExecRequest(_)
                        | WorkerMessage::ConsoleAttachRequest(_)
                        | WorkerMessage::ConsoleReadRequest(_)
                ),
                SvidRoleKind::Edge => matches!(
                    msg,
                    WorkerMessage::ConsoleAttachRequest(_) | WorkerMessage::ConsoleReadRequest(_)
                ),
                _ => false,
            },
            Peer::ControlPlane => true,
            Peer::Loopback | Peer::Remote => {
                peer_addr.is_some_and(|p| peer_authorized(self.peer_key.as_ref(), p.ip(), msg))
            }
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn build_handover_envelope(&self) -> HandoverEnvelope {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut jobs: Vec<HandoverJobRecord> = state
            .sandboxes
            .values()
            .map(|entry| HandoverJobRecord {
                job_id: entry.record.job_id,
                attempt: entry.record.attempt.0,
                epoch: entry.record.epoch.0,
                runtime_is_bare: entry.record.runtime == JobRuntime::Bare,
                warden_pid: 0,
                fd_count: 0,
            })
            .collect();
        jobs.sort_by_key(|j| j.job_id);
        HandoverEnvelope {
            worker_id: state.worker_id,
            lease_term: state.lease_term,
            highest_leader_term: state.highest_leader_term,
            worker_binary_version: u64::from(PROTOCOL_VERSION),
            listen_fd_count: 1,
            standby_switch_fd_count: 0,
            jobs,
        }
    }

    fn drain_console(&self, console: Option<&Arc<Console>>) {
        if let (Some(hub), Some(console)) = (&self.consoles, console) {
            hub.drain(console);
        }
    }

    fn complete_console_exit(&self, console: Option<&Arc<Console>>, reason: ExitReason, code: i32) {
        if let (Some(hub), Some(console)) = (&self.consoles, console) {
            hub.complete_exit(console, reason, code);
        }
    }

    fn finish_console(&self, console: Option<&Arc<Console>>, reason: ExitReason, code: i32) {
        if let (Some(hub), Some(console)) = (&self.consoles, console) {
            hub.finish(console, reason, code);
        }
    }

    /// Access the cross-swath TLS signer and GPU cleanup hooks owned by this worker.
    pub fn hooks(&self) -> &WorkerHooks {
        &self.hooks
    }

    /// Access the confined `gpuio` broker manager if configured for this worker.
    pub fn gpu_broker(&self) -> Option<&Arc<GpuBrokerManager>> {
        self.gpu_broker.as_ref()
    }

    /// Feed live tracked GPU VRAM bytes (`tracked_gpu_bytes`) into `exposure.gpu_bytes`
    /// for `job_id` so spot reclaim exposure accounting and pass triggers include GPU VRAM.
    pub fn update_job_gpu_bytes(&self, job_id: JobId, tracked_gpu_bytes: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.exposure.set_job_gpu_bytes(job_id, tracked_gpu_bytes);
    }

    /// Current total unshipped exposure bytes across all tracked non-`Terminate` jobs
    /// (including live GPU VRAM exposure).
    pub fn total_exposure_bytes(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .exposure
            .total_exposure_bytes()
    }

    /// Returns `true` when this reclaimable worker has reached its pass-trigger
    /// exposure threshold.
    pub fn should_trigger_pass(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .exposure
            .should_trigger_pass()
    }

    /// Return whether `job_id` is currently marked checkpointable for spot reclaim.
    pub fn is_job_checkpointable(&self, job_id: JobId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sandboxes
            .get(&job_id)
            .is_some_and(|e| e.is_checkpointable)
    }

    /// Return whether `job_id` has attached GPUs.
    pub fn job_has_gpu(&self, job_id: JobId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sandboxes
            .get(&job_id)
            .is_some_and(|e| e.has_gpu)
    }

    /// Update whether `job_id` has attached GPUs (e.g., on GPU broker adoption).
    pub fn set_job_has_gpu(&self, job_id: JobId, has_gpu: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.sandboxes.get_mut(&job_id) {
            entry.has_gpu = has_gpu;
        }
    }

    /// Record total attached GPU VRAM (MiB) for `job_id` so snapshot timeouts scale
    /// with device memory (Issue #1951).
    pub fn set_job_gpu_vram_mib(&self, job_id: JobId, vram_mib: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.sandboxes.get_mut(&job_id) {
            entry.gpu_vram_mib = vram_mib;
        }
    }

    /// Return the current tracked [`PreemptionOutcome`] for `job_id`, if registered.
    pub fn job_preemption_outcome(&self, job_id: JobId) -> Option<PreemptionOutcome> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .exposure
            .job_preemption_outcome(job_id)
    }

    /// Update whether `job_id` is checkpointable (e.g. `false` for MIG slices,
    /// `/dev/dxg`, or dynamic runtime disqualification).
    ///
    /// When `checkpointable` is `false`, also downgrades the job's
    /// [`PreemptionOutcome`] in [`ExposureTracker`] to
    /// [`PreemptionOutcome::Terminate`], immediately zeroing its exposure
    /// contribution and excluding it from pass snapshots.
    pub fn set_job_checkpointable(&self, job_id: JobId, checkpointable: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.sandboxes.get_mut(&job_id) {
            entry.is_checkpointable = checkpointable;
        }
        if !checkpointable {
            state
                .exposure
                .set_job_preemption_outcome(job_id, PreemptionOutcome::Terminate);
        }
    }

    /// Construct a standalone [`WorkerShared`] with a pluggable [`SnapshotBackend`]
    /// (useful for deterministic reclaim/snapshot integration tests without a live
    /// control-plane socket).
    #[cfg(test)]
    pub(crate) fn load_journal_for_test(&self) -> io::Result<JournalData> {
        self.journal.load()
    }

    pub fn new_standalone(
        worker_id: WorkerId,
        blob_dir: PathBuf,
        journal_dir: PathBuf,
        exposure_config: ExposureConfig,
        snapshot_backend: Arc<dyn SnapshotBackend>,
    ) -> io::Result<Arc<Self>> {
        fs::create_dir_all(&blob_dir)?;
        let journal = JournalStore::open(journal_dir)?;
        let state = WorkerState {
            worker_id,
            lease_term: LeaseTerm(1),
            lease_granted_at: Instant::now(),
            lease_duration_ms: 60_000,
            fence_margin_ms: 5_000,
            self_fenced: false,
            rejoin_on_fence: false,
            pending_lease_renews: VecDeque::new(),
            last_renew_sent_at: None,
            locality: WorkerLocality::default(),
            total_cpu_millis: 16_000,
            total_memory_mib: 65_536,
            used_cpu_millis: 0,
            used_memory_mib: 0,
            draining: false,
            shutdown: false,
            drain_deadline: None,
            reclaim_notice_received: false,
            reclaim_deadline: None,
            rebalance_notice_received: false,
            highest_leader_term: LeaderTerm(1),
            tombstones: HashMap::new(),
            terminate_tombstones: HashSet::new(),
            terminate_tombstone_order: VecDeque::new(),
            sandboxes: HashMap::new(),
            request_index: HashMap::new(),
            exited_sandboxes: HashMap::new(),
            exited_sandbox_order: VecDeque::new(),
            exited_consoles: ExitedConsoleCache::new(EXITED_CONSOLE_BUDGET_BYTES),
            exit_outbox: HashMap::new(),
            rewritten_exit_min_corr: HashMap::new(),
            outbox_flush_gen: 0,
            watermarks: WatermarkTracker::new(),
            exposure: ExposureTracker::new(exposure_config),
        };
        Ok(Arc::new(Self {
            blob_dir,
            warden_bin: PathBuf::from("/nonexistent/warden"),
            inherit_warden_stdout: false,
            consoles: None,
            peer_key: None,
            journal,
            negotiated_protocol_version: PROTOCOL_VERSION,
            telemetry_interval_ms: 1_000,
            pool: WardenPool::disabled(),
            net: None,
            vivid: None,
            data_config: None,
            snapshot_backend,
            spec_validator: None,
            snapshot_committed_hook: None,
            cgroup_hook: None,
            job_series: JobSeriesStore::new(false),
            job_lifecycle_hooks: Vec::new(),
            gpu_broker: None,
            hooks: WorkerHooks::default_for_gpu_count(0),
            state: Mutex::new(state),
            outbox_cv: Condvar::new(),
            outbox_ack_cv: Condvar::new(),
            telemetry_mu: Mutex::new(TelemetryWake::default()),
            telemetry_cv: Condvar::new(),
            lease_mu: Mutex::new(LeaseWake::default()),
            lease_cv: Condvar::new(),
            warden_renew_mu: Mutex::new(WardenRenewQueue::default()),
            warden_renew_cv: Condvar::new(),
            shutdown_mu: Mutex::new(false),
            shutdown_cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            active_supervisors: AtomicUsize::new(0),
            self_fence_cleanup_active: AtomicUsize::new(0),
            session_threads: Mutex::new(Vec::new()),
            in_flight_snapshots: AtomicUsize::new(0),
            in_flight_execs: AtomicUsize::new(0),
            exec_replay: Mutex::new(exec::ExecReplayCache::new()),
            next_corr_id: AtomicU64::new(1),
            next_snapshot_id: AtomicU64::new(1),
        }))
    }

    /// Register a live sandbox in `self` (for standalone/reclaim harnesses).
    pub fn register_live_sandbox(
        &self,
        record: ActiveSandboxRecord,
        control: Arc<SandboxControl>,
        outcome: PreemptionOutcome,
        initial_dirty_bytes: u64,
        has_gpu: bool,
        is_checkpointable: bool,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let job_id = record.job_id;
        let effective_outcome = if is_checkpointable {
            outcome
        } else {
            PreemptionOutcome::Terminate
        };
        state.exposure.register_job(
            job_id,
            initial_dirty_bytes,
            effective_outcome,
            Instant::now(),
        );
        state.sandboxes.insert(
            job_id,
            ActiveSandboxEntry {
                record,
                control,
                console: None,
                tenant_id: 0,
                is_checkpointable,
                has_gpu,
                gpu_vram_mib: 0,
            },
        );
    }

    /// Execute spot reclaim drain across all live sandboxes without stalling.
    ///
    /// - Non-checkpointable sandboxes or sandboxes with [`PreemptionOutcome::Terminate`]
    ///   are terminated immediately (`control.request_terminate(grace_ms)`).
    /// - Checkpointable sandboxes (`Move` / `Stop`) are checkpointed in
    ///   smallest-residue-first order using [`SnapshotParts::FULL_GPU`] when
    ///   `has_gpu` is `true` and [`SnapshotParts::FS_AND_MEMORY`] otherwise.
    /// - If the warden refuses a checkpoint with a `NotCheckpointable` error
    ///   (e.g., guest opened UVM / graphics / video after startup), the job is
    ///   immediately downgraded via [`Self::set_job_checkpointable`] (`false`,
    ///   which switches `ExposureTracker` to [`PreemptionOutcome::Terminate`])
    ///   and terminated immediately without stalling the drain loop.
    /// - Any other checkpoint failure during reclaim also falls back to
    ///   `Terminate` so `report.unaccounted_jobs` is always `0`.
    pub fn drain_for_reclaim(&self, grace_period: Duration) -> ReclaimDrainReport {
        struct DrainItem {
            worker_id: WorkerId,
            job_id: JobId,
            epoch: PlacementEpoch,
            dirty_bytes: u64,
            has_gpu: bool,
            gpu_vram_mib: u64,
            is_checkpointable: bool,
            outcome: PreemptionOutcome,
            control: Arc<SandboxControl>,
        }

        let grace_ms = u32::try_from(grace_period.as_millis()).unwrap_or(u32::MAX);
        let items: Vec<DrainItem> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.draining = true;
            state.reclaim_notice_received = true;

            let mut terminate_now = Vec::new();
            let mut checkpoint_candidates = Vec::new();
            let mut seen = HashSet::new();

            // Order checkpointable jobs smallest-residue-first via ExposureTracker.
            for jid in state.exposure.jobs_ordered_for_drain() {
                if let Some(entry) = state.sandboxes.get(&jid)
                    && entry.control.is_alive()
                {
                    seen.insert(jid);
                    let outcome = state
                        .exposure
                        .job_preemption_outcome(jid)
                        .unwrap_or(PreemptionOutcome::Move);
                    let item = DrainItem {
                        worker_id: state.worker_id,
                        job_id: jid,
                        epoch: entry.record.epoch,
                        dirty_bytes: state.exposure.job_exposure_bytes(jid),
                        has_gpu: entry.has_gpu,
                        gpu_vram_mib: entry.gpu_vram_mib,
                        is_checkpointable: entry.is_checkpointable,
                        outcome,
                        control: Arc::clone(&entry.control),
                    };
                    if !item.is_checkpointable
                        || matches!(item.outcome, PreemptionOutcome::Terminate)
                    {
                        terminate_now.push(item);
                    } else {
                        checkpoint_candidates.push(item);
                    }
                }
            }

            // Include any remaining live sandboxes (e.g., Terminate-outcome jobs
            // excluded from `jobs_ordered_for_drain`).
            let mut remaining: Vec<DrainItem> = state
                .sandboxes
                .iter()
                .filter(|(jid, entry)| !seen.contains(jid) && entry.control.is_alive())
                .map(|(&jid, entry)| {
                    let outcome = state
                        .exposure
                        .job_preemption_outcome(jid)
                        .unwrap_or(PreemptionOutcome::Terminate);
                    DrainItem {
                        worker_id: state.worker_id,
                        job_id: jid,
                        epoch: entry.record.epoch,
                        dirty_bytes: state.exposure.job_exposure_bytes(jid),
                        has_gpu: entry.has_gpu,
                        gpu_vram_mib: entry.gpu_vram_mib,
                        is_checkpointable: entry.is_checkpointable,
                        outcome,
                        control: Arc::clone(&entry.control),
                    }
                })
                .collect();
            remaining.sort_by_key(|item| item.job_id);
            terminate_now.extend(remaining);
            terminate_now.extend(checkpoint_candidates);
            terminate_now
        };

        let mut report = ReclaimDrainReport {
            total_jobs: items.len(),
            ..ReclaimDrainReport::default()
        };

        for item in items {
            if !item.is_checkpointable || matches!(item.outcome, PreemptionOutcome::Terminate) {
                let _ = item.control.request_terminate(grace_ms);
                report.terminated += 1;
                continue;
            }

            let mode = match item.outcome {
                PreemptionOutcome::Stop => SnapshotMode::Stop,
                PreemptionOutcome::Move | PreemptionOutcome::Terminate => SnapshotMode::Move,
            };
            let parts = if item.has_gpu {
                SnapshotParts::FULL_GPU
            } else {
                SnapshotParts::FS_AND_MEMORY
            };

            match self.snapshot_backend.execute_snapshot(SnapshotTask {
                worker_id: item.worker_id,
                job_id: item.job_id,
                epoch: item.epoch,
                mode,
                parts,
                dirty_bytes: item.dirty_bytes,
                blob_dir: &self.blob_dir,
                warden: &item.control,
                timeout: warden_snapshot_timeout(item.has_gpu, item.gpu_vram_mib),
            }) {
                Ok(exec)
                    if is_valid_snapshot_manifest(exec.manifest)
                        && exec.captured_parts.validate().is_ok() =>
                {
                    let committed = {
                        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        let now = Instant::now();
                        if !state.shutdown
                            && !state.self_fenced
                            && !state.lease_expired(now)
                            && state.sandboxes.get(&item.job_id).is_some_and(|e| {
                                e.record.epoch == item.epoch && e.control.is_alive()
                            })
                        {
                            state.exposure.record_snapshot_committed(
                                item.job_id,
                                mode,
                                exec.uploaded_bytes,
                                exec.elapsed,
                                now,
                            );
                            true
                        } else {
                            false
                        }
                    };
                    if committed {
                        let event = SnapshotCommitEvent {
                            job_id: item.job_id,
                            snapshot_id: self.next_snapshot_id(),
                            epoch: item.epoch,
                            mode,
                            manifest_blob_id: exec.manifest,
                            captured_parts: exec.captured_parts,
                            duration_ms: u64::try_from(exec.elapsed.as_millis())
                                .unwrap_or(u64::MAX),
                        };
                        let stopping = item.control.begin_stop(exec.manifest);
                        invoke_snapshot_committed_hook(self, event);
                        let _ = stopping && item.control.finish_stop();
                        report.checkpointed += 1;
                    } else {
                        let _ = item.control.request_terminate(grace_ms);
                        report.fallback_terminated += 1;
                    }
                }
                Ok(_) => {
                    let _ = item.control.request_terminate(grace_ms);
                    report.fallback_terminated += 1;
                }
                Err(msg) => {
                    if is_not_checkpointable_error(&msg) {
                        self.set_job_checkpointable(item.job_id, false);
                    }
                    let _ = item.control.request_terminate(grace_ms);
                    report.fallback_terminated += 1;
                }
            }
        }

        report.unaccounted_jobs = report
            .total_jobs
            .saturating_sub(report.checkpointed + report.terminated + report.fallback_terminated);
        report
    }

    /// Synchronously evaluate and execute a [`SnapshotRequest`] as if received from
    /// the control plane (sharing the exact validation, GPU parts pairing, and
    /// `NotCheckpointable` handling of `handle_snapshot_request`).
    pub fn handle_snapshot_request_sync(&self, req: SnapshotRequest) -> SnapshotResponse {
        match lookup_snapshot_request(self, req, Peer::ControlPlane) {
            Ok(SnapshotLookup::Immediate(status, message)) => SnapshotResponse {
                job_id: req.job_id,
                epoch: req.epoch,
                status,
                captured_parts: SnapshotParts::NONE,
                manifest: BlobId::ZERO,
                dirty_bytes: 0,
                message,
            },
            Ok(SnapshotLookup::Execute {
                worker_id,
                req,
                dirty_bytes,
                control,
                timeout,
            }) => execute_snapshot_fenced(self, worker_id, req, dirty_bytes, &control, timeout),
            Err(err) => SnapshotResponse {
                job_id: req.job_id,
                epoch: req.epoch,
                status: SnapshotStatus::Failed,
                captured_parts: SnapshotParts::NONE,
                manifest: BlobId::ZERO,
                dirty_bytes: 0,
                message: format!("journal persist failed: {err}"),
            },
        }
    }

    pub(crate) fn net(&self) -> Option<&WorkerNet> {
        self.net.as_ref()
    }

    pub(crate) fn has_data_endpoint(&self) -> bool {
        self.data_config.is_some()
    }

    pub(crate) fn vivid(&self) -> Option<&Monitor> {
        self.vivid.as_ref()
    }

    pub(crate) fn warden_data_args(&self, tenant_id: TenantId) -> Vec<String> {
        self.data_config
            .as_ref()
            .map(|cfg| cfg.to_warden_args(tenant_id))
            .unwrap_or_default()
    }

    /// The tenant the spawn push names, on a control-plane session new enough to carry one.
    pub(crate) fn pushed_tenant(&self, item: &SpawnItem) -> Option<TenantId> {
        (self.negotiated_protocol_version >= SPAWN_TENANT_PROTOCOL_VERSION)
            .then_some(item.tenant_id)
    }

    /// Persist the current state snapshot into `--journal-dir` atomically while
    /// holding `state` so journal writes are strictly linearizable.
    fn persist_locked(&self, state: &WorkerState) -> io::Result<()> {
        let data = state.snapshot_journal();
        self.journal.save(&data)
    }

    /// Wake the telemetry thread immediately to push an out-of-band
    /// `TelemetryBatch` (e.g., on IMDS reclaim notice).
    fn request_immediate_telemetry(&self) {
        if self.negotiated_protocol_version < 2 {
            return;
        }
        {
            let mut wake = self.telemetry_mu.lock().unwrap_or_else(|e| e.into_inner());
            wake.urgent = true;
        }
        self.telemetry_cv.notify_all();
    }

    /// Wake the lease monitor so it recalculates renewal/fence timers immediately.
    fn notify_lease_updated(&self) {
        {
            let mut wake = self.lease_mu.lock().unwrap_or_else(|e| e.into_inner());
            wake.updated = true;
        }
        self.lease_cv.notify_all();
    }

    /// Enqueue a `WardenControlMessage::RenewLease` fan-out batch onto the
    /// dedicated `"warden-renew"` worker so a slow or wedged warden socket
    /// can never block the control-plane read loop.
    fn enqueue_warden_renew(
        &self,
        deadline: Option<Instant>,
        fallback_ms: u64,
        controls: Vec<Arc<SandboxControl>>,
    ) {
        if self.negotiated_protocol_version < 2 || controls.is_empty() {
            return;
        }
        {
            let mut queue = self
                .warden_renew_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if queue.shutdown {
                return;
            }
            queue.latest = Some(WardenRenewJob {
                deadline,
                fallback_ms,
                controls,
            });
        }
        self.warden_renew_cv.notify_all();
    }

    /// Immediately self-fence the worker:
    /// - Phase 1 (pure lock-only, zero I/O): mark `self_fenced = true`, arm
    ///   `force_fence_killed` and a zero-slack hard-kill deadline across ALL
    ///   active sandboxes so every supervisor thread `SIGKILL`s its warden in
    ///   parallel, and revoke TLS signing keys.
    /// - Phase 2 (off-critical-path background cleanup): send best-effort
    ///   short-timeout `Terminate(0)` frames (for re-attached wardens), drain
    ///   pre-started idle wardens, and notify the GPU adapter of the drain.
    pub(crate) fn trigger_self_fence(self: &Arc<Self>, reason: &str) {
        self.trigger_self_fence_inner(reason, true);
    }

    fn trigger_self_fence_no_rejoin(self: &Arc<Self>, reason: &str) {
        self.trigger_self_fence_inner(reason, false);
    }

    fn trigger_self_fence_inner(self: &Arc<Self>, reason: &str, rejoin_after: bool) {
        let live_controls: Vec<Arc<SandboxControl>> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let already_fenced = state.self_fenced;
            state.self_fenced = true;
            if rejoin_after {
                state.rejoin_on_fence = true;
            }
            state.pending_lease_renews.clear();
            let controls: Vec<_> = state
                .sandboxes
                .values()
                .map(|entry| Arc::clone(&entry.control))
                .collect();
            if already_fenced && controls.is_empty() {
                drop(state);
                if rejoin_after {
                    self.notify_lease_updated();
                }
                return;
            }
            controls
        };

        eprintln!(
            "rvisor-worker: self-fencing ({reason}); stopping {} active sandbox(es)",
            live_controls.len()
        );

        // Phase 1: zero blocking I/O across all active sandboxes.
        for control in &live_controls {
            control.mark_force_fence_killed();
        }
        self.hooks.tls_signer.revoke_all();

        // Phase 2: off-critical-path socket notification, pool drain, and GPU cleanup.
        // Increment `self_fence_cleanup_active` BEFORE waking `lease_cv` so the lease
        // monitor waits for cleanup to finish before closing the session to rejoin.
        self.self_fence_cleanup_active
            .fetch_add(1, Ordering::AcqRel);
        self.notify_lease_updated();

        let cleanup_shared = Arc::clone(self);
        let fallback_controls = live_controls.clone();
        match thread::Builder::new()
            .name("self-fence-cleanup".into())
            .spawn(move || {
                struct CleanupGuard(Arc<WorkerShared>);
                impl Drop for CleanupGuard {
                    fn drop(&mut self) {
                        self.0
                            .self_fence_cleanup_active
                            .fetch_sub(1, Ordering::AcqRel);
                        self.0.notify_lease_updated();
                    }
                }
                let _guard = CleanupGuard(Arc::clone(&cleanup_shared));
                run_self_fence_cleanup(&cleanup_shared, live_controls);
            }) {
            Ok(handle) => self.track_session_thread(handle),
            Err(_) => {
                // Every operation inside `run_self_fence_cleanup` is bounded
                // (25ms write timeout / async GPU detach), so inline fallback stays safe.
                run_self_fence_cleanup(self, fallback_controls);
                self.self_fence_cleanup_active
                    .fetch_sub(1, Ordering::AcqRel);
                self.notify_lease_updated();
            }
        }
    }

    pub(crate) fn enter_active_supervisor(self: &Arc<Self>) -> ActiveSupervisorGuard {
        self.active_supervisors.fetch_add(1, Ordering::AcqRel);
        ActiveSupervisorGuard(Arc::clone(self))
    }

    fn track_session_thread(&self, handle: JoinHandle<()>) {
        let mut threads = self
            .session_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < threads.len() {
            if threads[i].is_finished() {
                let done = threads.swap_remove(i);
                let _ = done.join();
            } else {
                i += 1;
            }
        }
        threads.push(handle);
    }

    fn join_session_threads(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut threads = self
                .session_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *threads)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }

    fn should_rejoin_after_fence(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.self_fenced && state.rejoin_on_fence
    }

    fn build_telemetry_snapshot(&self, now: Instant) -> rvisor_protocol::TelemetryBatch {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        build_telemetry_batch(&TelemetrySnapshotInput {
            worker_id: state.worker_id,
            lease_term: state.lease_term,
            locality: state.locality,
            total_cpu_millis: state.total_cpu_millis,
            used_cpu_millis: state.used_cpu_millis,
            total_memory_mib: state.total_memory_mib,
            used_memory_mib: state.used_memory_mib,
            active_jobs: state.sandboxes.len(),
            pending_exits: state.exit_outbox.len(),
            draining: state.draining || state.self_fenced,
            drain_deadline: state.drain_deadline,
            reclaim_notice_received: state.reclaim_notice_received,
            reclaim_deadline: state.reclaim_deadline,
            exposure_bytes: state.exposure.total_exposure_bytes(),
            drain_rate_bps: state.exposure.drain_rate_bps(),
            watermarks: &state.watermarks,
            now,
        })
    }

    fn sample_job_series_round(
        &self,
        due_fds: &mut Vec<(JobId, Attempt, Arc<CgroupSeriesFds>)>,
        samples_buf: &mut Vec<(JobId, Attempt, CgroupSeriesSample)>,
    ) {
        if !self.job_series.cgroup_enabled() {
            return;
        }
        let now_ms = self.job_series.now_unix_ms();
        self.job_series.collect_due_fds(now_ms, due_fds);
        if due_fds.is_empty() {
            return;
        }
        samples_buf.clear();
        let mut stack_buf = [0u8; SERIES_READ_BUF_LEN];
        for (job_id, attempt, fds) in due_fds.iter() {
            let sample = fds.sample_with_buf(true, &mut stack_buf);
            samples_buf.push((*job_id, *attempt, sample));
        }
        due_fds.clear();
        self.job_series.record_samples_batch(samples_buf, now_ms);
    }

    /// Persist the OS process identity (`pid`, `/proc/<pid>/stat` start ticks) of a
    /// supervised child so restart recovery can verify and terminate an unresponsive
    /// process before reporting it killed (#2551).
    pub(crate) fn record_sandbox_process_identity(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        pid: u32,
        start_ticks: u64,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = state.sandboxes.get_mut(&job_id) else {
            return;
        };
        if entry.record.attempt != attempt || entry.record.epoch != epoch {
            return;
        }
        if entry.record.process_pid == pid && entry.record.process_start_ticks == start_ticks {
            return;
        }
        entry.record.process_pid = pid;
        entry.record.process_start_ticks = start_ticks;
        let _ = self.persist_locked(&state);
    }

    /// Atomically transition a starting sandbox to `RequestOutcome::Running`
    /// ONLY if the worker has not self-fenced and the sandbox is still registered.
    /// Returns `false` if the worker self-fenced concurrently, instructing the
    /// supervisor to kill the child and suppress `SpawnReadyEvent::Ready`.
    pub(crate) fn mark_sandbox_running_if_unfenced(
        &self,
        job_id: JobId,
        request_id: RequestId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        control_endpoint: String,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.self_fenced || !state.sandboxes.contains_key(&job_id) {
            return false;
        }
        state.request_index.insert(
            (request_id, attempt),
            RequestOutcome::Running {
                job_id,
                epoch,
                control_endpoint,
            },
        );
        true
    }

    /// Journal the failure and its `Failed` exit in one write, then send the failed ready
    /// event, then wake the outbox: the scheduler logs why before it logs the exit.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_startup_failure(
        &self,
        reply_writer: &FrameWriter,
        correlation_id: u64,
        job_id: JobId,
        request_id: RequestId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        deadline_unix_ms: u64,
        code: i32,
        message: String,
    ) {
        let failed_event = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id,
            job_id,
            attempt,
            epoch,
            outcome: ReadyOutcome::Failed {
                code,
                message: message.clone(),
            },
        });
        let (console, runtime, cleaning) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let cleaning = self.hooks.gpu_cleanup.begin_cleanup(job_id);
            let mut console = None;
            let mut runtime = JobRuntime::Rvisor;
            let effective_deadline = if let Some(entry) = state.sandboxes.remove(&job_id) {
                state.release(entry.record.limits);
                console = entry.console;
                runtime = entry.record.runtime;
                entry.record.deadline_unix_ms
            } else {
                deadline_unix_ms
            };
            state.exposure.unregister_job(job_id);
            let now_ms = now_unix_ms();
            if effective_deadline > now_ms {
                state.request_index.insert(
                    (request_id, attempt),
                    RequestOutcome::Failed {
                        job_id,
                        epoch,
                        code,
                        message: truncate_utf8(message, MAX_COMPLETED_ERROR_MESSAGE_BYTES),
                        deadline_unix_ms: effective_deadline,
                    },
                );
            } else {
                state.request_index.remove(&(request_id, attempt));
            }
            state.prune_expired_entries(now_ms);
            state.record_exited_sandbox(job_id, epoch);
            let exit = ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id,
                reason: ExitReason::Failed,
                worker_id: state.worker_id,
                epoch,
                attempt,
                exit_code: code,
                exited_at_unix_ms: now_ms,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            state.exit_outbox.insert(
                (job_id, attempt, epoch),
                ExitOutboxRecord {
                    record: exit,
                    result: BlobId::ZERO,
                },
            );
            if let Err(err) = self.persist_locked(&state) {
                eprintln!(
                    "rvisor-worker: failed to persist worker journal on startup failure: {err}"
                );
            }
            (console, runtime, cleaning)
        };
        self.finish_console(console.as_ref(), ExitReason::Failed, code);
        // Before the failure report reaches the control plane, mirroring `record_sandbox_exit`.
        self.detach_net(job_id);
        let _ = reply_writer.send(&failed_event, correlation_id);
        self.outbox_cv.notify_all();
        let _ = self.hooks.tls_signer.revoke_job_keys(job_id);
        let _ = self
            .hooks
            .gpu_cleanup
            .on_job_cleanup(job_id, GpuCleanupReason::StartupFailed);
        drop(cleaning);
        self.finish_job_series(job_id, attempt, epoch, runtime);
        self.run_on_exit_committed_hooks(job_id, attempt.0, epoch);
    }

    pub(crate) fn rollback_reattached_in_memory(&self, job_id: JobId) {
        let attempt = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let attempt = if let Some(entry) = state.sandboxes.remove(&job_id) {
                state.release(entry.record.limits);
                state
                    .request_index
                    .remove(&(entry.record.request_id, entry.record.attempt));
                Some(entry.record.attempt)
            } else {
                None
            };
            state.exposure.unregister_job(job_id);
            attempt
        };
        if let Some(attempt) = attempt {
            self.job_series.discard_live(job_id, attempt);
        }
    }

    pub(crate) fn detach_net(&self, job_id: JobId) {
        if let Some(net) = &self.net {
            net.detach(job_id);
        }
    }

    pub(crate) fn record_sandbox_exit(
        &self,
        control: &SandboxControl,
        mut record: ExitRecord,
        socket_path: &Path,
        exit_journal_path: &Path,
    ) -> ExitReason {
        control.wait_stop_published();
        // The exit is reported only once the output is drained, so whoever sees the job
        // exited can read all of it.
        let console = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .sandboxes
                .get(&record.job_id)
                .and_then(|entry| entry.console.clone())
        };
        self.drain_console(console.as_ref());
        crate::stage_trace::emit("exit_recorded", record.job_id);
        // Before the exit reaches the outbox, so no exit report precedes the unregistration.
        self.detach_net(record.job_id);
        let _ = fs::remove_file(crate::net::nic_socket_path(socket_path));
        let (persisted, runtime, cleaning) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let cleaning = self.hooks.gpu_cleanup.begin_cleanup(record.job_id);
            let stop_manifest = control.finalize_exit(&mut record);
            let now_ms = now_unix_ms();
            let (tenant_id, is_image_build, runtime) =
                if let Some(entry) = state.sandboxes.remove(&record.job_id) {
                    state.release(entry.record.limits);
                    if entry.record.deadline_unix_ms > now_ms {
                        state.request_index.insert(
                            (entry.record.request_id, entry.record.attempt),
                            RequestOutcome::Exited {
                                job_id: record.job_id,
                                epoch: record.epoch,
                                deadline_unix_ms: entry.record.deadline_unix_ms,
                            },
                        );
                    } else {
                        state
                            .request_index
                            .remove(&(entry.record.request_id, entry.record.attempt));
                    }
                    (
                        entry.tenant_id,
                        entry.record.is_image_build,
                        entry.record.runtime,
                    )
                } else {
                    (0, false, JobRuntime::Rvisor)
                };
            let result = resolve_exit_result(
                is_image_build,
                &mut record,
                exit_journal_path,
                stop_manifest,
            );
            state.exposure.unregister_job(record.job_id);
            state.prune_expired_entries(now_ms);
            state.record_exited_sandbox(record.job_id, record.epoch);
            if let Some(console) = console.clone() {
                state.keep_exited_console(record.job_id, record.epoch, tenant_id, console);
            }
            state.exit_outbox.insert(
                (record.job_id, record.attempt, record.epoch),
                ExitOutboxRecord { record, result },
            );
            (self.persist_locked(&state), runtime, cleaning)
        };
        self.complete_console_exit(console.as_ref(), record.reason, record.exit_code);

        let _ = self.hooks.tls_signer.revoke_job_keys(record.job_id);
        let gpu_reason = if matches!(record.reason, ExitReason::Killed | ExitReason::Signaled) {
            GpuCleanupReason::SandboxKilled
        } else {
            GpuCleanupReason::SandboxExited
        };
        let _ = self
            .hooks
            .gpu_cleanup
            .on_job_cleanup(record.job_id, gpu_reason);
        drop(cleaning);
        self.finish_job_series(record.job_id, record.attempt, record.epoch, runtime);
        self.run_on_exit_committed_hooks(record.job_id, record.attempt.0, record.epoch);

        match persisted {
            Ok(()) => {
                // Remove per-sandbox files ONLY after the worker journal has durably
                // captured the ExitRecord in `exit_outbox`.
                let _ = fs::remove_file(socket_path);
                remove_job_dir(&bare::job_dir(exit_journal_path));
                let _ = fs::remove_file(exit_journal_path);
            }
            Err(err) => {
                // Keep `exit_journal_path` (and socket) intact on disk so a restart
                // can still recover the `ExitRecord` from the warden's exit journal.
                eprintln!(
                    "rvisor-worker: failed to persist worker journal on sandbox exit \
                     (preserving exit journal {}): {err}",
                    exit_journal_path.display()
                );
            }
        }

        self.outbox_cv.notify_all();
        record.reason
    }

    pub(crate) fn remaining_fenced_lease_ms(&self) -> u64 {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.self_fenced {
            return 0;
        }
        state.remaining_fenced_lease_ms(Instant::now())
    }

    fn next_correlation_id(&self) -> u64 {
        self.next_corr_id.fetch_add(1, Ordering::Relaxed)
    }

    fn next_snapshot_id(&self) -> u64 {
        self.next_snapshot_id.fetch_add(1, Ordering::Relaxed)
    }

    fn sandbox_paths(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
    ) -> (PathBuf, PathBuf) {
        sandbox_paths(self.journal.dir(), job_id, attempt, epoch)
    }
}

fn sandbox_paths(
    dir: &Path,
    job_id: JobId,
    attempt: Attempt,
    epoch: PlacementEpoch,
) -> (PathBuf, PathBuf) {
    let tag = format!(
        "{:x}-{:x}-{:x}-{:x}",
        job_id.shard, job_id.sequence, attempt.0, epoch.0
    );
    (
        dir.join(format!("s-{tag}.sock")),
        dir.join(format!("s-{tag}.exit")),
    )
}

fn is_job_dir_name(name: &str) -> bool {
    let Some(tag) = name.strip_prefix("s-").and_then(|s| s.strip_suffix(".d")) else {
        return false;
    };
    let mut fields = tag.split('-');
    // Hex widths of the shard, sequence, attempt and placement epoch.
    [4, 16, 8, 16].into_iter().all(|width| {
        fields.next().is_some_and(|field| {
            !field.is_empty()
                && field.len() <= width
                && (field == "0" || !field.starts_with('0'))
                && field
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    }) && fields.next().is_none()
}

fn remove_inactive_job_dirs(dir: &Path, state: &WorkerState) {
    let active: HashSet<_> = state
        .sandboxes
        .values()
        .map(|job| {
            let r = &job.record;
            bare::job_dir(&sandbox_paths(dir, r.job_id, r.attempt, r.epoch).1)
        })
        .collect();
    let entries = match fs::read_dir(dir).and_then(Iterator::collect::<io::Result<Vec<_>>>) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!(
                "rvisor-worker: job directories in {} are not swept: {err}",
                dir.display()
            );
            return;
        }
    };
    for entry in entries {
        let path = entry.path();
        if entry.file_name().to_str().is_some_and(is_job_dir_name)
            && !active.contains(&path)
            && fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir())
        {
            remove_job_dir(&path);
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MountIdentity {
    dev_major: u32,
    dev_minor: u32,
    mnt_id: Option<u64>,
}

#[cfg(target_os = "linux")]
fn statx_mount_identity(stx: &rustix::fs::Statx) -> MountIdentity {
    let mnt_id = if stx.stx_mask & rustix::fs::StatxFlags::MNT_ID.bits() != 0 {
        Some(stx.stx_mnt_id)
    } else {
        None
    };
    MountIdentity {
        dev_major: stx.stx_dev_major,
        dev_minor: stx.stx_dev_minor,
        mnt_id,
    }
}

#[cfg(target_os = "linux")]
fn remove_dir_same_mount_with<F>(
    dir: &Path,
    log: &mut impl Write,
    is_mount_override: &F,
) -> io::Result<bool>
where
    F: Fn(&Path) -> bool,
{
    use rustix::fs::{
        AtFlags, CWD, Dir, FileType, Mode, OFlags, StatxFlags, openat, statx, unlinkat,
    };
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    fn map_err(err: rustix::io::Errno) -> io::Error {
        io::Error::from_raw_os_error(err.raw_os_error())
    }

    let Some(parent_path) = dir.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "job directory path has no parent",
        ));
    };
    let Some(dir_name) = dir.file_name() else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "job directory path has no file name",
        ));
    };

    let parent_fd = match openat(
        CWD,
        parent_path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => {
            let io_err = map_err(err);
            return if io_err.kind() == ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(io_err)
            };
        }
    };
    let parent_stx = statx(
        &parent_fd,
        "",
        AtFlags::EMPTY_PATH,
        StatxFlags::TYPE | StatxFlags::MNT_ID,
    )
    .map_err(map_err)?;
    let root_mount = statx_mount_identity(&parent_stx);

    let dir_stx = match statx(
        &parent_fd,
        dir_name,
        AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
        StatxFlags::TYPE | StatxFlags::MNT_ID,
    ) {
        Ok(stx) => stx,
        Err(err) => {
            let io_err = map_err(err);
            return if io_err.kind() == ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(io_err)
            };
        }
    };
    if FileType::from_raw_mode(dir_stx.stx_mode.into()) != FileType::Directory {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "job directory path is not a directory",
        ));
    }
    if statx_mount_identity(&dir_stx) != root_mount || is_mount_override(dir) {
        let _ = writeln!(
            log,
            "rvisor-worker: leaving job directory {} untouched because it crosses a mount boundary",
            dir.display()
        );
        return Ok(true);
    }

    let dir_fd = match openat(
        &parent_fd,
        dir_name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => {
            let io_err = map_err(err);
            return if io_err.kind() == ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(io_err)
            };
        }
    };
    let opened_stx = statx(
        &dir_fd,
        "",
        AtFlags::EMPTY_PATH,
        StatxFlags::TYPE | StatxFlags::MNT_ID,
    )
    .map_err(map_err)?;
    if statx_mount_identity(&opened_stx) != root_mount || is_mount_override(dir) {
        let _ = writeln!(
            log,
            "rvisor-worker: leaving job directory {} untouched because it crosses a mount boundary",
            dir.display()
        );
        return Ok(true);
    }

    #[allow(clippy::too_many_arguments)]
    fn clean_dir_fd<F: Fn(&Path) -> bool>(
        dir_fd: &rustix::fd::OwnedFd,
        dir_path: &Path,
        root_mount: MountIdentity,
        log: &mut impl Write,
        is_mount_override: &F,
    ) -> io::Result<bool> {
        let mut names = Vec::new();
        {
            let mut entries = Dir::read_from(dir_fd).map_err(map_err)?;
            for entry in &mut entries {
                let entry = entry.map_err(map_err)?;
                let raw = entry.file_name().to_bytes();
                if raw == b"." || raw == b".." {
                    continue;
                }
                names.push(raw.to_vec());
            }
        }

        let mut left_any = false;
        let mut first_err: Option<io::Error> = None;
        for raw_name in names {
            let os_name = OsStr::from_bytes(&raw_name);
            let child_path = dir_path.join(os_name);
            let stx = match statx(
                dir_fd,
                os_name,
                AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
                StatxFlags::TYPE | StatxFlags::MNT_ID,
            ) {
                Ok(stx) => stx,
                Err(err) => {
                    let io_err = map_err(err);
                    if io_err.kind() != ErrorKind::NotFound {
                        left_any = true;
                        first_err.get_or_insert(io_err);
                    }
                    continue;
                }
            };

            if FileType::from_raw_mode(stx.stx_mode.into()) == FileType::Directory {
                if statx_mount_identity(&stx) != root_mount || is_mount_override(&child_path) {
                    let _ = writeln!(
                        log,
                        "rvisor-worker: leaving mounted directory {} untouched while removing job directory",
                        child_path.display()
                    );
                    left_any = true;
                    continue;
                }
                let child_fd = match openat(
                    dir_fd,
                    os_name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(fd) => fd,
                    Err(err) => {
                        let io_err = map_err(err);
                        if io_err.kind() != ErrorKind::NotFound {
                            left_any = true;
                            first_err.get_or_insert(io_err);
                        }
                        continue;
                    }
                };
                let child_opened = match statx(
                    &child_fd,
                    "",
                    AtFlags::EMPTY_PATH,
                    StatxFlags::TYPE | StatxFlags::MNT_ID,
                ) {
                    Ok(stx) => stx,
                    Err(err) => {
                        left_any = true;
                        first_err.get_or_insert(map_err(err));
                        continue;
                    }
                };
                if statx_mount_identity(&child_opened) != root_mount
                    || is_mount_override(&child_path)
                {
                    let _ = writeln!(
                        log,
                        "rvisor-worker: leaving mounted directory {} untouched while removing job directory",
                        child_path.display()
                    );
                    left_any = true;
                    continue;
                }
                match clean_dir_fd(&child_fd, &child_path, root_mount, log, is_mount_override) {
                    Ok(true) => {
                        left_any = true;
                    }
                    Ok(false) => {
                        drop(child_fd);
                        if let Err(err) = unlinkat(dir_fd, os_name, AtFlags::REMOVEDIR) {
                            let io_err = map_err(err);
                            if io_err.kind() != ErrorKind::NotFound {
                                left_any = true;
                                first_err.get_or_insert(io_err);
                            }
                        }
                    }
                    Err(err) => {
                        left_any = true;
                        first_err.get_or_insert(err);
                    }
                }
            } else if let Err(err) = unlinkat(dir_fd, os_name, AtFlags::empty()) {
                let io_err = map_err(err);
                if io_err.kind() != ErrorKind::NotFound {
                    left_any = true;
                    first_err.get_or_insert(io_err);
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(left_any)
    }

    let left_any = clean_dir_fd(&dir_fd, dir, root_mount, log, is_mount_override)?;
    drop(dir_fd);
    if !left_any && let Err(err) = unlinkat(&parent_fd, dir_name, AtFlags::REMOVEDIR) {
        let io_err = map_err(err);
        if io_err.kind() != ErrorKind::NotFound {
            return Err(io_err);
        }
    }
    Ok(left_any)
}

#[cfg(not(target_os = "linux"))]
fn remove_dir_same_mount_with<F>(
    dir: &Path,
    log: &mut impl Write,
    is_mount_override: &F,
) -> io::Result<bool>
where
    F: Fn(&Path) -> bool,
{
    use std::os::unix::fs::MetadataExt;

    let Some(parent_path) = dir.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "job directory path has no parent",
        ));
    };
    let parent_dev = match fs::symlink_metadata(parent_path) {
        Ok(m) => m.dev(),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let dir_meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if !dir_meta.file_type().is_dir() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "job directory path is not a directory",
        ));
    }
    if dir_meta.dev() != parent_dev || is_mount_override(dir) {
        let _ = writeln!(
            log,
            "rvisor-worker: leaving job directory {} untouched because it crosses a mount boundary",
            dir.display()
        );
        return Ok(true);
    }

    fn clean_dir_path<F: Fn(&Path) -> bool>(
        dir_path: &Path,
        root_dev: u64,
        log: &mut impl Write,
        is_mount_override: &F,
    ) -> io::Result<bool> {
        let mut left_any = false;
        let mut first_err: Option<io::Error> = None;
        for entry in fs::read_dir(dir_path)? {
            let entry = entry?;
            let child_path = entry.path();
            let meta = match fs::symlink_metadata(&child_path) {
                Ok(m) => m,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => {
                    left_any = true;
                    first_err.get_or_insert(err);
                    continue;
                }
            };
            if meta.file_type().is_dir() {
                if meta.dev() != root_dev || is_mount_override(&child_path) {
                    let _ = writeln!(
                        log,
                        "rvisor-worker: leaving mounted directory {} untouched while removing job directory",
                        child_path.display()
                    );
                    left_any = true;
                    continue;
                }
                match clean_dir_path(&child_path, root_dev, log, is_mount_override) {
                    Ok(true) => left_any = true,
                    Ok(false) => {
                        if let Err(err) = fs::remove_dir(&child_path)
                            && err.kind() != ErrorKind::NotFound
                        {
                            left_any = true;
                            first_err.get_or_insert(err);
                        }
                    }
                    Err(err) => {
                        left_any = true;
                        first_err.get_or_insert(err);
                    }
                }
            } else if let Err(err) = fs::remove_file(&child_path)
                && err.kind() != ErrorKind::NotFound
            {
                left_any = true;
                first_err.get_or_insert(err);
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(left_any)
    }

    let left_any = clean_dir_path(dir, parent_dev, log, is_mount_override)?;
    if !left_any
        && let Err(err) = fs::remove_dir(dir)
        && err.kind() != ErrorKind::NotFound
    {
        return Err(err);
    }
    Ok(left_any)
}

/// Remove a job directory without descending into symlinks or across mount boundaries (#2552).
///
/// Compares the device (and on Linux `statx` `mnt_id`, catching same-filesystem bind mounts)
/// of `dir` against its parent and of each subdirectory against `dir`, logging anything left
/// behind instead of emptying a mounted filesystem.
pub(crate) fn remove_job_dir(dir: &Path) {
    let mut stderr = io::stderr();
    if let Err(err) = remove_dir_same_mount_with(dir, &mut stderr, &|_| false)
        && err.kind() != ErrorKind::NotFound
    {
        eprintln!(
            "rvisor-worker: failed to remove job directory {}: {err}",
            dir.display()
        );
    }
}

/// Raise the process's `RLIMIT_NOFILE` soft limit up to its hard limit so the
/// worker can hold console pipes, sockets, and per-attempt cgroup series
/// descriptors (up to 3 per live attempt) for many concurrent sandboxes.
/// Best-effort: logs a warning and continues if raising is denied.
#[cfg(target_os = "linux")]
fn raise_nofile_soft_limit_to_hard() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let current = getrlimit(Resource::Nofile);
    if current.current == current.maximum {
        return;
    }
    let desired = Rlimit {
        current: current.maximum,
        maximum: current.maximum,
    };
    if let Err(err) = setrlimit(Resource::Nofile, desired) {
        eprintln!(
            "rvisor-worker: warning: failed to raise RLIMIT_NOFILE soft limit from {:?} to {:?}: {err}",
            current.current, current.maximum
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn raise_nofile_soft_limit_to_hard() {}

/// Run the `rvisor-worker` daemon until the control-plane connection closes.
pub fn run(config: WorkerConfig) -> io::Result<()> {
    run_with(config, env::current_exe)
}

/// Run with an explicit worker bundle for the GPU scrub trampoline and default broker.
pub fn run_with_worker_binary(config: WorkerConfig, worker_binary: PathBuf) -> io::Result<()> {
    run_with(config, || Ok(worker_binary.clone()))
}

fn run_with(
    config: WorkerConfig,
    worker_binary: impl Fn() -> io::Result<PathBuf>,
) -> io::Result<()> {
    config
        .validate_gpu_broker()
        .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
    let _ = WardenDataConfig::from_options(
        config.data_socket.clone(),
        config.data_worker_socket.clone(),
        config.data_namespace_prefix.clone(),
    )
    .map_err(|msg| io::Error::new(ErrorKind::InvalidInput, msg))?;
    let peer_key = config
        .peer_key_file
        .as_deref()
        .map(PeerKey::read)
        .transpose()?;

    // Bind `--listen` once for the worker's lifetime so its port stays stable across
    // control-plane reconnects and `--tls-*` / `--upgrade-handover-sock` fail closed
    // before `--addr-file` is written or the control plane is dialed.
    let bind_start = Instant::now();
    let listener = bind_tcp_fast(&config.listen)?;
    listener.set_nonblocking(true)?;
    let bound_addr = listener.local_addr()?;

    let mtls_runtime = match config.tls.as_ref() {
        Some(tls) => Some(runtime_io::WorkerMtlsRuntime::init(
            tls,
            listener.try_clone()?,
        )?),
        None => {
            if peer_key.is_none() && !bound_addr.ip().is_loopback() {
                eprintln!(
                    "rvisor-worker: no --peer-key-file: requests on --listen {bound_addr} are served to loopback peers only"
                );
            }
            None
        }
    };

    #[cfg(unix)]
    let handover_endpoint = config
        .upgrade_handover_sock
        .clone()
        .map(runtime_io::UpgradeHandoverEndpoint::bind)
        .transpose()?;

    if let Some(ref addr_file) = config.addr_file {
        write_addr_file_atomic(addr_file, bound_addr)?;
    }
    let bind_us = elapsed_us(bind_start);

    let term_watcher = runtime_io::TermSignalWatcher::install()?;

    let mut session_idx: u64 = 0;
    let mut rejoin_backoff = Duration::from_millis(50);
    loop {
        if term_watcher.is_requested() {
            return Ok(());
        }
        let session_started = Instant::now();
        let session_res = run_session(
            config.clone(),
            &worker_binary,
            &listener,
            bound_addr,
            bind_us,
            peer_key.clone(),
            mtls_runtime.as_ref(),
            #[cfg(unix)]
            handover_endpoint.as_ref(),
            &term_watcher,
            session_idx,
        );
        if term_watcher.is_requested() {
            return Ok(());
        }
        match session_res {
            Ok(SessionOutcome::RejoinAfterFence) => {
                session_idx = session_idx.saturating_add(1);
                eprintln!(
                    "rvisor-worker: all fenced sandboxes ended; rejoining scheduler (session {session_idx})"
                );
                if session_started.elapsed() < Duration::from_millis(500) {
                    thread::sleep(rejoin_backoff);
                    rejoin_backoff = (rejoin_backoff * 2).min(Duration::from_secs(1));
                } else {
                    rejoin_backoff = Duration::from_millis(50);
                }
            }
            Ok(SessionOutcome::Ended) => {
                if mtls_runtime.is_none() {
                    return Ok(());
                }
                rejoin_backoff = Duration::from_millis(50);
                session_idx = session_idx.saturating_add(1);
            }
            Err(err) => {
                if session_idx == 0 {
                    return Err(err);
                }
                eprintln!("rvisor-worker: rejoin session {session_idx} failed: {err}; retrying");
                thread::sleep(rejoin_backoff);
                rejoin_backoff = (rejoin_backoff * 2).min(Duration::from_secs(1));
                session_idx = session_idx.saturating_add(1);
            }
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum SessionOutcome {
    Ended,
    RejoinAfterFence,
}

enum ControlPlaneConnect {
    Plain(TcpStream),
    Mtls(Box<MtlsClientStream>),
}

impl ControlPlaneConnect {
    fn set_nodelay(&self, nodelay: bool) {
        match self {
            Self::Plain(s) => {
                let _ = s.set_nodelay(nodelay);
            }
            Self::Mtls(s) => {
                let _ = s.get_ref().set_nodelay(nodelay);
            }
        }
    }

    fn set_io_timeouts(&self, read: Option<Duration>, write: Option<Duration>) {
        match self {
            Self::Plain(s) => {
                let _ = s.set_read_timeout(read);
                let _ = s.set_write_timeout(write);
            }
            Self::Mtls(s) => {
                let _ = s.get_ref().set_read_timeout(read);
                let _ = s.get_ref().set_write_timeout(write);
            }
        }
    }

    fn write_join_request(&mut self, version: u16, msg: &WorkerMessage) -> io::Result<()> {
        match self {
            Self::Plain(s) => write_worker_frame_with_version(s, version, msg, 1),
            Self::Mtls(s) => {
                write_worker_frame_with_version(&mut **s, version, msg, 1)?;
                s.flush()
            }
        }
    }

    fn read_join_response(
        &mut self,
    ) -> io::Result<Option<(rvisor_protocol::FrameHeader, WorkerMessage)>> {
        match self {
            Self::Plain(s) => read_worker_frame(s),
            Self::Mtls(s) => read_worker_frame(&mut **s),
        }
    }

    fn split(
        self,
        negotiated_protocol_version: u16,
    ) -> io::Result<(ConnectionReader, Arc<FrameWriter>)> {
        match self {
            Self::Plain(tcp) => {
                let writer = Arc::new(FrameWriter::with_protocol_version(
                    tcp.try_clone()?,
                    negotiated_protocol_version,
                ));
                Ok((ConnectionReader::Plain(tcp), writer))
            }
            Self::Mtls(mtls) => {
                let shared = SharedMtlsStream::new(*mtls)?;
                let writer = Arc::new(FrameWriter::with_mtls_client(
                    Arc::clone(&shared),
                    negotiated_protocol_version,
                ));
                Ok((
                    ConnectionReader::MtlsClient(SharedMtlsReader::new(shared)),
                    writer,
                ))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    mut config: WorkerConfig,
    worker_binary: &impl Fn() -> io::Result<PathBuf>,
    listener: &TcpListener,
    bound_addr: SocketAddr,
    bind_us: u64,
    peer_key: Option<PeerKey>,
    mtls_runtime: Option<&runtime_io::WorkerMtlsRuntime>,
    #[cfg(unix)] handover_endpoint: Option<&runtime_io::UpgradeHandoverEndpoint>,
    term_watcher: &runtime_io::TermSignalWatcher,
    session_idx: u64,
) -> io::Result<SessionOutcome> {
    let total_start = Instant::now();
    let data_config = WardenDataConfig::from_options(
        config.data_socket.clone(),
        config.data_worker_socket.clone(),
        config.data_namespace_prefix.clone(),
    )
    .map_err(|msg| io::Error::new(ErrorKind::InvalidInput, msg))?;
    // Taken first: a second worker on this directory stops before it touches a cgroup or warden.
    let journal = JournalStore::open(config.journal_dir.clone())?;
    raise_nofile_soft_limit_to_hard();
    let mut job_lifecycle_hooks = std::mem::take(&mut config.job_lifecycle_hooks);
    let mut cgroup_hook: Option<Arc<CgroupV2Hook>> = None;
    if let Some(ref cgroup_root) = config.cgroup_root {
        let hook = Arc::new(CgroupV2Hook::open(cgroup_root, CgroupPolicy::default())?);
        // Install cgroup v2 first so `after_spawn` applies limits before downstream
        // hooks run, and `on_exit_committed` tears down the cgroup last (LIFO).
        job_lifecycle_hooks.insert(0, Arc::clone(&hook) as Arc<dyn JobLifecycleHook>);
        cgroup_hook = Some(hook);
    } else if let Some(detected_root) = detect_delegated_cgroup_root() {
        if let Ok(hook) = CgroupV2Hook::open(&detected_root, CgroupPolicy::default()) {
            let hook = Arc::new(hook);
            job_lifecycle_hooks.insert(0, Arc::clone(&hook) as Arc<dyn JobLifecycleHook>);
            cgroup_hook = Some(hook);
        } else {
            eprintln!(
                "rvisor-worker: cgroup v2 limits disabled (detected subtree `{}` is unusable)",
                detected_root.display()
            );
        }
    } else {
        eprintln!(
            "rvisor-worker: cgroup v2 limits disabled \
             (no --cgroup-root configured and no delegated cgroup v2 subtree detected)"
        );
    }
    if let Some(ref admin_sock) = config.pager_admin_sock {
        job_lifecycle_hooks.push(Arc::new(PagerLifecycleHook::new(admin_sock.clone())));
    }
    fs::create_dir_all(&config.blob_dir)?;
    let loaded = journal.load()?;

    // Recover any prior state from `--journal-dir` (zero work on a fresh host).
    let now_ms = now_unix_ms();
    let mut tombstones: HashMap<(RequestId, Attempt), u64> = HashMap::new();
    let mut journal_dirty = false;
    for t in loaded.tombstones {
        if t.deadline_unix_ms > now_ms {
            tombstones.insert((t.request_id, t.attempt), t.deadline_unix_ms);
        } else {
            journal_dirty = true;
        }
    }

    let mut watermarks = WatermarkTracker::new();
    let mut exposure = ExposureTracker::new(ExposureConfig::from_worker_flags(
        config.reclaimable,
        config.reclaim_notice_ms,
        config.exposure_reserve_ms,
        config.initial_drain_rate_bps,
    ));

    let mut exit_outbox: HashMap<ExitOutboxKey, ExitOutboxRecord> = HashMap::new();
    let mut exited_sandboxes: HashMap<JobId, PlacementEpoch> = HashMap::new();
    let mut exited_sandbox_order: VecDeque<JobId> = VecDeque::new();
    for entry in loaded.exit_outbox {
        let rec = entry.record;
        watermarks.record_applied(rec.job_id);
        exit_outbox.insert((rec.job_id, rec.attempt, rec.epoch), entry);
        match exited_sandboxes.entry(rec.job_id) {
            Entry::Vacant(v) => {
                v.insert(rec.epoch);
                exited_sandbox_order.push_back(rec.job_id);
            }
            Entry::Occupied(mut o) => {
                if rec.epoch.0 >= o.get().0 {
                    o.insert(rec.epoch);
                }
            }
        }
    }

    let mut request_index: HashMap<(RequestId, Attempt), RequestOutcome> = HashMap::new();
    for c in loaded.completed_requests {
        watermarks.record_applied(c.job_id);
        if c.deadline_unix_ms > now_ms {
            let outcome = match c.outcome {
                CompletedOutcome::Exited => {
                    match exited_sandboxes.entry(c.job_id) {
                        Entry::Vacant(v) => {
                            v.insert(c.epoch);
                            exited_sandbox_order.push_back(c.job_id);
                        }
                        Entry::Occupied(mut o) => {
                            if c.epoch.0 >= o.get().0 {
                                o.insert(c.epoch);
                            }
                        }
                    }
                    RequestOutcome::Exited {
                        job_id: c.job_id,
                        epoch: c.epoch,
                        deadline_unix_ms: c.deadline_unix_ms,
                    }
                }
                CompletedOutcome::Failed => RequestOutcome::Failed {
                    job_id: c.job_id,
                    epoch: c.epoch,
                    code: c.code,
                    message: c.message,
                    deadline_unix_ms: c.deadline_unix_ms,
                },
            };
            request_index.insert((c.request_id, c.attempt), outcome);
        } else {
            journal_dirty = true;
        }
    }

    let mut recovered_sandboxes: HashMap<JobId, ActiveSandboxEntry> = HashMap::new();
    let mut reattached_wardens: Vec<ReattachedWarden> = Vec::new();
    let mut consumed_exit_journals: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    let mut recovered_exits: Vec<(JobId, u32, PlacementEpoch)> = Vec::new();
    let mut used_cpu_millis: u32 = 0;
    let mut used_memory_mib: u32 = 0;

    for active in loaded.active_jobs {
        watermarks.record_applied(active.job_id);
        match probe_and_reattach_with_version(&active, MIN_SUPPORTED_PROTOCOL_VERSION) {
            RecoveryOutcome::StillAlive(reattached) => {
                if reattached.record.process_pid != active.process_pid
                    || reattached.record.process_start_ticks != active.process_start_ticks
                {
                    journal_dirty = true;
                }
                let recovered_record = reattached.record.clone();
                used_cpu_millis = used_cpu_millis.saturating_add(active.limits.cpu_millis);
                used_memory_mib = used_memory_mib.saturating_add(active.limits.memory_mib);
                let initial_bytes = u64::from(active.limits.memory_mib).saturating_mul(1024 * 1024);
                let warden = active.runtime == JobRuntime::Rvisor && !active.is_image_build;
                let outcome = if warden {
                    PreemptionOutcome::Move
                } else {
                    PreemptionOutcome::Terminate
                };
                exposure.register_job(active.job_id, initial_bytes, outcome, Instant::now());
                let endpoint = active.control_socket_path.to_string_lossy().into_owned();
                request_index.insert(
                    (active.request_id, active.attempt),
                    RequestOutcome::Running {
                        job_id: active.job_id,
                        epoch: active.epoch,
                        control_endpoint: endpoint,
                    },
                );
                let is_checkpointable = warden;
                recovered_sandboxes.insert(
                    active.job_id,
                    ActiveSandboxEntry {
                        record: recovered_record,
                        control: Arc::clone(&reattached.control),
                        console: None,
                        tenant_id: 0,
                        is_checkpointable,
                        has_gpu: false,
                        gpu_vram_mib: 0,
                    },
                );
                reattached_wardens.push(reattached);
            }
            RecoveryOutcome::RecoveredExit {
                mut record,
                consume_exit_journal,
            } => {
                journal_dirty = true;
                let result = resolve_exit_result(
                    active.is_image_build,
                    &mut record,
                    &active.exit_journal_path,
                    None,
                );
                if active.deadline_unix_ms > now_ms {
                    request_index.insert(
                        (active.request_id, active.attempt),
                        RequestOutcome::Exited {
                            job_id: active.job_id,
                            epoch: active.epoch,
                            deadline_unix_ms: active.deadline_unix_ms,
                        },
                    );
                }
                match exited_sandboxes.entry(record.job_id) {
                    Entry::Vacant(v) => {
                        v.insert(record.epoch);
                        exited_sandbox_order.push_back(record.job_id);
                    }
                    Entry::Occupied(mut o) => {
                        if record.epoch.0 >= o.get().0 {
                            o.insert(record.epoch);
                        }
                    }
                }
                recovered_exits.push((record.job_id, record.attempt.0, record.epoch));
                exit_outbox.insert(
                    (record.job_id, record.attempt, record.epoch),
                    ExitOutboxRecord { record, result },
                );
                consumed_exit_journals.push((
                    active.control_socket_path,
                    active.exit_journal_path,
                    consume_exit_journal,
                ));
            }
        }
    }

    let warden_bin = config.resolved_warden_bin();

    // 1. Fast host capability probe (off network/DNS).
    let probe_start = Instant::now();
    let root = config
        .gpu_broker_manager
        .as_ref()
        .map_or(Path::new("/"), |m| m.config().sysfs_root.as_path());
    let inventory = host_gpu_inventory(root, &mut io::stderr());
    let gpu_slots = inventory
        .nvidia
        .as_ref()
        .map(|nv| nv.assignable_slots())
        .unwrap_or_default();
    let (count, classes) = advertised_gpus(&inventory, config.gpu_scrub_command.is_some());
    let mut probe = probe_with_gpus(
        &ProbeOptions {
            reclaimable: config.reclaimable,
            reclaim_notice_ms: config.reclaim_notice_ms,
            warden_bin: warden_bin.clone(),
        },
        count,
        classes,
    );
    let tool_dirs: Vec<PathBuf> =
        env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect();
    let vivid = crate::vivid::advertise(config.vivid.clone(), &mut probe, &tool_dirs);
    let identity = config.identity.clone().unwrap_or_else(default_identity);
    let probe_us = elapsed_us(probe_start);

    // 2. Bind the switch tunnel UDP socket (with `--net`) so the tunnel address is
    // known for `JoinRequest`. `--listen` was already bound in `run_with`.
    let bound_net = config.net.as_ref().map(WorkerNet::bind).transpose()?;

    // 3. Connect to `--control-plane` (TCP_NODELAY) and complete one-round-trip join.
    let connect_start = Instant::now();
    let mut cp_stream = match mtls_runtime {
        Some(mtls) => {
            if session_idx == 0 {
                ControlPlaneConnect::Mtls(Box::new(mtls.connect_scheduler(&config.control_plane)?))
            } else {
                let mut backoff = Duration::from_millis(50);
                loop {
                    if term_watcher.is_requested() {
                        return Ok(SessionOutcome::Ended);
                    }
                    match mtls.connect_scheduler(&config.control_plane) {
                        Ok(stream) => break ControlPlaneConnect::Mtls(Box::new(stream)),
                        Err(err) => {
                            eprintln!(
                                "rvisor-worker: reconnect to scheduler {} failed: {err}; retrying",
                                config.control_plane
                            );
                            thread::sleep(backoff);
                            backoff = (backoff * 2).min(Duration::from_millis(250));
                        }
                    }
                }
            }
        }
        None => {
            if session_idx == 0 {
                ControlPlaneConnect::Plain(connect_tcp_fast(&config.control_plane)?)
            } else {
                let mut backoff = Duration::from_millis(50);
                loop {
                    if term_watcher.is_requested() {
                        return Ok(SessionOutcome::Ended);
                    }
                    match connect_tcp_fast(&config.control_plane) {
                        Ok(stream) => break ControlPlaneConnect::Plain(stream),
                        Err(err) => {
                            eprintln!(
                                "rvisor-worker: reconnect to scheduler {} failed: {err}; retrying",
                                config.control_plane
                            );
                            thread::sleep(backoff);
                            backoff = (backoff * 2).min(Duration::from_millis(250));
                        }
                    }
                }
            }
        }
    };
    cp_stream.set_nodelay(true);
    let connect_us = elapsed_us(connect_start);

    // Anchor lease grant time BEFORE sending JoinRequest so network RTT never
    // shifts the worker fence past the control plane's grant window.
    let join_start = Instant::now();
    let tunnel_addr = bound_net
        .as_ref()
        .map(|net| net.tunnel_addr().to_string())
        .unwrap_or_default();
    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity,
        listen_addr: bound_addr.to_string(),
        tunnel_addr,
        probe: probe.clone(),
    });
    // Frame `JoinRequest` at `PROTOCOL_VERSION`; every join carries `tunnel_addr`
    // and `gpu_classes`.
    if session_idx > 0 {
        cp_stream.set_io_timeouts(Some(CP_WRITE_TIMEOUT), Some(CP_WRITE_TIMEOUT));
    }
    let join_frame_version = join_request_frame_version(&probe);
    cp_stream.write_join_request(join_frame_version, &join_req)?;

    let join_resp = match cp_stream.read_join_response()? {
        Some((_, WorkerMessage::JoinResponse(resp))) => resp,
        Some((_, other)) => {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("expected JoinResponse on join, got {other:?}"),
            ));
        }
        None => {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "control plane closed connection before JoinResponse",
            ));
        }
    };
    if session_idx > 0 {
        cp_stream.set_io_timeouts(None, Some(CP_WRITE_TIMEOUT));
    }
    if !is_supported_version(join_resp.negotiated_protocol_version) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "control plane negotiated unsupported protocol version {}",
                join_resp.negotiated_protocol_version
            ),
        ));
    }
    let negotiated_protocol_version = join_resp.negotiated_protocol_version;
    let lease_granted_at = join_start;
    let join_rtt_us = elapsed_us(join_start);
    let total_us = elapsed_us(total_start);

    let trace = JoinTrace {
        probe_us,
        bind_us,
        connect_us,
        join_rtt_us,
        total_us,
    };
    eprintln!(
        "join_trace worker_id={} lease_term={} proto={} probe_us={} bind_us={} connect_us={} join_rtt_us={} total_us={}",
        join_resp.worker_id,
        join_resp.lease_term.0,
        negotiated_protocol_version,
        trace.probe_us,
        trace.bind_us,
        trace.connect_us,
        trace.join_rtt_us,
        trace.total_us,
    );

    let locality = WorkerLocality {
        region_id: config.region_id,
        az_id: config.az_id,
        vpc_id: config.vpc_id,
    };

    let initially_expired = join_resp.lease_duration_ms <= join_resp.fence_margin_ms;
    let mut worker_state = WorkerState {
        worker_id: join_resp.worker_id,
        lease_term: join_resp.lease_term,
        lease_granted_at,
        lease_duration_ms: join_resp.lease_duration_ms,
        fence_margin_ms: join_resp.fence_margin_ms,
        self_fenced: initially_expired,
        rejoin_on_fence: false,
        pending_lease_renews: VecDeque::new(),
        last_renew_sent_at: None,
        locality,
        total_cpu_millis: probe.total_cpu_millis,
        total_memory_mib: probe.total_memory_mib,
        used_cpu_millis,
        used_memory_mib,
        draining: false,
        shutdown: false,
        drain_deadline: None,
        reclaim_notice_received: false,
        reclaim_deadline: None,
        rebalance_notice_received: false,
        highest_leader_term: loaded.highest_leader_term,
        tombstones,
        terminate_tombstones: HashSet::new(),
        terminate_tombstone_order: VecDeque::new(),
        sandboxes: recovered_sandboxes,
        request_index,
        exited_sandboxes,
        exited_sandbox_order,
        exited_consoles: ExitedConsoleCache::new(EXITED_CONSOLE_BUDGET_BYTES),
        exit_outbox,
        rewritten_exit_min_corr: HashMap::new(),
        outbox_flush_gen: 0,
        watermarks,
        exposure,
    };
    worker_state.trim_exited_sandboxes();

    if journal_dirty {
        journal.save(&worker_state.snapshot_journal())?;
        for (sock, exit_journal, consumed) in consumed_exit_journals {
            let _ = fs::remove_file(sock);
            if consumed {
                let _ = fs::remove_file(exit_journal);
            }
        }
    }

    remove_inactive_job_dirs(journal.dir(), &worker_state);

    if data_config.is_some() && negotiated_protocol_version < SPAWN_TENANT_PROTOCOL_VERSION {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "rvisor-worker: data service isolation requires wire protocol >= \
                 {SPAWN_TENANT_PROTOCOL_VERSION} for per-job tenant_id \
                 (scheduler negotiated v{negotiated_protocol_version}); refusing to start \
                 to prevent cross-tenant --data-namespace collapse"
            ),
        ));
    }

    if config.net.is_some() && negotiated_protocol_version < SPAWN_TENANT_PROTOCOL_VERSION {
        eprintln!(
            "rvisor-worker: protocol {negotiated_protocol_version} names no tenant per job; \
             every sandbox on this worker shares --net-tenant's network"
        );
    }
    let net = bound_net
        .zip(config.net.as_ref())
        .map(|(bound, cfg)| {
            bound.start(
                cfg,
                join_resp.worker_id,
                config.region_id,
                join_resp.tunnel_key,
            )
        })
        .transpose()?;

    // Start the pre-started idle warden pool strictly OFF the join critical path.
    // Disabled when `data_config.is_some()` because per-tenant `--data-namespace`
    // is bound at warden process spawn and cannot be assigned to a pre-started pool
    // warden.
    let consoles = if config.inherit_warden_stdout {
        None
    } else {
        Some(ConsoleHub::start()?)
    };
    let pool = if config.warden_pool_size > 0 && !initially_expired && data_config.is_none() {
        WardenPool::start_with_consoles(
            WardenPoolConfig {
                target_size: config.warden_pool_size,
                warden_bin: warden_bin.clone(),
                blob_dir: config.blob_dir.clone(),
                socket_dir: journal.dir().to_path_buf(),
                inherit_stdout: config.inherit_warden_stdout,
                nic_socket: net.is_some(),
            },
            consoles.clone(),
        )?
    } else {
        WardenPool::disabled()
    };

    let imds_config = match config.imds_endpoint.as_deref() {
        Some(raw) => {
            let ep =
                ImdsEndpoint::parse(raw).map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
            Some(ImdsConfig::new(
                ep,
                config.imds_poll_interval_ms,
                config.reclaim_notice_ms,
            ))
        }
        None => None,
    };
    let pass_interval = (config.reclaimable && config.pass_interval_ms > 0)
        .then(|| Duration::from_millis(config.pass_interval_ms));

    // Install the configured spec validator (or default strictly read-only
    // `ReadOnlyLocalDirSpecValidator` backed by `--blob-dir`, performing zero
    // directory creation and never failing post-join) strictly OFF the join path.
    let spec_validator: Option<Arc<dyn SpecValidatorHook>> =
        Some(config.spec_validator.unwrap_or_else(|| {
            Arc::new(ReadOnlyLocalDirSpecValidator::new(config.blob_dir.clone()))
        }));
    let snapshot_committed_hook = config.snapshot_committed_hook;

    // Wire confined `gpuio` broker manager and crash-safe GPU scrub adapter strictly
    // off the join critical path.
    let gpu_broker: Option<Arc<GpuBrokerManager>> = if let Some(mgr) =
        config.gpu_broker_manager.take()
    {
        Some(mgr)
    } else if let (Some(cgroup_parent), Some(uid), Some(gid)) = (
        config.gpu_broker_cgroup_parent.clone(),
        config.gpu_broker_uid,
        config.gpu_broker_gid,
    ) {
        if uid == 0 {
            eprintln!(
                "rvisor-worker: refusing --gpu-broker-uid 0 (root); confined gpuio broker disabled"
            );
            None
        } else {
            let broker_binary = worker_binary()?;
            let mut broker_cfg = GpuBrokerConfig::new(
                cgroup_parent,
                journal.dir().join("gpu-brokers"),
                broker_binary,
                uid,
                gid,
            );
            broker_cfg.nvidia_driver_layer = config.nvidia_driver_layer.clone();
            Some(Arc::new(GpuBrokerManager::new(broker_cfg)))
        }
    } else {
        None
    };

    let reattached_jobs = reattached_wardens.iter().map(|r| r.record.job_id).collect();
    let recovery = reconcile_gpu_jobs(gpu_broker.as_deref(), &reattached_jobs, &mut worker_state);
    let (mut gpu_cleanup, scrub_thread) = if let Some(adapter) = config.gpu_scrub_adapter.take() {
        let mut hook = GpuCleanupHook::new(adapter);
        hook.recover_injected(recovery);
        (hook, None)
    } else {
        let command = if let Some(command) = config.gpu_scrub_command {
            let scrub_uid = gpu_broker
                .as_ref()
                .map(|m| m.config().broker_uid)
                .or(config.gpu_broker_uid);
            let scrub_gid = gpu_broker
                .as_ref()
                .map(|m| m.config().broker_gid)
                .or(config.gpu_broker_gid);
            Some(CommandGpuScrubber {
                worker_binary: worker_binary()?,
                command,
                timeout: Duration::from_millis(config.gpu_scrub_timeout_ms),
                stop: Arc::new(AtomicBool::new(false)),
                uid: scrub_uid,
                gid: scrub_gid,
                temp_root: journal.dir().join("gpu-scrub-tmp"),
            })
        } else {
            None
        };
        open_host_gpu_cleanup(
            gpu_slots,
            gpu_broker.as_ref().map(|m| m.config().sysfs_root.as_path()),
            gpu_broker.is_some(),
            journal.dir().join("gpu-clean-marks"),
            command,
            recovery,
        )?
    };
    if let Some(nv) = inventory.nvidia {
        gpu_cleanup.set_models(
            nv.gpus
                .into_iter()
                .filter_map(|gpu| Some((gpu.uuid?, gpu.model)))
                .collect(),
        );
    }
    if let Some(manager) = &gpu_broker {
        gpu_cleanup = gpu_cleanup.with_broker_cleaner(manager.clone());
    }

    let hooks = WorkerHooks {
        tls_signer: Arc::new(TlsSignerHook::default()),
        gpu_cleanup,
    };

    let shared = Arc::new(WorkerShared {
        blob_dir: config.blob_dir,
        warden_bin,
        inherit_warden_stdout: config.inherit_warden_stdout,
        consoles,
        peer_key,
        journal,
        negotiated_protocol_version,
        telemetry_interval_ms: join_resp.telemetry_interval_ms,
        pool,
        net,
        vivid,
        data_config,
        snapshot_backend: Arc::new(WardenSnapshotBackend),
        spec_validator,
        snapshot_committed_hook,
        job_series: JobSeriesStore::new(cgroup_hook.is_some()),
        cgroup_hook,
        job_lifecycle_hooks,
        gpu_broker,
        hooks,
        state: Mutex::new(worker_state),
        outbox_cv: Condvar::new(),
        outbox_ack_cv: Condvar::new(),
        telemetry_mu: Mutex::new(TelemetryWake::default()),
        telemetry_cv: Condvar::new(),
        lease_mu: Mutex::new(LeaseWake::default()),
        lease_cv: Condvar::new(),
        warden_renew_mu: Mutex::new(WardenRenewQueue::default()),
        warden_renew_cv: Condvar::new(),
        shutdown_mu: Mutex::new(false),
        shutdown_cv: Condvar::new(),
        shutdown: AtomicBool::new(false),
        active_supervisors: AtomicUsize::new(0),
        self_fence_cleanup_active: AtomicUsize::new(0),
        session_threads: Mutex::new(Vec::new()),
        in_flight_snapshots: AtomicUsize::new(0),
        in_flight_execs: AtomicUsize::new(0),
        exec_replay: Mutex::new(exec::ExecReplayCache::new()),
        next_corr_id: AtomicU64::new(1_000_000),
        next_snapshot_id: AtomicU64::new(1),
    });

    for (job_id, attempt, epoch) in recovered_exits {
        shared.run_on_exit_committed_hooks(job_id, attempt, epoch);
    }

    let (cp_reader, cp_writer) = cp_stream.split(negotiated_protocol_version)?;
    let _ = cp_writer.set_write_timeout(Some(CP_WRITE_TIMEOUT));
    term_watcher.register_session(Arc::clone(&shared), Arc::clone(&cp_writer));

    let had_reattached = !reattached_wardens.is_empty();
    let reattached_controls: Vec<Arc<SandboxControl>> = reattached_wardens
        .iter()
        .map(|r| Arc::clone(&r.control))
        .collect();

    // Spawn re-attached warden supervisors recovered from `--journal-dir`.
    for reattached in reattached_wardens {
        let handle = spawn_reattached_supervisor(Arc::clone(&shared), reattached)?;
        shared.track_session_thread(handle);
    }

    if initially_expired && had_reattached {
        // Surviving wardens from before a restart must be fenced immediately
        // when the control plane grants an already-expired lease window.
        shared.trigger_self_fence_no_rejoin("joined with already-expired lease window");
    } else if !initially_expired && negotiated_protocol_version >= 2 {
        // Negotiate v2 per-warden via v1-framed `Hello` so v2 wardens upgrade
        // cleanly upon `HelloAck` while older v1 wardens stay safely at v1.
        for control in &reattached_controls {
            control.send_hello_negotiate(negotiated_protocol_version);
        }
    }

    let mut bg_threads: Vec<JoinHandle<()>> = Vec::with_capacity(7);

    // Spawn the exit outbox flusher (flushes recovered exits immediately and retries until ExitAck).
    let flusher_shared = Arc::clone(&shared);
    let flusher_writer = Arc::clone(&cp_writer);
    bg_threads.push(
        thread::Builder::new()
            .name("exit-outbox".into())
            .spawn(move || run_exit_outbox_flusher(flusher_shared, flusher_writer))?,
    );

    // Spawn inbound `--listen` accept loop so direct control callers (e.g. terminate) also work.
    // A peer there negotiated nothing, so it is answered at a version an N-1 caller reads.
    let listener_shared = Arc::clone(&shared);
    let peer_version = negotiated_protocol_version.min(DEFAULT_FRAME_VERSION);
    let accept_listener = listener.try_clone()?;
    let mtls_listener = mtls_runtime.map(|m| Arc::clone(m.listener()));
    match thread::Builder::new()
        .name("worker-listen".into())
        .spawn(move || {
            run_inbound_listener(
                accept_listener,
                mtls_listener,
                listener_shared,
                peer_version,
            )
        }) {
        Ok(h) => bg_threads.push(h),
        Err(err) => {
            term_watcher.clear_session();
            signal_shutdown(&shared, &cp_writer, scrub_thread);
            shared.pool.shutdown();
            for h in bg_threads {
                let _ = h.join();
            }
            return Err(err);
        }
    }

    // Spawn optional `--upgrade-handover-sock` accept loop (Unix).
    #[cfg(unix)]
    if let Some(endpoint) = handover_endpoint {
        let handover_listener = endpoint.try_clone_listener()?;
        let handover_tcp = listener.try_clone()?;
        let handover_shared = Arc::clone(&shared);
        match thread::Builder::new()
            .name("upgrade-handover".into())
            .spawn(move || {
                runtime_io::run_upgrade_handover_loop(
                    handover_listener,
                    handover_tcp,
                    handover_shared,
                )
            }) {
            Ok(h) => bg_threads.push(h),
            Err(err) => {
                term_watcher.clear_session();
                signal_shutdown(&shared, &cp_writer, scrub_thread);
                shared.pool.shutdown();
                for h in bg_threads {
                    let _ = h.join();
                }
                return Err(err);
            }
        }
    }

    // Spawn periodic v2 telemetry emitter & warden lease renewal fan-out worker
    // ONLY when wire protocol >= 2 was negotiated.
    if negotiated_protocol_version >= 2 {
        let tel_shared = Arc::clone(&shared);
        let tel_writer = Arc::clone(&cp_writer);
        if let Ok(h) = thread::Builder::new()
            .name("worker-telemetry".into())
            .spawn(move || run_telemetry_loop(tel_shared, tel_writer))
        {
            bg_threads.push(h);
        }

        let renew_shared = Arc::clone(&shared);
        match thread::Builder::new()
            .name("warden-renew".into())
            .spawn(move || run_warden_renew_loop(renew_shared))
        {
            Ok(h) => bg_threads.push(h),
            Err(err) => {
                term_watcher.clear_session();
                signal_shutdown(&shared, &cp_writer, scrub_thread);
                shared.pool.shutdown();
                for h in bg_threads {
                    let _ = h.join();
                }
                return Err(err);
            }
        }
    }

    // Spawn monotonic lease renewal & self-fencing monitor (mandatory for safety).
    {
        let lease_shared = Arc::clone(&shared);
        let lease_writer = Arc::clone(&cp_writer);
        match thread::Builder::new()
            .name("lease-monitor".into())
            .spawn(move || run_lease_monitor(lease_shared, lease_writer))
        {
            Ok(h) => bg_threads.push(h),
            Err(err) => {
                term_watcher.clear_session();
                signal_shutdown(&shared, &cp_writer, scrub_thread);
                shared.pool.shutdown();
                for h in bg_threads {
                    let _ = h.join();
                }
                return Err(err);
            }
        }
    }

    // Spawn optional IMDSv2 reclaim & rebalance notice poller.
    if let Some(cfg) = imds_config {
        let imds_shared = Arc::clone(&shared);
        if let Ok(h) = thread::Builder::new()
            .name("imds-poller".into())
            .spawn(move || run_imds_poller(imds_shared, cfg))
        {
            bg_threads.push(h);
        }
    }

    // Spawn optional background pass snapshot scheduler on reclaimable workers.
    if let Some(interval) = pass_interval {
        let pass_shared = Arc::clone(&shared);
        if let Ok(h) = thread::Builder::new()
            .name("pass-scheduler".into())
            .spawn(move || run_pass_scheduler(pass_shared, interval))
        {
            bg_threads.push(h);
        }
    }

    // Main bidirectional control-plane read loop.
    let loop_result = run_connection_loop(
        cp_reader,
        Arc::clone(&cp_writer),
        Arc::clone(&shared),
        Peer::ControlPlane,
    );

    // Clean shutdown without killing live active wardens (active wardens survive
    // worker process restart for re-attach), while cleanly reaping all idle
    // pre-started wardens in `WardenPool` and joining every background thread.
    // When tearing down after a self-fence to rejoin, join every supervisor and
    // self-fence cleanup thread first so every fenced sandbox has exited, written
    // its exit record to the journal, and released `JournalStore`'s lock before
    // the next session starts.
    let rejoin_after_fence = shared.should_rejoin_after_fence() && !term_watcher.is_requested();
    if rejoin_after_fence {
        cp_writer.shutdown();
        shared.join_session_threads();
    }
    term_watcher.clear_session();
    signal_shutdown(&shared, &cp_writer, scrub_thread);
    shared.pool.shutdown();
    for handle in bg_threads {
        let _ = handle.join();
    }
    if rejoin_after_fence {
        shared.join_session_threads();
    }
    drop(cp_writer);
    drop(shared);

    if rejoin_after_fence {
        Ok(SessionOutcome::RejoinAfterFence)
    } else {
        loop_result.map(|()| SessionOutcome::Ended)
    }
}

fn reconcile_gpu_jobs(
    broker: Option<&GpuBrokerManager>,
    reattached_jobs: &HashSet<JobId>,
    worker_state: &mut WorkerState,
) -> io::Result<HashSet<JobId>> {
    let mut recovered = HashSet::new();
    let recovery = broker.map_or(Ok(()), |manager| {
        manager.reconcile_into(reattached_jobs, &mut recovered)
    });
    for id in &recovered {
        if let Some(job) = worker_state.sandboxes.get_mut(id) {
            job.has_gpu = true;
        }
    }
    recovery.map(|()| recovered)
}

fn advertised_gpus(
    inventory: &rvisor_warden_gpu::inventory::HostGpuInventory,
    enabled: bool,
) -> (u16, Vec<rvisor_protocol::GpuSlotClass>) {
    if !enabled {
        return (0, Vec::new());
    }
    let classes = crate::probe::probe_gpu_classes_from_inventory(inventory);
    let count = if classes.is_empty() {
        inventory.nvidia.as_ref().map_or(0, |nv| {
            u16::try_from(nv.assignable_slots().len()).unwrap_or(u16::MAX)
        })
    } else {
        classes.iter().fold(0u16, |n, c| n.saturating_add(c.count))
    };
    (count, classes)
}

fn host_gpu_inventory(
    root: &Path,
    log: &mut impl Write,
) -> rvisor_warden_gpu::inventory::HostGpuInventory {
    let inv = match rvisor_warden_gpu::inventory::host_gpu_inventory(root) {
        Ok(inv) => inv,
        Err(err) => {
            let _ = writeln!(
                log,
                "rvisor-worker: GPU inventory: {err}; no GPU job is served until the worker is restarted"
            );
            return Default::default();
        }
    };
    let Some(nv) = &inv.nvidia else {
        return inv;
    };
    let unreadable = nv
        .gpu_errors
        .iter()
        .map(|card| (&card.bus_location, card.error.as_str()));
    let unnamed = nv
        .gpus
        .iter()
        .filter(|gpu| !gpu.excluded && gpu.uuid.is_none())
        .map(|gpu| (&gpu.bus_location, "no usable `GPU UUID`"));
    for (card, error) in unreadable.chain(unnamed) {
        let _ = writeln!(
            log,
            "rvisor-worker: GPU inventory: card {card}: {error}; it serves no job until the worker is restarted"
        );
    }
    inv
}

/// The slots of a fresh inventory after the driver query. The scrub thread reads them: the
/// query opens every card, which can take seconds a card, and the worker's start does not wait.
fn queried_gpu_slots(
    root: &Path,
    log: &mut impl Write,
) -> Vec<rvisor_warden_gpu::scrub::GpuSlotKey> {
    let Ok(Some(mut nv)) =
        rvisor_warden_gpu::inventory::host_gpu_inventory(root).map(|inv| inv.nvidia)
    else {
        return Vec::new();
    };
    if let Err(err) = nv.populate_driver_details() {
        let _ = writeln!(
            log,
            "rvisor-worker: GPU driver query: {err}; slots are those procfs alone gives"
        );
    }
    nv.assignable_slots()
}

fn open_host_gpu_cleanup(
    slots: Vec<rvisor_warden_gpu::scrub::GpuSlotKey>,
    broker_root: Option<&Path>,
    broker_configured: bool,
    mark_dir: PathBuf,
    command: Option<CommandGpuScrubber>,
    recovery: io::Result<HashSet<JobId>>,
) -> io::Result<(GpuCleanupHook, Option<crate::hooks::ScrubThread>)> {
    open_host_gpu_cleanup_with_log(
        slots,
        broker_root,
        broker_configured,
        mark_dir,
        command,
        recovery,
        &mut io::stderr(),
    )
}

fn open_host_gpu_cleanup_with_log(
    slots: Vec<rvisor_warden_gpu::scrub::GpuSlotKey>,
    broker_root: Option<&Path>,
    broker_configured: bool,
    mark_dir: PathBuf,
    command: Option<CommandGpuScrubber>,
    recovery: io::Result<HashSet<JobId>>,
    log: &mut impl Write,
) -> io::Result<(GpuCleanupHook, Option<crate::hooks::ScrubThread>)> {
    if slots.is_empty() && !broker_configured && command.is_none() {
        return Ok((GpuCleanupHook::default_for_gpu_count(0), None));
    }
    if slots.is_empty() {
        let _ = writeln!(log, "rvisor-worker: GPU slots at start: none found");
    } else {
        let listed: Vec<String> = slots.iter().map(|s| format!("{s:?}")).collect();
        let _ = writeln!(
            log,
            "rvisor-worker: GPU slots at start: {} ({})",
            slots.len(),
            listed.join(", ")
        );
    }
    let root = broker_root.unwrap_or(Path::new("/")).to_path_buf();
    let stop = command.as_ref().map(|cmd| cmd.stop.clone());
    let adapter = Arc::new(match command {
        Some(cmd) => PersistedGpuScrubAdapter::open_for_worker(
            slots,
            mark_dir,
            Box::new(cmd.clone()),
            Box::new(cmd),
        ),
        None => PersistedGpuScrubAdapter::open_for_worker(
            slots,
            mark_dir,
            Box::new(DefaultHostGpuScrubber),
            Box::new(DefaultHostGpuHealthChecker),
        ),
    });
    adapter.recover(recovery);
    let queried = move || queried_gpu_slots(&root, &mut io::stderr());
    let thread = stop
        .map(|stop| adapter.start_scrubbing(stop, queried))
        .transpose()?;
    Ok((
        GpuCleanupHook::with_persisted_adapter(adapter, None),
        thread,
    ))
}

#[cfg(all(test, target_os = "linux"))]
fn open_host_gpu_cleanup_from_root_with_log(
    root: &Path,
    broker_configured: bool,
    mark_dir: PathBuf,
    command: Option<CommandGpuScrubber>,
    recovery: io::Result<HashSet<JobId>>,
    log: &mut impl Write,
) -> io::Result<(GpuCleanupHook, Option<crate::hooks::ScrubThread>)> {
    let inventory = host_gpu_inventory(root, log);
    let slots = inventory
        .nvidia
        .as_ref()
        .map(|nv| nv.assignable_slots())
        .unwrap_or_default();
    open_host_gpu_cleanup_with_log(
        slots,
        Some(root),
        broker_configured,
        mark_dir,
        command,
        recovery,
        log,
    )
}

pub(crate) fn signal_shutdown(
    shared: &WorkerShared,
    cp_writer: &FrameWriter,
    scrub_thread: Option<crate::hooks::ScrubThread>,
) {
    if let Some(net) = &shared.net {
        net.stop();
    }
    {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        shared.shutdown.store(true, Ordering::Release);
    }
    {
        let mut flag = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
        *flag = true;
    }
    {
        let mut wake = shared
            .telemetry_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        wake.shutdown = true;
    }
    {
        let mut wake = shared.lease_mu.lock().unwrap_or_else(|e| e.into_inner());
        wake.shutdown = true;
    }
    {
        let mut queue = shared
            .warden_renew_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        queue.shutdown = true;
        queue.latest = None;
    }
    shared.outbox_cv.notify_all();
    shared.outbox_ack_cv.notify_all();
    shared.shutdown_cv.notify_all();
    shared.telemetry_cv.notify_all();
    shared.lease_cv.notify_all();
    shared.warden_renew_cv.notify_all();
    cp_writer.shutdown();
    if let Some(hub) = &shared.consoles {
        hub.shutdown();
    }
    drop(scrub_thread);
}

fn run_inbound_listener(
    listener: TcpListener,
    mtls_listener: Option<Arc<WorkerMtlsListener>>,
    shared: Arc<WorkerShared>,
    protocol_version: u16,
) {
    let mut peers: Vec<(TcpStream, JoinHandle<()>)> = Vec::new();
    let mut next_peer_id: u64 = 0;

    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((stream, addr)) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                let plain_peer = inbound_peer(addr);
                reap_finished_peers(&mut peers);
                if peers.len() >= MAX_INBOUND_PEERS {
                    // Enforce bounded concurrency by dropping excess connections cleanly.
                    let _ = socket2::SockRef::from(&stream).set_linger(Some(Duration::ZERO));
                    drop(stream);
                    continue;
                }
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(INBOUND_PEER_READ_TIMEOUT));
                let _ = stream.set_write_timeout(Some(INBOUND_PEER_WRITE_TIMEOUT));
                let Ok(shutdown_handle) = stream.try_clone() else {
                    continue;
                };
                let conn_shared = Arc::clone(&shared);
                let conn_mtls = mtls_listener.clone();
                next_peer_id = next_peer_id.wrapping_add(1);
                if let Ok(handle) = thread::Builder::new()
                    .name(format!("worker-peer-{next_peer_id}"))
                    .spawn(move || {
                        if let Some(mtls) = conn_mtls {
                            let Ok((mtls_stream, peer_svid)) = mtls.accept_control_stream(stream)
                            else {
                                return;
                            };
                            let Ok(role) = peer_svid.role() else {
                                return;
                            };
                            let Ok(shared_mtls) = SharedMtlsStream::new(mtls_stream) else {
                                return;
                            };
                            let peer_writer = Arc::new(FrameWriter::with_mtls_server(
                                Arc::clone(&shared_mtls),
                                protocol_version,
                            ));
                            let _ = run_connection_loop(
                                ConnectionReader::MtlsServer(SharedMtlsReader::new(shared_mtls)),
                                peer_writer,
                                conn_shared,
                                Peer::Mtls(role.kind()),
                            );
                        } else {
                            let Ok(write_half) = stream.try_clone() else {
                                return;
                            };
                            let peer_writer = Arc::new(FrameWriter::with_protocol_version(
                                write_half,
                                protocol_version,
                            ));
                            let _ = run_connection_loop(
                                ConnectionReader::Plain(stream),
                                peer_writer,
                                conn_shared,
                                plain_peer,
                            );
                        }
                    })
                {
                    peers.push((shutdown_handle, handle));
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                reap_finished_peers(&mut peers);
                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = shared
                    .shutdown_cv
                    .wait_timeout(guard, LISTENER_IDLE_POLL)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = shared
                    .shutdown_cv
                    .wait_timeout(guard, LISTENER_IDLE_POLL)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
        }
    }

    // Shut down all active peer sockets so blocked reads or handshakes wake immediately, then join.
    for (sock, _) in &peers {
        let _ = sock.shutdown(Shutdown::Both);
    }
    for (_, handle) in peers {
        let _ = handle.join();
    }
}

fn reap_finished_peers(peers: &mut Vec<(TcpStream, JoinHandle<()>)>) {
    let mut i = 0;
    while i < peers.len() {
        if peers[i].1.is_finished() {
            let (_, handle) = peers.swap_remove(i);
            let _ = handle.join();
        } else {
            i += 1;
        }
    }
}

/// Who sent a frame: the control-plane session the worker opened, an mTLS 1.3
/// authenticated inbound `--listen` peer, or a plaintext inbound `--listen` peer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Peer {
    ControlPlane,
    Mtls(SvidRoleKind),
    Loopback,
    Remote,
}

enum ConnectionReader {
    Plain(TcpStream),
    MtlsClient(SharedMtlsReader<MtlsClientStream>),
    MtlsServer(SharedMtlsReader<MtlsServerStream>),
}

impl ConnectionReader {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Plain(s) => s.peer_addr(),
            Self::MtlsClient(s) => s.shared().raw_tcp().peer_addr(),
            Self::MtlsServer(s) => s.shared().raw_tcp().peer_addr(),
        }
    }
}

impl Read for ConnectionReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::MtlsClient(s) => s.read(buf),
            Self::MtlsServer(s) => s.read(buf),
        }
    }
}

fn inbound_peer(addr: SocketAddr) -> Peer {
    if addr.ip().to_canonical().is_loopback() {
        Peer::Loopback
    } else {
        Peer::Remote
    }
}

fn run_connection_loop(
    mut stream: ConnectionReader,
    writer: Arc<FrameWriter>,
    shared: Arc<WorkerShared>,
    peer: Peer,
) -> io::Result<()> {
    let is_inbound_peer = peer != Peer::ControlPlane;
    let peer_addr = stream.peer_addr().ok();
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        let frame = match read_worker_frame(&mut stream) {
            Ok(Some(f)) => f,
            Ok(None) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::BrokenPipe
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::UnexpectedEof
                ) =>
            {
                return Ok(());
            }
            Err(e)
                if is_inbound_peer
                    && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return Ok(());
            }
            Err(e) => return Err(e),
        };

        let (hdr, msg) = frame;
        // An inbound `--listen` peer may deliver only what the API/Edge/Scheduler sends
        // there: direct terminate, snapshot, exec, and console requests (gated by mTLS
        // SPIFFE role when `--tls-*` is enabled, or `peer_auth` otherwise). Everything
        // else arrives on the outbound control-plane session the worker opened itself.
        if is_inbound_peer
            && !matches!(
                msg,
                WorkerMessage::TerminateRequest(_)
                    | WorkerMessage::AuthenticatedTerminateRequest(_)
                    | WorkerMessage::SnapshotRequest(_)
                    | WorkerMessage::AuthenticatedSnapshotRequest(_)
                    | WorkerMessage::ConsoleAttachRequest(_)
                    | WorkerMessage::ConsoleReadRequest(_)
                    | WorkerMessage::ExecRequest(_)
            )
        {
            continue;
        }
        let exec_authorized = is_inbound_peer
            && matches!(msg, WorkerMessage::ExecRequest(_))
            && shared.inbound_peer_authorized(peer, peer_addr, &msg);
        match msg {
            WorkerMessage::ExecRequest(req) if is_inbound_peer => {
                let job_id = req.job_id;
                let response = rvisor_protocol::WorkerExecResponse {
                    job_id,
                    result: exec::run(&shared, req, exec_authorized),
                };
                return writer.send_with_version(
                    rvisor_protocol::PROTOCOL_VERSION,
                    &WorkerMessage::ExecResponse(response),
                    hdr.correlation_id,
                );
            }
            WorkerMessage::SpawnBatch(batch) => {
                if let Err(err) = handle_spawn_batch(&shared, &writer, hdr.correlation_id, batch) {
                    eprintln!("rvisor-worker: journal persistence error during SpawnBatch: {err}");
                    return Err(err);
                }
            }
            WorkerMessage::CancelRequest(req) => {
                if let Err(err) = handle_cancel_request(&shared, &writer, hdr.correlation_id, req) {
                    eprintln!(
                        "rvisor-worker: journal persistence error during CancelRequest: {err}"
                    );
                    return Err(err);
                }
            }
            WorkerMessage::TerminateRequest(req) => {
                if is_inbound_peer
                    && !shared.inbound_peer_authorized(
                        peer,
                        peer_addr,
                        &WorkerMessage::TerminateRequest(req),
                    )
                {
                    let resp = WorkerMessage::TerminateResponse(TerminateResponse {
                        job_id: req.job_id,
                        status: TerminateStatus::NotFound,
                    });
                    let _ = writer.send(&resp, hdr.correlation_id);
                    continue;
                }
                if let Err(err) = handle_terminate_request(
                    &shared,
                    &writer,
                    hdr.correlation_id,
                    req,
                    is_inbound_peer,
                ) {
                    eprintln!(
                        "rvisor-worker: journal persistence error during TerminateRequest: {err}"
                    );
                    return Err(err);
                }
            }
            WorkerMessage::AuthenticatedTerminateRequest(auth_req) => {
                if is_inbound_peer
                    && !shared.inbound_peer_authorized(
                        peer,
                        peer_addr,
                        &WorkerMessage::AuthenticatedTerminateRequest(auth_req),
                    )
                {
                    let resp = WorkerMessage::TerminateResponse(TerminateResponse {
                        job_id: auth_req.req.job_id,
                        status: TerminateStatus::NotFound,
                    });
                    let _ = writer.send(&resp, hdr.correlation_id);
                    continue;
                }
                if let Err(err) = handle_terminate_request(
                    &shared,
                    &writer,
                    hdr.correlation_id,
                    auth_req.req,
                    is_inbound_peer,
                ) {
                    eprintln!(
                        "rvisor-worker: journal persistence error during AuthenticatedTerminateRequest: {err}"
                    );
                    return Err(err);
                }
            }
            WorkerMessage::DrainRequest(req) => {
                handle_drain_request(&shared, &writer, hdr.correlation_id, req);
            }
            WorkerMessage::ExitAck {
                job_id,
                attempt,
                epoch,
            } => {
                handle_exit_ack(&shared, job_id, attempt, epoch, hdr.correlation_id);
            }
            WorkerMessage::LeaseRenewResponse(resp) => {
                if shared.negotiated_protocol_version >= 2 {
                    handle_lease_renew_response(&shared, hdr.correlation_id, resp);
                }
            }
            WorkerMessage::ConsoleAttachRequest(_) | WorkerMessage::ConsoleReadRequest(_)
                if !is_inbound_peer => {}
            WorkerMessage::ConsoleAttachRequest(_) | WorkerMessage::ConsoleReadRequest(_)
                if shared.negotiated_protocol_version < CONSOLE_PROTOCOL_VERSION =>
            {
                return Ok(());
            }
            WorkerMessage::ConsoleAttachRequest(req) => {
                let authorized = shared.inbound_peer_authorized(
                    peer,
                    peer_addr,
                    &WorkerMessage::ConsoleAttachRequest(req),
                );
                handle_console_attach(
                    &shared,
                    hdr.correlation_id,
                    req,
                    authorized,
                    &writer,
                    stream,
                );
                return Ok(());
            }
            WorkerMessage::ConsoleReadRequest(req) => {
                let authorized = shared.inbound_peer_authorized(
                    peer,
                    peer_addr,
                    &WorkerMessage::ConsoleReadRequest(req),
                );
                handle_console_read(&shared, hdr.correlation_id, req, authorized, &writer);
            }
            WorkerMessage::SnapshotRequest(req) if writer.protocol_version() >= 2 => {
                if is_inbound_peer
                    && !shared.inbound_peer_authorized(
                        peer,
                        peer_addr,
                        &WorkerMessage::SnapshotRequest(req),
                    )
                {
                    let resp = WorkerMessage::SnapshotResponse(SnapshotResponse {
                        job_id: req.job_id,
                        epoch: req.epoch,
                        status: SnapshotStatus::NotFound,
                        captured_parts: SnapshotParts::NONE,
                        manifest: BlobId::ZERO,
                        dirty_bytes: 0,
                        message: String::new(),
                    });
                    let _ = writer.send(&resp, hdr.correlation_id);
                    continue;
                }
                if let Err(err) =
                    handle_snapshot_request(&shared, &writer, hdr.correlation_id, req, peer)
                {
                    eprintln!(
                        "rvisor-worker: journal persistence error during SnapshotRequest: {err}"
                    );
                    return Err(err);
                }
            }
            WorkerMessage::AuthenticatedSnapshotRequest(auth_req)
                if writer.protocol_version() >= 2 =>
            {
                if is_inbound_peer
                    && !shared.inbound_peer_authorized(
                        peer,
                        peer_addr,
                        &WorkerMessage::AuthenticatedSnapshotRequest(auth_req),
                    )
                {
                    let resp = WorkerMessage::SnapshotResponse(SnapshotResponse {
                        job_id: auth_req.req.job_id,
                        epoch: auth_req.req.epoch,
                        status: SnapshotStatus::NotFound,
                        captured_parts: SnapshotParts::NONE,
                        manifest: BlobId::ZERO,
                        dirty_bytes: 0,
                        message: String::new(),
                    });
                    let _ = writer.send(&resp, hdr.correlation_id);
                    continue;
                }
                if let Err(err) = handle_snapshot_request(
                    &shared,
                    &writer,
                    hdr.correlation_id,
                    auth_req.req,
                    peer,
                ) {
                    eprintln!(
                        "rvisor-worker: journal persistence error during AuthenticatedSnapshotRequest: {err}"
                    );
                    return Err(err);
                }
            }
            _ => {
                // Ignore unexpected message directions on an established session.
            }
        }
    }
}

fn handle_spawn_batch(
    shared: &Arc<WorkerShared>,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    batch: SpawnBatch,
) -> io::Result<()> {
    if batch.items.is_empty() {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if !state.self_fenced
            && batch.lease_term == state.lease_term
            && !state.lease_expired(now)
            && batch.leader_term > state.highest_leader_term
        {
            let prev = state.highest_leader_term;
            state.highest_leader_term = batch.leader_term;
            if let Err(err) = shared.persist_locked(&state) {
                state.highest_leader_term = prev;
                return Err(err);
            }
        }
        return Ok(());
    }

    // Process each item independently and emit `SpawnAdmitReply` immediately
    // without waiting for other items in the batch or for warden startup.
    // Lease and leader term fencing are re-verified inside the mutex per item
    // so concurrent term updates or lease expiration cannot race across items.
    for item in batch.items {
        crate::stage_trace::emit("worker_recv", item.job_id);
        if let Some(handle) = process_single_spawn_item(
            shared,
            writer,
            correlation_id,
            batch.leader_term,
            batch.lease_term,
            item,
        )? {
            shared.track_session_thread(handle);
        }
    }
    Ok(())
}

enum ItemAdmission {
    Refuse(RefusalReason),
    IdempotentAdmitted(Option<SpawnReadyEvent>),
    Launch(Box<FreshLaunchSpec>),
}

/// Evaluate lease/leader fencing, tombstones, and idempotent retries under `state`.
/// Returns `Ok(Some(admission))` if already resolved, or `Ok(None)` if this is a fresh item.
fn check_locked_fence_or_existing(
    shared: &WorkerShared,
    state: &mut WorkerState,
    leader_term: LeaderTerm,
    lease_term: LeaseTerm,
    now: Instant,
    now_ms: u64,
    item: &SpawnItem,
) -> io::Result<Option<ItemAdmission>> {
    // Check LeaseTerm, self-fence, & lease expiration FIRST; never mutate
    // highest_leader_term or placement watermarks when fenced or stale.
    if state.self_fenced || lease_term != state.lease_term || state.lease_expired(now) {
        return Ok(Some(ItemAdmission::Refuse(RefusalReason::StaleLeaseTerm)));
    }
    if leader_term < state.highest_leader_term {
        return Ok(Some(ItemAdmission::Refuse(RefusalReason::StaleLeaderTerm)));
    }
    if state.shutdown {
        return Ok(Some(ItemAdmission::Refuse(RefusalReason::Draining)));
    }

    state.prune_expired_entries(now_ms);
    let key = (item.request_id, item.attempt);
    let prev_leader_term = state.highest_leader_term;
    let leader_term_advanced = leader_term > prev_leader_term;

    if state.tombstones.contains_key(&key)
        || state
            .terminate_tombstones
            .contains(&(item.job_id, item.epoch))
    {
        if leader_term_advanced {
            state.highest_leader_term = leader_term;
            if let Err(err) = shared.persist_locked(state) {
                state.highest_leader_term = prev_leader_term;
                return Err(err);
            }
        }
        return Ok(Some(ItemAdmission::Refuse(RefusalReason::Tombstoned)));
    }

    if let Some(existing) = state.request_index.get(&key).cloned() {
        if leader_term_advanced {
            state.highest_leader_term = leader_term;
            if let Err(err) = shared.persist_locked(state) {
                state.highest_leader_term = prev_leader_term;
                return Err(err);
            }
        }
        let ready_replay = match existing {
            RequestOutcome::Starting | RequestOutcome::Exited { .. } => None,
            RequestOutcome::Running {
                job_id,
                epoch,
                control_endpoint,
            } => Some(SpawnReadyEvent {
                request_id: item.request_id,
                job_id,
                attempt: item.attempt,
                epoch,
                outcome: ReadyOutcome::Ready { control_endpoint },
            }),
            RequestOutcome::Failed {
                job_id,
                epoch,
                code,
                message,
                ..
            } => Some(SpawnReadyEvent {
                request_id: item.request_id,
                job_id,
                attempt: item.attempt,
                epoch,
                outcome: ReadyOutcome::Failed { code, message },
            }),
        };
        return Ok(Some(ItemAdmission::IdempotentAdmitted(ready_replay)));
    }

    Ok(None)
}

fn process_single_spawn_item(
    shared: &Arc<WorkerShared>,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    leader_term: LeaderTerm,
    lease_term: LeaseTerm,
    item: SpawnItem,
) -> io::Result<Option<JoinHandle<()>>> {
    let admission = if let Some(ref validator) = shared.spec_validator {
        // Phase 1: check fencing, tombstones, idempotency, deadline, and draining
        // before performing any spec lookup outside the worker state mutex.
        let pre_resolved = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let now_ms = now_unix_ms();
            if let Some(resolved) = check_locked_fence_or_existing(
                shared,
                &mut state,
                leader_term,
                lease_term,
                now,
                now_ms,
                &item,
            )? {
                Some(resolved)
            } else if item.deadline_unix_ms <= now_ms || state.draining {
                let reason = if item.deadline_unix_ms <= now_ms {
                    RefusalReason::Tombstoned
                } else {
                    RefusalReason::Draining
                };
                let prev_leader_term = state.highest_leader_term;
                if leader_term > prev_leader_term {
                    state.highest_leader_term = leader_term;
                    if let Err(err) = shared.persist_locked(&state) {
                        state.highest_leader_term = prev_leader_term;
                        return Err(err);
                    }
                }
                Some(ItemAdmission::Refuse(reason))
            } else {
                None
            }
        };

        if let Some(resolved) = pre_resolved {
            resolved
        } else {
            // Phase 2: validate spec blob WITHOUT holding `shared.state` mutex so
            // background threads (`lease-monitor`, `worker-telemetry`, `exit-outbox`,
            // and sandbox supervisors) are never blocked on state contention. Because
            // this runs synchronously on `run_connection_loop`, `SpecValidatorHook`
            // implementations must remain fast, O(1), bounded local checks so
            // subsequent control-plane frames (e.g., `LeaseRenewResponse`) are not delayed.
            let spec_validation = validator.validate_spawn(&item);

            // Phase 3: re-acquire mutex and re-verify fencing, shutdown, tombstones,
            // and idempotency atomically before admitting or refusing.
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let now_ms = now_unix_ms();
            if let Some(resolved) = check_locked_fence_or_existing(
                shared,
                &mut state,
                leader_term,
                lease_term,
                now,
                now_ms,
                &item,
            )? {
                resolved
            } else {
                admit_fresh_item(
                    shared,
                    &mut state,
                    writer,
                    correlation_id,
                    leader_term,
                    now_ms,
                    spec_validation,
                    item,
                )?
            }
        }
    } else {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let now_ms = now_unix_ms();
        if let Some(resolved) = check_locked_fence_or_existing(
            shared,
            &mut state,
            leader_term,
            lease_term,
            now,
            now_ms,
            &item,
        )? {
            resolved
        } else {
            admit_fresh_item(
                shared,
                &mut state,
                writer,
                correlation_id,
                leader_term,
                now_ms,
                Ok(()),
                item,
            )?
        }
    };

    match admission {
        ItemAdmission::Refuse(reason) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: item.request_id,
                job_id: item.job_id,
                attempt: item.attempt,
                decision: AdmitDecision::Refused(reason),
            });
            let _ = writer.send(&reply, correlation_id);
        }
        ItemAdmission::IdempotentAdmitted(ready_replay) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: item.request_id,
                job_id: item.job_id,
                attempt: item.attempt,
                decision: AdmitDecision::Admitted,
            });
            let _ = writer.send(&reply, correlation_id);
            if let Some(ev) = ready_replay {
                let _ = writer.send(&WorkerMessage::SpawnReadyEvent(ev), correlation_id);
            }
        }
        ItemAdmission::Launch(launch_spec) => {
            let reply = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                request_id: item.request_id,
                job_id: item.job_id,
                attempt: item.attempt,
                decision: AdmitDecision::Admitted,
            });
            let _ = writer.send(&reply, correlation_id);
            match spawn_fresh_supervisor(Arc::clone(shared), *launch_spec) {
                Ok(handle) => return Ok(Some(handle)),
                Err(err) => eprintln!("rvisor-worker: failed to spawn supervisor thread: {err}"),
            }
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn admit_fresh_item(
    shared: &WorkerShared,
    state: &mut WorkerState,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    leader_term: LeaderTerm,
    now_ms: u64,
    spec_validation: Result<(), RefusalReason>,
    item: SpawnItem,
) -> io::Result<ItemAdmission> {
    let prev_leader_term = state.highest_leader_term;
    let leader_term_advanced = leader_term > prev_leader_term;

    let initial_exposure_bytes = u64::from(item.limits.memory_mib).saturating_mul(1024 * 1024);
    let is_manifest = matches!(item.source, SpawnSource::Manifest { .. });
    let bare = matches!(item.source, SpawnSource::Bare { .. });
    let is_image_build = matches!(item.source, SpawnSource::ImageBuild { .. });
    let self_supervised = bare || is_image_build;
    let vivid = item.runtime == JobRuntime::Vivid;
    // An rvisor sandbox under a warden: the one kind with a pool, a console, a NIC, GPUs
    // and, so far, a snapshot.
    let warden = !self_supervised && !vivid;
    let gpu_count = item.gpu_count;
    let self_bin = if self_supervised && bare::SUPPORTED {
        env::current_exe().ok()
    } else {
        None
    };
    let outcome = if warden {
        PreemptionOutcome::Move
    } else {
        PreemptionOutcome::Terminate
    };

    // Enforce the exact same `<= now_ms` cutoff used by `prune_expired_entries`
    // and `handle_cancel_request`: once a request's deadline has passed, its
    // tombstone or completed-request record may have been evicted, so a delayed
    // fresh SpawnBatch MUST be refused rather than bypassing cancellation or
    // re-executing a finished attempt.
    let refusal = if item.deadline_unix_ms <= now_ms {
        Some(RefusalReason::Tombstoned)
    } else if state.draining || state.shutdown {
        Some(RefusalReason::Draining)
    } else if let Err(reason) = spec_validation {
        Some(reason)
    } else if bare != (item.runtime == JobRuntime::Bare)
        || (is_image_build && vivid)
        || (gpu_count > 0 && !warden)
    {
        Some(RefusalReason::InvalidSpec)
    } else if (is_manifest && shared.negotiated_protocol_version < 2)
        || (self_supervised && self_bin.is_none())
        || (vivid && shared.vivid.is_none())
    {
        Some(RefusalReason::UnsupportedBuild)
    } else if state.sandboxes.contains_key(&item.job_id) {
        Some(RefusalReason::InvalidSpec)
    } else if is_manifest
        && state
            .exited_sandboxes
            .get(&item.job_id)
            .is_some_and(|&exited| exited >= item.epoch)
    {
        Some(RefusalReason::Tombstoned)
    } else if (gpu_count > 0
        && (shared.gpu_broker.is_none()
            || shared.hooks.gpu_cleanup.cleanup_pending(item.job_id)
            || shared.hooks.gpu_cleanup.clean_slot_count(item.gpu_kind) < usize::from(gpu_count)))
        || !state.can_fit(item.limits)
        || !state.exposure.can_admit(initial_exposure_bytes, outcome)
    {
        Some(RefusalReason::NoCapacity)
    } else {
        None
    };

    if let Some(reason) = refusal {
        if leader_term_advanced {
            state.highest_leader_term = leader_term;
            if let Err(err) = shared.persist_locked(state) {
                state.highest_leader_term = prev_leader_term;
                return Err(err);
            }
        }
        return Ok(ItemAdmission::Refuse(reason));
    }

    // GPU jobs, self-supervised jobs (bare and image-build), and data-scoped
    // jobs must never consume an idle pre-started warden (data-scoped jobs
    // carry a per-tenant `--data-namespace` at warden spawn time).
    let prestarted = if !warden || gpu_count > 0 || shared.has_data_endpoint() {
        None
    } else {
        shared.pool.try_acquire()
    };
    let pool_stage = if prestarted.is_some() {
        "pool_hit"
    } else {
        "pool_miss"
    };
    crate::stage_trace::emit(pool_stage, item.job_id);
    let (socket_path, exit_journal_path) = if let Some(ref pre) = prestarted {
        (
            pre.socket_path().to_path_buf(),
            pre.exit_journal_path().to_path_buf(),
        )
    } else {
        shared.sandbox_paths(item.job_id, item.attempt, item.epoch)
    };
    let now = Instant::now();
    // Start fresh wardens at DEFAULT_FRAME_VERSION (v2) before Hello negotiation;
    // the supervisor upgrades rvisor wardens up to negotiated_protocol_version post-Ready.
    let warden_protocol_version = shared
        .negotiated_protocol_version
        .min(DEFAULT_FRAME_VERSION);
    let control = Arc::new(SandboxControl::new_with_version(warden_protocol_version));
    let key = (item.request_id, item.attempt);
    let runtime = if self_supervised {
        JobRuntime::Bare
    } else {
        item.runtime
    };
    let console = match runtime {
        JobRuntime::Rvisor => match &prestarted {
            Some(pre) => pre.console(),
            None => shared.consoles.as_ref().map(|_| Console::new()),
        },
        JobRuntime::Bare | JobRuntime::Vivid => None,
    };
    if !self_supervised && let Some(ref console) = console {
        console.attach_control(&control);
    }

    let record = ActiveSandboxRecord {
        job_id: item.job_id,
        request_id: item.request_id,
        attempt: item.attempt,
        epoch: item.epoch,
        worker_id: state.worker_id,
        limits: item.limits,
        deadline_unix_ms: item.deadline_unix_ms,
        control_socket_path: socket_path.clone(),
        exit_journal_path: exit_journal_path.clone(),
        runtime,
        is_image_build,
        process_pid: 0,
        process_start_ticks: 0,
    };

    if leader_term_advanced {
        state.highest_leader_term = leader_term;
    }
    state.reserve(item.limits);
    state.sandboxes.insert(
        item.job_id,
        ActiveSandboxEntry {
            record,
            control: Arc::clone(&control),
            console: console.clone(),
            tenant_id: item.tenant_id,
            is_checkpointable: warden,
            has_gpu: gpu_count > 0,
            gpu_vram_mib: 0,
        },
    );
    state.request_index.insert(key, RequestOutcome::Starting);

    if let Err(err) = shared.persist_locked(state) {
        // Roll back all in-memory state and capacity; do not admit or launch a warden.
        // Any acquired `prestarted` warden is cleanly killed/reaped on drop.
        state.highest_leader_term = prev_leader_term;
        state.sandboxes.remove(&item.job_id);
        state.request_index.remove(&key);
        state.release(item.limits);
        drop(prestarted);
        return Err(err);
    }

    // Placement is durably admitted and accounted locally: advance per-shard
    // placement watermark and register initial exposure bytes.
    state.watermarks.record_applied(item.job_id);
    state
        .exposure
        .register_job(item.job_id, initial_exposure_bytes, outcome, now);
    // A Vivid job's directory is named in the spec once its supervisor has made it.
    let job_dir = self_supervised.then(|| bare::job_dir(&exit_journal_path));
    let warden_bin = match &shared.vivid {
        Some(monitor) if vivid => monitor.bin.clone(),
        _ => self_bin.unwrap_or_else(|| shared.warden_bin.clone()),
    };

    Ok(ItemAdmission::Launch(Box::new(FreshLaunchSpec {
        item,
        worker_id: state.worker_id,
        warden_protocol_version,
        max_warden_protocol_version: shared.negotiated_protocol_version,
        socket_path,
        exit_journal_path,
        runtime,
        warden_bin,
        job_dir,
        inherit_warden_stdout: shared.inherit_warden_stdout,
        blob_dir: shared.blob_dir.clone(),
        correlation_id,
        reply_writer: Arc::clone(writer),
        control,
        prestarted,
        console,
    })))
}

fn handle_cancel_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: CancelRequest,
) -> io::Result<()> {
    let status = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (req.request_id, req.attempt);
        let now = Instant::now();
        let now_ms = now_unix_ms();
        state.prune_expired_entries(now_ms);

        if state.self_fenced
            || req.lease_term != state.lease_term
            || state.lease_expired(now)
            || req.leader_term < state.highest_leader_term
        {
            // Do not mutate leader term or record a tombstone for a stale cancel.
            match state.request_index.get(&key) {
                Some(RequestOutcome::Exited { .. } | RequestOutcome::Failed { .. }) => {
                    CancelStatus::Exited
                }
                _ => CancelStatus::Running,
            }
        } else {
            let prev_leader_term = state.highest_leader_term;
            let leader_term_advanced = req.leader_term > prev_leader_term;
            if leader_term_advanced {
                state.highest_leader_term = req.leader_term;
            }

            match state.request_index.get(&key) {
                Some(RequestOutcome::Starting | RequestOutcome::Running { .. }) => {
                    if leader_term_advanced && let Err(err) = shared.persist_locked(&state) {
                        state.highest_leader_term = prev_leader_term;
                        return Err(err);
                    }
                    CancelStatus::Running
                }
                Some(RequestOutcome::Exited { .. } | RequestOutcome::Failed { .. }) => {
                    if leader_term_advanced && let Err(err) = shared.persist_locked(&state) {
                        state.highest_leader_term = prev_leader_term;
                        return Err(err);
                    }
                    CancelStatus::Exited
                }
                None => {
                    let prev_tombstone = state.tombstones.get(&key).copied();
                    let deadline = prev_tombstone
                        .map_or(req.deadline_unix_ms, |old| old.max(req.deadline_unix_ms));
                    let tombstone_changed = deadline > now_ms && prev_tombstone != Some(deadline);
                    if tombstone_changed {
                        state.tombstones.insert(key, deadline);
                    }
                    if (tombstone_changed || leader_term_advanced)
                        && let Err(err) = shared.persist_locked(&state)
                    {
                        state.highest_leader_term = prev_leader_term;
                        match prev_tombstone {
                            Some(old) => {
                                state.tombstones.insert(key, old);
                            }
                            None => {
                                state.tombstones.remove(&key);
                            }
                        }
                        return Err(err);
                    }
                    CancelStatus::Cancelled
                }
            }
        }
    };

    let resp = WorkerMessage::CancelResponse(CancelResponse {
        request_id: req.request_id,
        attempt: req.attempt,
        status,
    });
    let _ = writer.send(&resp, correlation_id);
    Ok(())
}

/// An inbound `--listen` peer is unauthenticated, so its request never moves the worker's
/// leader term, and a wrong lease term is answered like an unknown job.
fn handle_terminate_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: TerminateRequest,
    inbound: bool,
) -> io::Result<()> {
    enum Lookup {
        Immediate(TerminateStatus),
        Deliver(Arc<SandboxControl>),
    }

    let lookup = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if state.self_fenced || state.lease_expired(now) {
            Lookup::Immediate(TerminateStatus::StaleTerm)
        } else if inbound && req.lease_term != state.lease_term {
            Lookup::Immediate(TerminateStatus::NotFound)
        } else if req.lease_term != state.lease_term || req.leader_term < state.highest_leader_term
        {
            Lookup::Immediate(TerminateStatus::StaleTerm)
        } else {
            if !inbound && req.leader_term > state.highest_leader_term {
                let prev = state.highest_leader_term;
                state.highest_leader_term = req.leader_term;
                if let Err(err) = shared.persist_locked(&state) {
                    state.highest_leader_term = prev;
                    return Err(err);
                }
            }
            if let Some(entry) = state.sandboxes.get(&req.job_id) {
                if entry.record.epoch != req.epoch {
                    Lookup::Immediate(TerminateStatus::StaleTerm)
                } else {
                    Lookup::Deliver(Arc::clone(&entry.control))
                }
            } else if let Some(&exited_epoch) = state.exited_sandboxes.get(&req.job_id) {
                if exited_epoch == req.epoch {
                    Lookup::Immediate(TerminateStatus::AlreadyExited)
                } else {
                    Lookup::Immediate(TerminateStatus::StaleTerm)
                }
            } else {
                state.record_terminate_tombstone(req.job_id, req.epoch);
                Lookup::Immediate(TerminateStatus::NotFound)
            }
        }
    };

    let status = match lookup {
        Lookup::Immediate(TerminateStatus::AlreadyExited) => {
            cancel_moved_exit_in_outbox(shared, req.job_id, req.epoch, inbound)?;
            TerminateStatus::AlreadyExited
        }
        Lookup::Immediate(s) => s,
        Lookup::Deliver(control) => match control.request_terminate(req.grace_ms) {
            TerminateDelivery::Delivered => TerminateStatus::Delivered,
            TerminateDelivery::AlreadyGone => {
                cancel_moved_exit_in_outbox(shared, req.job_id, req.epoch, inbound)?;
                TerminateStatus::AlreadyExited
            }
        },
    };

    let resp = WorkerMessage::TerminateResponse(TerminateResponse {
        job_id: req.job_id,
        status,
    });
    let _ = writer.send(&resp, correlation_id);
    Ok(())
}

/// Answer a console attach and, if accepted, give the connection to the console
/// thread: from then on it carries console frames and this peer thread is done.
fn handle_console_attach(
    shared: &WorkerShared,
    correlation_id: u64,
    req: ConsoleAttachRequest,
    authorized: bool,
    writer: &FrameWriter,
    stream: ConnectionReader,
) {
    let found = if !authorized {
        Err(ConsoleStatus::NotFound)
    } else {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.console_for(req.leader_term, req.lease_term, req.job_id, req.epoch)
    };
    let reserved = match (found, shared.consoles()) {
        (Ok(console), Some(hub)) if hub.reserve(&console) => Ok((hub, console)),
        (Ok(_), Some(_)) => Err(ConsoleStatus::Busy),
        (Ok(_), None) => Err(ConsoleStatus::NoConsole),
        (Err(status), _) => Err(status),
    };
    let reply = |status| {
        writer.send_with_version(
            CONSOLE_PROTOCOL_VERSION,
            &WorkerMessage::ConsoleAttachResponse(ConsoleAttachResponse {
                job_id: req.job_id,
                status,
            }),
            correlation_id,
        )
    };
    match reserved {
        Ok((hub, console)) => {
            if reply(ConsoleStatus::Ok).is_ok() {
                match stream {
                    ConnectionReader::Plain(tcp) => hub.attach(&console, tcp, req.offset),
                    ConnectionReader::MtlsServer(mtls_reader) => {
                        runtime_io::relay_console_over_mtls(hub, &console, req.offset, mtls_reader);
                    }
                    ConnectionReader::MtlsClient(_) => {
                        hub.release(&console);
                    }
                }
            } else {
                hub.release(&console);
            }
        }
        Err(status) => {
            let _ = reply(status);
        }
    }
}

fn handle_console_read(
    shared: &WorkerShared,
    correlation_id: u64,
    req: ConsoleReadRequest,
    authorized: bool,
    writer: &FrameWriter,
) {
    let found = if !authorized {
        Err(ConsoleStatus::NotFound)
    } else {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.console_for(req.leader_term, req.lease_term, req.job_id, req.epoch)
    };
    let (status, offset, data) = match found {
        Ok(console) => {
            let (offset, data) = console.read(req.offset, (req.max_len as usize).min(RING_BYTES));
            (ConsoleStatus::Ok, offset, data)
        }
        Err(status) => (status, 0, Vec::new()),
    };
    let _ = writer.send_with_version(
        CONSOLE_PROTOCOL_VERSION,
        &WorkerMessage::ConsoleReadResponse(ConsoleReadResponse {
            job_id: req.job_id,
            status,
            offset,
            data,
        }),
        correlation_id,
    );
}

/// If a racing `Stop`/`Move` already finalized `ExitReason::Moved` into `exit_outbox`
/// for `(job_id, epoch)` and it has not yet been acknowledged by the scheduler, rewrite
/// it to `ExitReason::Killed`, persist the journal, wake the outbox flusher, and (for
/// inbound API callers on their own thread) wait for the scheduler's `ExitAck` so the
/// terminal exit is committed to the log before the caller observes `AlreadyExited`.
fn cancel_moved_exit_in_outbox(
    shared: &WorkerShared,
    job_id: JobId,
    epoch: PlacementEpoch,
    inbound: bool,
) -> io::Result<()> {
    let wait_key = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let matching_key = state.exit_outbox.iter().find_map(|(&key, entry)| {
            (key.0 == job_id
                && key.2 == epoch
                && (entry.record.reason == ExitReason::Moved
                    || state.rewritten_exit_min_corr.contains_key(&key)))
            .then_some(key)
        });
        let Some(key) = matching_key else {
            return Ok(());
        };
        let mut needs_notify = false;
        if let Some(entry) = state.exit_outbox.get_mut(&key)
            && entry.record.reason == ExitReason::Moved
        {
            let prev = *entry;
            entry.record.reason = ExitReason::Killed;
            entry.result = BlobId::ZERO;
            let min_corr = shared.next_correlation_id();
            let prev_min_corr = state.rewritten_exit_min_corr.insert(key, min_corr);
            if let Err(err) = shared.persist_locked(&state) {
                if let Some(entry) = state.exit_outbox.get_mut(&key) {
                    *entry = prev;
                }
                match prev_min_corr {
                    Some(c) => {
                        state.rewritten_exit_min_corr.insert(key, c);
                    }
                    None => {
                        state.rewritten_exit_min_corr.remove(&key);
                    }
                }
                return Err(err);
            }
            needs_notify = true;
        }
        if needs_notify {
            drop(state);
            shared.outbox_cv.notify_all();
        }
        key
    };

    if inbound {
        let deadline = Instant::now() + REWRITTEN_EXIT_ACK_WAIT;
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while !state.shutdown && state.exit_outbox.contains_key(&wait_key) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next_state, timeout) = shared
                .outbox_ack_cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next_state;
            if timeout.timed_out() {
                break;
            }
        }
    }

    Ok(())
}

fn handle_drain_request(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: DrainRequest,
) {
    let (resp, should_flush) = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let active_jobs = u32::try_from(state.sandboxes.len()).unwrap_or(u32::MAX);
        let pending_exits = u32::try_from(state.exit_outbox.len()).unwrap_or(u32::MAX);
        if req.lease_term != state.lease_term {
            (
                DrainResponse {
                    worker_id: state.worker_id,
                    active_jobs,
                    pending_exits,
                    accepted: false,
                },
                false,
            )
        } else {
            state.draining = true;
            state.drain_deadline =
                Instant::now().checked_add(Duration::from_millis(req.deadline_ms));
            (
                DrainResponse {
                    worker_id: state.worker_id,
                    active_jobs,
                    pending_exits,
                    accepted: true,
                },
                pending_exits > 0,
            )
        }
    };

    // Always send DrainResponse before waking the outbox flusher so synchronous
    // callers reading the immediate reply see DrainResponse first.
    let accepted = resp.accepted;
    let _ = writer.send(&WorkerMessage::DrainResponse(resp), correlation_id);
    if accepted {
        shared.pool.drain_and_pause();
        let _ = shared.hooks.gpu_cleanup.on_worker_drain();
    }
    if should_flush {
        {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.outbox_flush_gen = state.outbox_flush_gen.wrapping_add(1);
        }
        shared.outbox_cv.notify_all();
    }
}

fn run_self_fence_cleanup(shared: &WorkerShared, live_controls: Vec<Arc<SandboxControl>>) {
    shared.pool.drain_and_pause();
    for control in live_controls {
        control.notify_fence_terminate();
        // The supervisor releases GPU slots after it reaps the warden.
    }
    let _ = shared.hooks.gpu_cleanup.on_worker_drain();
}

fn run_warden_renew_loop(shared: Arc<WorkerShared>) {
    loop {
        let job = {
            let mut queue = shared
                .warden_renew_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            loop {
                if queue.shutdown {
                    return;
                }
                if let Some(job) = queue.latest.take() {
                    break job;
                }
                queue = shared
                    .warden_renew_cv
                    .wait(queue)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };

        if let Some(net) = &shared.net {
            net.renew(
                job.deadline
                    .unwrap_or_else(|| Instant::now() + Duration::from_millis(job.fallback_ms)),
            );
        }
        for control in job.controls {
            if shared.shutdown.load(Ordering::Acquire) {
                return;
            }
            if control.was_force_fence_killed() {
                continue;
            }
            let _ = control.send_renew_lease_deadline(job.deadline, job.fallback_ms);
        }
    }
}

fn handle_lease_renew_response(
    shared: &Arc<WorkerShared>,
    correlation_id: u64,
    resp: LeaseRenewResponse,
) {
    enum RenewOutcome {
        IgnoreStale,
        SelfFence(&'static str),
        Extend {
            deadline: Option<Instant>,
            fallback_ms: u64,
            controls: Vec<Arc<SandboxControl>>,
            lease_term_changed: bool,
        },
    }

    let outcome = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if resp.worker_id != state.worker_id || state.self_fenced {
            // Ignore responses addressed to a different worker or arriving
            // after self-fencing (only a fresh `join` with a higher `LeaseTerm`
            // may resume).
            RenewOutcome::IgnoreStale
        } else if let Some(idx) = state
            .pending_lease_renews
            .iter()
            .position(|(corr, _)| *corr == correlation_id)
        {
            let sent_at = state.pending_lease_renews[idx].1;
            // Prune the matched request and all older superseded retries so
            // delayed responses to earlier retries can never overwrite a newer anchor.
            state.pending_lease_renews.drain(..=idx);

            if !resp.accepted {
                RenewOutcome::SelfFence("lease renewal refused by control plane")
            } else if resp.lease_term < state.lease_term {
                RenewOutcome::IgnoreStale
            } else if resp.lease_duration_ms <= resp.fence_margin_ms {
                RenewOutcome::SelfFence("accepted lease renewal had zero fenced window")
            } else {
                let now = Instant::now();
                let lease_term_changed = resp.lease_term != state.lease_term;
                state.lease_term = resp.lease_term;
                state.lease_granted_at = sent_at;
                state.lease_duration_ms = resp.lease_duration_ms;
                state.fence_margin_ms = resp.fence_margin_ms;
                state.last_renew_sent_at = None;

                let fallback_ms = state.remaining_fenced_lease_ms(now);
                if fallback_ms == 0 {
                    RenewOutcome::SelfFence("lease renewal response arrived past monotonic fence")
                } else {
                    let deadline = state.fenced_lease_deadline();
                    let controls = state
                        .sandboxes
                        .values()
                        .map(|e| Arc::clone(&e.control))
                        .collect();
                    RenewOutcome::Extend {
                        deadline,
                        fallback_ms,
                        controls,
                        lease_term_changed,
                    }
                }
            }
        } else {
            // Never fall back to `Instant::now()` or another retry's `sent_at`
            // when `correlation_id` is unknown or already superseded.
            RenewOutcome::IgnoreStale
        }
    };

    match outcome {
        RenewOutcome::IgnoreStale => {}
        RenewOutcome::SelfFence(reason) => shared.trigger_self_fence(reason),
        RenewOutcome::Extend {
            deadline,
            fallback_ms,
            controls,
            lease_term_changed,
        } => {
            shared.notify_lease_updated();
            if lease_term_changed {
                shared.outbox_cv.notify_all();
            }
            shared.enqueue_warden_renew(deadline, fallback_ms, controls);
        }
    }
}

struct SnapshotSlotGuard(Arc<WorkerShared>);

impl Drop for SnapshotSlotGuard {
    fn drop(&mut self) {
        self.0.in_flight_snapshots.fetch_sub(1, Ordering::AcqRel);
        self.0.notify_lease_updated();
    }
}

fn try_acquire_snapshot_slot(shared: &Arc<WorkerShared>) -> Option<SnapshotSlotGuard> {
    try_acquire_snapshot_slot_below(shared, MAX_CONCURRENT_SNAPSHOTS)
}

fn try_acquire_snapshot_slot_below(
    shared: &Arc<WorkerShared>,
    cap: usize,
) -> Option<SnapshotSlotGuard> {
    let mut cur = shared.in_flight_snapshots.load(Ordering::Acquire);
    while cur < cap {
        match shared.in_flight_snapshots.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(SnapshotSlotGuard(Arc::clone(shared))),
            Err(observed) => cur = observed,
        }
    }
    None
}

enum SnapshotLookup {
    Immediate(SnapshotStatus, String),
    Execute {
        worker_id: WorkerId,
        req: SnapshotRequest,
        dirty_bytes: u64,
        control: Arc<SandboxControl>,
        timeout: Duration,
    },
}

fn lookup_snapshot_request(
    shared: &WorkerShared,
    mut req: SnapshotRequest,
    peer: Peer,
) -> io::Result<SnapshotLookup> {
    let not_found =
        || SnapshotLookup::Immediate(SnapshotStatus::NotFound, "sandbox not found".into());
    if peer == Peer::Remote && shared.peer_key.is_none() {
        return Ok(not_found());
    }
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if peer != Peer::ControlPlane && req.lease_term != state.lease_term {
        Ok(not_found())
    } else if state.shutdown
        || state.self_fenced
        || req.lease_term != state.lease_term
        || state.lease_expired(now)
        || req.leader_term < state.highest_leader_term
    {
        Ok(SnapshotLookup::Immediate(
            SnapshotStatus::StaleTerm,
            if state.shutdown {
                "worker shutting down".into()
            } else {
                "stale lease or leader term".into()
            },
        ))
    } else {
        if peer == Peer::ControlPlane && req.leader_term > state.highest_leader_term {
            let prev = state.highest_leader_term;
            state.highest_leader_term = req.leader_term;
            if let Err(err) = shared.persist_locked(&state) {
                state.highest_leader_term = prev;
                return Err(err);
            }
        }

        if let Some(entry) = state.sandboxes.get(&req.job_id) {
            if entry.record.epoch != req.epoch {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::StaleTerm,
                    "stale placement epoch".into(),
                ))
            } else if entry.record.is_image_build {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::Failed,
                    "an image build job has no snapshot".into(),
                ))
            } else if entry.record.runtime == JobRuntime::Bare {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::Failed,
                    "a bare job has no snapshot".into(),
                ))
            } else if matches!(req.mode, SnapshotMode::Move | SnapshotMode::Stop)
                && !entry.is_checkpointable
            {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::Failed,
                    "NotCheckpointable: sandbox is not checkpointable".into(),
                ))
            } else if !entry.control.is_alive() {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::AlreadyExited,
                    "sandbox is already exiting".into(),
                ))
            } else {
                if entry.has_gpu
                    && matches!(req.mode, SnapshotMode::Move | SnapshotMode::Stop)
                    && !req.parts.contains(SnapshotParts::GPU)
                {
                    req.parts = req.parts.union(SnapshotParts::FULL_GPU);
                }
                let dirty_bytes = state.exposure.job_exposure_bytes(req.job_id);
                let timeout = warden_snapshot_timeout(entry.has_gpu, entry.gpu_vram_mib);
                Ok(SnapshotLookup::Execute {
                    worker_id: state.worker_id,
                    req,
                    dirty_bytes,
                    control: Arc::clone(&entry.control),
                    timeout,
                })
            }
        } else if let Some(&exited_epoch) = state.exited_sandboxes.get(&req.job_id) {
            if exited_epoch == req.epoch {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::AlreadyExited,
                    "sandbox already exited".into(),
                ))
            } else {
                Ok(SnapshotLookup::Immediate(
                    SnapshotStatus::StaleTerm,
                    "stale placement epoch".into(),
                ))
            }
        } else {
            Ok(not_found())
        }
    }
}

/// A snapshot from an inbound peer is authorized by `inbound_peer_authorized` before dispatch
/// (HMAC-SHA256 when `--peer-key-file` is set, loopback-only otherwise; issue #419).
/// An inbound peer never raises the leader term, and a wrong lease term reads as an unknown job.
fn handle_snapshot_request(
    shared: &Arc<WorkerShared>,
    writer: &Arc<FrameWriter>,
    correlation_id: u64,
    req: SnapshotRequest,
    peer: Peer,
) -> io::Result<()> {
    let lookup = lookup_snapshot_request(shared, req, peer)?;

    match lookup {
        SnapshotLookup::Immediate(status, message) => {
            let resp = SnapshotResponse {
                job_id: req.job_id,
                epoch: req.epoch,
                status,
                captured_parts: SnapshotParts::NONE,
                manifest: BlobId::ZERO,
                dirty_bytes: 0,
                message,
            };
            let _ = writer.send(&WorkerMessage::SnapshotResponse(resp), correlation_id);
        }
        SnapshotLookup::Execute {
            worker_id,
            req,
            dirty_bytes,
            control,
            timeout,
        } => {
            let Some(slot_guard) = try_acquire_snapshot_slot(shared) else {
                let resp = SnapshotResponse {
                    job_id: req.job_id,
                    epoch: req.epoch,
                    status: SnapshotStatus::Failed,
                    captured_parts: SnapshotParts::NONE,
                    manifest: BlobId::ZERO,
                    dirty_bytes: 0,
                    message: "too many concurrent snapshots".into(),
                };
                let _ = writer.send(&WorkerMessage::SnapshotResponse(resp), correlation_id);
                return Ok(());
            };

            // Execute snapshot I/O off the control-plane read loop so lease
            // renewals, terminates, and cancellations remain non-blocking.
            let exec_shared = Arc::clone(shared);
            let exec_writer = Arc::clone(writer);
            let thread_name = format!("snap-{}-{}", req.job_id.shard, req.job_id.sequence);
            match thread::Builder::new().name(thread_name).spawn(move || {
                let _slot = slot_guard;
                let resp = execute_snapshot_fenced(
                    &exec_shared,
                    worker_id,
                    req,
                    dirty_bytes,
                    &control,
                    timeout,
                );
                let _ = exec_writer.send(&WorkerMessage::SnapshotResponse(resp), correlation_id);
            }) {
                Ok(handle) => shared.track_session_thread(handle),
                Err(err) => {
                    let resp = SnapshotResponse {
                        job_id: req.job_id,
                        epoch: req.epoch,
                        status: SnapshotStatus::Failed,
                        captured_parts: SnapshotParts::NONE,
                        manifest: BlobId::ZERO,
                        dirty_bytes: 0,
                        message: format!("failed to spawn snapshot executor: {err}"),
                    };
                    let _ = writer.send(&WorkerMessage::SnapshotResponse(resp), correlation_id);
                }
            }
        }
    }
    Ok(())
}

fn invoke_snapshot_committed_hook(shared: &WorkerShared, event: SnapshotCommitEvent) {
    if let Some(ref hook) = shared.snapshot_committed_hook
        && catch_unwind(AssertUnwindSafe(|| {
            hook.on_snapshot_committed(event);
        }))
        .is_err()
    {
        eprintln!(
            "rvisor-worker: SnapshotCommittedHook panicked for job {} snapshot_id={}",
            event.job_id, event.snapshot_id
        );
    }
}

fn execute_snapshot_fenced(
    shared: &WorkerShared,
    worker_id: WorkerId,
    req: SnapshotRequest,
    dirty_bytes: u64,
    control: &SandboxControl,
    timeout: Duration,
) -> SnapshotResponse {
    if !control.is_alive() {
        return SnapshotResponse {
            job_id: req.job_id,
            epoch: req.epoch,
            status: SnapshotStatus::AlreadyExited,
            captured_parts: SnapshotParts::NONE,
            manifest: BlobId::ZERO,
            dirty_bytes: 0,
            message: "sandbox exited before snapshot started".into(),
        };
    }

    match shared.snapshot_backend.execute_snapshot(SnapshotTask {
        worker_id,
        job_id: req.job_id,
        epoch: req.epoch,
        mode: req.mode,
        parts: req.parts,
        dirty_bytes,
        blob_dir: &shared.blob_dir,
        warden: control,
        timeout,
    }) {
        Ok(exec) => {
            // Reject malformed backend results before mutating exposure or notifying hooks.
            if !is_valid_snapshot_manifest(exec.manifest) || exec.captured_parts.validate().is_err()
            {
                return SnapshotResponse {
                    job_id: req.job_id,
                    epoch: req.epoch,
                    status: SnapshotStatus::Failed,
                    captured_parts: SnapshotParts::NONE,
                    manifest: BlobId::ZERO,
                    dirty_bytes: 0,
                    message: "snapshot backend produced invalid manifest or captured_parts".into(),
                };
            }

            // Re-verify worker shutdown, fencing, lease/leader terms, and sandbox liveness
            // after snapshot execution before mutating exposure or stopping the sandbox.
            let post_check = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                if state.shutdown
                    || state.self_fenced
                    || req.lease_term != state.lease_term
                    || state.lease_expired(now)
                    || req.leader_term < state.highest_leader_term
                {
                    Err((
                        SnapshotStatus::StaleTerm,
                        if state.shutdown {
                            "worker shutting down while snapshot was in flight".into()
                        } else {
                            "worker fenced while snapshot was in flight".into()
                        },
                    ))
                } else if let Some(entry) = state.sandboxes.get(&req.job_id) {
                    if entry.record.epoch != req.epoch {
                        Err((
                            SnapshotStatus::StaleTerm,
                            "placement epoch changed while snapshot was in flight".into(),
                        ))
                    } else if !entry.control.is_alive() {
                        Err((
                            SnapshotStatus::AlreadyExited,
                            "sandbox exited while snapshot was in flight".into(),
                        ))
                    } else {
                        state.exposure.record_snapshot_committed(
                            req.job_id,
                            req.mode,
                            exec.uploaded_bytes,
                            exec.elapsed,
                            now,
                        );
                        Ok(())
                    }
                } else if let Some(&exited_epoch) = state.exited_sandboxes.get(&req.job_id) {
                    if exited_epoch == req.epoch {
                        Err((
                            SnapshotStatus::AlreadyExited,
                            "sandbox exited while snapshot was in flight".into(),
                        ))
                    } else {
                        Err((
                            SnapshotStatus::StaleTerm,
                            "placement epoch changed while snapshot was in flight".into(),
                        ))
                    }
                } else {
                    Err((
                        SnapshotStatus::NotFound,
                        "sandbox removed while snapshot was in flight".into(),
                    ))
                }
            };

            match post_check {
                Ok(()) => {
                    // Notify SnapshotCommittedHook strictly on Committed, right here on the
                    // off-loop snapshot worker thread (never holding state mutex or blocking
                    // the control-plane read loop), BEFORE terminating a `Stop` sandbox or
                    // sending `SnapshotResponse` so downstream registries observe the commit
                    // before the job's exit is recorded or callers act on the manifest. The
                    // warden ends a stopped sandbox by itself after its hold, so the manifest
                    // is attached to the exit first and the record waits for the hook. Guarded
                    // with `catch_unwind` so a panicking hook never skips `Stop` termination.
                    let event = SnapshotCommitEvent {
                        job_id: req.job_id,
                        snapshot_id: shared.next_snapshot_id(),
                        epoch: req.epoch,
                        mode: req.mode,
                        manifest_blob_id: exec.manifest,
                        captured_parts: exec.captured_parts,
                        duration_ms: u64::try_from(exec.elapsed.as_millis()).unwrap_or(u64::MAX),
                    };
                    let stop = matches!(req.mode, SnapshotMode::Stop | SnapshotMode::Move);
                    let stopping = stop && control.begin_stop(exec.manifest);
                    invoke_snapshot_committed_hook(shared, event);
                    if stop {
                        let exit = if stopping && control.finish_stop() {
                            control
                                .wait_exited(STOP_EXIT_WAIT)
                                .or_else(|| control.abandon_stop(STOP_EXIT_WAIT))
                        } else {
                            Some(ExitReason::Killed)
                        };
                        match exit {
                            Some(ExitReason::Moved) => {}
                            Some(reason) => {
                                return SnapshotResponse {
                                    job_id: req.job_id,
                                    epoch: req.epoch,
                                    status: SnapshotStatus::AlreadyExited,
                                    captured_parts: SnapshotParts::NONE,
                                    manifest: BlobId::ZERO,
                                    dirty_bytes: 0,
                                    message: format!(
                                        "sandbox exited or was terminated ({reason:?}) before the stop"
                                    ),
                                };
                            }
                            None => {
                                return SnapshotResponse {
                                    job_id: req.job_id,
                                    epoch: req.epoch,
                                    status: SnapshotStatus::Failed,
                                    captured_parts: SnapshotParts::NONE,
                                    manifest: BlobId::ZERO,
                                    dirty_bytes: 0,
                                    message: format!(
                                        "sandbox did not exit within {STOP_EXIT_WAIT:?} of the stop"
                                    ),
                                };
                            }
                        }
                    }
                    SnapshotResponse {
                        job_id: req.job_id,
                        epoch: req.epoch,
                        status: SnapshotStatus::Committed,
                        captured_parts: exec.captured_parts,
                        manifest: exec.manifest,
                        dirty_bytes: exec.cleared_dirty_bytes,
                        message: exec.message,
                    }
                }
                Err((status, message)) => SnapshotResponse {
                    job_id: req.job_id,
                    epoch: req.epoch,
                    status,
                    captured_parts: SnapshotParts::NONE,
                    manifest: BlobId::ZERO,
                    dirty_bytes: 0,
                    message,
                },
            }
        }
        Err(err) => {
            if is_not_checkpointable_error(&err) {
                shared.set_job_checkpointable(req.job_id, false);
            }
            SnapshotResponse {
                job_id: req.job_id,
                epoch: req.epoch,
                status: SnapshotStatus::Failed,
                captured_parts: SnapshotParts::NONE,
                manifest: BlobId::ZERO,
                dirty_bytes: 0,
                message: err,
            }
        }
    }
}

fn run_telemetry_loop(shared: Arc<WorkerShared>, cp_writer: Arc<FrameWriter>) {
    let interval = (shared.telemetry_interval_ms > 0)
        .then(|| Duration::from_millis(u64::from(shared.telemetry_interval_ms)));
    let mut due_fds: Vec<(JobId, Attempt, Arc<CgroupSeriesFds>)> = Vec::new();
    let mut samples_buf: Vec<(JobId, Attempt, CgroupSeriesSample)> = Vec::new();

    loop {
        let should_send = {
            let mut wake = shared
                .telemetry_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if wake.shutdown {
                return;
            }
            if wake.urgent {
                wake.urgent = false;
                true
            } else {
                let (mut guard, timed_out) = match interval {
                    Some(dur) => {
                        let (g, res) = shared
                            .telemetry_cv
                            .wait_timeout(wake, dur)
                            .unwrap_or_else(|e| e.into_inner());
                        (g, res.timed_out())
                    }
                    None => {
                        let g = shared
                            .telemetry_cv
                            .wait(wake)
                            .unwrap_or_else(|e| e.into_inner());
                        (g, false)
                    }
                };
                if guard.shutdown {
                    return;
                }
                if guard.urgent {
                    guard.urgent = false;
                    true
                } else {
                    timed_out
                }
            }
        };

        if !should_send || shared.shutdown.load(Ordering::Acquire) {
            continue;
        }

        let batch = shared.build_telemetry_snapshot(Instant::now());
        shared.sample_job_series_round(&mut due_fds, &mut samples_buf);
        let corr = shared.next_correlation_id();
        if cp_writer
            .send(&WorkerMessage::TelemetryBatch(batch), corr)
            .is_err()
        {
            return;
        }
    }
}

fn run_lease_monitor(shared: Arc<WorkerShared>, cp_writer: Arc<FrameWriter>) {
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }

        enum Action {
            Wait(Duration),
            WaitIndefinite,
            CloseToRejoin,
            SendRenew(u64, LeaseRenewRequest),
            SelfFence(&'static str),
        }

        let action = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                return;
            }
            if state.self_fenced {
                if state.rejoin_on_fence
                    && state.sandboxes.is_empty()
                    && shared.active_supervisors.load(Ordering::Acquire) == 0
                    && shared.self_fence_cleanup_active.load(Ordering::Acquire) == 0
                    && shared.in_flight_snapshots.load(Ordering::Acquire) == 0
                {
                    Action::CloseToRejoin
                } else {
                    Action::WaitIndefinite
                }
            } else {
                let now = Instant::now();
                let fenced_window_ms = state
                    .lease_duration_ms
                    .saturating_sub(state.fence_margin_ms);
                if fenced_window_ms == 0 {
                    // Already expired on arrival; mark fenced without emitting spurious renew.
                    state.self_fenced = true;
                    Action::WaitIndefinite
                } else if state.lease_expired(now) {
                    Action::SelfFence("monotonic lease fence expired")
                } else {
                    let fenced_window = Duration::from_millis(fenced_window_ms);
                    let renew_offset = fenced_window / 2;
                    let retry_step = (fenced_window / 4)
                        .clamp(Duration::from_millis(25), Duration::from_secs(2));
                    let fenced_deadline = state.lease_granted_at.checked_add(fenced_window);
                    let renew_at = state.lease_granted_at.checked_add(renew_offset);

                    let due_for_renew = shared.negotiated_protocol_version >= 2
                        && renew_at.is_some_and(|t| now >= t)
                        && state
                            .last_renew_sent_at
                            .is_none_or(|prev| now.saturating_duration_since(prev) >= retry_step);

                    if due_for_renew {
                        let corr = shared.next_correlation_id();
                        state.push_pending_lease_renew(corr, now);
                        state.last_renew_sent_at = Some(now);
                        let req = LeaseRenewRequest {
                            worker_id: state.worker_id,
                            current_lease_term: state.lease_term,
                            draining: state.draining,
                            drain_until_ms: remaining_ms(state.drain_deadline, now),
                        };
                        Action::SendRenew(corr, req)
                    } else {
                        let mut next_wait = Duration::from_secs(1);
                        if let Some(dl) = fenced_deadline {
                            next_wait = next_wait.min(dl.saturating_duration_since(now));
                        }
                        if shared.negotiated_protocol_version >= 2 {
                            if let Some(prev) = state.last_renew_sent_at {
                                let next_retry =
                                    retry_step.saturating_sub(now.saturating_duration_since(prev));
                                next_wait = next_wait.min(next_retry);
                            } else if let Some(ra) = renew_at {
                                next_wait = next_wait.min(ra.saturating_duration_since(now));
                            }
                        }
                        Action::Wait(next_wait.max(Duration::from_millis(5)))
                    }
                }
            }
        };

        match action {
            Action::SelfFence(reason) => {
                shared.trigger_self_fence(reason);
            }
            Action::CloseToRejoin => {
                cp_writer.shutdown();
                return;
            }
            Action::SendRenew(corr, req) => {
                let _ = cp_writer.send(&WorkerMessage::LeaseRenewRequest(req), corr);
            }
            Action::Wait(dur) => {
                let mut wake = shared.lease_mu.lock().unwrap_or_else(|e| e.into_inner());
                if wake.shutdown {
                    return;
                }
                if wake.updated {
                    wake.updated = false;
                    continue;
                }
                let (mut guard, _) = shared
                    .lease_cv
                    .wait_timeout(wake, dur)
                    .unwrap_or_else(|e| e.into_inner());
                if guard.shutdown {
                    return;
                }
                guard.updated = false;
            }
            Action::WaitIndefinite => {
                let mut wake = shared.lease_mu.lock().unwrap_or_else(|e| e.into_inner());
                if wake.shutdown {
                    return;
                }
                if wake.updated {
                    wake.updated = false;
                    continue;
                }
                let (mut guard, _) = shared
                    .lease_cv
                    .wait_timeout(wake, Duration::from_millis(200))
                    .unwrap_or_else(|e| e.into_inner());
                if guard.shutdown {
                    return;
                }
                guard.updated = false;
            }
        }
    }
}

fn run_imds_poller(shared: Arc<WorkerShared>, cfg: ImdsConfig) {
    let poll_interval = cfg.poll_interval;
    let mut client = ImdsClient::new(cfg);

    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }

        if let Ok(outcome) = client.poll_once() {
            if let Some(rebalance) = outcome.rebalance {
                apply_imds_rebalance(&shared, &rebalance);
            }
            if let Some(reclaim) = outcome.reclaim {
                apply_imds_reclaim(&shared, &reclaim);
            }
        }

        let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return;
        }
        let (guard, _) = shared
            .shutdown_cv
            .wait_timeout(guard, poll_interval)
            .unwrap_or_else(|e| e.into_inner());
        if *guard {
            return;
        }
    }
}

fn apply_imds_rebalance(shared: &WorkerShared, _notice: &RebalanceNotice) {
    let newly_triggered = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let first = !state.rebalance_notice_received;
        state.rebalance_notice_received = true;
        state.draining = true;
        state.exposure.set_rebalance_tightened(true);
        first
    };
    if newly_triggered {
        // Cordon new spawns and tighten passes without killing running sandboxes.
        shared.pool.drain_and_pause();
        shared.request_immediate_telemetry();
    }
}

fn apply_imds_reclaim(shared: &WorkerShared, notice: &ReclaimNotice) {
    let newly_triggered = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let first = !state.reclaim_notice_received;
        state.reclaim_notice_received = true;
        state.draining = true;
        state.exposure.set_rebalance_tightened(true);
        if first {
            let dl = Instant::now().checked_add(Duration::from_millis(notice.deadline_ms));
            state.reclaim_deadline = dl;
            state.drain_deadline = match (state.drain_deadline, dl) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            state.outbox_flush_gen = state.outbox_flush_gen.wrapping_add(1);
        }
        first
    };
    if newly_triggered {
        shared.pool.drain_and_pause();
        let _ = shared.hooks.gpu_cleanup.on_worker_drain();
        // Flush pending exit records and push an immediate TelemetryBatch so the
        // control plane / autoscaler sees the reclaim notice without waiting for
        // the next periodic telemetry tick.
        shared.outbox_cv.notify_all();
        shared.request_immediate_telemetry();
    }
}

fn run_pass_scheduler(shared: Arc<WorkerShared>, base_interval: Duration) {
    loop {
        let wait_dur = {
            let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                return;
            }
            state.exposure.effective_pass_interval(base_interval)
        };

        {
            let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
            if *guard {
                return;
            }
            let (guard, _) = shared
                .shutdown_cv
                .wait_timeout(guard, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            if *guard {
                return;
            }
        }

        run_pass_scheduler_once(&shared);
    }
}

fn run_pass_scheduler_once(shared: &Arc<WorkerShared>) {
    struct PassTarget {
        worker_id: WorkerId,
        job_id: JobId,
        epoch: PlacementEpoch,
        dirty_bytes: u64,
        has_gpu: bool,
        gpu_vram_mib: u64,
        is_checkpointable: bool,
        control: Arc<SandboxControl>,
    }

    let targets: Vec<PassTarget> = {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if state.shutdown || state.self_fenced || state.lease_expired(now) {
            return;
        }
        state
            .exposure
            .jobs_needing_pass()
            .into_iter()
            .filter_map(|jid| {
                let entry = state.sandboxes.get(&jid)?;
                let dirty = state.exposure.job_exposure_bytes(jid);
                (entry.is_checkpointable && dirty > 0 && entry.control.is_alive()).then(|| {
                    PassTarget {
                        worker_id: state.worker_id,
                        job_id: jid,
                        epoch: entry.record.epoch,
                        dirty_bytes: dirty,
                        has_gpu: entry.has_gpu,
                        gpu_vram_mib: entry.gpu_vram_mib,
                        is_checkpointable: entry.is_checkpointable,
                        control: Arc::clone(&entry.control),
                    }
                })
            })
            .collect()
    };

    // Passes leave one slot free for explicit requests and run per job, so one
    // slow warden never delays the others; the scope joins them before the next round.
    thread::scope(|scope| {
        for target in targets {
            {
                let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                if state.shutdown || state.self_fenced || state.lease_expired(now) {
                    break;
                }
            }
            if shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            if !target.control.is_alive() {
                continue;
            }
            let Some(slot) = try_acquire_snapshot_slot_below(shared, MAX_CONCURRENT_SNAPSHOTS - 1)
            else {
                break;
            };
            let spawned = thread::Builder::new()
                .name(format!(
                    "pass-{}-{}",
                    target.job_id.shard, target.job_id.sequence
                ))
                .spawn_scoped(scope, move || {
                    let _slot = slot;
                    run_pass(
                        shared,
                        target.worker_id,
                        target.job_id,
                        target.epoch,
                        target.dirty_bytes,
                        target.has_gpu,
                        target.gpu_vram_mib,
                        target.is_checkpointable,
                        &target.control,
                    );
                });
            if spawned.is_err() {
                break;
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn run_pass(
    shared: &WorkerShared,
    worker_id: WorkerId,
    job_id: JobId,
    epoch: PlacementEpoch,
    dirty_bytes: u64,
    has_gpu: bool,
    gpu_vram_mib: u64,
    is_checkpointable: bool,
    control: &SandboxControl,
) {
    if !is_checkpointable {
        return;
    }
    let parts = if has_gpu {
        SnapshotParts::FULL_GPU
    } else {
        SnapshotParts::FS_AND_MEMORY
    };
    match shared.snapshot_backend.execute_snapshot(SnapshotTask {
        worker_id,
        job_id,
        epoch,
        mode: SnapshotMode::Pass,
        parts,
        dirty_bytes,
        blob_dir: &shared.blob_dir,
        warden: control,
        timeout: warden_snapshot_timeout(has_gpu, gpu_vram_mib),
    }) {
        Ok(exec) => {
            if exec.manifest.is_zero() || exec.captured_parts.validate().is_err() {
                return;
            }
            let committed = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                if !state.shutdown
                    && !state.self_fenced
                    && !state.lease_expired(now)
                    && state.sandboxes.get(&job_id).is_some_and(|entry| {
                        entry.record.epoch == epoch && entry.control.is_alive()
                    })
                {
                    state.exposure.record_snapshot_committed(
                        job_id,
                        SnapshotMode::Pass,
                        exec.uploaded_bytes,
                        exec.elapsed,
                        now,
                    );
                    true
                } else {
                    false
                }
            };
            if committed {
                let event = SnapshotCommitEvent {
                    job_id,
                    snapshot_id: shared.next_snapshot_id(),
                    epoch,
                    mode: SnapshotMode::Pass,
                    manifest_blob_id: exec.manifest,
                    captured_parts: exec.captured_parts,
                    duration_ms: u64::try_from(exec.elapsed.as_millis()).unwrap_or(u64::MAX),
                };
                invoke_snapshot_committed_hook(shared, event);
            }
        }
        Err(msg) => {
            if is_not_checkpointable_error(&msg) {
                shared.set_job_checkpointable(job_id, false);
            }
        }
    }
}

fn handle_exit_ack(
    shared: &WorkerShared,
    job_id: JobId,
    attempt: Attempt,
    epoch: PlacementEpoch,
    correlation_id: u64,
) {
    let acked = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (job_id, attempt, epoch);
        if let Some(&min_corr) = state.rewritten_exit_min_corr.get(&key)
            && correlation_id < min_corr
        {
            return;
        }
        if let Some(removed) = state.exit_outbox.remove(&key) {
            let prev_min_corr = state.rewritten_exit_min_corr.remove(&key);
            state.trim_exited_sandboxes();
            if let Err(err) = shared.persist_locked(&state) {
                state.exit_outbox.insert(key, removed);
                if let Some(c) = prev_min_corr {
                    state.rewritten_exit_min_corr.insert(key, c);
                }
                eprintln!("rvisor-worker: failed to persist worker journal on ExitAck: {err}");
                false
            } else {
                true
            }
        } else {
            false
        }
    };
    if acked {
        shared.outbox_ack_cv.notify_all();
    }
}

#[derive(Copy, Clone, Debug)]
struct ScheduledExit {
    last_sent: ExitOutboxRecord,
    next_send_at: Instant,
    next_retry_delay: Duration,
}

/// Per-entry send schedule for `run_exit_outbox_flusher`.
///
/// Tracks when each unacknowledged outbox entry was last transmitted and its
/// exponential backoff deadline so newly arrived exits are sent once by
/// themselves instead of re-flushing the entire outbox.
struct ExitOutboxScheduler {
    initial_retry: Duration,
    max_retry: Duration,
    last_lease_term: Option<LeaseTerm>,
    last_flush_gen: u64,
    entries: HashMap<ExitOutboxKey, ScheduledExit>,
}

impl ExitOutboxScheduler {
    fn new(initial_retry: Duration, max_retry: Duration) -> Self {
        Self {
            initial_retry,
            max_retry: max_retry.max(initial_retry),
            last_lease_term: None,
            last_flush_gen: 0,
            entries: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn tracked_len(&self) -> usize {
        self.entries.len()
    }

    /// Collect all outbox entries that are due at `now`, advance their per-entry
    /// backoff deadlines, prune entries no longer present in `outbox`, and
    /// return `(due_entries, earliest_next_wakeup)` in deterministic key order
    /// `(job_id, attempt, epoch)`.
    fn poll_due(
        &mut self,
        outbox: &HashMap<ExitOutboxKey, ExitOutboxRecord>,
        lease_term: LeaseTerm,
        flush_gen: u64,
        now: Instant,
    ) -> (Vec<ExitOutboxRecord>, Option<Instant>) {
        if self.last_lease_term != Some(lease_term) || self.last_flush_gen != flush_gen {
            self.entries.clear();
            self.last_lease_term = Some(lease_term);
            self.last_flush_gen = flush_gen;
        }

        self.entries.retain(|key, _| outbox.contains_key(key));

        let mut due = Vec::new();
        let mut next_wakeup: Option<Instant> = None;

        for (&key, &record) in outbox {
            let is_new_or_rewritten = match self.entries.get(&key) {
                None => true,
                Some(scheduled) => scheduled.last_sent != record,
            };

            if is_new_or_rewritten {
                let delay = self.initial_retry;
                let next_send_at = now + delay;
                let next_retry_delay = delay.saturating_mul(2).min(self.max_retry);
                self.entries.insert(
                    key,
                    ScheduledExit {
                        last_sent: record,
                        next_send_at,
                        next_retry_delay,
                    },
                );
                due.push(record);
                next_wakeup = Some(match next_wakeup {
                    Some(cur) => cur.min(next_send_at),
                    None => next_send_at,
                });
            } else if let Some(scheduled) = self.entries.get_mut(&key) {
                if now >= scheduled.next_send_at {
                    let delay = scheduled.next_retry_delay;
                    let next_send_at = now + delay;
                    scheduled.next_send_at = next_send_at;
                    scheduled.next_retry_delay = delay.saturating_mul(2).min(self.max_retry);
                    due.push(record);
                    next_wakeup = Some(match next_wakeup {
                        Some(cur) => cur.min(next_send_at),
                        None => next_send_at,
                    });
                } else {
                    next_wakeup = Some(match next_wakeup {
                        Some(cur) => cur.min(scheduled.next_send_at),
                        None => scheduled.next_send_at,
                    });
                }
            }
        }

        due.sort_by_key(|r| (r.record.job_id, r.record.attempt.0, r.record.epoch.0));
        (due, next_wakeup)
    }
}

fn run_exit_outbox_flusher(shared: Arc<WorkerShared>, cp_writer: Arc<FrameWriter>) {
    let mut scheduler =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    loop {
        let (lease_term, pending): (LeaseTerm, Vec<(ExitOutboxRecord, u64)>) = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.shutdown {
                    return;
                }
                let now = Instant::now();
                let (due, next_wakeup) = scheduler.poll_due(
                    &state.exit_outbox,
                    state.lease_term,
                    state.outbox_flush_gen,
                    now,
                );
                if !due.is_empty() {
                    let pending = due
                        .into_iter()
                        .map(|r| (r, shared.next_correlation_id()))
                        .collect();
                    break (state.lease_term, pending);
                }
                match next_wakeup {
                    Some(deadline) => {
                        let wait_dur = deadline.saturating_duration_since(now);
                        let (next_state, _) = shared
                            .outbox_cv
                            .wait_timeout(state, wait_dur)
                            .unwrap_or_else(|e| e.into_inner());
                        state = next_state;
                    }
                    None => {
                        state = shared
                            .outbox_cv
                            .wait(state)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                }
            }
        };

        for (entry, corr) in pending {
            if shared.shutdown.load(Ordering::Acquire) {
                return;
            }
            let msg = WorkerMessage::ExitReport(ExitReport {
                lease_term,
                record: entry.record,
                result: entry.result,
            });
            if cp_writer.send(&msg, corr).is_err() {
                return;
            }
            crate::stage_trace::emit("exit_sent", entry.record.job_id);
        }
    }
}

fn bind_tcp_fast(addr: &str) -> io::Result<TcpListener> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        TcpListener::bind(sock)
    } else {
        TcpListener::bind(addr)
    }
}

fn connect_tcp_fast(addr: &str) -> io::Result<TcpStream> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        TcpStream::connect(sock)
    } else {
        TcpStream::connect(addr)
    }
}

fn write_addr_file_atomic(path: &Path, addr: SocketAddr) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp_path = PathBuf::from(tmp);
    {
        let mut f = File::create(&tmp_path)?;
        writeln!(f, "{addr}")?;
    }
    fs::rename(&tmp_path, path)
}

fn truncate_utf8(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exposure::LocalSnapshotBackend;

    fn test_worker_state(lease_duration_ms: u64, fence_margin_ms: u64) -> WorkerState {
        WorkerState {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            lease_granted_at: Instant::now(),
            lease_duration_ms,
            fence_margin_ms,
            self_fenced: false,
            rejoin_on_fence: false,
            pending_lease_renews: VecDeque::new(),
            last_renew_sent_at: None,
            locality: WorkerLocality::default(),
            total_cpu_millis: 4000,
            total_memory_mib: 4096,
            used_cpu_millis: 0,
            used_memory_mib: 0,
            draining: false,
            shutdown: false,
            drain_deadline: None,
            reclaim_notice_received: false,
            reclaim_deadline: None,
            rebalance_notice_received: false,
            highest_leader_term: LeaderTerm(1),
            tombstones: HashMap::new(),
            terminate_tombstones: HashSet::new(),
            terminate_tombstone_order: VecDeque::new(),
            sandboxes: HashMap::new(),
            request_index: HashMap::new(),
            exited_sandboxes: HashMap::new(),
            exited_sandbox_order: VecDeque::new(),
            exited_consoles: ExitedConsoleCache::new(EXITED_CONSOLE_BUDGET_BYTES),
            exit_outbox: HashMap::new(),
            rewritten_exit_min_corr: HashMap::new(),
            outbox_flush_gen: 0,
            watermarks: WatermarkTracker::new(),
            exposure: ExposureTracker::new(ExposureConfig::from_worker_flags(false, 0, None, None)),
        }
    }

    #[test]
    fn lease_fence_edge_cases_and_u64_max_no_panic() {
        let now = Instant::now();

        let equal = test_worker_state(5_000, 5_000);
        assert!(equal.lease_expired(now));
        assert_eq!(equal.remaining_fenced_lease_ms(now), 0);

        let shorter = test_worker_state(3_000, 5_000);
        assert!(shorter.lease_expired(now));
        assert_eq!(shorter.remaining_fenced_lease_ms(now), 0);

        let zero = test_worker_state(0, 0);
        assert!(zero.lease_expired(now));
        assert_eq!(zero.remaining_fenced_lease_ms(now), 0);

        let huge = test_worker_state(u64::MAX, 5_000);
        assert!(!huge.lease_expired(now));
        assert!(huge.remaining_fenced_lease_ms(now) > 0);
    }

    #[test]
    fn prune_expired_entries_evicts_expired_completed_and_tombstones_only() {
        let mut state = test_worker_state(30_000, 5_000);
        state.tombstones.insert(([1; 16], Attempt(1)), 100);
        state.tombstones.insert(([2; 16], Attempt(1)), 500);

        state
            .request_index
            .insert(([3; 16], Attempt(1)), RequestOutcome::Starting);
        state.request_index.insert(
            ([4; 16], Attempt(1)),
            RequestOutcome::Running {
                job_id: JobId::new(1, 4),
                epoch: PlacementEpoch(1),
                control_endpoint: "/tmp/s.sock".into(),
            },
        );
        state.request_index.insert(
            ([5; 16], Attempt(1)),
            RequestOutcome::Exited {
                job_id: JobId::new(1, 5),
                epoch: PlacementEpoch(1),
                deadline_unix_ms: 100,
            },
        );
        state.request_index.insert(
            ([6; 16], Attempt(1)),
            RequestOutcome::Exited {
                job_id: JobId::new(1, 6),
                epoch: PlacementEpoch(1),
                deadline_unix_ms: 500,
            },
        );
        state.request_index.insert(
            ([7; 16], Attempt(1)),
            RequestOutcome::Failed {
                job_id: JobId::new(1, 7),
                epoch: PlacementEpoch(1),
                code: 77,
                message: "expired fail".into(),
                deadline_unix_ms: 200,
            },
        );
        state.request_index.insert(
            ([8; 16], Attempt(1)),
            RequestOutcome::Failed {
                job_id: JobId::new(1, 8),
                epoch: PlacementEpoch(1),
                code: 77,
                message: "live fail".into(),
                deadline_unix_ms: 500,
            },
        );

        assert!(state.prune_expired_entries(200));
        assert!(!state.tombstones.contains_key(&([1; 16], Attempt(1))));
        assert!(state.tombstones.contains_key(&([2; 16], Attempt(1))));
        assert!(state.request_index.contains_key(&([3; 16], Attempt(1))));
        assert!(state.request_index.contains_key(&([4; 16], Attempt(1))));
        assert!(!state.request_index.contains_key(&([5; 16], Attempt(1))));
        assert!(state.request_index.contains_key(&([6; 16], Attempt(1))));
        assert!(!state.request_index.contains_key(&([7; 16], Attempt(1))));
        assert!(state.request_index.contains_key(&([8; 16], Attempt(1))));

        // Second prune at same timestamp is a no-op.
        assert!(!state.prune_expired_entries(200));
    }

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct MidFlightFencingBackend {
        on_execute: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl SnapshotBackend for MidFlightFencingBackend {
        fn execute_snapshot(
            &self,
            task: SnapshotTask<'_>,
        ) -> Result<crate::exposure::SnapshotExecution, String> {
            if let Some(cb) = self
                .on_execute
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                cb();
            }
            LocalSnapshotBackend.execute_snapshot(task)
        }
    }

    fn make_test_shared(
        tmp: &TestTempDir,
        state: WorkerState,
        backend: Arc<dyn SnapshotBackend>,
        snapshot_committed_hook: Option<Arc<dyn SnapshotCommittedHook>>,
    ) -> Arc<WorkerShared> {
        // One journal directory per worker state: some tests build several on one `tmp`.
        static JOURNALS: AtomicU64 = AtomicU64::new(0);
        let blob_dir = tmp.0.join("blobs");
        let journal_dir = tmp.0.join(format!(
            "journal-{}",
            JOURNALS.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&blob_dir).unwrap();
        let journal = JournalStore::open(journal_dir).unwrap();
        Arc::new(WorkerShared {
            blob_dir,
            warden_bin: PathBuf::from("/nonexistent/warden"),
            inherit_warden_stdout: false,
            consoles: None,
            peer_key: None,
            journal,
            negotiated_protocol_version: PROTOCOL_VERSION,
            telemetry_interval_ms: 1_000,
            pool: WardenPool::disabled(),
            net: None,
            vivid: None,
            data_config: None,
            snapshot_backend: backend,
            spec_validator: None,
            snapshot_committed_hook,
            cgroup_hook: None,
            job_series: JobSeriesStore::new(false),
            job_lifecycle_hooks: Vec::new(),
            gpu_broker: None,
            hooks: WorkerHooks::default_for_gpu_count(0),
            state: Mutex::new(state),
            outbox_cv: Condvar::new(),
            outbox_ack_cv: Condvar::new(),
            telemetry_mu: Mutex::new(TelemetryWake::default()),
            telemetry_cv: Condvar::new(),
            lease_mu: Mutex::new(LeaseWake::default()),
            lease_cv: Condvar::new(),
            warden_renew_mu: Mutex::new(WardenRenewQueue::default()),
            warden_renew_cv: Condvar::new(),
            shutdown_mu: Mutex::new(false),
            shutdown_cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            active_supervisors: AtomicUsize::new(0),
            self_fence_cleanup_active: AtomicUsize::new(0),
            session_threads: Mutex::new(Vec::new()),
            in_flight_snapshots: AtomicUsize::new(0),
            in_flight_execs: AtomicUsize::new(0),
            exec_replay: Mutex::new(exec::ExecReplayCache::new()),
            next_corr_id: AtomicU64::new(1),
            next_snapshot_id: AtomicU64::new(1),
        })
    }

    #[test]
    fn snapshot_concurrency_cap_enforced_and_released_on_drop() {
        let tmp = TestTempDir::new("rvisor-unit-snap-cap");
        let shared = make_test_shared(
            &tmp,
            test_worker_state(30_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        );
        let mut guards = Vec::new();
        for _ in 0..MAX_CONCURRENT_SNAPSHOTS {
            guards.push(
                try_acquire_snapshot_slot(&shared).expect("slot below cap should be granted"),
            );
        }
        assert!(
            try_acquire_snapshot_slot(&shared).is_none(),
            "slot acquisition must fail once MAX_CONCURRENT_SNAPSHOTS are in flight"
        );
        drop(guards.pop());
        assert!(
            try_acquire_snapshot_slot(&shared).is_some(),
            "dropping SnapshotSlotGuard must release concurrency slot immediately"
        );
    }

    #[test]
    fn inbound_snapshot_from_another_host_reads_like_an_unknown_job() {
        for (addr, peer) in [
            ("127.0.0.1:1", Peer::Loopback),
            ("[::1]:1", Peer::Loopback),
            ("[::ffff:127.0.0.1]:1", Peer::Loopback),
            ("10.1.2.3:1", Peer::Remote),
            ("[::ffff:10.1.2.3]:1", Peer::Remote),
            ("[fd00::1]:1", Peer::Remote),
        ] {
            assert_eq!(inbound_peer(addr.parse().unwrap()), peer, "{addr}");
        }

        let tmp = TestTempDir::new("rvisor-unit-snap-peer");
        let job_id = JobId::new(1, 42);
        let unknown = JobId::new(1, 43);
        let epoch = PlacementEpoch(3);
        let mut state = test_worker_state(30_000, 5_000);
        state.sandboxes.insert(
            job_id,
            ActiveSandboxEntry {
                record: ActiveSandboxRecord {
                    job_id,
                    request_id: [0xAB; 16],
                    attempt: Attempt(1),
                    epoch,
                    worker_id: 1,
                    limits: JobLimits {
                        cpu_millis: 100,
                        memory_mib: 64,
                    },
                    deadline_unix_ms: 4_000_000_000_000,
                    control_socket_path: tmp.0.join("s.sock"),
                    exit_journal_path: tmp.0.join("s.exit"),
                    runtime: JobRuntime::Rvisor,
                    is_image_build: false,
                    process_pid: 0,
                    process_start_ticks: 0,
                },
                control: Arc::new(SandboxControl::new()),
                console: None,
                tenant_id: 0,
                is_checkpointable: true,
                has_gpu: false,
                gpu_vram_mib: 0,
            },
        );
        let shared = make_test_shared(&tmp, state, Arc::new(LocalSnapshotBackend), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let writer = Arc::new(FrameWriter::with_protocol_version(client, PROTOCOL_VERSION));
        let mut ask = |peer, job_id, lease_term, leader_term| {
            let req = SnapshotRequest {
                leader_term: LeaderTerm(leader_term),
                lease_term: LeaseTerm(lease_term),
                job_id,
                epoch,
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            };
            handle_snapshot_request(&shared, &writer, 7, req, peer).unwrap();
            match read_worker_frame(&mut server).unwrap() {
                Some((_, WorkerMessage::SnapshotResponse(r))) => (r.status, r.message),
                other => panic!("expected a SnapshotResponse, got {other:?}"),
            }
        };

        let unknown_job = ask(Peer::ControlPlane, unknown, 1, 1);
        assert_eq!(unknown_job.0, SnapshotStatus::NotFound);
        assert_eq!(ask(Peer::Remote, job_id, 1, 1), unknown_job);
        assert_eq!(ask(Peer::Remote, unknown, 1, 1), unknown_job);
        assert_eq!(ask(Peer::Loopback, job_id, 2, 1), unknown_job);
        assert_eq!(ask(Peer::Loopback, unknown, 1, u64::MAX), unknown_job);
        assert_eq!(
            shared.state.lock().unwrap().highest_leader_term,
            LeaderTerm(1),
            "an inbound peer must not raise the leader term"
        );
    }

    #[test]
    fn execute_snapshot_fenced_rejects_commit_if_worker_fences_mid_flight() {
        struct CountingHook(AtomicUsize);
        impl SnapshotCommittedHook for CountingHook {
            fn on_snapshot_committed(&self, _event: SnapshotCommitEvent) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let tmp = TestTempDir::new("rvisor-unit-snap-fence");
        let job_id = JobId::new(1, 42);
        let epoch = PlacementEpoch(3);
        let control = Arc::new(SandboxControl::new());

        let mut state = test_worker_state(30_000, 5_000);
        state.sandboxes.insert(
            job_id,
            ActiveSandboxEntry {
                record: ActiveSandboxRecord {
                    job_id,
                    request_id: [0xAB; 16],
                    attempt: Attempt(1),
                    epoch,
                    worker_id: 1,
                    limits: JobLimits {
                        cpu_millis: 100,
                        memory_mib: 64,
                    },
                    deadline_unix_ms: 4_000_000_000_000,
                    control_socket_path: tmp.0.join("s.sock"),
                    exit_journal_path: tmp.0.join("s.exit"),
                    runtime: JobRuntime::Rvisor,
                    is_image_build: false,
                    process_pid: 0,
                    process_start_ticks: 0,
                },
                control: Arc::clone(&control),
                console: None,
                tenant_id: 0,
                is_checkpointable: true,
                has_gpu: false,
                gpu_vram_mib: 0,
            },
        );
        let initial_dirty = 64 * 1024 * 1024;
        state.exposure.register_job(
            job_id,
            initial_dirty,
            PreemptionOutcome::Move,
            Instant::now(),
        );

        let backend = Arc::new(MidFlightFencingBackend {
            on_execute: Mutex::new(None),
        });
        let hook = Arc::new(CountingHook(AtomicUsize::new(0)));
        let shared = make_test_shared(
            &tmp,
            state,
            backend.clone(),
            Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
        );

        // Arm callback that self-fences the worker while snapshot execution is in flight.
        let fence_shared = Arc::clone(&shared);
        *backend.on_execute.lock().unwrap() = Some(Box::new(move || {
            let mut st = fence_shared.state.lock().unwrap();
            st.self_fenced = true;
        }));

        let resp = execute_snapshot_fenced(
            &shared,
            1,
            SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id,
                epoch,
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            initial_dirty,
            &control,
            crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
        );
        assert_eq!(resp.status, SnapshotStatus::StaleTerm);
        assert_eq!(resp.captured_parts, SnapshotParts::NONE);
        assert_eq!(resp.manifest, BlobId::ZERO);
        assert_eq!(resp.dirty_bytes, 0);
        assert_eq!(
            hook.0.load(Ordering::Relaxed),
            0,
            "fenced StaleTerm snapshot must NEVER fire SnapshotCommittedHook"
        );
        assert!(
            !control.was_terminated(),
            "fenced SnapshotMode::Stop must NOT send Terminate after mid-flight self-fence"
        );
        let st = shared.state.lock().unwrap();
        assert_eq!(
            st.exposure.job_exposure_bytes(job_id),
            initial_dirty,
            "fenced snapshot must NOT mutate exposure accounting"
        );
    }

    #[test]
    fn execute_snapshot_fenced_does_not_fire_hook_on_backend_failure() {
        struct FailingBackend;
        impl SnapshotBackend for FailingBackend {
            fn execute_snapshot(
                &self,
                _task: SnapshotTask<'_>,
            ) -> Result<crate::exposure::SnapshotExecution, String> {
                Err("injected snapshot failure".into())
            }
        }

        struct CountingHook(AtomicUsize);
        impl SnapshotCommittedHook for CountingHook {
            fn on_snapshot_committed(&self, _event: SnapshotCommitEvent) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let tmp = TestTempDir::new("rvisor-unit-snap-fail-hook");
        let job_id = JobId::new(1, 43);
        let epoch = PlacementEpoch(1);
        let control = Arc::new(SandboxControl::new());

        let mut state = test_worker_state(30_000, 5_000);
        state.sandboxes.insert(
            job_id,
            ActiveSandboxEntry {
                record: ActiveSandboxRecord {
                    job_id,
                    request_id: [0xAC; 16],
                    attempt: Attempt(1),
                    epoch,
                    worker_id: 1,
                    limits: JobLimits {
                        cpu_millis: 100,
                        memory_mib: 64,
                    },
                    deadline_unix_ms: 4_000_000_000_000,
                    control_socket_path: tmp.0.join("s.sock"),
                    exit_journal_path: tmp.0.join("s.exit"),
                    runtime: JobRuntime::Rvisor,
                    is_image_build: false,
                    process_pid: 0,
                    process_start_ticks: 0,
                },
                control: Arc::clone(&control),
                console: None,
                tenant_id: 0,
                is_checkpointable: true,
                has_gpu: false,
                gpu_vram_mib: 0,
            },
        );
        let hook = Arc::new(CountingHook(AtomicUsize::new(0)));
        let shared = make_test_shared(
            &tmp,
            state,
            Arc::new(FailingBackend),
            Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
        );

        let resp = execute_snapshot_fenced(
            &shared,
            1,
            SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id,
                epoch,
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            1024,
            &control,
            crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
        );
        assert_eq!(resp.status, SnapshotStatus::Failed);
        assert_eq!(resp.captured_parts, SnapshotParts::NONE);
        assert_eq!(resp.manifest, BlobId::ZERO);
        assert_eq!(
            hook.0.load(Ordering::Relaxed),
            0,
            "Failed snapshot must NEVER fire SnapshotCommittedHook"
        );
    }

    #[test]
    fn execute_snapshot_fenced_rejects_invalid_backend_output_and_mid_flight_shutdown() {
        struct MalformedBackend {
            manifest: BlobId,
            parts: SnapshotParts,
        }
        impl SnapshotBackend for MalformedBackend {
            fn execute_snapshot(
                &self,
                _task: SnapshotTask<'_>,
            ) -> Result<crate::exposure::SnapshotExecution, String> {
                Ok(crate::exposure::SnapshotExecution {
                    manifest: self.manifest,
                    captured_parts: self.parts,
                    cleared_dirty_bytes: 1024,
                    uploaded_bytes: 0,
                    elapsed: Duration::from_millis(1),
                    message: "bad".into(),
                })
            }
        }

        struct CountingHook(AtomicUsize);
        impl SnapshotCommittedHook for CountingHook {
            fn on_snapshot_committed(&self, _event: SnapshotCommitEvent) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let tmp = TestTempDir::new("rvisor-unit-snap-invalid-and-shutdown");
        let job_id = JobId::new(1, 44);
        let epoch = PlacementEpoch(2);
        let control = Arc::new(SandboxControl::new());

        let make_state_with_job = || {
            let mut st = test_worker_state(30_000, 5_000);
            st.sandboxes.insert(
                job_id,
                ActiveSandboxEntry {
                    record: ActiveSandboxRecord {
                        job_id,
                        request_id: [0xAD; 16],
                        attempt: Attempt(1),
                        epoch,
                        worker_id: 1,
                        limits: JobLimits {
                            cpu_millis: 100,
                            memory_mib: 64,
                        },
                        deadline_unix_ms: 4_000_000_000_000,
                        control_socket_path: tmp.0.join("s.sock"),
                        exit_journal_path: tmp.0.join("s.exit"),
                        runtime: JobRuntime::Rvisor,
                        is_image_build: false,
                        process_pid: 0,
                        process_start_ticks: 0,
                    },
                    control: Arc::clone(&control),
                    console: None,
                    tenant_id: 0,
                    is_checkpointable: true,
                    has_gpu: false,
                    gpu_vram_mib: 0,
                },
            );
            st.exposure
                .register_job(job_id, 4096, PreemptionOutcome::Move, Instant::now());
            st
        };

        // 1. Zero manifest OR invalid captured_parts -> SnapshotStatus::Failed, 0 hook calls.
        let valid_blob = BlobId::new(
            rvisor_protocol::BlobTag::new(
                rvisor_protocol::HashAlgorithm::Sha256Leaf,
                rvisor_protocol::BlobClass::Index,
            ),
            [0x11; 32],
        );
        for (manifest, parts) in [
            (BlobId::ZERO, SnapshotParts::FS_AND_MEMORY),
            (valid_blob, SnapshotParts::NONE),
            (valid_blob, SnapshotParts::MEMORY),
        ] {
            let hook = Arc::new(CountingHook(AtomicUsize::new(0)));
            let shared = make_test_shared(
                &tmp,
                make_state_with_job(),
                Arc::new(MalformedBackend { manifest, parts }),
                Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
            );
            let resp = execute_snapshot_fenced(
                &shared,
                1,
                SnapshotRequest {
                    leader_term: LeaderTerm(1),
                    lease_term: LeaseTerm(1),
                    job_id,
                    epoch,
                    mode: SnapshotMode::Pass,
                    parts: SnapshotParts::FS_AND_MEMORY,
                },
                4096,
                &control,
                crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
            );
            assert_eq!(resp.status, SnapshotStatus::Failed);
            assert_eq!(hook.0.load(Ordering::Relaxed), 0);
            assert_eq!(
                shared
                    .state
                    .lock()
                    .unwrap()
                    .exposure
                    .job_exposure_bytes(job_id),
                4096
            );
        }

        // 2. Mid-flight worker shutdown -> SnapshotStatus::StaleTerm, 0 hook calls, no Stop terminate.
        let backend = Arc::new(MidFlightFencingBackend {
            on_execute: Mutex::new(None),
        });
        let hook = Arc::new(CountingHook(AtomicUsize::new(0)));
        let shared = make_test_shared(
            &tmp,
            make_state_with_job(),
            backend.clone(),
            Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
        );
        let shutdown_shared = Arc::clone(&shared);
        *backend.on_execute.lock().unwrap() = Some(Box::new(move || {
            let mut st = shutdown_shared.state.lock().unwrap();
            st.shutdown = true;
            shutdown_shared.shutdown.store(true, Ordering::Release);
        }));
        let resp = execute_snapshot_fenced(
            &shared,
            1,
            SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id,
                epoch,
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            4096,
            &control,
            crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
        );
        assert_eq!(resp.status, SnapshotStatus::StaleTerm);
        assert_eq!(hook.0.load(Ordering::Relaxed), 0);
        assert!(!control.was_terminated());

        // 3. Panicking hook during SnapshotMode::Stop still terminates sandbox & returns Committed.
        struct PanickingHook;
        impl SnapshotCommittedHook for PanickingHook {
            fn on_snapshot_committed(&self, _event: SnapshotCommitEvent) {
                panic!("simulated user hook panic");
            }
        }
        let shared_panic = make_test_shared(
            &tmp,
            make_state_with_job(),
            Arc::new(LocalSnapshotBackend),
            Some(Arc::new(PanickingHook)),
        );
        let supervisor_control = Arc::clone(&control);
        let supervisor = thread::spawn(move || {
            while !supervisor_control.was_terminated() {
                thread::yield_now();
            }
            let mut rec = ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id,
                reason: ExitReason::Killed,
                worker_id: 1,
                epoch,
                attempt: Attempt(1),
                exit_code: 9,
                exited_at_unix_ms: 0,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            supervisor_control.finalize_exit(&mut rec);
            supervisor_control.mark_exited(rec.reason);
            rec.reason
        });
        let resp_stop = execute_snapshot_fenced(
            &shared_panic,
            1,
            SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id,
                epoch,
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            4096,
            &control,
            crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
        );
        assert_eq!(resp_stop.status, SnapshotStatus::Committed);
        assert!(
            control.was_terminated(),
            "SnapshotMode::Stop must still terminate sandbox even if SnapshotCommittedHook panics"
        );
        assert_eq!(supervisor.join().unwrap(), ExitReason::Moved);
    }

    #[test]
    fn handle_snapshot_request_sizes_timeout_from_gpu_vram() {
        struct RecordingBackend {
            timeouts: Mutex<Vec<Duration>>,
        }
        impl SnapshotBackend for RecordingBackend {
            fn execute_snapshot(
                &self,
                task: SnapshotTask<'_>,
            ) -> Result<crate::exposure::SnapshotExecution, String> {
                self.timeouts.lock().unwrap().push(task.timeout);
                LocalSnapshotBackend.execute_snapshot(task)
            }
        }

        let tmp = TestTempDir::new("rvisor-unit-gpu-snap-timeout");
        let backend = Arc::new(RecordingBackend {
            timeouts: Mutex::new(Vec::new()),
        });
        let state = test_worker_state(30_000, 5_000);
        let shared = make_test_shared(&tmp, state, backend.clone(), None);

        let make_rec = |seq: u64| ActiveSandboxRecord {
            job_id: JobId::new(1, seq),
            request_id: [seq as u8; 16],
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            worker_id: 1,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 4_000_000_000_000,
            control_socket_path: tmp.0.join(format!("s{seq}.sock")),
            exit_journal_path: tmp.0.join(format!("s{seq}.exit")),
            runtime: JobRuntime::Rvisor,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        };

        let cpu_job = JobId::new(1, 1);
        let gpu_32g_job = JobId::new(1, 2);
        let gpu_unknown_job = JobId::new(1, 3);

        shared.register_live_sandbox(
            make_rec(1),
            Arc::new(SandboxControl::new()),
            PreemptionOutcome::Move,
            1024,
            false,
            true,
        );
        shared.register_live_sandbox(
            make_rec(2),
            Arc::new(SandboxControl::new()),
            PreemptionOutcome::Move,
            1024,
            true,
            true,
        );
        shared.set_job_gpu_vram_mib(gpu_32g_job, 32 * 1024);
        shared.register_live_sandbox(
            make_rec(3),
            Arc::new(SandboxControl::new()),
            PreemptionOutcome::Move,
            1024,
            true,
            true,
        );

        for jid in [cpu_job, gpu_32g_job, gpu_unknown_job] {
            let resp = shared.handle_snapshot_request_sync(SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id: jid,
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            });
            assert_eq!(resp.status, SnapshotStatus::Committed, "{resp:?}");
        }

        let recorded = backend.timeouts.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
                Duration::from_millis(30_000 + 32 * 1024 * 3),
                crate::exposure::WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT,
            ]
        );
    }

    #[test]
    fn pass_scheduler_fires_hook_on_commit_and_suppresses_on_lease_expiry_or_shutdown() {
        struct RecordingHook(Mutex<Vec<SnapshotCommitEvent>>);
        impl SnapshotCommittedHook for RecordingHook {
            fn on_snapshot_committed(&self, event: SnapshotCommitEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let tmp = TestTempDir::new("rvisor-unit-pass-sched-hook");
        let job_id = JobId::new(2, 11);
        let epoch = PlacementEpoch(4);
        let control = Arc::new(SandboxControl::new());

        let build_reclaimable_state = |lease_duration_ms: u64, fence_margin_ms: u64| {
            let mut st = test_worker_state(lease_duration_ms, fence_margin_ms);
            // 10s notice - 2s reserve = 8s * 10 MiB/s = 80 MiB budget; 70 MiB >= 75% triggers pass.
            st.exposure = ExposureTracker::new(ExposureConfig::from_worker_flags(
                true,
                10_000,
                Some(2_000),
                Some(10 * 1024 * 1024),
            ));
            st.sandboxes.insert(
                job_id,
                ActiveSandboxEntry {
                    record: ActiveSandboxRecord {
                        job_id,
                        request_id: [0xAE; 16],
                        attempt: Attempt(1),
                        epoch,
                        worker_id: 1,
                        limits: JobLimits {
                            cpu_millis: 100,
                            memory_mib: 64,
                        },
                        deadline_unix_ms: 4_000_000_000_000,
                        control_socket_path: tmp.0.join("s.sock"),
                        exit_journal_path: tmp.0.join("s.exit"),
                        runtime: JobRuntime::Rvisor,
                        is_image_build: false,
                        process_pid: 0,
                        process_start_ticks: 0,
                    },
                    control: Arc::clone(&control),
                    console: None,
                    tenant_id: 0,
                    is_checkpointable: true,
                    has_gpu: false,
                    gpu_vram_mib: 0,
                },
            );
            st.exposure.register_job(
                job_id,
                70 * 1024 * 1024,
                PreemptionOutcome::Move,
                Instant::now(),
            );
            st
        };

        // 1. Committed background pass fires hook once with monotonic snapshot_id, Pass mode, and epoch.
        let hook = Arc::new(RecordingHook(Mutex::new(Vec::new())));
        let shared = make_test_shared(
            &tmp,
            build_reclaimable_state(30_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
        );
        run_pass_scheduler_once(&shared);
        let events = hook.0.lock().unwrap().clone();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].job_id, job_id);
        assert_eq!(events[0].snapshot_id, 1);
        assert_eq!(events[0].epoch, epoch);
        assert_eq!(events[0].mode, SnapshotMode::Pass);
        assert_eq!(events[0].captured_parts, SnapshotParts::FS_AND_MEMORY);
        assert!(!events[0].manifest_blob_id.is_zero());

        // 2. Expired lease BEFORE pass starts suppresses both backend I/O and hook.
        struct PanicIfCalledBackend;
        impl SnapshotBackend for PanicIfCalledBackend {
            fn execute_snapshot(
                &self,
                _task: SnapshotTask<'_>,
            ) -> Result<crate::exposure::SnapshotExecution, String> {
                panic!("expired lease must suppress pass snapshot before backend I/O");
            }
        }
        let hook_exp = Arc::new(RecordingHook(Mutex::new(Vec::new())));
        let shared_exp = make_test_shared(
            &tmp,
            build_reclaimable_state(5_000, 5_000), // already expired
            Arc::new(PanicIfCalledBackend),
            Some(Arc::clone(&hook_exp) as Arc<dyn SnapshotCommittedHook>),
        );
        run_pass_scheduler_once(&shared_exp);
        assert!(hook_exp.0.lock().unwrap().is_empty());

        // 3. Shutdown mid-flight suppresses exposure commit and hook.
        let mid_backend = Arc::new(MidFlightFencingBackend {
            on_execute: Mutex::new(None),
        });
        let hook_sd = Arc::new(RecordingHook(Mutex::new(Vec::new())));
        let shared_sd = make_test_shared(
            &tmp,
            build_reclaimable_state(30_000, 5_000),
            mid_backend.clone(),
            Some(Arc::clone(&hook_sd) as Arc<dyn SnapshotCommittedHook>),
        );
        let sd_ref = Arc::clone(&shared_sd);
        *mid_backend.on_execute.lock().unwrap() = Some(Box::new(move || {
            let mut st = sd_ref.state.lock().unwrap();
            st.shutdown = true;
            sd_ref.shutdown.store(true, Ordering::Release);
        }));
        run_pass_scheduler_once(&shared_sd);
        assert!(
            hook_sd.0.lock().unwrap().is_empty(),
            "mid-flight shutdown must suppress SnapshotCommittedHook in pass scheduler"
        );
        assert_eq!(
            shared_sd
                .state
                .lock()
                .unwrap()
                .exposure
                .job_exposure_bytes(job_id),
            70 * 1024 * 1024
        );
    }

    #[test]
    fn spawn_phase_check_refuses_with_draining_during_shutdown() {
        let tmp = TestTempDir::new("rvisor-unit-spawn-shutdown");
        let mut st = test_worker_state(30_000, 5_000);
        st.shutdown = true;
        let shared = make_test_shared(&tmp, st, Arc::new(LocalSnapshotBackend), None);
        let item = SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [0x55; 16],
            job_id: JobId::new(1, 5),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::ColdBoot { spec: BlobId::ZERO },
            mode: rvisor_protocol::SpawnMode::Clone,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
        };
        let mut guard = shared.state.lock().unwrap();
        let resolved = check_locked_fence_or_existing(
            &shared,
            &mut guard,
            LeaderTerm(1),
            LeaseTerm(1),
            Instant::now(),
            1_000,
            &item,
        )
        .unwrap();
        assert!(matches!(
            resolved,
            Some(ItemAdmission::Refuse(RefusalReason::Draining))
        ));
    }

    fn starting_entry(job_id: JobId, epoch: PlacementEpoch) -> ActiveSandboxEntry {
        ActiveSandboxEntry {
            record: ActiveSandboxRecord {
                job_id,
                request_id: [0x5A; 16],
                attempt: Attempt(1),
                epoch,
                worker_id: 1,
                limits: JobLimits {
                    cpu_millis: 100,
                    memory_mib: 64,
                },
                deadline_unix_ms: now_unix_ms() + 60_000,
                control_socket_path: PathBuf::from("/nonexistent/sock"),
                exit_journal_path: PathBuf::from("/nonexistent/exit"),
                runtime: JobRuntime::Rvisor,
                is_image_build: false,
                process_pid: 0,
                process_start_ticks: 0,
            },
            tenant_id: 1,
            control: Arc::new(SandboxControl::new()),
            console: None,
            is_checkpointable: true,
            has_gpu: false,
            gpu_vram_mib: 0,
        }
    }

    /// The job leaves the active table, its `Failed` exit enters the outbox and the exited
    /// table in the same journal write, and a terminate then answers `AlreadyExited`.
    fn assert_failure_recorded(shared: &WorkerShared, job_id: JobId) {
        let epoch = PlacementEpoch(1);
        {
            let state = shared.state.lock().unwrap();
            assert!(!state.sandboxes.contains_key(&job_id));
            assert_eq!(state.exited_sandboxes.get(&job_id), Some(&epoch));
            let exit = state.exit_outbox[&(job_id, Attempt(1), epoch)];
            assert_eq!(
                (exit.record.reason, exit.record.worker_id),
                (ExitReason::Failed, 1)
            );
            assert_eq!(exit.result, BlobId::ZERO);
        }
        let journaled = shared.journal.load().unwrap();
        assert!(
            journaled
                .exit_outbox
                .iter()
                .any(|r| r.record.job_id == job_id && r.record.reason == ExitReason::Failed),
            "the exit must be durable with the failure"
        );
        assert!(journaled.active_jobs.iter().all(|r| r.job_id != job_id));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let writer = FrameWriter::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
        let (mut peer, _) = listener.accept().unwrap();
        let req = TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch,
            grace_ms: 0,
        };
        handle_terminate_request(shared, &writer, 9, req, false).unwrap();
        match crate::wire::read_worker_frame(&mut peer).unwrap() {
            Some((_, WorkerMessage::TerminateResponse(resp))) => {
                assert_eq!(resp.status, TerminateStatus::AlreadyExited);
            }
            other => panic!("expected TerminateResponse, got {other:?}"),
        }
    }

    #[test]
    fn startup_failure_records_its_exit_in_one_journal_write() {
        let tmp = TestTempDir::new("rvisor-unit-startup-exit");
        let job_id = JobId::new(1, 77);
        let mut state = test_worker_state(30_000, 5_000);
        state
            .sandboxes
            .insert(job_id, starting_entry(job_id, PlacementEpoch(1)));
        let shared = make_test_shared(&tmp, state, Arc::new(LocalSnapshotBackend), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let writer = FrameWriter::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
        let (_peer, _) = listener.accept().unwrap();
        shared.record_startup_failure(
            &writer,
            5,
            job_id,
            [0x5A; 16],
            Attempt(1),
            PlacementEpoch(1),
            now_unix_ms() + 60_000,
            -10,
            "blob error".into(),
        );
        assert_failure_recorded(&shared, job_id);
    }

    #[test]
    fn supervisor_spawn_failure_rollback_records_its_exit() {
        let tmp = TestTempDir::new("rvisor-unit-rollback-exit");
        let job_id = JobId::new(1, 78);
        let mut state = test_worker_state(30_000, 5_000);
        let entry = starting_entry(job_id, PlacementEpoch(1));
        let control = Arc::clone(&entry.control);
        state.sandboxes.insert(job_id, entry);
        let shared = make_test_shared(&tmp, state, Arc::new(LocalSnapshotBackend), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let writer = FrameWriter::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
        let (mut peer, _) = listener.accept().unwrap();
        crate::supervisor::rollback_fresh_supervisor_spawn_failure(
            &shared,
            &control,
            &writer,
            5,
            job_id,
            [0x5A; 16],
            Attempt(1),
            PlacementEpoch(1),
            now_unix_ms() + 60_000,
            "thread spawn failed".into(),
        );
        assert!(matches!(
            crate::wire::read_worker_frame(&mut peer).unwrap(),
            Some((
                _,
                WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                    outcome: ReadyOutcome::Failed { .. },
                    ..
                })
            ))
        ));
        assert_failure_recorded(&shared, job_id);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn raise_nofile_soft_limit_restores_lowered_soft_to_hard() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worker::tests::raise_nofile_soft_limit_child",
                "--nocapture",
            ])
            .env("RVISOR_TEST_NOFILE_CHILD", "1")
            .output()
            .expect("spawn child test");
        assert!(
            output.status.success(),
            "child failed ({}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn raise_nofile_soft_limit_child() {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

        if std::env::var_os("RVISOR_TEST_NOFILE_CHILD").is_none() {
            return;
        }
        let initial = getrlimit(Resource::Nofile);
        let lowered_soft = match initial.maximum {
            Some(hard) => {
                if hard <= 64 {
                    // Hard limit is too small to lower safely; still verify helper doesn't panic.
                    raise_nofile_soft_limit_to_hard();
                    assert_eq!(getrlimit(Resource::Nofile).current, initial.maximum);
                    return;
                }
                hard.saturating_sub(1).max(64)
            }
            None => 4096,
        };
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(lowered_soft),
                maximum: initial.maximum,
            },
        )
        .expect("lower soft RLIMIT_NOFILE in child");
        assert_eq!(getrlimit(Resource::Nofile).current, Some(lowered_soft));

        raise_nofile_soft_limit_to_hard();
        let after = getrlimit(Resource::Nofile);
        assert_eq!(after.current, initial.maximum);
        assert_eq!(after.maximum, initial.maximum);
    }

    #[test]
    fn exited_console_cache_noisy_tenant_does_not_evict_quiet_tenant() {
        let mut cache = ExitedConsoleCache::new(4096);
        let epoch = PlacementEpoch(1);

        let make_console = |len: usize, fill: u8| {
            let c = Console::new();
            c.push_for_test(&vec![fill; len]);
            c
        };

        // Quiet tenant 1 exits one job holding 1024 bytes.
        let quiet_job = JobId::new(1, 1);
        cache.insert(quiet_job, epoch, 1, make_console(1024, b'q'));
        assert_eq!(cache.total_bytes, 1024);

        // Noisy tenant 2 churns 50 exited jobs of 1024 bytes each (50 KiB >> 4 KiB budget).
        for seq in 2..=51 {
            let noisy_job = JobId::new(1, seq);
            cache.insert(noisy_job, epoch, 2, make_console(1024, b'n'));
            assert!(
                cache.total_bytes <= 4096,
                "global budget exceeded at seq={seq}: {}",
                cache.total_bytes
            );
            assert!(
                cache.get(quiet_job, epoch).is_some(),
                "quiet tenant's exited console was evicted at seq={seq}"
            );
        }

        // Quiet tenant still has its full output; noisy tenant kept only its newest 3 jobs.
        let quiet = cache.get(quiet_job, epoch).expect("quiet job retained");
        assert_eq!(quiet.read(0, 2048), (0, vec![b'q'; 1024]));
        assert!(cache.get(JobId::new(1, 2), epoch).is_none());
        assert!(cache.get(JobId::new(1, 48), epoch).is_none());
        for seq in 49..=51 {
            assert!(
                cache.get(JobId::new(1, seq), epoch).is_some(),
                "expected newest noisy job {seq} to be retained"
            );
        }
        assert_eq!(cache.total_bytes, 4096);

        // Removing the quiet job cleans up its tenant accounting cleanly.
        cache.remove(quiet_job);
        assert!(cache.get(quiet_job, epoch).is_none());
        assert_eq!(cache.total_bytes, 3072);
        assert!(!cache.tenants.contains_key(&1));
    }

    #[test]
    fn exited_console_cache_equal_tenants_evict_globally_oldest() {
        let mut cache = ExitedConsoleCache::new(3072);
        let epoch = PlacementEpoch(1);

        let make_console = |len: usize| {
            let c = Console::new();
            c.push_for_test(&vec![b'x'; len]);
            c
        };

        // Four distinct tenants each insert one 1024-byte exited console under a 3072-byte cap.
        for tid in 1..=4u64 {
            cache.insert(JobId::new(1, tid), epoch, tid, make_console(1024));
        }
        assert_eq!(cache.total_bytes, 3072);
        assert!(cache.get(JobId::new(1, 1), epoch).is_none());
        for tid in 2..=4u64 {
            assert!(cache.get(JobId::new(1, tid), epoch).is_some());
        }
    }

    #[test]
    fn run_on_exit_committed_hooks_isolates_panics_and_preserves_lifo_order() {
        type ExitCall = (&'static str, JobId, u32, PlacementEpoch);

        let tmp = TestTempDir::new("rvisor-unit-hook-panic");
        let st = test_worker_state(30_000, 5_000);
        let calls: Arc<Mutex<Vec<ExitCall>>> = Arc::new(Mutex::new(Vec::new()));

        struct TrackingHook {
            name: &'static str,
            panic_on_exit: bool,
            calls: Arc<Mutex<Vec<ExitCall>>>,
        }
        impl JobLifecycleHook for TrackingHook {
            fn after_spawn(&self, _ctx: &JobSpawnContext) -> io::Result<()> {
                Ok(())
            }
            fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
                self.calls
                    .lock()
                    .unwrap()
                    .push((self.name, job_id, attempt, epoch));
                if self.panic_on_exit {
                    panic!("injected hook panic");
                }
            }
        }

        let mut shared = Arc::try_unwrap(make_test_shared(
            &tmp,
            st,
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared.job_lifecycle_hooks = vec![
            Arc::new(TrackingHook {
                name: "first",
                panic_on_exit: false,
                calls: Arc::clone(&calls),
            }),
            Arc::new(TrackingHook {
                name: "middle_panic",
                panic_on_exit: true,
                calls: Arc::clone(&calls),
            }),
            Arc::new(TrackingHook {
                name: "last",
                panic_on_exit: false,
                calls: Arc::clone(&calls),
            }),
        ];

        let job_id = JobId::new(4, 99);
        let epoch = PlacementEpoch(7);
        shared.run_on_exit_committed_hooks(job_id, 3, epoch);

        let recorded = calls.lock().unwrap();
        assert_eq!(
            *recorded,
            vec![
                ("last", job_id, 3, epoch),
                ("middle_panic", job_id, 3, epoch),
                ("first", job_id, 3, epoch),
            ]
        );
    }

    #[test]
    fn bare_runtime_passes_job_runtime_bare_to_after_spawn_and_commits_on_exit() {
        use rvisor_warden_control::WardenControlMessage;
        use std::net::TcpListener;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let tmp = TestTempDir::new("rvisor-unit-bare-hook");
        let st = test_worker_state(30_000, 5_000);
        let after_spawn_ctxs: Arc<Mutex<Vec<JobSpawnContext>>> = Arc::new(Mutex::new(Vec::new()));
        let exit_calls: Arc<Mutex<Vec<(JobId, u32, PlacementEpoch)>>> =
            Arc::new(Mutex::new(Vec::new()));

        struct BareCheckHook {
            after_spawn_ctxs: Arc<Mutex<Vec<JobSpawnContext>>>,
            exit_calls: Arc<Mutex<Vec<(JobId, u32, PlacementEpoch)>>>,
        }
        impl JobLifecycleHook for BareCheckHook {
            fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
                self.after_spawn_ctxs.lock().unwrap().push(*ctx);
                Ok(())
            }
            fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
                self.exit_calls
                    .lock()
                    .unwrap()
                    .push((job_id, attempt, epoch));
            }
        }

        let mut shared_inner = Arc::try_unwrap(make_test_shared(
            &tmp,
            st,
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared_inner.job_lifecycle_hooks = vec![Arc::new(BareCheckHook {
            after_spawn_ctxs: Arc::clone(&after_spawn_ctxs),
            exit_calls: Arc::clone(&exit_calls),
        })];
        let shared = Arc::new(shared_inner);

        let started_marker = tmp.0.join("bare-started");
        let stub_bin = tmp.0.join("fake-bare.sh");
        fs::write(
            &stub_bin,
            format!(
                "#!/bin/sh\ntouch \"{}\"\nexec sleep 10\n",
                started_marker.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&stub_bin).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&stub_bin, perms).unwrap();

        let job_id = JobId::new(2, 55);
        let attempt = Attempt(2);
        let epoch = PlacementEpoch(4);
        let (socket_path, exit_journal_path) = shared.sandbox_paths(job_id, attempt, epoch);
        let bare_job_dir = crate::bare::job_dir(&exit_journal_path);
        fs::create_dir_all(&bare_job_dir).unwrap();

        let sock_for_server = socket_path.clone();
        let fake_server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !started_marker.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let listener = UnixListener::bind(&sock_for_server).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = crate::wire::WardenFrameReader::new();
            let crate::wire::FrameRead::Frame(_, WardenControlMessage::StartColdBoot(s)) =
                reader.read_next(&mut stream).unwrap()
            else {
                panic!("expected StartColdBoot");
            };
            crate::wire::write_warden_frame_with_version(
                &mut stream,
                PROTOCOL_VERSION,
                &WardenControlMessage::Ready,
                1,
            )
            .unwrap();
            crate::wire::write_warden_frame_with_version(
                &mut stream,
                PROTOCOL_VERSION,
                &WardenControlMessage::Exited(ExitRecord {
                    record_version: rvisor_protocol::RECORD_VERSION,
                    job_id: s.job_id,
                    reason: ExitReason::Exited,
                    worker_id: s.worker_id,
                    epoch: s.epoch,
                    attempt: s.attempt,
                    exit_code: 0,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                }),
                2,
            )
            .unwrap();
        });

        let tcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_client = TcpStream::connect(tcp_listener.local_addr().unwrap()).unwrap();
        let (_tcp_server, _) = tcp_listener.accept().unwrap();
        let reply_writer = Arc::new(FrameWriter::with_protocol_version(
            tcp_client,
            PROTOCOL_VERSION,
        ));
        let control = Arc::new(SandboxControl::new_with_version(PROTOCOL_VERSION));

        let spec = crate::supervisor::FreshLaunchSpec {
            item: SpawnItem {
                gpu_count: 0,
                gpu_kind: rvisor_protocol::GpuKind::ANY,
                request_id: [0xAB; 16],
                job_id,
                attempt,
                epoch,
                source: SpawnSource::Bare { spec: BlobId::ZERO },
                mode: rvisor_protocol::SpawnMode::Clone,
                runtime: JobRuntime::Bare,
                limits: JobLimits {
                    cpu_millis: 500,
                    memory_mib: 64,
                },
                deadline_unix_ms: now_unix_ms() + 60_000,
                tenant_id: 77,
                environment_id: 0,
                mesh_ids: [0; 4],
            },
            worker_id: 1,
            warden_protocol_version: PROTOCOL_VERSION,
            max_warden_protocol_version: PROTOCOL_VERSION,
            socket_path,
            exit_journal_path,
            runtime: JobRuntime::Bare,
            warden_bin: stub_bin,
            job_dir: Some(bare_job_dir),
            inherit_warden_stdout: false,
            blob_dir: tmp.0.join("blobs"),
            correlation_id: 1,
            reply_writer,
            control,
            prestarted: None,
            console: None,
        };

        let handle = crate::supervisor::spawn_fresh_supervisor(Arc::clone(&shared), spec).unwrap();
        handle.join().unwrap();
        fake_server.join().unwrap();

        let ctxs = after_spawn_ctxs.lock().unwrap();
        assert_eq!(ctxs.len(), 1);
        assert_eq!(ctxs[0].job_id, job_id);
        assert_eq!(ctxs[0].attempt, attempt);
        assert_eq!(ctxs[0].epoch, epoch);
        assert_eq!(ctxs[0].runtime, JobRuntime::Bare);
        assert!(ctxs[0].pid > 0);
        assert!(!ctxs[0].is_prestarted_pool);

        let exits = exit_calls.lock().unwrap();
        assert_eq!(*exits, vec![(job_id, attempt.0, epoch)]);
    }

    fn vivid_item(job_id: JobId, source: SpawnSource) -> SpawnItem {
        SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [job_id.sequence as u8; 16],
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(2),
            source,
            mode: rvisor_protocol::SpawnMode::Clone,
            runtime: JobRuntime::Vivid,
            limits: JobLimits {
                cpu_millis: 500,
                memory_mib: 64,
            },
            deadline_unix_ms: now_unix_ms() + 60_000,
            tenant_id: 7,
            environment_id: 0,
            mesh_ids: [0; 4],
        }
    }

    /// A worker with `vivid` set, a control-plane writer, and the end its replies arrive on.
    fn vivid_test_worker(
        tmp: &TestTempDir,
        vivid: Option<Monitor>,
        hooks: Vec<Arc<dyn JobLifecycleHook>>,
    ) -> (Arc<WorkerShared>, Arc<FrameWriter>, TcpStream) {
        let mut inner = Arc::try_unwrap(make_test_shared(
            tmp,
            test_worker_state(30_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        inner.vivid = vivid;
        inner.job_lifecycle_hooks = hooks;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let writer = Arc::new(FrameWriter::with_protocol_version(client, PROTOCOL_VERSION));
        (Arc::new(inner), writer, server)
    }

    fn spawn_one(shared: &Arc<WorkerShared>, writer: &Arc<FrameWriter>, item: SpawnItem) {
        let batch = SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item],
        };
        handle_spawn_batch(shared, writer, 9, batch).unwrap();
    }

    #[test]
    fn cpu_only_start_skips_gpu_worker_binary_lookup() {
        let tmp = TestTempDir::new("cpu-no-gpu-binary");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let crate::CliAction::RunWorker(cfg) = crate::parse_args(
            "rvisor-worker",
            [
                "--control-plane",
                &addr,
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                tmp.0.join("blobs").to_str().unwrap(),
                "--journal-dir",
                tmp.0.join("journal").to_str().unwrap(),
                "--warden-bin",
                "/bin/false",
            ],
        )
        .unwrap() else {
            panic!("worker configuration")
        };
        listener.set_nonblocking(true).unwrap();
        thread::scope(|scope| {
            let worker = scope.spawn(|| run_with(cfg, || panic!("unexpected GPU binary lookup")));
            let bound = Duration::from_secs(5);
            let deadline = Instant::now() + bound;
            let mut cp = loop {
                match listener.accept() {
                    Ok((cp, _)) => break cp,
                    Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => panic!("worker connection: {e}"),
                }
            };
            cp.set_read_timeout(Some(bound)).unwrap();
            let (hdr, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
            let WorkerMessage::JoinRequest(join) = msg else {
                panic!("expected join")
            };
            assert_eq!(join.probe.gpu_count, 0);
            assert!(join.probe.gpu_classes.is_empty());
            crate::wire::write_worker_frame(
                &mut cp,
                &WorkerMessage::JoinResponse(rvisor_protocol::JoinResponse {
                    worker_id: 1,
                    lease_term: LeaseTerm(1),
                    lease_duration_ms: 30_000,
                    fence_margin_ms: 5_000,
                    telemetry_interval_ms: 60_000,
                    tunnel_key: [0; 32],
                    negotiated_protocol_version: PROTOCOL_VERSION,
                }),
                hdr.correlation_id,
            )
            .unwrap();
            drop(cp);
            worker.join().unwrap().unwrap();
        });
    }

    #[test]
    fn gpu_scrub_recovery_error_preserves_reattached_gpu_flags() {
        let tmp = TestTempDir::new("gpu-reattach");
        let groups = tmp.0.join("groups");
        let records = tmp.0.join("records");
        fs::create_dir_all(groups.join("gpuio-1-1")).unwrap();
        fs::create_dir(&records).unwrap();
        fs::write(records.join("broker-1-2.state"), "invalid").unwrap();
        let broker =
            GpuBrokerManager::new(GpuBrokerConfig::new(groups, records, "/bin/false", 1, 1));
        let mut state = test_worker_state(30_000, 5_000);
        let jobs = [1, 2, 3].map(|n| JobId::new(1, n));
        for job in jobs {
            state
                .sandboxes
                .insert(job, starting_entry(job, PlacementEpoch(1)));
        }
        assert!(reconcile_gpu_jobs(Some(&broker), &HashSet::from(jobs), &mut state).is_err());
        assert_eq!(
            jobs.map(|id| state.sandboxes[&id].has_gpu),
            [true, true, false]
        );
    }

    #[test]
    fn gpu_scrub_device_count_cannot_supply_missing_slot_keys() {
        let tmp = TestTempDir::new("gpu-count");
        let root = tmp.0.join("sysfs");
        let info = root.join("proc/driver/nvidia/gpus/0000:01:00.0");
        fs::create_dir_all(&info).unwrap();
        fs::write(
            root.join("proc/driver/nvidia/version"),
            "NVRM version: NVIDIA UNIX x86_64 580.105.08",
        )
        .unwrap();
        fs::write(
            info.join("information"),
            "Model: NVIDIA H100\nDevice Minor: 0\nBus Location: 0000:01:00.0\n",
        )
        .unwrap();
        let (hook, _) = open_host_gpu_cleanup(
            host_gpu_inventory(&root, &mut io::sink())
                .nvidia
                .unwrap()
                .assignable_slots(),
            Some(&root),
            true,
            tmp.0.join("marks"),
            None,
            Ok(HashSet::new()),
        )
        .unwrap();
        assert_eq!(hook.clean_slot_count(rvisor_protocol::GpuKind::ANY), 0);
        assert!(
            hook.acquire_clean_slots(JobId::new(1, 1), 1, rvisor_protocol::GpuKind::ANY)
                .is_err()
        );
    }

    #[test]
    fn gpu_scrub_a_card_that_gives_no_slot_is_named_once_and_the_others_serve() {
        use rvisor_warden_gpu::{inventory::parse_gpu_uuid, scrub::GpuSlotKey};

        let tmp = TestTempDir::new("gpu-card-error");
        let root = tmp.0.join("sysfs");
        let gpus = root.join("proc/driver/nvidia/gpus");
        fs::create_dir_all(&gpus).unwrap();
        fs::write(
            root.join("proc/driver/nvidia/version"),
            "NVRM version: NVIDIA UNIX x86_64 580.105.08",
        )
        .unwrap();
        let uuid = "GPU-11111111-2222-3333-4444-555555555555";
        let card = |minor: u32, rest: &str| {
            let bus = format!("0000:0{minor}:00.0");
            fs::create_dir(gpus.join(&bus)).unwrap();
            fs::write(
                gpus.join(&bus).join("information"),
                format!("Model: NVIDIA H100\nDevice Minor: {minor}\nBus Location: {bus}\n{rest}"),
            )
            .unwrap();
        };
        fs::create_dir_all(gpus.join("0000:00:00.0/information")).unwrap();
        let unreadable = fs::read_to_string(gpus.join("0000:00:00.0/information")).unwrap_err();
        card(1, &format!("GPU UUID: {uuid}\n"));
        card(2, "");
        card(3, "GPU UUID: GPU-????\n");
        card(4, "GPU Excluded: Yes\n");

        let mut log = Vec::new();
        let slots = host_gpu_inventory(&root, &mut log)
            .nvidia
            .unwrap()
            .assignable_slots();
        assert_eq!(
            slots,
            [GpuSlotKey::whole_gpu(1, parse_gpu_uuid(uuid).unwrap())]
        );
        let restart = "it serves no job until the worker is restarted";
        assert_eq!(
            String::from_utf8(log).unwrap(),
            format!(
                "rvisor-worker: GPU inventory: card 0000:00:00.0: {unreadable}; {restart}\n\
                 rvisor-worker: GPU inventory: card 0000:02:00.0: no usable `GPU UUID`; {restart}\n\
                 rvisor-worker: GPU inventory: card 0000:03:00.0: no usable `GPU UUID`; {restart}\n"
            )
        );

        // The scrub thread's read: the same slots, and no line unless the query fails.
        let mut log = Vec::new();
        assert_eq!(queried_gpu_slots(&root, &mut log), slots);
        assert!(log.is_empty());
        // A control node that cannot be opened for writing: the query runs, fails and is logged.
        if cfg!(target_os = "linux") {
            fs::create_dir_all(root.join("dev/nvidiactl")).unwrap();
            assert_eq!(queried_gpu_slots(&root, &mut log), slots);
            let log = String::from_utf8(log).unwrap();
            assert!(
                log.starts_with("rvisor-worker: GPU driver query: ")
                    && log.ends_with("; slots are those procfs alone gives\n")
                    && log.lines().count() == 1,
                "{log}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gpu_scrub_opener_logs_mixed_inventory_and_scrubs_healthy_card() {
        use rvisor_warden_gpu::{inventory::parse_gpu_uuid, scrub::GpuSlotKey};
        use std::os::unix::fs::PermissionsExt;

        let tmp = TestTempDir::new("gpu-opener-mixed-inv");
        let root = tmp.0.join("sysfs");
        let gpus = root.join("proc/driver/nvidia/gpus");
        fs::create_dir_all(&gpus).unwrap();
        fs::write(
            root.join("proc/driver/nvidia/version"),
            "NVRM version: NVIDIA UNIX x86_64 580.105.08",
        )
        .unwrap();
        let healthy_uuid = "GPU-22222222-3333-4444-5555-666666666666";
        // Card 0: unreadable information directory
        fs::create_dir_all(gpus.join("0000:00:00.0/information")).unwrap();
        // Card 1: healthy
        fs::create_dir(gpus.join("0000:01:00.0")).unwrap();
        fs::write(
            gpus.join("0000:01:00.0/information"),
            format!(
                "Model: NVIDIA H100\nDevice Minor: 1\nBus Location: 0000:01:00.0\nGPU UUID: {healthy_uuid}\n"
            ),
        )
        .unwrap();
        // Card 2: unusable UUID
        fs::create_dir(gpus.join("0000:02:00.0")).unwrap();
        fs::write(
            gpus.join("0000:02:00.0/information"),
            "Model: NVIDIA H100\nDevice Minor: 2\nBus Location: 0000:02:00.0\nGPU UUID: GPU-????\n",
        )
        .unwrap();

        let scrub_cmd = tmp.0.join("stub-scrub.sh");
        fs::write(
            &scrub_cmd,
            "#!/bin/sh\necho \"scrub: clean card=$1 covered_mib=1\"\n",
        )
        .unwrap();
        fs::set_permissions(&scrub_cmd, fs::Permissions::from_mode(0o755)).unwrap();

        let worker_bin = std::env::current_exe()
            .unwrap()
            .ancestors()
            .map(|dir| dir.join("rvisor-worker"))
            .find(|exe| exe.is_file())
            .expect("built rvisor-worker bundle");

        let mut log = Vec::new();
        let (hook, scrub_thread) = open_host_gpu_cleanup_from_root_with_log(
            &root,
            true,
            tmp.0.join("clean-marks"),
            Some(CommandGpuScrubber {
                worker_binary: worker_bin,
                command: scrub_cmd,
                timeout: Duration::from_secs(10),
                stop: Arc::new(AtomicBool::new(false)),
                uid: None,
                gid: None,
                temp_root: tmp.0.join("scrub-tmp"),
            }),
            Ok(HashSet::new()),
            &mut log,
        )
        .expect("open_host_gpu_cleanup_from_root_with_log");

        let expected_slot = GpuSlotKey::whole_gpu(1, parse_gpu_uuid(healthy_uuid).unwrap());
        let log_text = String::from_utf8(log).unwrap();
        assert!(
            log_text.contains("card 0000:00:00.0:"),
            "expected unreadable card warning in opener log: {log_text}"
        );
        assert!(
            log_text.contains("card 0000:02:00.0: no usable `GPU UUID`"),
            "expected bad-UUID card warning in opener log: {log_text}"
        );
        assert!(
            log_text.contains("rvisor-worker: GPU slots at start: 1 (")
                && log_text.contains(&format!("{expected_slot:?}")),
            "expected start slot list in opener log: {log_text}"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let leased = loop {
            if let Ok(slots) =
                hook.acquire_clean_slots(JobId::new(1, 77), 1, rvisor_protocol::GpuKind::ANY)
            {
                break slots;
            }
            assert!(
                Instant::now() < deadline,
                "healthy card was never scrubbed to Clean and leased"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(leased, vec![expected_slot]);
        drop(scrub_thread);

        // Also verify empty inventory logs `none found`.
        let empty_root = tmp.0.join("empty-sysfs");
        fs::create_dir_all(&empty_root).unwrap();
        let mut empty_log = Vec::new();
        let (_hook2, thread2) = open_host_gpu_cleanup_from_root_with_log(
            &empty_root,
            true,
            tmp.0.join("clean-marks-empty"),
            None,
            Ok(HashSet::new()),
            &mut empty_log,
        )
        .expect("open empty inventory");
        drop(thread2);
        let empty_text = String::from_utf8(empty_log).unwrap();
        assert!(
            empty_text.contains("rvisor-worker: GPU slots at start: none found"),
            "expected none-found start line: {empty_text}"
        );
    }

    #[test]
    fn gpu_scrub_inventory_error_reports_restart_once() {
        let tmp = TestTempDir::new("gpu-inventory-error");
        let version = tmp.0.join("proc/driver/nvidia/version");
        fs::create_dir_all(&version).unwrap();
        let error = fs::read_to_string(&version).unwrap_err();
        let open = |log: &mut Vec<u8>| {
            open_host_gpu_cleanup(
                host_gpu_inventory(&tmp.0, log)
                    .nvidia
                    .map(|nv| nv.assignable_slots())
                    .unwrap_or_default(),
                Some(&tmp.0),
                true,
                tmp.0.join("marks"),
                None,
                Ok(HashSet::new()),
            )
            .unwrap()
            .0
        };
        let mut log = Vec::new();
        let hook = open(&mut log);
        assert_eq!(
            String::from_utf8(log).unwrap(),
            format!(
                "rvisor-worker: GPU inventory: {error}; no GPU job is served until the worker is restarted\n"
            )
        );
        assert_eq!(hook.clean_slot_count(rvisor_protocol::GpuKind::ANY), 0);
        assert!(
            hook.acquire_clean_slots(JobId::new(1, 1), 1, rvisor_protocol::GpuKind::ANY)
                .is_err()
        );
        fs::remove_dir(version).unwrap();
        let mut log = Vec::new();
        assert_eq!(
            open(&mut log).clean_slot_count(rvisor_protocol::GpuKind::ANY),
            0
        );
        assert!(log.is_empty());
    }

    #[test]
    fn gpu_scrub_scanner_panic_refuses_gpu_item() {
        use crate::hooks::GpuScrubAdapter;
        use rvisor_warden_gpu::{
            nvidia::GpuUuid,
            scrub::{GpuScrubber, GpuSlotKey, MockGpuHealthChecker, ScrubError, ScrubReport},
        };
        struct PanicOnSecondCard;
        impl GpuScrubber for PanicOnSecondCard {
            fn scrub(&mut self, slot: &GpuSlotKey) -> Result<ScrubReport, ScrubError> {
                assert_eq!(slot.host_minor, 0, "injected scrub failure");
                Ok(ScrubReport::default())
            }
        }
        let tmp = TestTempDir::new("gpu-panic");
        let (mut shared, writer, mut replies) = vivid_test_worker(&tmp, None, vec![]);
        let inner = Arc::get_mut(&mut shared).unwrap();
        let slots = [0, 1]
            .map(|minor| GpuSlotKey::whole_gpu(minor, GpuUuid::from_bytes([minor as u8; 16])));
        let adapter = Arc::new(
            PersistedGpuScrubAdapter::open(
                slots,
                "boot",
                tmp.0.join("marks"),
                Box::new(PanicOnSecondCard),
                Box::new(MockGpuHealthChecker::new()),
            )
            .unwrap(),
        );
        assert!(adapter.scrub_slot(&slots[0]).unwrap().is_clean());
        let _thread = adapter
            .start_scrubbing(Arc::new(AtomicBool::new(false)), move || slots.to_vec())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while adapter.clean_slot_count(&|_| true) != 0 {
            assert!(
                Instant::now() < deadline,
                "scanner still reports the first clean slot"
            );
            thread::yield_now();
        }
        let job = JobId::new(1, 1);
        assert!(adapter.acquire_clean_slots(job, 1, &|_| true).is_err());
        inner.gpu_broker = Some(Arc::new(GpuBrokerManager::new(GpuBrokerConfig::new(
            tmp.0.join("cg"),
            tmp.0.join("state"),
            "/bin/false",
            1,
            1,
        ))));
        inner.hooks.gpu_cleanup = GpuCleanupHook::new(adapter);
        let mut item = vivid_item(job, VIVID_COLD_BOOT);
        item.runtime = JobRuntime::Rvisor;
        item.gpu_count = 1;
        spawn_one(&shared, &writer, item);
        let (_, reply) = read_worker_frame(&mut replies).unwrap().unwrap();
        assert!(
            matches!(reply,WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity))
        );
    }

    #[test]
    fn gpu_scrub_no_attempt_is_admitted_during_the_jobs_gpu_cleanup() {
        use rvisor_warden_gpu::{
            nvidia::GpuUuid,
            scrub::{GpuSlotKey, MockGpuHealthChecker, MockGpuScrubber},
        };
        let tmp = TestTempDir::new("gpu-pending");
        let (mut shared, writer, mut replies) = vivid_test_worker(&tmp, None, vec![]);
        let inner = Arc::get_mut(&mut shared).unwrap();
        let slot = GpuSlotKey::whole_gpu(0, GpuUuid::from_bytes([7; 16]));
        let adapter = Arc::new(
            PersistedGpuScrubAdapter::open(
                [slot],
                "boot",
                tmp.0.join("marks"),
                Box::new(MockGpuScrubber::new()),
                Box::new(MockGpuHealthChecker::new()),
            )
            .unwrap(),
        );
        assert!(adapter.scrub_slot(&slot).unwrap().is_clean());
        inner.gpu_broker = Some(Arc::new(GpuBrokerManager::new(GpuBrokerConfig::new(
            tmp.0.join("cg"),
            tmp.0.join("state"),
            "/bin/false",
            1,
            1,
        ))));
        inner.hooks.gpu_cleanup = GpuCleanupHook::new(adapter);
        let hook = &shared.hooks.gpu_cleanup;
        let job = JobId::new(1, 1);

        // Two cleanups of one job: it stays excluded until the last has ended.
        let cleanings = [hook.begin_cleanup(job), hook.begin_cleanup(job)];
        for cleaning in cleanings {
            assert_eq!(hook.clean_slot_count(rvisor_protocol::GpuKind::ANY), 1);
            let mut item = vivid_item(job, VIVID_COLD_BOOT);
            item.runtime = JobRuntime::Rvisor;
            item.gpu_count = 1;
            spawn_one(&shared, &writer, item);
            let (_, reply) = read_worker_frame(&mut replies).unwrap().unwrap();
            assert!(
                matches!(reply, WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity))
            );
            assert!(
                hook.acquire_clean_slots(job, 1, rvisor_protocol::GpuKind::ANY)
                    .is_err()
            );
            drop(cleaning);
        }
        assert!(!hook.cleanup_pending(job));
        // Another job was never held back, and this one may lease again.
        assert_eq!(
            hook.acquire_clean_slots(job, 1, rvisor_protocol::GpuKind::ANY)
                .unwrap(),
            [slot]
        );
    }

    /// The two paths that end a job mark its GPU cleanup as under way before they give up the
    /// job's entry, and until the cleanup has returned.
    #[test]
    fn gpu_scrub_both_job_endings_hold_admission_through_the_cleanup() {
        use crate::hooks::{GpuCleanupReport, GpuScrubAdapter};
        #[derive(Debug, Default)]
        struct Probe {
            hook: Mutex<Option<GpuCleanupHook>>,
            pending_during_cleanup: Mutex<Vec<bool>>,
        }
        impl GpuScrubAdapter for Probe {
            fn on_job_assign(&self, _: JobId, _: &[u32]) -> Result<(), String> {
                Ok(())
            }
            fn register_gpuio_broker(&self, _: JobId, _: PathBuf) {}
            fn on_job_cleanup(&self, job_id: JobId, _: GpuCleanupReason) -> GpuCleanupReport {
                let hook = self.hook.lock().unwrap().clone().unwrap();
                self.pending_during_cleanup
                    .lock()
                    .unwrap()
                    .push(hook.cleanup_pending(job_id));
                GpuCleanupReport {
                    job_id,
                    slots_marked_dirty: 0,
                    brokers_detached: 0,
                }
            }
            fn on_worker_drain(&self) -> usize {
                0
            }
        }
        let tmp = TestTempDir::new("gpu-pending-paths");
        let failed = JobId::new(1, 1);
        let exited = JobId::new(1, 2);
        let mut state = test_worker_state(30_000, 5_000);
        let entry = starting_entry(exited, PlacementEpoch(1));
        let control = Arc::clone(&entry.control);
        state.sandboxes.insert(exited, entry);
        state
            .sandboxes
            .insert(failed, starting_entry(failed, PlacementEpoch(1)));
        let mut shared = make_test_shared(&tmp, state, Arc::new(LocalSnapshotBackend), None);
        let probe = Arc::new(Probe::default());
        let hook = GpuCleanupHook::new(probe.clone());
        *probe.hook.lock().unwrap() = Some(hook.clone());
        Arc::get_mut(&mut shared).unwrap().hooks.gpu_cleanup = hook.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let writer = FrameWriter::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
        let (_peer, _) = listener.accept().unwrap();

        shared.record_startup_failure(
            &writer,
            5,
            failed,
            [0x5A; 16],
            Attempt(1),
            PlacementEpoch(1),
            now_unix_ms() + 60_000,
            -10,
            "no card".into(),
        );
        shared.record_sandbox_exit(
            &control,
            ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id: exited,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: now_unix_ms(),
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            &tmp.0.join("exited.sock"),
            &tmp.0.join("exited.journal"),
        );
        assert_eq!(*probe.pending_during_cleanup.lock().unwrap(), [true, true]);
        assert!(!hook.cleanup_pending(failed) && !hook.cleanup_pending(exited));
    }

    const VIVID_COLD_BOOT: SpawnSource = SpawnSource::ColdBoot { spec: BlobId::ZERO };

    /// What the stand-in monitor does with its start.
    #[derive(Clone, Copy, PartialEq)]
    enum MonitorStart {
        Ready,
        Refused,
        /// Keeps answering lease renewals and never says `Ready`.
        AnswersRenewalsOnly,
    }

    fn exercise_vivid_launch(
        source: SpawnSource,
        monitor: MonitorStart,
        on_ready: impl FnOnce(&WorkerShared, SpawnItem, rvisor_warden_control::WardenControlMessage),
    ) -> JournalData {
        use rvisor_warden_control::{ExitJournal, WardenControlMessage};
        use std::os::unix::net::UnixListener;

        struct Seen(Arc<Mutex<Vec<JobRuntime>>>);
        impl JobLifecycleHook for Seen {
            fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
                self.0.lock().unwrap().push(ctx.runtime);
                Ok(())
            }
            fn on_exit_committed(&self, _: JobId, _: u32, _: PlacementEpoch) {}
        }

        let tmp = TestTempDir::new("rvisor-unit-vivid-launch");
        let monitor_bin = tmp.0.join("monitor");
        crate::vivid::write_script(
            &monitor_bin,
            r#"printf '%s\n' "$@" > "$2/argv.tmp" && mv "$2/argv.tmp" "$2/argv"
exec sleep 20"#,
        );
        let runtimes = Arc::new(Mutex::new(Vec::new()));
        let (mut shared, writer, mut replies) = vivid_test_worker(
            &tmp,
            Some(Monitor::new(
                VividConfig {
                    monitor_bin,
                    cache_dir: None,
                    initrd: None,
                    upper_mib: 1024,
                    monitor_args: vec!["--kernel=/boot/vmlinux".into()],
                },
                crate::vivid::VividCaps::PLAIN,
            )),
            vec![Arc::new(Seen(Arc::clone(&runtimes)))],
        );

        Arc::get_mut(&mut shared).unwrap().net =
            Some(WorkerNet::start(&crate::net::NetConfig::default(), 1, 0, [0; 32]).unwrap());
        let job_id = JobId::new(3, 41);
        let mut item = vivid_item(job_id, source);
        if monitor == MonitorStart::AnswersRenewalsOnly {
            // Generous budget so admission and monitor launch do not consume it on a busy host;
            // the test itself waits for the deadline and verifies a post-deadline ack (#2211).
            item.deadline_unix_ms = now_unix_ms() + 1_200;
        }
        let (socket, journal) = shared.sandbox_paths(job_id, item.attempt, item.epoch);
        let dir = bare::job_dir(&journal);
        thread::scope(|scope| {
            if let Some(handle) =
                process_single_spawn_item(&shared, &writer, 9, LeaderTerm(1), LeaseTerm(1), item)
                    .unwrap()
            {
                scope.spawn(move || handle.join().unwrap());
            }
            let mut reply = || {
                read_worker_frame(&mut replies)
                    .unwrap()
                    .expect("worker reply")
                    .1
            };
            assert!(
                matches!(reply(), WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted)
            );

            let deadline = Instant::now() + Duration::from_secs(5);
            while !dir.join("argv").exists() {
                assert!(Instant::now() < deadline, "monitor did not publish argv");
                thread::sleep(Duration::from_millis(5));
            }
            let args: Vec<_> = fs::read_to_string(dir.join("argv"))
                .unwrap()
                .lines()
                .map(PathBuf::from)
                .collect();
            assert_eq!(
                args,
                [
                    Path::new("--job-dir"),
                    &dir,
                    Path::new("--control-socket"),
                    &socket,
                    Path::new("--exit-journal"),
                    &journal,
                    Path::new("--kernel=/boot/vmlinux"),
                ]
            );
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => panic!("accept monitor connection: {e}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let crate::wire::FrameRead::Frame(_, start) = crate::wire::WardenFrameReader::new()
                .read_next(&mut stream)
                .unwrap()
            else {
                panic!("missing start frame")
            };
            let mut try_send = |msg, seq| {
                crate::wire::write_warden_frame_with_version(
                    &mut stream,
                    DEFAULT_FRAME_VERSION,
                    &msg,
                    seq,
                )
            };
            if monitor == MonitorStart::AnswersRenewalsOnly {
                // Renewal answers keep arriving past the create deadline with no short give-up.
                // Verify both that the budget was not spent before admission and that the worker
                // processed an acknowledgement after the deadline while still failing on it (#2211).
                let control = Arc::clone(
                    &shared
                        .state
                        .lock()
                        .unwrap()
                        .sandboxes
                        .get(&job_id)
                        .expect("admitted sandbox entry")
                        .control,
                );
                let failed = AtomicBool::new(false);
                let gave_up = AtomicBool::new(false);
                let sent_before_deadline = AtomicU64::new(0);
                thread::scope(|acks| {
                    acks.spawn(|| {
                        let safety_cap = Instant::now() + Duration::from_secs(30);
                        let mut sent = 0u64;
                        // Send acknowledgements until shortly before the deadline so `sent > 0`
                        // proves the launch reached the wait loop well before the deadline.
                        while !failed.load(Ordering::Acquire)
                            && now_unix_ms() + 6 < item.deadline_unix_ms
                        {
                            if try_send(WardenControlMessage::RenewLeaseAck, 1).is_ok() {
                                sent += 1;
                            }
                            thread::sleep(Duration::from_millis(4));
                        }
                        // Send one final pre-deadline ack around `deadline - 4 ms` and wait for
                        // the worker to process every pre-deadline ack so it re-enters `read_once`
                        // right before `deadline` (20 ms timeout cannot expire until ~`deadline + 16 ms`).
                        if !failed.load(Ordering::Acquire)
                            && now_unix_ms() < item.deadline_unix_ms
                            && try_send(WardenControlMessage::RenewLeaseAck, 1).is_ok()
                        {
                            sent += 1;
                        }
                        let wait_ack = Instant::now() + Duration::from_millis(50);
                        while control.renew_acks() < sent && Instant::now() < wait_ack {
                            thread::sleep(Duration::from_millis(1));
                        }
                        sent_before_deadline.store(sent, Ordering::Release);
                        // Cross the deadline well inside the 20 ms poll window, then keep sending
                        // renewals until the worker fails so a post-deadline ack is processed.
                        while !failed.load(Ordering::Acquire)
                            && now_unix_ms() < item.deadline_unix_ms + 2
                        {
                            thread::sleep(Duration::from_millis(1));
                        }
                        while !failed.load(Ordering::Acquire) {
                            if Instant::now() >= safety_cap {
                                gave_up.store(true, Ordering::Release);
                                break;
                            }
                            if try_send(WardenControlMessage::RenewLeaseAck, 1).is_err() {
                                break;
                            }
                            thread::sleep(Duration::from_millis(2));
                        }
                    });
                    let event = reply();
                    failed.store(true, Ordering::Release);
                    assert!(
                        matches!(&event, WorkerMessage::SpawnReadyEvent(ev)
                            if matches!(&ev.outcome, ReadyOutcome::Failed { message, .. } if message.contains("create deadline"))),
                        "{event:?}"
                    );
                });
                assert!(
                    !gave_up.load(Ordering::Acquire),
                    "the launch outlived its create deadline while renewals were answered"
                );
                let before = sent_before_deadline.load(Ordering::Acquire);
                let total = control.renew_acks();
                assert!(
                    before > 0,
                    "stand-in must deliver at least one renewal ack before the create deadline"
                );
                assert!(
                    total > before,
                    "worker must have processed a renewal ack after the create deadline (sent_before={before}, total={total})"
                );
                return;
            }
            let mut send = |msg, seq| try_send(msg, seq).unwrap();
            let record = ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id,
                worker_id: 1,
                attempt: item.attempt,
                epoch: item.epoch,
                reason: ExitReason::Exited,
                exit_code: 42,
                exited_at_unix_ms: now_unix_ms(),
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            if monitor == MonitorStart::Refused {
                ExitJournal::write_atomic(&journal, &record).unwrap();
                send(
                    WardenControlMessage::Error {
                        code: -95,
                        message: "start refused".into(),
                    },
                    1,
                );
                assert!(matches!(reply(), WorkerMessage::SpawnReadyEvent(ev)
                    if matches!(&ev.outcome, ReadyOutcome::Failed { code: -95, message } if message == "start refused")));
            } else {
                send(WardenControlMessage::Ready, 1);
                assert!(matches!(reply(), WorkerMessage::SpawnReadyEvent(ev)
                    if matches!(ev.outcome, ReadyOutcome::Ready { .. })));
                assert_eq!(*runtimes.lock().unwrap(), [JobRuntime::Vivid]);
                on_ready(&shared, item, start);
                ExitJournal::write_atomic(&journal, &record).unwrap();
                send(WardenControlMessage::Exited(record), 2);
            }
        });
        assert!(!dir.exists(), "job directory survived");
        assert!(!socket.exists(), "socket survived");
        assert!(!journal.exists(), "exit journal survived");
        shared.journal.load().unwrap()
    }

    #[test]
    fn a_vivid_job_starts_under_the_monitor_and_leaves_nothing_behind() {
        exercise_vivid_launch(VIVID_COLD_BOOT, MonitorStart::Ready, |shared, item, _| {
            assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
            let state = shared.state.lock().unwrap();
            let entry = &state.sandboxes[&item.job_id];
            assert_eq!(entry.record.runtime, JobRuntime::Vivid);
            assert!(!entry.is_checkpointable && !entry.has_gpu && entry.console.is_none());
        });
    }

    #[test]
    fn vivid_cold_boot_carries_the_remaining_fenced_lease() {
        exercise_vivid_launch(
            VIVID_COLD_BOOT,
            MonitorStart::Ready,
            |shared, item, start| {
                let rvisor_warden_control::WardenControlMessage::StartColdBoot(start) = start
                else {
                    panic!("expected StartColdBoot")
                };
                assert_eq!(
                    (start.job_id, start.attempt, start.epoch, start.spec_blob),
                    (item.job_id, item.attempt, item.epoch, BlobId::ZERO)
                );
                let remaining = shared.remaining_fenced_lease_ms();
                assert!(remaining > 0 && (remaining..=25_000).contains(&start.lease_deadline_ms));
            },
        );
    }

    #[test]
    fn vivid_manifest_start_carries_the_manifest_spec_and_mode() {
        let manifest = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [7; 32]);
        let spec = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [8; 32]);
        exercise_vivid_launch(
            SpawnSource::Manifest { manifest, spec },
            MonitorStart::Ready,
            |_, item, start| {
                let rvisor_warden_control::WardenControlMessage::StartFromManifest(start) = start
                else {
                    panic!("expected StartFromManifest")
                };
                assert_eq!(
                    (start.job_id, start.manifest, start.spec_blob, start.mode),
                    (item.job_id, manifest, spec, item.mode)
                );
            },
        );
    }

    #[test]
    fn vivid_exposure_terminates_a_fresh_job() {
        exercise_vivid_launch(VIVID_COLD_BOOT, MonitorStart::Ready, |shared, item, _| {
            assert_eq!(
                shared
                    .state
                    .lock()
                    .unwrap()
                    .exposure
                    .job_preemption_outcome(item.job_id),
                Some(PreemptionOutcome::Terminate)
            );
        });
    }

    #[test]
    fn vivid_failed_start_reports_the_refusal_and_cleans_up() {
        let data = exercise_vivid_launch(
            VIVID_COLD_BOOT,
            MonitorStart::Refused,
            |_, _, _| unreachable!(),
        );
        assert!(data.active_jobs.is_empty());
        assert_eq!(data.completed_requests[0].outcome, CompletedOutcome::Failed);
    }

    #[test]
    fn a_monitor_that_answers_renewals_is_not_ready_after_the_create_deadline() {
        let data = exercise_vivid_launch(
            VIVID_COLD_BOOT,
            MonitorStart::AnswersRenewalsOnly,
            |_, _, _| unreachable!(),
        );
        assert!(data.active_jobs.is_empty());
    }

    #[test]
    fn vivid_committed_exit_removes_the_monitor_journal() {
        let data = exercise_vivid_launch(VIVID_COLD_BOOT, MonitorStart::Ready, |_, _, _| {});
        assert!(data.active_jobs.is_empty());
        assert_eq!(data.exit_outbox.len(), 1);
        assert_eq!(data.exit_outbox[0].record.exit_code, 42);
    }

    /// Without a monitor a Vivid item is not run here; with one, only a sandbox's sources
    /// go with the runtime.
    #[test]
    fn a_vivid_item_needs_a_monitor_and_a_sandbox_source() {
        let tmp = TestTempDir::new("rvisor-unit-vivid-refuse");
        let monitor = VividConfig {
            monitor_bin: tmp.0.join("never-started"),
            cache_dir: None,
            initrd: None,
            upper_mib: 1024,
            monitor_args: Vec::new(),
        };
        let spec = BlobId::ZERO;
        for (n, (vivid, source, reason)) in [
            (
                None,
                SpawnSource::ColdBoot { spec },
                RefusalReason::UnsupportedBuild,
            ),
            (
                Some(monitor.clone()),
                SpawnSource::ImageBuild { spec },
                RefusalReason::InvalidSpec,
            ),
            (
                Some(monitor),
                SpawnSource::Bare { spec },
                RefusalReason::InvalidSpec,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let (shared, writer, mut replies) = vivid_test_worker(
                &tmp,
                vivid.map(|c| Monitor::new(c, crate::vivid::VividCaps::PLAIN)),
                Vec::new(),
            );
            spawn_one(
                &shared,
                &writer,
                vivid_item(JobId::new(3, 50 + n as u64), source),
            );
            let reply = read_worker_frame(&mut replies).unwrap().expect("a reply").1;
            assert!(
                matches!(
                    &reply,
                    WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(reason)
                ),
                "{source:?}: {reply:?}"
            );
            assert!(shared.state.lock().unwrap().sandboxes.is_empty());
        }
    }

    #[cfg(target_os = "linux")]
    mod vivid_images {
        use super::*;
        use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore, hex_encode};
        use rvisor_warden_control::WardenControlMessage;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        const WAIT: Duration = Duration::from_secs(5);

        struct Worker {
            shared: Arc<WorkerShared>,
            store: LocalDirStore,
            writer: Arc<FrameWriter>,
            replies: TcpStream,
            supervisors: Vec<JoinHandle<()>>,
        }

        /// The probe words of a monitor that runs image jobs.
        const IMAGES: &str = "overlay=1 agent=1";

        fn config(tmp: &TestTempDir) -> VividConfig {
            let initrd = tmp.0.join("initrd.cpio");
            fs::write(&initrd, b"test cpio").unwrap();
            VividConfig {
                monitor_bin: tmp.0.join("monitor"),
                monitor_args: vec!["--kernel=test".into()],
                initrd: Some(initrd),
                cache_dir: Some(tmp.0.join("cache")),
                upper_mib: 4,
            }
        }

        impl Worker {
            /// `probe` is what the monitor's probe line says after `kvm=1 userfaultfd=1`.
            fn new(tmp: &TestTempDir, config: VividConfig, probe: &str) -> Self {
                let peer = tmp.0.join("peer");
                if !peer.exists() {
                    std::os::unix::fs::symlink(env::current_exe().unwrap(), peer).unwrap();
                }
                let script = r#"if [ "$1" = --probe ]; then echo 'kvm=1 userfaultfd=1 PROBE'; exit; fi
touch "$2.started"
printf '%s\n' "$@" > "$2/argv"
export RVISOR_TEST_VIVID_SOCKET="$4" RVISOR_TEST_VIVID_DIR="$2"
exec "${0%/*}/peer" --exact worker::tests::vivid_images::vivid_image_monitor_peer"#;
                crate::vivid::write_script(&config.monitor_bin, &script.replace("PROBE", probe));
                for tool in ["mke2fs", "debugfs"] {
                    crate::vivid::write_script(&tmp.0.join(tool), "exit 0");
                }
                let mut host = crate::probe::probe_host(&crate::probe::ProbeOptions {
                    reclaimable: false,
                    reclaim_notice_ms: 0,
                    warden_bin: tmp.0.join("absent"),
                });
                host.has_kvm = true;
                let monitor =
                    crate::vivid::advertise(Some(config), &mut host, std::slice::from_ref(&tmp.0))
                        .unwrap();
                let (shared, writer, replies) = vivid_test_worker(tmp, Some(monitor), Vec::new());
                let store = LocalDirStore::open(&shared.blob_dir).unwrap();
                Self {
                    shared,
                    store,
                    writer,
                    replies,
                    supervisors: Vec::new(),
                }
            }

            fn image(&self, data: &[u8]) -> (BlobId, SpawnSource) {
                let image = rvisor_image::ingest_single_binary(
                    &self.store,
                    "/bin/app",
                    data,
                    Default::default(),
                    &Default::default(),
                )
                .unwrap()
                .image_id;
                let spec = self
                    .store
                    .put_cold_boot_spec(&ColdBootSpec {
                        image,
                        argv: vec![],
                        env: vec![],
                        tty: false,
                        options: Default::default(),
                    })
                    .unwrap()
                    .0;
                (image, SpawnSource::ColdBoot { spec })
            }

            fn reply(&mut self) -> WorkerMessage {
                read_worker_frame(&mut self.replies).unwrap().unwrap().1
            }

            fn start(&mut self, item: SpawnItem) -> PathBuf {
                self.try_start(item).expect("admitted")
            }

            /// The job's directory, or `None` for an item the worker refused.
            fn try_start(&mut self, item: SpawnItem) -> Option<PathBuf> {
                let (_, journal) = self
                    .shared
                    .sandbox_paths(item.job_id, item.attempt, item.epoch);
                let thread = process_single_spawn_item(
                    &self.shared,
                    &self.writer,
                    1,
                    LeaderTerm(1),
                    LeaseTerm(1),
                    item,
                )
                .unwrap();
                assert!(
                    matches!(self.reply(), WorkerMessage::SpawnAdmitReply(r) if r.job_id == item.job_id && (r.decision == AdmitDecision::Admitted) == thread.is_some())
                );
                self.supervisors.push(thread?);
                Some(bare::job_dir(&journal))
            }

            fn ready(&mut self, items: &[SpawnItem]) {
                let mut pending: HashSet<_> = items.iter().map(|i| i.job_id).collect();
                while !pending.is_empty() {
                    let reply = self.reply();
                    assert!(
                        matches!(&reply, WorkerMessage::SpawnReadyEvent(e) if matches!(e.outcome, ReadyOutcome::Ready { .. }) && pending.remove(&e.job_id)),
                        "{reply:?}"
                    );
                }
            }

            fn failed(&mut self, dir: &Path, why: &str) -> String {
                let reply = self.reply();
                let WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                    outcome: ReadyOutcome::Failed { message, .. },
                    ..
                }) = reply
                else {
                    panic!("{reply:?}")
                };
                assert!(message.contains(why), "{message}");
                assert!(!dir.with_extension("d.started").exists(), "monitor started");
                assert!(!dir.exists(), "failed job directory survived");
                message
            }

            fn terminate(&mut self, item: SpawnItem) {
                handle_terminate_request(
                    &self.shared,
                    &self.writer,
                    1,
                    TerminateRequest {
                        leader_term: LeaderTerm(1),
                        lease_term: LeaseTerm(1),
                        job_id: item.job_id,
                        epoch: item.epoch,
                        grace_ms: 0,
                    },
                    false,
                )
                .unwrap();
                assert!(
                    matches!(self.reply(), WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
                );
            }
        }

        impl Drop for Worker {
            fn drop(&mut self) {
                for entry in self.shared.state.lock().unwrap().sandboxes.values() {
                    entry.control.mark_force_fence_killed();
                }
                let deadline = Instant::now() + Duration::from_secs(20);
                for handle in self.supervisors.drain(..) {
                    while !handle.is_finished() && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(5));
                    }
                    if handle.is_finished() {
                        let _ = handle.join();
                    } else if !thread::panicking() {
                        panic!("supervisor did not stop")
                    }
                }
            }
        }

        fn item(seq: u64, source: SpawnSource) -> SpawnItem {
            vivid_item(JobId::new(3, seq), source)
        }

        fn cached(tmp: &TestTempDir, image: BlobId) -> PathBuf {
            tmp.0.join("cache").join(format!(
                "{}.erofs",
                hex_encode(&rvisor_image::root_lower_key(&image))
            ))
        }

        fn assert_args(
            worker: &Worker,
            item: SpawnItem,
            dir: &Path,
            cpio: Option<&Path>,
            operator_args: &[&str],
        ) {
            let (socket, journal) =
                worker
                    .shared
                    .sandbox_paths(item.job_id, item.attempt, item.epoch);
            let mut want: Vec<PathBuf> = vec![
                "--job-dir".into(),
                dir.into(),
                "--control-socket".into(),
                socket,
                "--exit-journal".into(),
                journal,
            ];
            if let Some(cpio) = cpio {
                want.extend([
                    "--initrd".into(),
                    cpio.into(),
                    "--lower-disk".into(),
                    dir.join("lower.erofs"),
                    "--upper-disk".into(),
                    dir.join("upper.ext4"),
                    "--agent".into(),
                ]);
            }
            want.extend(operator_args.iter().map(PathBuf::from));
            assert_eq!(
                fs::read_to_string(dir.join("argv"))
                    .unwrap()
                    .lines()
                    .map(PathBuf::from)
                    .collect::<Vec<_>>(),
                want
            );
        }

        fn wait_for(mut condition: impl FnMut() -> bool) {
            let deadline = Instant::now() + WAIT;
            while !condition() {
                assert!(Instant::now() < deadline, "wait expired");
                thread::sleep(Duration::from_millis(5));
            }
        }

        #[test]
        fn vivid_image_monitor_peer() {
            use std::os::unix::net::UnixListener;
            let Some(sock) = env::var_os("RVISOR_TEST_VIVID_SOCKET") else {
                return;
            };
            let dir = PathBuf::from(env::var_os("RVISOR_TEST_VIVID_DIR").unwrap());
            let lower = dir.join("lower.erofs");
            if lower.exists() {
                // Whether mode 0444 refuses this process a write is the host's to say: a file
                // of this process's own with that mode tells.
                let own = dir.join("mode-probe");
                let write = |path: &Path| fs::OpenOptions::new().write(true).open(path);
                fs::write(&own, b"").unwrap();
                fs::set_permissions(&own, fs::Permissions::from_mode(0o444)).unwrap();
                if write(&own).is_err() {
                    assert_eq!(
                        write(&lower).unwrap_err().kind(),
                        ErrorKind::PermissionDenied
                    );
                }
                fs::remove_file(own).unwrap();
            }
            let listener = UnixListener::bind(sock).unwrap();
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + WAIT;
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            stream.set_read_timeout(Some(WAIT)).unwrap();
            stream.set_write_timeout(Some(WAIT)).unwrap();
            let start = crate::wire::WardenFrameReader::new()
                .read_next(&mut stream)
                .unwrap();
            assert!(matches!(
                start,
                crate::wire::FrameRead::Frame(_, WardenControlMessage::StartColdBoot(_))
            ));
            crate::wire::write_warden_frame(&mut stream, &WardenControlMessage::Ready, 1).unwrap();
            let exit = dir.join("exit");
            let until = Instant::now() + Duration::from_secs(15);
            while Instant::now() < until {
                if exit.exists() {
                    stream.write_all(&fs::read(exit).unwrap()).unwrap();
                    return;
                }
                // An exec comes on a connection of its own; answer it as a monitor with an
                // agent would, with the command line for output.
                if let Ok((mut conn, _)) = listener.accept() {
                    use crate::wire::{FrameRead, write_warden_frame_with_version as write};
                    use rvisor_protocol::{PROTOCOL_VERSION, WardenExecResult};
                    conn.set_nonblocking(false).unwrap();
                    conn.set_read_timeout(Some(WAIT)).unwrap();
                    let mut reader = crate::wire::WardenFrameReader::new();
                    let hello = reader.read_next(&mut conn).unwrap();
                    assert!(matches!(
                        hello,
                        FrameRead::Frame(_, WardenControlMessage::Hello { .. })
                    ));
                    let ack = WardenControlMessage::HelloAck {
                        negotiated_protocol_version: PROTOCOL_VERSION,
                    };
                    write(&mut conn, PROTOCOL_VERSION, &ack, 1).unwrap();
                    let FrameRead::Frame(_, WardenControlMessage::Exec(exec)) =
                        reader.read_next(&mut conn).unwrap()
                    else {
                        panic!("not an exec")
                    };
                    let result = WardenControlMessage::ExecResult(WardenExecResult::Exited {
                        exit_code: 7,
                        stdout: exec.argv.join(" ").into_bytes(),
                        stderr: Vec::new(),
                    });
                    write(&mut conn, PROTOCOL_VERSION, &result, 2).unwrap();
                }
                thread::sleep(Duration::from_millis(5));
            }
        }

        #[test]
        fn vivid_image_jobs_share_only_the_lower_through_exit_and_terminate() {
            let tmp = TestTempDir::new("vi-share");
            let mut cfg = config(&tmp);
            let operator = [
                "--kernel=test",
                "--initrd=operator.cpio",
                "--lower-disk=operator",
            ];
            cfg.monitor_args = operator.map(String::from).to_vec();
            let mut w = Worker::new(&tmp, cfg.clone(), IMAGES);
            let (image, source) = w.image(b"first");
            let cache = cached(&tmp, image);
            let a = item(1, source);
            let ad = w.start(a);
            w.ready(&[a]);
            let before = cache.metadata().unwrap();
            w.store.delete(&image, None).unwrap();
            let b = item(2, source);
            let bd = w.start(b);
            w.ready(&[b]);
            for (job, dir) in [(a, &ad), (b, &bd)] {
                assert_args(&w, job, dir, cfg.initrd.as_deref(), &operator);
                let lower = dir.join("lower.erofs").metadata().unwrap();
                assert_eq!(lower.ino(), before.ino());
                assert_eq!(lower.permissions().mode() & 0o777, 0o444);
                assert_eq!(dir.join("upper.ext4").metadata().unwrap().len(), 4 << 20);
            }
            assert_eq!(
                before.modified().unwrap(),
                cache.metadata().unwrap().modified().unwrap()
            );
            assert_ne!(
                ad.join("upper.ext4").metadata().unwrap().ino(),
                bd.join("upper.ext4").metadata().unwrap().ino()
            );
            let rec = ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id: a.job_id,
                worker_id: 1,
                attempt: a.attempt,
                epoch: a.epoch,
                reason: ExitReason::Exited,
                exit_code: 42,
                exited_at_unix_ms: now_unix_ms(),
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            fs::write(
                ad.join("exit.tmp"),
                WardenControlMessage::Exited(rec).encode_frame(2).unwrap(),
            )
            .unwrap();
            fs::rename(ad.join("exit.tmp"), ad.join("exit")).unwrap();
            wait_for(|| !ad.exists());
            assert!(bd.join("upper.ext4").is_file());
            w.terminate(b);
            wait_for(|| !bd.exists());
            assert_eq!(cache.metadata().unwrap().ino(), before.ino());
            assert_eq!(cache.metadata().unwrap().nlink(), 1);
        }

        fn hold_build(tmp: &TestTempDir, image: BlobId) -> File {
            let path = cached(tmp, image).with_extension("lock");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let lock = File::create_new(path).unwrap();
            lock.try_lock().unwrap();
            lock
        }

        #[test]
        fn vivid_image_builds_once_while_a_different_image_can_start() {
            let tmp = TestTempDir::new("vi-build");
            let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
            let (image, source) = w.image(b"one");
            let (other, different) = w.image(b"two");
            let (a, b, c) = (item(1, source), item(2, source), item(3, different));
            let lock = hold_build(&tmp, image);
            let ad = w.start(a);
            let bd = w.start(b);
            let cd = w.start(c);
            w.ready(&[c]);
            assert!(!cached(&tmp, image).exists());
            drop(lock);
            w.ready(&[a, b]);
            let inode = cached(&tmp, image).metadata().unwrap().ino();
            for dir in [ad, bd] {
                assert_eq!(dir.join("lower.erofs").metadata().unwrap().ino(), inode);
            }
            assert_eq!(
                cd.join("lower.erofs").metadata().unwrap().ino(),
                cached(&tmp, other).metadata().unwrap().ino()
            );
            assert_ne!(inode, cached(&tmp, other).metadata().unwrap().ino());
        }

        #[test]
        fn vivid_job_directory_name_in_use_fails_the_start_and_is_left() {
            for link in [true, false] {
                let tmp = TestTempDir::new("vi-occupied");
                let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
                let (_, source) = w.image(b"app");
                let job = item(1, source);
                let (_, journal) = w.shared.sandbox_paths(job.job_id, job.attempt, job.epoch);
                let dir = bare::job_dir(&journal);
                let held = if link {
                    tmp.0.join("elsewhere")
                } else {
                    dir.clone()
                };
                fs::create_dir(&held).unwrap();
                fs::write(held.join("upper.ext4"), b"kept").unwrap();
                if link {
                    std::os::unix::fs::symlink(&held, &dir).unwrap();
                }
                w.start(job);
                let reply = w.reply();
                let WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                    outcome: ReadyOutcome::Failed { message, .. },
                    ..
                }) = reply
                else {
                    panic!("{reply:?}")
                };
                assert!(
                    message.contains(&format!("job directory {}: File exists", dir.display())),
                    "{message}"
                );
                assert_eq!(dir.symlink_metadata().unwrap().is_symlink(), link);
                assert_eq!(fs::read(held.join("upper.ext4")).unwrap(), b"kept");
                assert!(!held.join("lower.erofs").exists());
            }
        }

        #[test]
        fn vivid_self_fence_before_the_launch_leaves_a_taken_name() {
            let tmp = TestTempDir::new("vi-fenced");
            let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
            let admission = admit_fresh_item(
                &w.shared,
                &mut w.shared.state.lock().unwrap(),
                &w.writer,
                1,
                LeaderTerm(1),
                now_unix_ms(),
                Ok(()),
                item(1, VIVID_COLD_BOOT),
            )
            .unwrap();
            let ItemAdmission::Launch(spec) = admission else {
                panic!("not admitted")
            };
            let dir = bare::job_dir(&spec.exit_journal_path);
            fs::create_dir(&dir).unwrap();
            spec.control.mark_force_fence_killed();
            spawn_fresh_supervisor(Arc::clone(&w.shared), *spec)
                .unwrap()
                .join()
                .unwrap();
            let reply = w.reply();
            assert!(
                matches!(&reply, WorkerMessage::SpawnReadyEvent(e) if matches!(&e.outcome, ReadyOutcome::Failed { message, .. } if message.contains("self-fenced"))),
                "{reply:?}"
            );
            assert!(dir.is_dir());
        }

        #[test]
        fn vivid_job_answers_an_exec_through_its_monitor() {
            use rvisor_protocol::{WardenExec, WardenExecResult, WorkerExecRequest};
            let tmp = TestTempDir::new("vi-exec");
            let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
            let (_, source) = w.image(b"app");
            let job = item(1, source);
            w.start(job);
            w.ready(&[job]);
            let request = |id: u8| WorkerExecRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id: job.job_id,
                epoch: job.epoch,
                request_id: [id; 16],
                issued_unix_ms: now_unix_ms(),
                exec: WardenExec {
                    argv: vec!["/bin/echo".into(), "hi".into()],
                    env: vec![],
                    workdir: None,
                    timeout_ms: 1000,
                },
                auth: [0; 32],
            };
            assert_eq!(
                exec::run(&w.shared, request(1), true),
                WardenExecResult::Exited {
                    exit_code: 7,
                    stdout: b"/bin/echo hi".to_vec(),
                    stderr: Vec::new(),
                }
            );
            // A self-supervised job has nothing to exec in.
            let mut state = w.shared.state.lock().unwrap();
            state.sandboxes.get_mut(&job.job_id).unwrap().record.runtime = JobRuntime::Bare;
            drop(state);
            assert!(matches!(
                exec::run(&w.shared, request(2), true),
                WardenExecResult::Failed { code: -95, .. }
            ));
            w.shared
                .state
                .lock()
                .unwrap()
                .sandboxes
                .get_mut(&job.job_id)
                .unwrap()
                .record
                .runtime = JobRuntime::Vivid;
        }

        #[test]
        fn vivid_image_build_counts_against_start_deadline() {
            let tmp = TestTempDir::new("vi-deadline");
            let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
            let (image, source) = w.image(b"slow");
            let lock = hold_build(&tmp, image);
            // An item this thread is kept from handing over for its 500 ms is refused as
            // expired: the next one is tried.
            let (job, dir) = (1..=20)
                .find_map(|seq| {
                    let mut job = item(seq, source);
                    job.deadline_unix_ms = now_unix_ms() + 500;
                    w.try_start(job).map(|dir| (job, dir))
                })
                .expect("an item admitted before its deadline");
            // The supervisor has made the directory, so the build is what it does next.
            wait_for(|| dir.exists());
            wait_for(|| now_unix_ms() > job.deadline_unix_ms + 20);
            assert!(!cached(&tmp, image).exists());
            drop(lock);
            w.failed(&dir, "create deadline");
            assert!(cached(&tmp, image).is_file());
        }

        #[test]
        fn vivid_image_requires_all_four_prerequisites_only_for_an_image() {
            for why in [
                "--vivid-cache-dir",
                "--vivid-initrd",
                "overlay=1",
                "agent=1",
            ] {
                let tmp = TestTempDir::new("vi-cap");
                let mut cfg = config(&tmp);
                let mut probe = IMAGES;
                match why {
                    "--vivid-cache-dir" => cfg.cache_dir = None,
                    "--vivid-initrd" => cfg.initrd = None,
                    "overlay=1" => probe = "other_overlay=1 overlay=0 agent=1",
                    _ => probe = "overlay=1 agent=0",
                }
                let mut w = Worker::new(&tmp, cfg, probe);
                let (image, source) = w.image(b"app");
                let dir = w.start(item(1, source));
                w.failed(&dir, why);
                assert!(!cached(&tmp, image).exists());
                let plain = item(2, VIVID_COLD_BOOT);
                let dir = w.start(plain);
                w.ready(&[plain]);
                assert_args(&w, plain, &dir, None, &["--kernel=test"]);
                assert!(!dir.join("upper.ext4").exists());
                assert!(!dir.join("lower.erofs").exists());
            }
        }

        #[test]
        fn vivid_image_missing_content_fails_before_monitor_start() {
            let tmp = TestTempDir::new("vi-missing");
            let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
            let bytes = vec![42; 65536];
            let (image, source) = w.image(&bytes);
            let data = w.store.list(Some(BlobClass::Data)).unwrap()[0].0;
            assert!(w.store.delete(&data, None).unwrap());
            let dir = w.start(item(1, source));
            w.failed(&dir, &rvisor_blob::format_key(&data).unwrap());
            assert!(!cached(&tmp, image).exists());
        }

        #[test]
        fn vivid_zero_spec_launch_forwards_operator_words() {
            use crate::cli::{CliAction, parse_args};
            for words in [
                &["--cmdline", "--lower-disk"][..],
                &[
                    "--initrd",
                    "operator.cpio",
                    "--lower-disk",
                    "lower",
                    "--upper-disk",
                    "upper",
                ],
                &["--initrd=operator.cpio"],
            ] {
                for worker_initrd in [false, true] {
                    let tmp = TestTempDir::new("vi-argv");
                    let cfg = config(&tmp);
                    let mut argv = vec![
                        "--control-plane=127.0.0.1:0".into(),
                        "--listen=127.0.0.1:0".into(),
                        "--blob-dir=blobs".into(),
                        "--journal-dir=journal".into(),
                        format!("--vivid-monitor-bin={}", cfg.monitor_bin.display()),
                    ];
                    if worker_initrd {
                        argv.push(format!("--vivid-initrd={}", cfg.initrd.unwrap().display()));
                    }
                    argv.extend(
                        words
                            .iter()
                            .map(|word| format!("--vivid-monitor-arg={word}")),
                    );
                    let CliAction::RunWorker(cfg) = parse_args("rvisor-worker", &argv).unwrap()
                    else {
                        panic!("expected worker");
                    };
                    let mut w = Worker::new(&tmp, cfg.vivid.unwrap(), IMAGES);
                    let job = item(1, VIVID_COLD_BOOT);
                    let dir = w.start(job);
                    w.ready(&[job]);
                    assert_args(&w, job, &dir, None, words);
                }
            }
        }

        #[test]
        fn vivid_image_missing_spec_fails_before_monitor_start() {
            let tmp = TestTempDir::new("vi-no-spec");
            let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
            let (_, source) = w.image(b"app");
            let SpawnSource::ColdBoot { spec } = source else {
                unreachable!()
            };
            assert!(w.store.delete(&spec, None).unwrap());
            let dir = w.start(item(1, source));
            let msg = w.failed(&dir, &hex_encode(&spec.digest));
            assert!(
                msg.contains("cold-boot spec") && msg.contains("blob not found"),
                "{msg}"
            );
        }

        #[test]
        fn vivid_image_wrong_spec_kind_fails_before_monitor_start() {
            let tmp = TestTempDir::new("vi-spec-kind");
            let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
            let (image, _) = w.image(b"app");
            let dir = w.start(item(1, SpawnSource::ColdBoot { spec: image }));
            let msg = w.failed(&dir, &hex_encode(&image.digest));
            assert!(msg.contains("expected IndexKind::Spec"), "{msg}");
        }

        #[test]
        fn vivid_image_unusable_cache_fails_at_job_start() {
            let tmp = TestTempDir::new("vi-cache");
            let cfg = config(&tmp);
            let cache = cfg.cache_dir.clone().unwrap();
            let mut w = Worker::new(&tmp, cfg, IMAGES);
            assert!(!cache.exists());
            fs::write(&cache, b"occupied").unwrap();
            let (image, source) = w.image(b"app");
            let dir = w.start(item(1, source));
            let msg = w.failed(&dir, cache.to_str().unwrap());
            assert!(
                msg.contains(&hex_encode(&image.digest)) && msg.contains("Not a directory"),
                "{msg}"
            );
            fs::remove_file(cache).unwrap();
            let next = item(2, source);
            w.start(next);
            w.ready(&[next]);
        }

        #[test]
        fn vivid_image_restart_reuses_lower_and_restores_read_only_mode() {
            let tmp = TestTempDir::new("vi-hit");
            let cfg = config(&tmp);
            let mut w = Worker::new(&tmp, cfg.clone(), IMAGES);
            let (image, source) = w.image(b"app");
            let first = item(1, source);
            w.start(first);
            w.ready(&[first]);
            let cache = cached(&tmp, image);
            let before = File::open(&cache).unwrap();
            assert!(w.store.delete(&image, None).unwrap());
            drop(w);
            fs::set_permissions(&cache, fs::Permissions::from_mode(0o644)).unwrap();
            let mut w = Worker::new(&tmp, cfg, IMAGES);
            let job = item(2, source);
            let dir = w.start(job);
            w.ready(&[job]);
            for path in [cache, dir.join("lower.erofs")] {
                let meta = path.symlink_metadata().unwrap();
                assert_eq!(meta.ino(), before.metadata().unwrap().ino());
                assert_eq!(meta.mode() & 0o7777, 0o444);
            }
        }

        #[test]
        fn vivid_image_cache_symlink_is_rebuilt_without_touching_its_target() {
            for relative in [false, true] {
                let tmp = TestTempDir::new("vi-symlink");
                let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
                let (image, source) = w.image(b"app");
                let (other, _) = w.image(b"other app");
                let outside = tmp.0.join("other.erofs");
                rvisor_image::build_root_lower(&w.store, &other, &outside).unwrap();
                fs::set_permissions(&outside, fs::Permissions::from_mode(0o640)).unwrap();
                let contents = fs::read(&outside).unwrap();
                let expected = tmp.0.join("expected.erofs");
                rvisor_image::build_root_lower(&w.store, &image, &expected).unwrap();
                let cache = cached(&tmp, image);
                fs::create_dir(cache.parent().unwrap()).unwrap();
                let target = if relative {
                    Path::new("../other.erofs")
                } else {
                    &outside
                };
                std::os::unix::fs::symlink(target, &cache).unwrap();
                let job = item(1, source);
                let dir = w.start(job);
                w.ready(&[job]);
                let lower = dir.join("lower.erofs");
                assert!(lower.symlink_metadata().unwrap().is_file());
                assert_eq!(
                    lower.metadata().unwrap().ino(),
                    cache.metadata().unwrap().ino()
                );
                assert!(fs::read(lower).unwrap() == fs::read(expected).unwrap());
                assert!(fs::read(&outside).unwrap() == contents);
                assert_eq!(outside.metadata().unwrap().mode() & 0o7777, 0o640);
            }
        }

        #[test]
        fn vivid_image_hard_link_failure_names_both_directories() {
            let tmp = TestTempDir::new("vi-link");
            let mut cfg = config(&tmp);
            // The cache on another file system, where this host has one that holds a lower.
            let skip = || eprintln!("skipped: no second file system that holds a lower");
            let path = Path::new("/dev/shm").join(tmp.0.file_name().unwrap());
            if fs::create_dir(&path).is_err() {
                return skip();
            }
            let cache = TestTempDir(path);
            if cache.0.metadata().unwrap().dev() == tmp.0.metadata().unwrap().dev() {
                return skip();
            }
            cfg.cache_dir = Some(cache.0.clone());
            let mut w = Worker::new(&tmp, cfg, IMAGES);
            let (image, source) = w.image(b"link");
            if rvisor_image::ensure_root_lower(&w.store, &image, &cache.0).is_err() {
                return skip();
            }
            let dir = w.start(item(1, source));
            let message = w.failed(&dir, "hard link");
            for path in [&dir, &cache.0] {
                assert!(message.contains(path.to_str().unwrap()), "{message}");
            }
        }
    }

    #[test]
    fn terminate_tombstones_bounded_fifo_eviction() {
        let mut state = test_worker_state(30_000, 2_000);
        let overflow = 64usize;
        let total = MAX_TERMINATE_TOMBSTONES + overflow;

        for i in 0..total {
            let job_id = JobId::new(1, i as u64 + 1);
            let epoch = PlacementEpoch(1);
            state.record_terminate_tombstone(job_id, epoch);
            // Duplicate insert must not grow the queue or evict other entries.
            state.record_terminate_tombstone(job_id, epoch);
            assert!(state.terminate_tombstones.len() <= MAX_TERMINATE_TOMBSTONES);
            assert_eq!(
                state.terminate_tombstones.len(),
                state.terminate_tombstone_order.len()
            );
        }

        assert_eq!(state.terminate_tombstones.len(), MAX_TERMINATE_TOMBSTONES);
        assert_eq!(
            state.terminate_tombstone_order.len(),
            MAX_TERMINATE_TOMBSTONES
        );

        // Oldest `overflow` entries were evicted in FIFO order.
        for i in 0..overflow {
            assert!(
                !state
                    .terminate_tombstones
                    .contains(&(JobId::new(1, i as u64 + 1), PlacementEpoch(1)))
            );
        }
        // Newest `MAX_TERMINATE_TOMBSTONES` entries remain present.
        for i in overflow..total {
            assert!(
                state
                    .terminate_tombstones
                    .contains(&(JobId::new(1, i as u64 + 1), PlacementEpoch(1)))
            );
        }
    }

    #[test]
    fn exec_replay_full_returns_busy_without_evicting_and_admits_after_expiry() {
        use rvisor_protocol::{
            EXEC_REQUEST_WINDOW_MS, JobLimits, JobRuntime, WardenExec, WardenExecResult,
            WorkerExecRequest,
        };
        let tmp = TestTempDir::new("rvisor-unit-exec-replay");
        let shared = make_test_shared(
            &tmp,
            test_worker_state(30_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        );
        *shared.exec_replay.lock().unwrap() =
            ExecReplayCache::with_capacity_and_window(2, EXEC_REQUEST_WINDOW_MS);

        let make_req_for = |job_id: JobId, id: u8, issued: u64| WorkerExecRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch: PlacementEpoch(1),
            request_id: [id; 16],
            issued_unix_ms: issued,
            exec: WardenExec {
                argv: vec!["/bin/true".into()],
                env: vec![],
                workdir: None,
                timeout_ms: 1000,
            },
            auth: [0; 32],
        };
        let t0 = 1_700_000_000_000u64;

        // Missing or unready sandboxes must fail placement lookup without consuming a replay entry.
        assert!(matches!(
            exec::run_at(&shared, make_req_for(JobId::new(0, 99), 9, t0), true, t0),
            WardenExecResult::Failed { code: -3, .. }
        ));
        assert_eq!(shared.exec_replay.lock().unwrap().len(), 0);

        let add_sandbox = |job_id: JobId, ready: bool| {
            let control = Arc::new(SandboxControl::new());
            if ready {
                control.mark_ready();
            }
            shared.state.lock().unwrap().sandboxes.insert(
                job_id,
                ActiveSandboxEntry {
                    record: ActiveSandboxRecord {
                        job_id,
                        request_id: [0; 16],
                        attempt: Attempt(1),
                        epoch: PlacementEpoch(1),
                        worker_id: 1,
                        limits: JobLimits {
                            cpu_millis: 100,
                            memory_mib: 64,
                        },
                        deadline_unix_ms: u64::MAX,
                        control_socket_path: tmp.0.join(format!("no-{}.sock", job_id.sequence)),
                        exit_journal_path: tmp.0.join(format!("exit-{}.bin", job_id.sequence)),
                        runtime: JobRuntime::Rvisor,
                        is_image_build: false,
                        process_pid: 0,
                        process_start_ticks: 0,
                    },
                    control,
                    console: None,
                    tenant_id: 1,
                    is_checkpointable: true,
                    has_gpu: false,
                    gpu_vram_mib: 0,
                },
            );
        };
        add_sandbox(JobId::new(0, 2), false);
        assert!(matches!(
            exec::run_at(&shared, make_req_for(JobId::new(0, 2), 9, t0), true, t0),
            WardenExecResult::Failed { code: -3, .. }
        ));
        assert_eq!(shared.exec_replay.lock().unwrap().len(), 0);

        // Out-of-window fails with -74 before placement lookup.
        assert!(matches!(
            exec::run_at(
                &shared,
                make_req_for(JobId::new(0, 99), 9, t0 + EXEC_REQUEST_WINDOW_MS + 1),
                true,
                t0,
            ),
            WardenExecResult::Failed { code: -74, ref message }
                if message.contains("time window")
        ));

        let ready_job = JobId::new(0, 1);
        add_sandbox(ready_job, true);
        let make_req = |id: u8, issued: u64| make_req_for(ready_job, id, issued);

        // Admitted into the replay cache (reaches warden connect, which fails with -5 on missing sock).
        assert!(matches!(
            exec::run_at(&shared, make_req(1, t0), true, t0),
            WardenExecResult::Failed { code: -5, .. }
        ));
        assert!(matches!(
            exec::run_at(&shared, make_req(2, t0), true, t0),
            WardenExecResult::Failed { code: -5, .. }
        ));
        // Cache is full of live entries -> refuses with -16 (busy) without evicting id 1 or 2.
        assert!(matches!(
            exec::run_at(&shared, make_req(3, t0), true, t0),
            WardenExecResult::Failed { code: -16, .. }
        ));
        // Live entries 1 and 2 are still present (duplicate -> -74, not -16).
        assert!(matches!(
            exec::run_at(&shared, make_req(1, t0), true, t0),
            WardenExecResult::Failed { code: -74, ref message }
                if message.contains("duplicate")
        ));
        // At exact expiry boundary (t0 + window), entries are still live -> still busy (-16).
        let at_edge = t0 + EXEC_REQUEST_WINDOW_MS;
        assert!(matches!(
            exec::run_at(&shared, make_req(3, at_edge), true, at_edge),
            WardenExecResult::Failed { code: -16, .. }
        ));
        // One millisecond past expiry, entries 1 and 2 age out and id 3 is admitted.
        let after = at_edge + 1;
        assert!(matches!(
            exec::run_at(&shared, make_req(3, after), true, after),
            WardenExecResult::Failed { code: -5, .. }
        ));
        assert_eq!(shared.exec_replay.lock().unwrap().len(), 1);
    }

    #[test]
    fn resolve_exit_result_enforces_build_receipt_invariants() {
        let tmp = TestTempDir::new("resolve-exit-result");
        let exit_journal = tmp.0.join("j-1-1-1.exit");
        let job_dir = bare::job_dir(&exit_journal);
        let receipt = BlobId::new(
            rvisor_protocol::BlobTag::new(
                rvisor_protocol::HashAlgorithm::Sha256Leaf,
                rvisor_protocol::BlobClass::Index,
            ),
            [0x42; 32],
        );
        let base_record = ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            worker_id: 1,
            reason: ExitReason::Exited,
            exit_code: 0,
            exited_at_unix_ms: 100,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };

        // Successful image build with no result file downgrades to Failed + ZERO.
        let mut rec = base_record;
        let resolved = resolve_exit_result(true, &mut rec, &exit_journal, None);
        assert_eq!(resolved, BlobId::ZERO);
        assert_eq!(rec.reason, ExitReason::Failed);
        assert_eq!(rec.exit_code, -1);

        // Successful image build with valid result file returns receipt id.
        bare::write_result_atomic(&job_dir, receipt).unwrap();
        let mut rec = base_record;
        let resolved = resolve_exit_result(true, &mut rec, &exit_journal, None);
        assert_eq!(resolved, receipt);
        assert_eq!(rec.reason, ExitReason::Exited);
        assert_eq!(rec.exit_code, 0);

        // Non-build Exited job always returns ZERO even if a result file or stop_manifest is present.
        let mut rec = base_record;
        let resolved = resolve_exit_result(false, &mut rec, &exit_journal, Some(receipt));
        assert_eq!(resolved, BlobId::ZERO);
        assert_eq!(rec.reason, ExitReason::Exited);

        // Non-build Moved job with committed stop manifest carries it; without one returns ZERO.
        let mut rec = ExitRecord {
            reason: ExitReason::Moved,
            ..base_record
        };
        assert_eq!(
            resolve_exit_result(false, &mut rec, &exit_journal, Some(receipt)),
            receipt
        );
        assert_eq!(
            resolve_exit_result(false, &mut rec, &exit_journal, None),
            BlobId::ZERO
        );

        // Failed / non-zero image build returns ZERO without altering reason.
        let mut rec = ExitRecord {
            reason: ExitReason::Killed,
            exit_code: -1,
            ..base_record
        };
        let resolved = resolve_exit_result(true, &mut rec, &exit_journal, None);
        assert_eq!(resolved, BlobId::ZERO);
        assert_eq!(rec.reason, ExitReason::Killed);
    }

    #[test]
    fn drain_for_reclaim_uncommitted_snapshot_terminates_as_killed() {
        struct ShutdownDuringSnapshotBackend {
            manifest: BlobId,
            on_snapshot: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        }

        impl SnapshotBackend for ShutdownDuringSnapshotBackend {
            fn execute_snapshot(
                &self,
                task: SnapshotTask<'_>,
            ) -> Result<crate::exposure::SnapshotExecution, String> {
                if let Some(cb) = self.on_snapshot.lock().unwrap().take() {
                    cb();
                }
                Ok(crate::exposure::SnapshotExecution {
                    manifest: self.manifest,
                    captured_parts: task.parts,
                    uploaded_bytes: 4096,
                    cleared_dirty_bytes: 0,
                    elapsed: Duration::from_millis(5),
                    message: String::new(),
                })
            }
        }

        let tmp = TestTempDir::new("rvisor-unit-reclaim-uncommitted");
        let manifest = BlobId::new(
            rvisor_protocol::BlobTag::new(
                rvisor_protocol::HashAlgorithm::Sha256Leaf,
                rvisor_protocol::BlobClass::Index,
            ),
            [0x5A; 32],
        );
        let backend = Arc::new(ShutdownDuringSnapshotBackend {
            manifest,
            on_snapshot: Mutex::new(None),
        });
        let exposure_cfg =
            ExposureConfig::from_worker_flags(true, 120_000, Some(15_000), Some(100 * 1024 * 1024));
        let shared = Arc::new(
            WorkerShared::new_standalone(
                7,
                tmp.0.join("blobs"),
                tmp.0.join("journal"),
                exposure_cfg,
                Arc::clone(&backend) as Arc<dyn SnapshotBackend>,
            )
            .expect("create standalone worker"),
        );

        // Simulate shutdown flipping while the reclaim snapshot is in flight so `committed == false`.
        let shared_for_cb = Arc::clone(&shared);
        *backend.on_snapshot.lock().unwrap() = Some(Box::new(move || {
            shared_for_cb.state.lock().unwrap().shutdown = true;
        }));

        let job_id = JobId::new(1, 501);
        let epoch = PlacementEpoch(2);
        let control = Arc::new(SandboxControl::new());
        shared.register_live_sandbox(
            ActiveSandboxRecord {
                job_id,
                request_id: [0x11; 16],
                attempt: Attempt(1),
                epoch,
                worker_id: 7,
                limits: JobLimits {
                    cpu_millis: 500,
                    memory_mib: 128,
                },
                deadline_unix_ms: u64::MAX,
                control_socket_path: tmp.0.join("ctrl.sock"),
                exit_journal_path: tmp.0.join("j.exit"),
                runtime: JobRuntime::Rvisor,
                is_image_build: false,
                process_pid: 0,
                process_start_ticks: 0,
            },
            Arc::clone(&control),
            PreemptionOutcome::Stop,
            16 * 1024 * 1024,
            false,
            true,
        );

        let report = shared.drain_for_reclaim(Duration::from_secs(5));
        assert_eq!(
            report,
            ReclaimDrainReport {
                total_jobs: 1,
                checkpointed: 0,
                terminated: 0,
                fallback_terminated: 1,
                unaccounted_jobs: 0,
            }
        );
        assert!(control.was_terminated());

        // Finalizing the resulting forced exit must keep `Killed` (not rewrite to `Moved`)
        // and carry no stop manifest.
        let mut exit_rec = ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id,
            worker_id: 7,
            epoch,
            attempt: Attempt(1),
            exit_code: -9,
            reason: ExitReason::Killed,
            exited_at_unix_ms: 200,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        assert_eq!(control.finalize_exit(&mut exit_rec), None);
        assert_eq!(exit_rec.reason, ExitReason::Killed);
    }

    #[test]
    fn telemetry_loop_samples_fake_cgroup_into_series_and_retains_after_exit() {
        use crate::cgroup::job_cgroup_dir_name;
        use crate::job_series::{
            SERIES_EXITED_RETENTION, SERIES_MAX_EXITED, SERIES_POINT_INTERVAL, SeriesColumns,
            SeriesRead,
        };

        let tmp = TestTempDir::new("rvisor-unit-telemetry-series");
        let cg_root = tmp.0.join("cg-root");
        fs::create_dir_all(&cg_root).unwrap();
        fs::write(cg_root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(cg_root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
        fs::write(cg_root.join("cgroup.procs"), "").unwrap();

        let cg_hook = Arc::new(
            CgroupV2Hook::open(
                &cg_root,
                CgroupPolicy {
                    kill_drain_timeout: Duration::from_millis(5),
                    ..CgroupPolicy::default()
                },
            )
            .expect("open fake cgroup root"),
        );

        let t0 = 1_700_000_000_000u64;
        let clock_ms = Arc::new(AtomicU64::new(t0));
        let clock_ref = Arc::clone(&clock_ms);
        let series_store = JobSeriesStore::with_config(
            true,
            SERIES_POINT_INTERVAL,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            Arc::new(move || clock_ref.load(Ordering::Acquire)),
        );

        let exact_job_id = JobId::new(3, 77);
        let sampled_job_id = JobId::new(3, 79);
        let bare_job_id = JobId::new(3, 78);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(2);

        // Pre-populate fake cgroup files before `after_spawn` (just as real cgroupfs
        // creates them when the cgroup directory is created) so held descriptors open
        // at registration: `exact_job_id` has writable `memory.peak`, `sampled_job_id`
        // has no `memory.peak`.
        let exact_cg_dir = cg_root.join(job_cgroup_dir_name(exact_job_id, attempt.0, epoch));
        fs::create_dir_all(&exact_cg_dir).unwrap();
        fs::write(exact_cg_dir.join("cpu.stat"), "usage_usec 0\n").unwrap();
        fs::write(exact_cg_dir.join("memory.current"), "0\n").unwrap();
        fs::write(
            exact_cg_dir.join("memory.peak"),
            format!("{}\n", 96 * 1024 * 1024u64),
        )
        .unwrap();

        let sampled_cg_dir = cg_root.join(job_cgroup_dir_name(sampled_job_id, attempt.0, epoch));
        fs::create_dir_all(&sampled_cg_dir).unwrap();
        fs::write(sampled_cg_dir.join("cpu.stat"), "usage_usec 0\n").unwrap();
        fs::write(sampled_cg_dir.join("memory.current"), "0\n").unwrap();

        let mut shared_inner = Arc::try_unwrap(make_test_shared(
            &tmp,
            test_worker_state(60_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        // Drive ticks deterministically via `request_immediate_telemetry` (no sleeps).
        shared_inner.telemetry_interval_ms = 0;
        shared_inner.cgroup_hook = Some(Arc::clone(&cg_hook));
        shared_inner.job_series = series_store;
        shared_inner.job_lifecycle_hooks = vec![Arc::clone(&cg_hook) as Arc<dyn JobLifecycleHook>];
        let shared = Arc::new(shared_inner);

        let (sock_path, exit_journal_path) = shared.sandbox_paths(exact_job_id, attempt, epoch);
        let (sampled_sock, sampled_exit) = shared.sandbox_paths(sampled_job_id, attempt, epoch);
        let (bare_sock, bare_exit) = shared.sandbox_paths(bare_job_id, attempt, epoch);
        let control = Arc::new(SandboxControl::new());
        let sampled_control = Arc::new(SandboxControl::new());
        let bare_control = Arc::new(SandboxControl::new());

        for (jid, req_byte, sp, ep, runtime, ctrl) in [
            (
                exact_job_id,
                0x11,
                sock_path.clone(),
                exit_journal_path.clone(),
                JobRuntime::Rvisor,
                Arc::clone(&control),
            ),
            (
                sampled_job_id,
                0x33,
                sampled_sock.clone(),
                sampled_exit.clone(),
                JobRuntime::Rvisor,
                Arc::clone(&sampled_control),
            ),
            (
                bare_job_id,
                0x22,
                bare_sock,
                bare_exit,
                JobRuntime::Bare,
                bare_control,
            ),
        ] {
            shared.register_live_sandbox(
                ActiveSandboxRecord {
                    job_id: jid,
                    request_id: [req_byte; 16],
                    attempt,
                    epoch,
                    worker_id: 1,
                    limits: JobLimits {
                        cpu_millis: 1000,
                        memory_mib: 128,
                    },
                    deadline_unix_ms: u64::MAX,
                    control_socket_path: sp,
                    exit_journal_path: ep,
                    runtime,
                    is_image_build: false,
                    process_pid: 0,
                    process_start_ticks: 0,
                },
                ctrl,
                PreemptionOutcome::Move,
                0,
                false,
                runtime != JobRuntime::Bare,
            );
            shared
                .run_after_spawn_hooks(&JobSpawnContext {
                    job_id: jid,
                    tenant_id: 1,
                    attempt,
                    epoch,
                    pid: 4240 + u32::from(req_byte),
                    uid: 1000,
                    cpu_millis: 1000,
                    memory_mib: 128,
                    runtime,
                    is_prestarted_pool: false,
                })
                .expect("after_spawn");
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut cp_server, _) = listener.accept().unwrap();
        cp_server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let cp_writer = Arc::new(FrameWriter::with_protocol_version(client, PROTOCOL_VERSION));

        let loop_shared = Arc::clone(&shared);
        let loop_writer = Arc::clone(&cp_writer);
        let tel_thread = thread::spawn(move || run_telemetry_loop(loop_shared, loop_writer));

        let mut trigger_tick = || {
            shared.request_immediate_telemetry();
            let (_, msg) = read_worker_frame(&mut cp_server)
                .expect("read telemetry frame")
                .expect("expected TelemetryBatch");
            assert!(matches!(msg, WorkerMessage::TelemetryBatch(_)));
        };

        // Ticks at 1 s..9 s send telemetry batches without sampling or resetting memory.peak.
        for _ in 1..=9u64 {
            clock_ms.fetch_add(1_000, Ordering::AcqRel);
            trigger_tick();
        }
        assert_eq!(
            fs::read_to_string(exact_cg_dir.join("memory.peak")).unwrap(),
            format!("{}\n", 96 * 1024 * 1024u64),
            "memory.peak must not be sampled or reset before SERIES_POINT_INTERVAL elapses"
        );
        assert_eq!(
            shared.read_job_series(exact_job_id, attempt, 0, u64::MAX),
            SeriesRead::NeverSampled
        );

        // At 10 s: first point sampled; exact job reads 96 MiB peak and writes "1" reset.
        clock_ms.fetch_add(1_000, Ordering::AcqRel);
        fs::write(
            exact_cg_dir.join("cpu.stat"),
            "usage_usec 2500000\nuser_usec 2500000\nsystem_usec 0\n",
        )
        .unwrap();
        fs::write(
            exact_cg_dir.join("memory.current"),
            format!("{}\n", 32 * 1024 * 1024u64),
        )
        .unwrap();
        fs::write(
            sampled_cg_dir.join("cpu.stat"),
            "usage_usec 1000000\nuser_usec 1000000\nsystem_usec 0\n",
        )
        .unwrap();
        fs::write(
            sampled_cg_dir.join("memory.current"),
            format!("{}\n", 80 * 1024 * 1024u64),
        )
        .unwrap();
        trigger_tick();
        assert!(
            fs::read_to_string(exact_cg_dir.join("memory.peak"))
                .unwrap()
                .starts_with('1'),
            "exact job must reset memory.peak through held descriptor"
        );

        // Next 10 s interval: ticks 11..19 do not sample; tick 20 samples once.
        fs::write(
            exact_cg_dir.join("memory.peak"),
            format!("{}\n", 48 * 1024 * 1024u64),
        )
        .unwrap();
        for _ in 11..=19u64 {
            clock_ms.fetch_add(1_000, Ordering::AcqRel);
            trigger_tick();
        }
        assert_eq!(
            fs::read_to_string(exact_cg_dir.join("memory.peak")).unwrap(),
            format!("{}\n", 48 * 1024 * 1024u64)
        );
        clock_ms.fetch_add(1_000, Ordering::AcqRel);
        fs::write(
            exact_cg_dir.join("cpu.stat"),
            "usage_usec 5000000\nuser_usec 5000000\nsystem_usec 0\n",
        )
        .unwrap();
        fs::write(
            exact_cg_dir.join("memory.current"),
            format!("{}\n", 40 * 1024 * 1024u64),
        )
        .unwrap();
        fs::write(
            sampled_cg_dir.join("cpu.stat"),
            "usage_usec 2000000\nuser_usec 2000000\nsystem_usec 0\n",
        )
        .unwrap();
        fs::write(
            sampled_cg_dir.join("memory.current"),
            format!("{}\n", 30 * 1024 * 1024u64),
        )
        .unwrap();
        trigger_tick();

        assert_eq!(
            shared.read_job_series(exact_job_id, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
                columns: SeriesColumns {
                    t_unix_ms: vec![t0 + 10_000, t0 + 20_000],
                    cpu_usec_total: vec![2_500_000, 5_000_000],
                    memory_bytes: vec![32 * 1024 * 1024, 40 * 1024 * 1024],
                    memory_peak_bytes: vec![96 * 1024 * 1024, 48 * 1024 * 1024],
                },
            }
        );
        assert_eq!(
            shared.read_job_series(sampled_job_id, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: true,
                columns: SeriesColumns {
                    t_unix_ms: vec![t0 + 10_000, t0 + 20_000],
                    cpu_usec_total: vec![1_000_000, 2_000_000],
                    memory_bytes: vec![80 * 1024 * 1024, 30 * 1024 * 1024],
                    memory_peak_bytes: vec![80 * 1024 * 1024, 80 * 1024 * 1024],
                },
            }
        );
        assert_eq!(
            shared.read_job_series(bare_job_id, attempt, 0, u64::MAX),
            SeriesRead::RuntimeHasNoCgroup
        );

        // Shut down the telemetry loop cleanly before exiting the jobs.
        {
            let mut wake = shared
                .telemetry_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            wake.shutdown = true;
        }
        shared.telemetry_cv.notify_all();
        tel_thread.join().unwrap();

        // Advance clock by 4 s, write final cgroup readings, and exit both jobs.
        clock_ms.fetch_add(4_000, Ordering::AcqRel);
        fs::write(
            exact_cg_dir.join("cpu.stat"),
            "usage_usec 5800000\nuser_usec 5800000\nsystem_usec 0\n",
        )
        .unwrap();
        fs::write(
            exact_cg_dir.join("memory.current"),
            format!("{}\n", 44 * 1024 * 1024u64),
        )
        .unwrap();
        fs::write(
            exact_cg_dir.join("memory.peak"),
            format!("{}\n", 64 * 1024 * 1024u64),
        )
        .unwrap();
        fs::write(
            sampled_cg_dir.join("cpu.stat"),
            "usage_usec 2400000\nuser_usec 2400000\nsystem_usec 0\n",
        )
        .unwrap();
        fs::write(
            sampled_cg_dir.join("memory.current"),
            format!("{}\n", 50 * 1024 * 1024u64),
        )
        .unwrap();

        shared.record_sandbox_exit(
            &control,
            ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id: exact_job_id,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch,
                attempt,
                exit_code: 0,
                exited_at_unix_ms: t0 + 24_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            &sock_path,
            &exit_journal_path,
        );
        shared.record_sandbox_exit(
            &sampled_control,
            ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id: sampled_job_id,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch,
                attempt,
                exit_code: 0,
                exited_at_unix_ms: t0 + 24_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            &sampled_sock,
            &sampled_exit,
        );

        // Cgroup teardown ran after the final sample was taken, and held FDs were dropped.
        assert_eq!(
            fs::read_to_string(exact_cg_dir.join("cgroup.kill")).unwrap(),
            "1\n"
        );
        assert!(
            shared
                .job_series()
                .fds_for_live(exact_job_id, attempt)
                .is_none()
        );
        assert_eq!(
            shared.read_job_series(exact_job_id, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
                columns: SeriesColumns {
                    t_unix_ms: vec![t0 + 10_000, t0 + 20_000, t0 + 24_000],
                    cpu_usec_total: vec![2_500_000, 5_000_000, 5_800_000],
                    memory_bytes: vec![32 * 1024 * 1024, 40 * 1024 * 1024, 44 * 1024 * 1024],
                    memory_peak_bytes: vec![96 * 1024 * 1024, 48 * 1024 * 1024, 64 * 1024 * 1024],
                },
            }
        );
        assert_eq!(
            shared.read_job_series(sampled_job_id, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: true,
                columns: SeriesColumns {
                    t_unix_ms: vec![t0 + 10_000, t0 + 20_000, t0 + 24_000],
                    cpu_usec_total: vec![1_000_000, 2_000_000, 2_400_000],
                    memory_bytes: vec![80 * 1024 * 1024, 30 * 1024 * 1024, 50 * 1024 * 1024],
                    memory_peak_bytes: vec![80 * 1024 * 1024, 80 * 1024 * 1024, 50 * 1024 * 1024],
                },
            }
        );

        // Partial open (missing cpu.stat) holds no FDs, is never polled, and answers NeverSampled.
        let partial_job_id = JobId::new(3, 80);
        let partial_cg_dir = cg_root.join(job_cgroup_dir_name(partial_job_id, attempt.0, epoch));
        fs::create_dir_all(&partial_cg_dir).unwrap();
        fs::write(partial_cg_dir.join("memory.current"), "4096\n").unwrap();
        fs::write(partial_cg_dir.join("memory.peak"), "8192\n").unwrap();
        shared
            .run_after_spawn_hooks(&JobSpawnContext {
                job_id: partial_job_id,
                tenant_id: 1,
                attempt,
                epoch,
                pid: 4299,
                uid: 1000,
                cpu_millis: 1000,
                memory_mib: 128,
                runtime: JobRuntime::Rvisor,
                is_prestarted_pool: false,
            })
            .expect("after_spawn with partial cgroup files");
        assert!(
            shared
                .job_series()
                .fds_for_live(partial_job_id, attempt)
                .is_none(),
            "partial open must hold no FDs"
        );
        let mut due = Vec::new();
        shared
            .job_series()
            .collect_due_fds(clock_ms.load(Ordering::Acquire) + 60_000, &mut due);
        assert!(
            due.is_empty(),
            "partial open attempt must never be polled on ticks"
        );
        assert_eq!(
            shared.read_job_series(partial_job_id, attempt, 0, u64::MAX),
            SeriesRead::NeverSampled
        );
    }

    #[test]
    fn reattached_jobs_are_sampled_take_exit_sample_and_unregister_on_rollback() {
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        use rvisor_warden_control::{WardenControlMessage, WardenStatus};

        use crate::cgroup::job_cgroup_dir_name;
        use crate::job_series::{
            SERIES_EXITED_RETENTION, SERIES_MAX_EXITED, SERIES_POINT_INTERVAL, SeriesColumns,
            SeriesRead,
        };
        use crate::wire::{FrameRead, WardenFrameReader, write_warden_frame};

        let tmp = TestTempDir::new("rvisor-unit-reattach-series");
        let cg_root = tmp.0.join("cg-root");
        fs::create_dir_all(&cg_root).unwrap();
        fs::write(cg_root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(cg_root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
        fs::write(cg_root.join("cgroup.procs"), "").unwrap();

        let cg_hook = Arc::new(
            CgroupV2Hook::open(
                &cg_root,
                CgroupPolicy {
                    kill_drain_timeout: Duration::from_millis(5),
                    ..CgroupPolicy::default()
                },
            )
            .expect("open fake cgroup root"),
        );

        let t0 = 1_750_000_000_000u64;
        let clock_ms = Arc::new(AtomicU64::new(t0));
        let clock_ref = Arc::clone(&clock_ms);
        let series_store = JobSeriesStore::with_config(
            true,
            SERIES_POINT_INTERVAL,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            Arc::new(move || clock_ref.load(Ordering::Acquire)),
        );

        let mut shared_inner = Arc::try_unwrap(make_test_shared(
            &tmp,
            test_worker_state(60_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared_inner.telemetry_interval_ms = 0;
        shared_inner.cgroup_hook = Some(Arc::clone(&cg_hook));
        shared_inner.job_series = series_store;
        shared_inner.job_lifecycle_hooks = vec![Arc::clone(&cg_hook) as Arc<dyn JobLifecycleHook>];
        let shared = Arc::new(shared_inner);

        let attempt = Attempt(1);
        let epoch = PlacementEpoch(2);
        let cg_job = JobId::new(4, 1);
        let bare_job = JobId::new(4, 2);
        let missing_job = JobId::new(4, 3);
        let rollback_job = JobId::new(4, 4);

        // Pre-existing on-disk cgroup directory from before restart (`cg_hook.active` is empty).
        let cg_dir = cg_root.join(job_cgroup_dir_name(cg_job, attempt.0, epoch));
        fs::create_dir_all(&cg_dir).unwrap();
        fs::write(cg_dir.join("cpu.stat"), "usage_usec 1000000\n").unwrap();
        fs::write(
            cg_dir.join("memory.current"),
            format!("{}\n", 16 * 1024 * 1024u64),
        )
        .unwrap();
        fs::write(
            cg_dir.join("memory.peak"),
            format!("{}\n", 48 * 1024 * 1024u64),
        )
        .unwrap();

        let mut server_threads = Vec::new();
        let mut exit_txs = Vec::new();
        let mut sup_handles = Vec::new();

        for (jid, req_byte, runtime) in [
            (cg_job, 0x41u8, JobRuntime::Rvisor),
            (bare_job, 0x42u8, JobRuntime::Bare),
            (missing_job, 0x43u8, JobRuntime::Rvisor),
        ] {
            let (sock_path, exit_journal_path) = shared.sandbox_paths(jid, attempt, epoch);
            let active = ActiveSandboxRecord {
                job_id: jid,
                request_id: [req_byte; 16],
                attempt,
                epoch,
                worker_id: 1,
                limits: JobLimits {
                    cpu_millis: 1000,
                    memory_mib: 128,
                },
                deadline_unix_ms: u64::MAX,
                control_socket_path: sock_path.clone(),
                exit_journal_path,
                runtime,
                is_image_build: false,
                process_pid: 0,
                process_start_ticks: 0,
            };
            let listener = UnixListener::bind(&sock_path).expect("bind fake warden socket");
            let (tx, rx) = mpsc::channel::<ExitRecord>();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept reattach");
                let mut reader = WardenFrameReader::new();
                let FrameRead::Frame(hdr, WardenControlMessage::QueryStatus) =
                    reader.read_next(&mut stream).expect("read QueryStatus")
                else {
                    panic!("expected QueryStatus");
                };
                write_warden_frame(
                    &mut stream,
                    &WardenControlMessage::Status(WardenStatus::Running),
                    hdr.correlation_id,
                )
                .expect("write Status(Running)");
                if let Ok(rec) = rx.recv() {
                    let _ = write_warden_frame(&mut stream, &WardenControlMessage::Exited(rec), 0);
                }
            });

            let RecoveryOutcome::StillAlive(reattached) =
                crate::supervisor::probe_and_reattach(&active)
            else {
                panic!("expected StillAlive for {jid:?}");
            };
            shared.register_live_sandbox(
                active,
                Arc::clone(&reattached.control),
                PreemptionOutcome::Move,
                0,
                false,
                runtime != JobRuntime::Bare,
            );
            let handle =
                spawn_reattached_supervisor(Arc::clone(&shared), reattached).expect("spawn");
            sup_handles.push(handle);
            server_threads.push(server);
            exit_txs.push((jid, tx));
        }

        // Drive telemetry loop: after 10 s the re-attached cgroup job is sampled.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut cp_server, _) = listener.accept().unwrap();
        cp_server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let cp_writer = Arc::new(FrameWriter::with_protocol_version(client, PROTOCOL_VERSION));

        let loop_shared = Arc::clone(&shared);
        let loop_writer = Arc::clone(&cp_writer);
        let tel_thread = thread::spawn(move || run_telemetry_loop(loop_shared, loop_writer));

        clock_ms.fetch_add(10_000, Ordering::AcqRel);
        shared.request_immediate_telemetry();
        let (_, msg) = read_worker_frame(&mut cp_server)
            .expect("read telemetry frame")
            .expect("expected TelemetryBatch");
        assert!(matches!(msg, WorkerMessage::TelemetryBatch(_)));

        assert_eq!(
            shared.read_job_series(cg_job, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
                columns: SeriesColumns {
                    t_unix_ms: vec![t0 + 10_000],
                    cpu_usec_total: vec![1_000_000],
                    memory_bytes: vec![16 * 1024 * 1024],
                    memory_peak_bytes: vec![48 * 1024 * 1024],
                },
            }
        );
        assert!(
            fs::read_to_string(cg_dir.join("memory.peak"))
                .unwrap()
                .starts_with('1'),
            "re-attached job must reset memory.peak through held descriptor"
        );
        assert_eq!(
            shared.read_job_series(bare_job, attempt, 0, u64::MAX),
            SeriesRead::RuntimeHasNoCgroup
        );
        assert_eq!(
            shared.read_job_series(missing_job, attempt, 0, u64::MAX),
            SeriesRead::NeverSampled
        );
        assert!(
            shared
                .job_series()
                .fds_for_live(missing_job, attempt)
                .is_none()
        );

        {
            let mut wake = shared
                .telemetry_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            wake.shutdown = true;
        }
        shared.telemetry_cv.notify_all();
        tel_thread.join().unwrap();

        // Exit takes final sample before cgroup teardown and drops FDs.
        clock_ms.fetch_add(5_000, Ordering::AcqRel);
        fs::write(cg_dir.join("cpu.stat"), "usage_usec 1500000\n").unwrap();
        fs::write(
            cg_dir.join("memory.current"),
            format!("{}\n", 20 * 1024 * 1024u64),
        )
        .unwrap();
        fs::write(
            cg_dir.join("memory.peak"),
            format!("{}\n", 36 * 1024 * 1024u64),
        )
        .unwrap();

        for (jid, tx) in exit_txs {
            tx.send(ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id: jid,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch,
                attempt,
                exit_code: 0,
                exited_at_unix_ms: t0 + 15_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            })
            .unwrap();
        }
        for h in sup_handles {
            h.join().unwrap();
        }
        for s in server_threads {
            s.join().unwrap();
        }

        assert!(shared.job_series().fds_for_live(cg_job, attempt).is_none());
        assert_eq!(
            shared.read_job_series(cg_job, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
                columns: SeriesColumns {
                    t_unix_ms: vec![t0 + 10_000, t0 + 15_000],
                    cpu_usec_total: vec![1_000_000, 1_500_000],
                    memory_bytes: vec![16 * 1024 * 1024, 20 * 1024 * 1024],
                    memory_peak_bytes: vec![48 * 1024 * 1024, 36 * 1024 * 1024],
                },
            }
        );
        assert_eq!(
            shared.read_job_series(bare_job, attempt, 0, u64::MAX),
            SeriesRead::RuntimeHasNoCgroup
        );
        assert_eq!(
            shared.read_job_series(missing_job, attempt, 0, u64::MAX),
            SeriesRead::NeverSampled
        );

        // Rollback unregisters the re-attached attempt (including nested `<job_dir>/guest`)
        // and drops its descriptors.
        let rb_dir = cg_root
            .join(job_cgroup_dir_name(rollback_job, attempt.0, epoch))
            .join("guest");
        fs::create_dir_all(&rb_dir).unwrap();
        fs::write(rb_dir.join("cpu.stat"), "usage_usec 10\n").unwrap();
        fs::write(rb_dir.join("memory.current"), "4096\n").unwrap();
        fs::write(rb_dir.join("memory.peak"), "8192\n").unwrap();
        let (rb_sock, rb_exit) = shared.sandbox_paths(rollback_job, attempt, epoch);
        let rb_rec = ActiveSandboxRecord {
            job_id: rollback_job,
            request_id: [0x44; 16],
            attempt,
            epoch,
            worker_id: 1,
            limits: JobLimits {
                cpu_millis: 1000,
                memory_mib: 128,
            },
            deadline_unix_ms: u64::MAX,
            control_socket_path: rb_sock,
            exit_journal_path: rb_exit,
            runtime: JobRuntime::Rvisor,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        };
        shared.register_live_sandbox(
            rb_rec.clone(),
            Arc::new(SandboxControl::new()),
            PreemptionOutcome::Move,
            0,
            false,
            true,
        );
        shared.register_reattached_job_series(&rb_rec);
        let rb_fds = shared
            .job_series()
            .fds_for_live(rollback_job, attempt)
            .expect("re-attached nested guest cgroup must open FDs");
        let rb_weak = Arc::downgrade(&rb_fds);
        drop(rb_fds);
        assert!(rb_weak.upgrade().is_some());
        shared.rollback_reattached_in_memory(rollback_job);
        assert!(
            rb_weak.upgrade().is_none(),
            "rollback must drop held descriptors"
        );
        assert_eq!(
            shared.read_job_series(rollback_job, attempt, 0, u64::MAX),
            SeriesRead::Expired
        );
    }

    #[test]
    fn gpu_retry_series_fake_warden_helper() {
        use std::os::unix::net::UnixListener;

        use rvisor_warden_control::WardenControlMessage;

        use crate::wire::{FrameRead, WardenFrameReader, write_warden_frame};

        let Ok(sock_path) = std::env::var("RVISOR_TEST_GPU_RETRY_SERIES_SOCKET") else {
            return;
        };
        let attempt_file =
            std::env::var("RVISOR_TEST_GPU_RETRY_SERIES_ATTEMPT").expect("attempt file env");
        let attempt_num: u32 = fs::read_to_string(&attempt_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
            + 1;
        fs::write(&attempt_file, format!("{attempt_num}\n")).expect("write attempt count");

        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind fake warden socket");
        let (mut stream, _) = listener.accept().expect("accept worker");
        let mut reader = WardenFrameReader::new();
        let FrameRead::Frame(hdr, msg) = reader.read_next(&mut stream).expect("read start") else {
            panic!("expected StartColdBoot");
        };
        let WardenControlMessage::StartColdBoot(start) = msg else {
            panic!("expected StartColdBoot, got {msg:?}");
        };

        if attempt_num == 1 {
            // Drop socket after StartColdBoot so `after_spawn_ran == true` hits RetryableFailure.
            drop(stream);
            std::process::exit(1);
        }

        write_warden_frame(
            &mut stream,
            &WardenControlMessage::Ready,
            hdr.correlation_id,
        )
        .expect("send Ready");

        // Wait for Terminate from the test, then send clean Exited.
        loop {
            match reader.read_next(&mut stream) {
                Ok(FrameRead::Frame(_, WardenControlMessage::Terminate { .. })) => {
                    let rec = ExitRecord {
                        record_version: rvisor_protocol::RECORD_VERSION,
                        job_id: start.job_id,
                        reason: ExitReason::Exited,
                        worker_id: start.worker_id,
                        epoch: start.epoch,
                        attempt: start.attempt,
                        exit_code: 0,
                        exited_at_unix_ms: now_unix_ms(),
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    };
                    let _ = write_warden_frame(&mut stream, &WardenControlMessage::Exited(rec), 0);
                    break;
                }
                Ok(FrameRead::Timeout) => continue,
                _ => break,
            }
        }
    }

    #[test]
    fn gpu_retry_drops_live_series_fds_before_cgroup_teardown_and_reregisters() {
        use std::os::unix::fs::PermissionsExt;

        use rvisor_protocol::{BlobId, BlobTag, SpawnItem, SpawnMode, SpawnSource};
        use rvisor_warden_gpu::inventory::parse_gpu_uuid;
        use rvisor_warden_gpu::scrub::GpuSlotKey;

        use crate::cgroup::job_cgroup_dir_name;
        use crate::gpu_broker::{
            DeviceCgroupFactory, DeviceCgroupHandle, DeviceRule, GpuBrokerConfig, GpuBrokerManager,
        };
        use crate::hooks::{GpuCleanupHook, GpuCleanupReason, GpuCleanupReport, GpuScrubAdapter};
        use crate::job_series::{
            SERIES_EXITED_RETENTION, SERIES_MAX_EXITED, SERIES_POINT_INTERVAL, SeriesColumns,
            SeriesRead,
        };

        #[derive(Debug)]
        struct NoopDeviceCgroup(PathBuf);
        impl DeviceCgroupHandle for NoopDeviceCgroup {
            fn path(&self) -> &Path {
                &self.0
            }
            fn confine(&self, _cmd: &mut std::process::Command) -> io::Result<()> {
                Ok(())
            }
            fn kill(&self) -> io::Result<()> {
                Ok(())
            }
            fn remove(self: Box<Self>) -> io::Result<()> {
                let _ = fs::remove_dir_all(&self.0);
                Ok(())
            }
            fn into_path(self: Box<Self>) -> PathBuf {
                self.0
            }
        }

        #[derive(Debug)]
        struct NoopDeviceCgroupFactory;
        impl DeviceCgroupFactory for NoopDeviceCgroupFactory {
            fn create(
                &self,
                parent: &Path,
                name: &str,
                _rules: &[DeviceRule],
            ) -> io::Result<Box<dyn DeviceCgroupHandle>> {
                let p = parent.join(name);
                fs::create_dir_all(&p)?;
                Ok(Box::new(NoopDeviceCgroup(p)))
            }
            fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle> {
                Box::new(NoopDeviceCgroup(path))
            }
        }

        #[derive(Debug)]
        struct SingleSlotAdapter {
            slot: GpuSlotKey,
        }
        impl GpuScrubAdapter for SingleSlotAdapter {
            fn clean_slot_count(&self, eligible: &dyn Fn(&GpuSlotKey) -> bool) -> usize {
                usize::from(eligible(&self.slot))
            }
            fn on_job_assign(&self, _job_id: JobId, _device_minors: &[u32]) -> Result<(), String> {
                Ok(())
            }
            fn acquire_clean_slots(
                &self,
                _job_id: JobId,
                count: u16,
                eligible: &dyn Fn(&GpuSlotKey) -> bool,
            ) -> Result<Vec<GpuSlotKey>, String> {
                assert!(eligible(&self.slot));
                assert_eq!(count, 1);
                Ok(vec![self.slot])
            }
            fn register_gpuio_broker(&self, _job_id: JobId, _broker_socket: PathBuf) {}
            fn on_job_cleanup(&self, job_id: JobId, _reason: GpuCleanupReason) -> GpuCleanupReport {
                GpuCleanupReport {
                    job_id,
                    slots_marked_dirty: 1,
                    brokers_detached: 1,
                }
            }
            fn on_worker_drain(&self) -> usize {
                0
            }
        }

        struct BrokerGuard {
            mgr: Arc<GpuBrokerManager>,
            job_id: JobId,
        }
        impl Drop for BrokerGuard {
            fn drop(&mut self) {
                let _ = self.mgr.cleanup_job(self.job_id);
            }
        }

        struct SeriesOrderProbeHook {
            cg_root: PathBuf,
            shared_slot: Mutex<Option<std::sync::Weak<WorkerShared>>>,
            after_spawn_count: Mutex<usize>,
            fds_present_at_exit_hook: Mutex<Vec<bool>>,
        }
        impl JobLifecycleHook for SeriesOrderProbeHook {
            fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
                let dir =
                    self.cg_root
                        .join(job_cgroup_dir_name(ctx.job_id, ctx.attempt.0, ctx.epoch));
                fs::write(dir.join("cpu.stat"), "usage_usec 3000000\n")?;
                fs::write(
                    dir.join("memory.current"),
                    format!("{}\n", 24 * 1024 * 1024u64),
                )?;
                fs::write(
                    dir.join("memory.peak"),
                    format!("{}\n", 56 * 1024 * 1024u64),
                )?;
                *self.after_spawn_count.lock().unwrap() += 1;
                Ok(())
            }

            fn on_exit_committed(&self, job_id: JobId, attempt: u32, _epoch: PlacementEpoch) {
                let present = self
                    .shared_slot
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|w| w.upgrade())
                    .is_some_and(|s| {
                        s.job_series()
                            .fds_for_live(job_id, Attempt(attempt))
                            .is_some()
                    });
                self.fds_present_at_exit_hook.lock().unwrap().push(present);
            }
        }

        let tmp = TestTempDir::new("rvisor-unit-gpu-retry-series");
        let cg_root = tmp.0.join("cg-root");
        fs::create_dir_all(&cg_root).unwrap();
        fs::write(cg_root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(cg_root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
        fs::write(cg_root.join("cgroup.procs"), "").unwrap();

        let sysfs = tmp.0.join("sysfs");
        let write_sysfs = |rel: &str, body: &str| {
            let p = sysfs.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        };
        let uuid_str = "GPU-11111111-2222-3333-4444-555555555555";
        write_sysfs(
            "proc/devices",
            "Character devices:\n195 nvidia\n236 nvidia-uvm\n510 nvidia-caps\n\nBlock devices:\n",
        );
        write_sysfs(
            "proc/driver/nvidia/version",
            "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.105.08  Release Build\n",
        );
        write_sysfs(
            "proc/driver/nvidia/gpus/0000:01:00.0/information",
            &format!(
                "Model: \t\t NVIDIA H100 80GB HBM3\n\
                 IRQ: \t\t 42\n\
                 GPU UUID: \t {uuid_str}\n\
                 Video BIOS: \t 96.00.89.00.01\n\
                 Bus Type: \t PCIe\n\
                 Bus Location: \t 0000:01:00.0\n\
                 Device Minor: \t 0\n\
                 GPU Excluded: \t No\n"
            ),
        );
        write_sysfs("sys/bus/pci/devices/0000:01:00.0/vendor", "0x10de\n");
        write_sysfs("sys/bus/pci/devices/0000:01:00.0/device", "0x2330\n");

        let broker_cgroups = tmp.0.join("broker-cg");
        let broker_state = tmp.0.join("broker-state");
        let driver_layer = tmp.0.join("driver-layer");
        fs::create_dir_all(&broker_cgroups).unwrap();
        fs::create_dir_all(&broker_state).unwrap();
        fs::create_dir_all(&driver_layer).unwrap();

        let broker_script = tmp.0.join("fake-broker.sh");
        fs::write(&broker_script, "#!/bin/sh\necho READY\nexec sleep 60\n").unwrap();
        fs::set_permissions(&broker_script, fs::Permissions::from_mode(0o755)).unwrap();

        let attempt_file = tmp.0.join("warden-attempt.txt");
        let test_exe = std::env::current_exe().expect("current_exe");
        let warden_script = tmp.0.join("fake-warden.sh");
        fs::write(
            &warden_script,
            format!(
                "#!/bin/sh\n\
                 SOCK=\"\"\n\
                 PREV=\"\"\n\
                 for arg in \"$@\"; do\n\
                   if [ \"$PREV\" = \"--control-socket\" ]; then SOCK=\"$arg\"; fi\n\
                   PREV=\"$arg\"\n\
                 done\n\
                 export RVISOR_TEST_GPU_RETRY_SERIES_SOCKET=\"$SOCK\"\n\
                 export RVISOR_TEST_GPU_RETRY_SERIES_ATTEMPT=\"{attempt}\"\n\
                 exec \"{exe}\" --exact worker::tests::gpu_retry_series_fake_warden_helper --nocapture\n",
                attempt = attempt_file.display(),
                exe = test_exe.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&warden_script, fs::Permissions::from_mode(0o755)).unwrap();

        let uid = crate::hooks::current_process_uid();
        let (broker_uid, broker_gid) = if uid == 0 { (65534, 65534) } else { (uid, uid) };
        let mut broker_cfg = GpuBrokerConfig::new(
            &broker_cgroups,
            &broker_state,
            &broker_script,
            broker_uid,
            broker_gid,
        );
        broker_cfg.sysfs_root = sysfs;
        broker_cfg.nvidia_driver_layer = Some(driver_layer);
        let broker_mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(
            broker_cfg,
            Arc::new(NoopDeviceCgroupFactory),
        ));

        let cg_hook = Arc::new(
            CgroupV2Hook::open(
                &cg_root,
                CgroupPolicy {
                    kill_drain_timeout: Duration::from_millis(5),
                    ..CgroupPolicy::default()
                },
            )
            .expect("open fake cgroup root"),
        );
        let probe_hook = Arc::new(SeriesOrderProbeHook {
            cg_root: cg_root.clone(),
            shared_slot: Mutex::new(None),
            after_spawn_count: Mutex::new(0),
            fds_present_at_exit_hook: Mutex::new(Vec::new()),
        });

        let t0 = 1_760_000_000_000u64;
        let clock_ms = Arc::new(AtomicU64::new(t0));
        let clock_ref = Arc::clone(&clock_ms);
        let series_store = JobSeriesStore::with_config(
            true,
            SERIES_POINT_INTERVAL,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            Arc::new(move || clock_ref.load(Ordering::Acquire)),
        );

        let slot = GpuSlotKey::whole_gpu(0, parse_gpu_uuid(uuid_str).unwrap());
        let mut shared_inner = Arc::try_unwrap(make_test_shared(
            &tmp,
            test_worker_state(60_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared_inner.warden_bin = warden_script;
        shared_inner.cgroup_hook = Some(Arc::clone(&cg_hook));
        shared_inner.job_series = series_store;
        // Forward after_spawn: cg_hook creates dir, probe_hook writes fake files, then job_series opens FDs.
        // Reverse on_exit_committed: probe_hook checks FDs are gone BEFORE cg_hook removes the dir.
        shared_inner.job_lifecycle_hooks = vec![
            Arc::clone(&cg_hook) as Arc<dyn JobLifecycleHook>,
            Arc::clone(&probe_hook) as Arc<dyn JobLifecycleHook>,
        ];
        shared_inner.gpu_broker = Some(Arc::clone(&broker_mgr));
        shared_inner.hooks.gpu_cleanup = GpuCleanupHook::new(Arc::new(SingleSlotAdapter { slot }));
        let shared = Arc::new(shared_inner);
        *probe_hook.shared_slot.lock().unwrap() = Some(Arc::downgrade(&shared));

        let job_id = JobId::new(9, 1);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(1);
        let _broker_guard = BrokerGuard {
            mgr: Arc::clone(&broker_mgr),
            job_id,
        };

        let (sock_path, exit_journal_path) = shared.sandbox_paths(job_id, attempt, epoch);
        let control = Arc::new(SandboxControl::new());
        shared.register_live_sandbox(
            ActiveSandboxRecord {
                job_id,
                request_id: [0x91; 16],
                attempt,
                epoch,
                worker_id: 1,
                limits: JobLimits {
                    cpu_millis: 1000,
                    memory_mib: 128,
                },
                deadline_unix_ms: u64::MAX,
                control_socket_path: sock_path.clone(),
                exit_journal_path: exit_journal_path.clone(),
                runtime: JobRuntime::Rvisor,
                is_image_build: false,
                process_pid: 0,
                process_start_ticks: 0,
            },
            Arc::clone(&control),
            PreemptionOutcome::Terminate,
            0,
            true,
            false,
        );

        let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cp_client = TcpStream::connect(cp_listener.local_addr().unwrap()).unwrap();
        let (mut cp_server, _) = cp_listener.accept().unwrap();
        cp_server
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let reply_writer = Arc::new(FrameWriter::with_protocol_version(
            cp_client,
            PROTOCOL_VERSION,
        ));

        let item = SpawnItem {
            gpu_count: 1,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [0x91; 16],
            job_id,
            tenant_id: 1,
            attempt,
            epoch,
            limits: JobLimits {
                cpu_millis: 1000,
                memory_mib: 128,
            },
            mode: SpawnMode::Clone,
            runtime: JobRuntime::Rvisor,
            source: SpawnSource::ColdBoot {
                spec: BlobId::new(BlobTag(1), [0xAB; 32]),
            },
            deadline_unix_ms: now_unix_ms() + 30_000,
            environment_id: 0,
            mesh_ids: [0; 4],
        };
        let spec = FreshLaunchSpec {
            item,
            worker_id: 1,
            correlation_id: 1,
            reply_writer,
            control: Arc::clone(&control),
            socket_path: sock_path,
            exit_journal_path,
            blob_dir: shared.blob_dir.clone(),
            runtime: JobRuntime::Rvisor,
            warden_bin: shared.warden_bin.clone(),
            inherit_warden_stdout: false,
            warden_protocol_version: PROTOCOL_VERSION,
            max_warden_protocol_version: PROTOCOL_VERSION,
            prestarted: None,
            console: None,
            job_dir: None,
        };
        let sup_handle = spawn_fresh_supervisor(Arc::clone(&shared), spec).expect("spawn");

        // Wait for Ready from the retried attempt.
        let (_, msg) = read_worker_frame(&mut cp_server)
            .expect("read ready frame")
            .expect("expected SpawnReadyEvent");
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        assert!(
            matches!(ev.outcome, ReadyOutcome::Ready { .. }),
            "expected Ready after GPU retry, got {:?}",
            ev.outcome
        );

        // Retried attempt must be registered with fresh live FDs and sample cleanly.
        assert!(
            shared.job_series().fds_for_live(job_id, attempt).is_some(),
            "restarted attempt must re-register live series descriptors"
        );
        clock_ms.fetch_add(10_000, Ordering::AcqRel);
        let mut due_fds = Vec::new();
        let mut samples_buf = Vec::new();
        shared.sample_job_series_round(&mut due_fds, &mut samples_buf);

        // Terminate cleanly and wait for supervisor exit.
        clock_ms.fetch_add(2_000, Ordering::AcqRel);
        let cg_dir = cg_root.join(job_cgroup_dir_name(job_id, attempt.0, epoch));
        fs::write(cg_dir.join("cpu.stat"), "usage_usec 3500000\n").unwrap();
        fs::write(
            cg_dir.join("memory.current"),
            format!("{}\n", 28 * 1024 * 1024u64),
        )
        .unwrap();
        fs::write(
            cg_dir.join("memory.peak"),
            format!("{}\n", 40 * 1024 * 1024u64),
        )
        .unwrap();
        let _ = control.request_terminate(1_000);
        sup_handle.join().unwrap();

        assert_eq!(*probe_hook.after_spawn_count.lock().unwrap(), 2);
        let fds_at_exit = probe_hook.fds_present_at_exit_hook.lock().unwrap().clone();
        assert_eq!(
            fds_at_exit,
            vec![false, false],
            "live series descriptors must be dropped BEFORE on_exit_committed on retry and exit"
        );
        assert_eq!(
            shared.read_job_series(job_id, attempt, 0, u64::MAX),
            SeriesRead::Points {
                epoch,
                interval_ms: 10_000,
                peaks_sampled: false,
                columns: SeriesColumns {
                    t_unix_ms: vec![t0 + 10_000, t0 + 12_000],
                    cpu_usec_total: vec![3_000_000, 3_500_000],
                    memory_bytes: vec![24 * 1024 * 1024, 28 * 1024 * 1024],
                    memory_peak_bytes: vec![56 * 1024 * 1024, 40 * 1024 * 1024],
                },
            }
        );
    }

    #[test]
    fn spec_options_fake_warden_helper() {
        use std::os::unix::net::UnixListener;

        use rvisor_warden_control::WardenControlMessage;
        use rvisor_worker_switch::WardenShmNicHandle;

        use crate::wire::{FrameRead, WardenFrameReader, write_warden_frame};

        let Ok(sock_path) = std::env::var("RVISOR_TEST_SPEC_OPT_CONTROL_SOCKET") else {
            return;
        };
        if let Ok(pid_file) = std::env::var("RVISOR_TEST_SPEC_OPT_PID_FILE") {
            let _ = fs::write(&pid_file, format!("{}\n", std::process::id()));
        }
        let nic_sock = std::env::var("RVISOR_TEST_SPEC_OPT_NIC_SOCKET")
            .ok()
            .filter(|s| !s.is_empty());

        let hard_deadline = Instant::now() + Duration::from_secs(15);

        let nic_thread = nic_sock.map(|path| {
            let _ = fs::remove_file(&path);
            let listener = UnixListener::bind(&path).expect("bind nic socket");
            listener.set_nonblocking(true).unwrap();
            thread::spawn(move || {
                while Instant::now() < hard_deadline {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _handle = WardenShmNicHandle::attach_from_peer_default(&stream);
                            return _handle.ok();
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return None,
                    }
                }
                None
            })
        });

        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind control socket");
        let (mut stream, _) = listener.accept().expect("accept control socket");
        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
        let mut reader = WardenFrameReader::new();
        let mut started = None;
        while Instant::now() < hard_deadline {
            match reader.read_next(&mut stream) {
                Ok(FrameRead::Frame(_, WardenControlMessage::StartColdBoot(s))) => {
                    started = Some((s.job_id, s.worker_id, s.epoch, s.attempt));
                    break;
                }
                Ok(FrameRead::Frame(_, WardenControlMessage::StartFromManifest(s))) => {
                    started = Some((s.job_id, s.worker_id, s.epoch, s.attempt));
                    break;
                }
                Ok(FrameRead::Timeout) => continue,
                Ok(FrameRead::Frame(_, _)) => continue,
                Ok(FrameRead::Eof) | Err(_) => return,
            }
        }
        let Some((job_id, worker_id, epoch, attempt)) = started else {
            return;
        };
        let _nic_guard = nic_thread.and_then(|t| t.join().ok().flatten());
        let _ = write_warden_frame(&mut stream, &WardenControlMessage::Ready, 1);

        while Instant::now() < hard_deadline {
            match reader.read_next(&mut stream) {
                Ok(FrameRead::Frame(_, WardenControlMessage::Terminate(_))) => {
                    let _ = write_warden_frame(
                        &mut stream,
                        &WardenControlMessage::Exited(ExitRecord {
                            record_version: rvisor_protocol::RECORD_VERSION,
                            job_id,
                            reason: ExitReason::Killed,
                            worker_id,
                            epoch,
                            attempt,
                            exit_code: 0,
                            exited_at_unix_ms: now_unix_ms(),
                            cpu_usec_total: 0,
                            mem_byte_ms_total: 0,
                        }),
                        2,
                    );
                    return;
                }
                Ok(FrameRead::Timeout) => continue,
                Ok(FrameRead::Frame(_, _)) => continue,
                Ok(FrameRead::Eof) | Err(_) => return,
            }
        }
    }

    fn write_spec_options_warden_launcher(dir: &Path, name: &str, pid_file: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let test_exe = std::env::current_exe().expect("current_exe");
        let script = dir.join(format!("{name}.sh"));
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 SOCK=\"\"\n\
                 NIC=\"\"\n\
                 PREV=\"\"\n\
                 for arg in \"$@\"; do\n\
                   if [ \"$PREV\" = \"--control-socket\" ]; then SOCK=\"$arg\"; fi\n\
                   if [ \"$PREV\" = \"--nic-socket\" ]; then NIC=\"$arg\"; fi\n\
                   PREV=\"$arg\"\n\
                 done\n\
                 export RVISOR_TEST_SPEC_OPT_CONTROL_SOCKET=\"$SOCK\"\n\
                 export RVISOR_TEST_SPEC_OPT_NIC_SOCKET=\"$NIC\"\n\
                 export RVISOR_TEST_SPEC_OPT_PID_FILE=\"{pid}\"\n\
                 exec \"{exe}\" --exact worker::tests::spec_options_fake_warden_helper --nocapture\n",
                pid = pid_file.display(),
                exe = test_exe.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn test_net_policy_bytes() -> (Vec<u8>, rvisor_worker_switch::EgressPolicy) {
        use std::net::Ipv4Addr;

        use rvisor_worker_switch::{
            CidrProto, CidrRule, IpCidr, NetPolicySpec, PortRange, RuleAction,
        };

        let spec = NetPolicySpec {
            default_action: RuleAction::Deny,
            allow_http_host_on_port_80: false,
            cidr_rules: vec![
                CidrRule::allow(IpCidr::v4(Ipv4Addr::new(198, 51, 100, 10), 32))
                    .with_proto(CidrProto::Tcp)
                    .with_ports(PortRange { lo: 443, hi: 443 }),
            ],
            domain_rules: Vec::new(),
        };
        let bytes = spec.encode().unwrap();
        let compiled = spec.compile();
        (bytes, compiled)
    }

    fn make_spec_options_launch(
        shared: &Arc<WorkerShared>,
        job_id: JobId,
        source: SpawnSource,
        mode: rvisor_protocol::SpawnMode,
        job_dir: Option<PathBuf>,
    ) -> (FreshLaunchSpec, Arc<SandboxControl>, TcpStream) {
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(1);
        let (socket_path, exit_journal_path) = shared.sandbox_paths(job_id, attempt, epoch);
        let runtime = if job_dir.is_some() {
            JobRuntime::Bare
        } else {
            JobRuntime::Rvisor
        };
        let control = Arc::new(SandboxControl::new());
        let req_id = [job_id.sequence as u8; 16];
        shared.register_live_sandbox(
            ActiveSandboxRecord {
                job_id,
                request_id: req_id,
                attempt,
                epoch,
                worker_id: 1,
                limits: JobLimits {
                    cpu_millis: 500,
                    memory_mib: 64,
                },
                deadline_unix_ms: now_unix_ms() + 30_000,
                control_socket_path: socket_path.clone(),
                exit_journal_path: exit_journal_path.clone(),
                runtime,
                is_image_build: false,
                process_pid: 0,
                process_start_ticks: 0,
            },
            Arc::clone(&control),
            PreemptionOutcome::Terminate,
            0,
            false,
            false,
        );

        let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cp_client = TcpStream::connect(cp_listener.local_addr().unwrap()).unwrap();
        let (cp_server, _) = cp_listener.accept().unwrap();
        cp_server
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let reply_writer = Arc::new(FrameWriter::with_protocol_version(
            cp_client,
            PROTOCOL_VERSION,
        ));

        let spec = FreshLaunchSpec {
            item: SpawnItem {
                request_id: req_id,
                job_id,
                tenant_id: 1,
                attempt,
                epoch,
                limits: JobLimits {
                    cpu_millis: 500,
                    memory_mib: 64,
                },
                mode,
                source,
                deadline_unix_ms: now_unix_ms() + 30_000,
                environment_id: 0,
                mesh_ids: [0; 4],
                runtime,
                gpu_count: 0,
                gpu_kind: rvisor_protocol::GpuKind::ANY,
            },
            worker_id: 1,
            correlation_id: 1,
            reply_writer,
            control: Arc::clone(&control),
            socket_path,
            exit_journal_path,
            blob_dir: shared.blob_dir.clone(),
            runtime,
            warden_bin: shared.warden_bin.clone(),
            inherit_warden_stdout: false,
            warden_protocol_version: PROTOCOL_VERSION,
            max_warden_protocol_version: PROTOCOL_VERSION,
            prestarted: None,
            console: None,
            job_dir,
        };
        (spec, control, cp_server)
    }

    #[test]
    fn cold_boot_spec_options_apply_net_policy_and_default_when_unset() {
        use std::net::{Ipv4Addr, Ipv6Addr};

        use rvisor_blob::{
            BlobClass, BlobStore, BlobTag, ColdBootOptions, ColdBootSpec, HashAlgorithm,
            LocalDirStore,
        };
        use rvisor_protocol::SpawnMode;
        use rvisor_worker_switch::{EgressPolicy, IpCidr};

        use crate::net::{EgressUplinkMode, NetConfig};

        let tmp = TestTempDir::new("rvisor-unit-spec-opt-net");
        let pid_file = tmp.0.join("warden.pid");
        let warden_bin = write_spec_options_warden_launcher(&tmp.0, "ok-warden", &pid_file);

        let net_cfg = NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&net_cfg, 1, 0, [7; 32]).unwrap();
        let default_host_policy = EgressPolicy::allow_cidrs([
            IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0),
            IpCidr::v6(Ipv6Addr::UNSPECIFIED, 0),
        ]);

        let mut shared_inner = Arc::try_unwrap(make_test_shared(
            &tmp,
            test_worker_state(60_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared_inner.warden_bin = warden_bin;
        shared_inner.net = Some(net);
        let shared = Arc::new(shared_inner);

        let store = LocalDirStore::open(&shared.blob_dir).unwrap();
        let (elf_id, _) = store.put_data(b"\x7fELF-test").unwrap();
        let (policy_bytes, expected_policy) = test_net_policy_bytes();
        assert_ne!(expected_policy.digest(), default_host_policy.digest());

        let (spec_with_policy, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image: elf_id,
                argv: vec!["/bin/app".into()],
                env: Vec::new(),
                tty: false,
                options: ColdBootOptions {
                    net_policy: Some(policy_bytes),
                    ..Default::default()
                },
            })
            .unwrap();
        let (spec_no_options, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image: elf_id,
                argv: vec!["/bin/app".into()],
                env: Vec::new(),
                tty: false,
                options: ColdBootOptions::default(),
            })
            .unwrap();

        // 1. Cold boot with policy bytes -> switch holds that job's compiled policy.
        let job_policy = JobId::new(1, 101);
        let (launch, control, mut cp) = make_spec_options_launch(
            &shared,
            job_policy,
            SpawnSource::ColdBoot {
                spec: spec_with_policy,
            },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        assert!(
            matches!(ev.outcome, ReadyOutcome::Ready { .. }),
            "expected Ready, got {:?}",
            ev.outcome
        );
        let state = shared
            .net()
            .unwrap()
            .switch()
            .export_sandbox_state(job_policy)
            .unwrap();
        assert_eq!(state.policy_digest, expected_policy.digest());
        let _ = control.request_terminate(1_000);
        handle.join().unwrap();
        assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);

        // 2. Cold boot with no options -> worker default policy.
        let job_default = JobId::new(1, 102);
        let (launch, control, mut cp) = make_spec_options_launch(
            &shared,
            job_default,
            SpawnSource::ColdBoot {
                spec: spec_no_options,
            },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        assert!(
            matches!(ev.outcome, ReadyOutcome::Ready { .. }),
            "expected Ready, got {:?}",
            ev.outcome
        );
        let state = shared
            .net()
            .unwrap()
            .switch()
            .export_sandbox_state(job_default)
            .unwrap();
        assert_eq!(state.policy_digest, default_host_policy.digest());
        let _ = control.request_terminate(1_000);
        handle.join().unwrap();
        assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);

        // 3. Start from a manifest carrying a non-zero spec blob -> same job policy.
        let job_resume = JobId::new(1, 103);
        let fake_manifest = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0x44; 32],
        );
        let (launch, control, mut cp) = make_spec_options_launch(
            &shared,
            job_resume,
            SpawnSource::Manifest {
                manifest: fake_manifest,
                spec: spec_with_policy,
            },
            SpawnMode::Resume,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        assert!(
            matches!(ev.outcome, ReadyOutcome::Ready { .. }),
            "expected Ready, got {:?}",
            ev.outcome
        );
        let state = shared
            .net()
            .unwrap()
            .switch()
            .export_sandbox_state(job_resume)
            .unwrap();
        assert_eq!(state.policy_digest, expected_policy.digest());
        let _ = control.request_terminate(1_000);
        handle.join().unwrap();

        shared.net().unwrap().stop();
    }

    #[test]
    fn spec_options_errors_fail_launch_without_block_pager_or_warden() {
        use std::net::Ipv4Addr;
        use std::os::unix::net::UnixListener;

        use rvisor_blob::{
            BlobClass, BlobStore, BlobTag, ColdBootOptions, ColdBootSpec, HashAlgorithm,
            LocalDirStore, format_key, hash_index,
        };
        use rvisor_protocol::SpawnMode;

        use crate::net::{EgressUplinkMode, NetConfig};
        use crate::supervisor::MAX_COLD_BOOT_SPEC_BYTES;

        let tmp = TestTempDir::new("rvisor-unit-spec-opt-err");
        let admin_sock = tmp.0.join("pager-admin.sock");
        let admin_listener = UnixListener::bind(&admin_sock).unwrap();
        admin_listener.set_nonblocking(true).unwrap();
        let pager_hook = Arc::new(PagerLifecycleHook::new(&admin_sock));

        let net_cfg = NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&net_cfg, 1, 0, [8; 32]).unwrap();

        let pid_file = tmp.0.join("warden.pid");
        let warden_bin = write_spec_options_warden_launcher(&tmp.0, "err-warden", &pid_file);

        let mut shared_inner = Arc::try_unwrap(make_test_shared(
            &tmp,
            test_worker_state(60_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared_inner.warden_bin = warden_bin;
        shared_inner.net = Some(net);
        shared_inner.job_lifecycle_hooks =
            vec![Arc::clone(&pager_hook) as Arc<dyn JobLifecycleHook>];
        let shared = Arc::new(shared_inner);

        let store = LocalDirStore::open(&shared.blob_dir).unwrap();
        let (elf_id, _) = store.put_data(b"\x7fELF-test").unwrap();

        // 1. Invalid policy bytes: fails at net.attach, no egress block, no pager, warden killed.
        let (bad_policy_spec, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image: elf_id,
                argv: vec!["/bin/app".into()],
                env: Vec::new(),
                tty: false,
                options: ColdBootOptions {
                    net_policy: Some(b"not-a-policy".to_vec()),
                    ..Default::default()
                },
            })
            .unwrap();
        let (launch, _control, mut cp) = make_spec_options_launch(
            &shared,
            JobId::new(1, 201),
            SpawnSource::ColdBoot {
                spec: bad_policy_spec,
            },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        handle.join().unwrap();
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        match ev.outcome {
            ReadyOutcome::Failed { message, .. } => assert!(
                message.contains("invalid network policy"),
                "expected invalid policy message, got: {message}"
            ),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
        assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
        assert_eq!(shared.net().unwrap().switch().registered_sandbox_count(), 0);
        assert_eq!(pager_hook.tracked_count(), 0);
        assert_eq!(
            admin_listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock,
            "invalid policy must not contact pager"
        );
        let spawned_pid: u32 = fs::read_to_string(&pid_file)
            .expect("warden pid written")
            .trim()
            .parse()
            .unwrap();
        #[cfg(target_os = "linux")]
        assert!(
            !Path::new(&format!("/proc/{spawned_pid}")).exists(),
            "warden pid {spawned_pid} must be killed and reaped"
        );
        let _ = fs::remove_file(&pid_file);

        // 2. Missing spec blob: fails before spawn, no egress block, no pager, no warden.
        let missing_spec = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0xDD; 32],
        );
        let (launch, _control, mut cp) = make_spec_options_launch(
            &shared,
            JobId::new(1, 202),
            SpawnSource::ColdBoot { spec: missing_spec },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        handle.join().unwrap();
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        match ev.outcome {
            ReadyOutcome::Failed { message, .. } => assert!(
                message.contains("not found"),
                "expected missing spec message, got: {message}"
            ),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
        assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
        assert_eq!(pager_hook.tracked_count(), 0);
        assert_eq!(
            admin_listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(
            !pid_file.exists(),
            "missing spec blob must fail before spawning a warden"
        );

        // 3. Oversized spec blob: refused before reading whole, no block, no pager, no warden.
        let oversized_bytes = vec![0x5Au8; MAX_COLD_BOOT_SPEC_BYTES as usize + 1];
        let oversized_id = hash_index(&oversized_bytes);
        let oversized_path = shared.blob_dir.join(format_key(&oversized_id).unwrap());
        fs::create_dir_all(oversized_path.parent().unwrap()).unwrap();
        fs::write(&oversized_path, &oversized_bytes).unwrap();

        let (launch, _control, mut cp) = make_spec_options_launch(
            &shared,
            JobId::new(1, 203),
            SpawnSource::ColdBoot { spec: oversized_id },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        handle.join().unwrap();
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        match ev.outcome {
            ReadyOutcome::Failed { message, .. } => assert!(
                message.contains("exceeds maximum"),
                "expected oversized spec message, got: {message}"
            ),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
        assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
        assert_eq!(pager_hook.tracked_count(), 0);
        assert_eq!(
            admin_listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(
            !pid_file.exists(),
            "oversized spec blob must fail before spawning a warden"
        );

        // 4. Corrupt / undecodable spec blob whose bytes hash to spec_id: fails before spawn.
        let corrupt_bytes = b"not-a-valid-cold-boot-spec";
        let corrupt_id = hash_index(corrupt_bytes);
        let corrupt_path = shared.blob_dir.join(format_key(&corrupt_id).unwrap());
        fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
        fs::write(&corrupt_path, corrupt_bytes).unwrap();

        let (launch, _control, mut cp) = make_spec_options_launch(
            &shared,
            JobId::new(1, 204),
            SpawnSource::ColdBoot { spec: corrupt_id },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        handle.join().unwrap();
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        match ev.outcome {
            ReadyOutcome::Failed { message, .. } => assert!(
                message.contains("failed to decode spec blob"),
                "expected decode failure message, got: {message}"
            ),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
        assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
        assert_eq!(shared.net().unwrap().switch().registered_sandbox_count(), 0);
        assert_eq!(pager_hook.tracked_count(), 0);
        assert_eq!(
            admin_listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(
            !pid_file.exists(),
            "corrupt spec blob must fail before spawning a warden"
        );

        // 5. Digest mismatch: valid encoded ColdBootSpec bytes stored at a different spec_id path.
        let valid_spec_bytes = ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/app".into()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        }
        .encode()
        .unwrap();
        let tampered_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0xCC; 32],
        );
        assert_ne!(hash_index(&valid_spec_bytes), tampered_id);
        let tampered_path = shared.blob_dir.join(format_key(&tampered_id).unwrap());
        fs::create_dir_all(tampered_path.parent().unwrap()).unwrap();
        fs::write(&tampered_path, &valid_spec_bytes).unwrap();

        let (launch, _control, mut cp) = make_spec_options_launch(
            &shared,
            JobId::new(1, 205),
            SpawnSource::ColdBoot { spec: tampered_id },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        handle.join().unwrap();
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        match ev.outcome {
            ReadyOutcome::Failed { message, .. } => assert!(
                message.contains("digest mismatch"),
                "expected digest mismatch message, got: {message}"
            ),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
        assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
        assert_eq!(shared.net().unwrap().switch().registered_sandbox_count(), 0);
        assert_eq!(pager_hook.tracked_count(), 0);
        assert_eq!(
            admin_listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(
            !pid_file.exists(),
            "digest mismatch spec blob must fail before spawning a warden"
        );

        shared.net().unwrap().stop();
    }

    #[test]
    fn worker_without_net_refuses_spec_with_net_policy() {
        use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore};
        use rvisor_protocol::SpawnMode;

        let tmp = TestTempDir::new("rvisor-unit-no-net-policy");
        let pid_file = tmp.0.join("warden.pid");
        let warden_bin = write_spec_options_warden_launcher(&tmp.0, "no-net-warden", &pid_file);

        let mut shared_inner = Arc::try_unwrap(make_test_shared(
            &tmp,
            test_worker_state(60_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared_inner.warden_bin = warden_bin;
        let shared = Arc::new(shared_inner);

        let store = LocalDirStore::open(&shared.blob_dir).unwrap();
        let (elf_id, _) = store.put_data(b"\x7fELF-test").unwrap();
        let (policy_bytes, _) = test_net_policy_bytes();
        let (spec_id, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image: elf_id,
                argv: vec!["/bin/app".into()],
                env: Vec::new(),
                tty: false,
                options: ColdBootOptions {
                    net_policy: Some(policy_bytes),
                    ..Default::default()
                },
            })
            .unwrap();

        let (launch, _control, mut cp) = make_spec_options_launch(
            &shared,
            JobId::new(1, 301),
            SpawnSource::ColdBoot { spec: spec_id },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        handle.join().unwrap();
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        match ev.outcome {
            ReadyOutcome::Failed { message, .. } => {
                assert!(
                    message.contains("net_policy") && message.contains("--net"),
                    "expected --net refusal message, got: {message}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(!pid_file.exists());
    }

    #[test]
    fn bare_job_does_not_read_spec_in_worker() {
        use std::net::Ipv4Addr;

        use rvisor_blob::{format_key, hash_index};
        use rvisor_protocol::SpawnMode;

        use crate::net::{EgressUplinkMode, NetConfig};
        use crate::supervisor::MAX_COLD_BOOT_SPEC_BYTES;

        let tmp = TestTempDir::new("rvisor-unit-bare-no-spec-read");
        let pid_file = tmp.0.join("bare.pid");
        let warden_bin = write_spec_options_warden_launcher(&tmp.0, "bare-stub", &pid_file);

        let net_cfg = NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&net_cfg, 1, 0, [9; 32]).unwrap();

        let mut shared_inner = Arc::try_unwrap(make_test_shared(
            &tmp,
            test_worker_state(60_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared_inner.warden_bin = warden_bin;
        shared_inner.net = Some(net);
        let shared = Arc::new(shared_inner);

        // Store an oversized spec blob that an `rvisor` job would reject before spawn.
        let oversized_bytes = vec![0x77u8; MAX_COLD_BOOT_SPEC_BYTES as usize + 1];
        let oversized_id = hash_index(&oversized_bytes);
        let oversized_path = shared.blob_dir.join(format_key(&oversized_id).unwrap());
        fs::create_dir_all(oversized_path.parent().unwrap()).unwrap();
        fs::write(&oversized_path, &oversized_bytes).unwrap();

        let job_id = JobId::new(1, 401);
        let (_, exit_journal_path) = shared.sandbox_paths(job_id, Attempt(1), PlacementEpoch(1));
        let bare_job_dir = crate::bare::job_dir(&exit_journal_path);
        fs::create_dir_all(&bare_job_dir).unwrap();

        let (launch, control, mut cp) = make_spec_options_launch(
            &shared,
            job_id,
            SpawnSource::Bare { spec: oversized_id },
            SpawnMode::Clone,
            Some(bare_job_dir),
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        assert!(
            matches!(ev.outcome, ReadyOutcome::Ready { .. }),
            "worker must leave spec reading to bare supervisor, got {:?}",
            ev.outcome
        );
        assert!(pid_file.exists(), "bare supervisor process must have run");
        assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
        assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);

        let _ = control.request_terminate(1_000);
        handle.join().unwrap();
        shared.net().unwrap().stop();
    }

    #[test]
    fn fifo_at_spec_path_fails_launch_promptly_without_blocking() {
        use std::net::Ipv4Addr;
        use std::os::unix::net::UnixListener;
        use std::process::Command;

        use rvisor_blob::{BlobClass, BlobTag, HashAlgorithm, format_key};
        use rvisor_protocol::SpawnMode;

        use crate::net::{EgressUplinkMode, NetConfig};

        let tmp = TestTempDir::new("rvisor-unit-spec-fifo");
        let admin_sock = tmp.0.join("pager-admin.sock");
        let admin_listener = UnixListener::bind(&admin_sock).unwrap();
        admin_listener.set_nonblocking(true).unwrap();
        let pager_hook = Arc::new(PagerLifecycleHook::new(&admin_sock));

        let net_cfg = NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&net_cfg, 1, 0, [10; 32]).unwrap();

        let pid_file = tmp.0.join("warden.pid");
        let warden_bin = write_spec_options_warden_launcher(&tmp.0, "fifo-warden", &pid_file);

        let mut shared_inner = Arc::try_unwrap(make_test_shared(
            &tmp,
            test_worker_state(60_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared_inner.warden_bin = warden_bin;
        shared_inner.net = Some(net);
        shared_inner.job_lifecycle_hooks =
            vec![Arc::clone(&pager_hook) as Arc<dyn JobLifecycleHook>];
        let shared = Arc::new(shared_inner);

        let fifo_spec_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0xF1; 32],
        );
        let fifo_path = shared.blob_dir.join(format_key(&fifo_spec_id).unwrap());
        fs::create_dir_all(fifo_path.parent().unwrap()).unwrap();
        let status = Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("invoke mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");

        let (launch, _control, mut cp) = make_spec_options_launch(
            &shared,
            JobId::new(1, 501),
            SpawnSource::ColdBoot { spec: fifo_spec_id },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            let msg = read_worker_frame(&mut cp).unwrap().unwrap().1;
            let _ = tx.send(msg);
        });

        let msg = match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(msg) => msg,
            Err(_) => {
                // Unblock a hung O_RDONLY open on the FIFO so teardown can finish cleanly.
                let unblock_path = fifo_path.clone();
                let _ = thread::spawn(move || {
                    let _ = fs::OpenOptions::new().write(true).open(&unblock_path);
                });
                let _ = handle.join();
                let _ = reader.join();
                shared.net().unwrap().stop();
                panic!("launch hung on FIFO at spec path instead of failing promptly");
            }
        };
        handle.join().unwrap();
        reader.join().unwrap();

        let WorkerMessage::SpawnReadyEvent(ev) = msg else {
            panic!("expected SpawnReadyEvent, got {msg:?}");
        };
        match ev.outcome {
            ReadyOutcome::Failed { message, .. } => assert!(
                message.contains("not a regular file"),
                "expected non-regular-file message, got: {message}"
            ),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
        assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
        assert_eq!(pager_hook.tracked_count(), 0);
        assert_eq!(
            admin_listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(
            !pid_file.exists(),
            "FIFO at spec path must fail before spawning a warden"
        );

        shared.net().unwrap().stop();
    }

    #[test]
    fn warden_spawn_and_pool_pass_net_policy_enforced_only_with_net() {
        use std::net::Ipv4Addr;
        use std::os::unix::fs::PermissionsExt;

        use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
        use rvisor_protocol::SpawnMode;

        use crate::net::{EgressUplinkMode, NetConfig};
        use crate::pool::{WardenPool, WardenPoolConfig};

        let tmp = TestTempDir::new("rvisor-unit-warden-net-args");
        let test_exe = std::env::current_exe().expect("current_exe");

        let write_arg_recording_warden = |name: &str, args_file: &Path, pid_file: &Path| {
            let script = tmp.0.join(format!("{name}.sh"));
            fs::write(
                &script,
                format!(
                    "#!/bin/sh\n\
                     printf '%s\\n' \"$@\" > \"{args}.$$\"\n\
                     mv -f \"{args}.$$\" \"{args}\"\n\
                     SOCK=\"\"\n\
                     NIC=\"\"\n\
                     PREV=\"\"\n\
                     for arg in \"$@\"; do\n\
                       if [ \"$PREV\" = \"--control-socket\" ]; then SOCK=\"$arg\"; fi\n\
                       if [ \"$PREV\" = \"--nic-socket\" ]; then NIC=\"$arg\"; fi\n\
                       PREV=\"$arg\"\n\
                     done\n\
                     export RVISOR_TEST_SPEC_OPT_CONTROL_SOCKET=\"$SOCK\"\n\
                     export RVISOR_TEST_SPEC_OPT_NIC_SOCKET=\"$NIC\"\n\
                     export RVISOR_TEST_SPEC_OPT_PID_FILE=\"{pid}\"\n\
                     exec \"{exe}\" --exact worker::tests::spec_options_fake_warden_helper --nocapture\n",
                    args = args_file.display(),
                    pid = pid_file.display(),
                    exe = test_exe.display(),
                ),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            script
        };

        // 1. Fresh launch WITH --net: passes both --nic-socket and --net-policy-enforced.
        let with_net_args_file = tmp.0.join("fresh-with-net.args");
        let with_net_pid = tmp.0.join("fresh-with-net.pid");
        let with_net_bin =
            write_arg_recording_warden("fresh-with-net", &with_net_args_file, &with_net_pid);
        let net_cfg = NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&net_cfg, 1, 0, [11; 32]).unwrap();
        let mut shared_with_net = Arc::try_unwrap(make_test_shared(
            &tmp,
            test_worker_state(60_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared_with_net.warden_bin = with_net_bin;
        shared_with_net.net = Some(net);
        let shared_with_net = Arc::new(shared_with_net);

        let store = LocalDirStore::open(&shared_with_net.blob_dir).unwrap();
        let (elf_id, _) = store.put_data(b"\x7fELF-test").unwrap();
        let (plain_spec, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image: elf_id,
                argv: vec!["/bin/app".into()],
                env: Vec::new(),
                tty: false,
                options: Default::default(),
            })
            .unwrap();

        let (launch, control, mut cp) = make_spec_options_launch(
            &shared_with_net,
            JobId::new(1, 601),
            SpawnSource::ColdBoot { spec: plain_spec },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared_with_net), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        assert!(matches!(
            msg,
            WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                outcome: ReadyOutcome::Ready { .. },
                ..
            })
        ));
        let _ = control.request_terminate(1_000);
        handle.join().unwrap();
        shared_with_net.net().unwrap().stop();

        let fresh_with_net_args: Vec<String> = fs::read_to_string(&with_net_args_file)
            .unwrap()
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert!(
            fresh_with_net_args.iter().any(|a| a == "--nic-socket"),
            "fresh launch with --net must pass --nic-socket: {fresh_with_net_args:?}"
        );
        assert!(
            fresh_with_net_args
                .iter()
                .any(|a| a == "--net-policy-enforced"),
            "fresh launch with --net must pass --net-policy-enforced: {fresh_with_net_args:?}"
        );

        // 2. Fresh launch WITHOUT --net: passes neither --nic-socket nor --net-policy-enforced.
        let no_net_args_file = tmp.0.join("fresh-no-net.args");
        let no_net_pid = tmp.0.join("fresh-no-net.pid");
        let no_net_bin = write_arg_recording_warden("fresh-no-net", &no_net_args_file, &no_net_pid);
        let mut shared_no_net = Arc::try_unwrap(make_test_shared(
            &tmp,
            test_worker_state(60_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        ))
        .ok()
        .expect("unique Arc");
        shared_no_net.warden_bin = no_net_bin;
        let shared_no_net = Arc::new(shared_no_net);

        let (launch, control, mut cp) = make_spec_options_launch(
            &shared_no_net,
            JobId::new(1, 602),
            SpawnSource::ColdBoot { spec: plain_spec },
            SpawnMode::Clone,
            None,
        );
        let handle = spawn_fresh_supervisor(Arc::clone(&shared_no_net), launch).unwrap();
        let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        assert!(matches!(
            msg,
            WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                outcome: ReadyOutcome::Ready { .. },
                ..
            })
        ));
        let _ = control.request_terminate(1_000);
        handle.join().unwrap();

        let fresh_no_net_args: Vec<String> = fs::read_to_string(&no_net_args_file)
            .unwrap()
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert!(
            !fresh_no_net_args.iter().any(|a| a == "--nic-socket"),
            "fresh launch without --net must not pass --nic-socket: {fresh_no_net_args:?}"
        );
        assert!(
            !fresh_no_net_args
                .iter()
                .any(|a| a == "--net-policy-enforced"),
            "fresh launch without --net must not pass --net-policy-enforced: {fresh_no_net_args:?}"
        );

        // 3. Pre-started pool WITH nic_socket=true and WITH nic_socket=false.
        for (nic_socket, label) in [(true, "pool-with-net"), (false, "pool-no-net")] {
            let pool_args_file = tmp.0.join(format!("{label}.args"));
            let pool_pid = tmp.0.join(format!("{label}.pid"));
            let pool_bin = write_arg_recording_warden(label, &pool_args_file, &pool_pid);
            let sock_dir = tmp.0.join(format!("{label}-socks"));
            fs::create_dir_all(&sock_dir).unwrap();
            let pool = WardenPool::start(WardenPoolConfig {
                target_size: 1,
                warden_bin: pool_bin,
                blob_dir: shared_no_net.blob_dir.clone(),
                socket_dir: sock_dir,
                inherit_stdout: false,
                nic_socket,
            })
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let prestarted = loop {
                if let Some(p) = pool.try_acquire() {
                    break p;
                }
                assert!(
                    Instant::now() < deadline,
                    "pool {label} never produced a warden"
                );
                thread::sleep(Duration::from_millis(10));
            };
            drop(prestarted);
            pool.shutdown();

            let pool_args: Vec<String> = fs::read_to_string(&pool_args_file)
                .unwrap()
                .lines()
                .map(ToOwned::to_owned)
                .collect();
            assert_eq!(
                pool_args.iter().any(|a| a == "--nic-socket"),
                nic_socket,
                "{label}: --nic-socket mismatch in {pool_args:?}"
            );
            assert_eq!(
                pool_args.iter().any(|a| a == "--net-policy-enforced"),
                nic_socket,
                "{label}: --net-policy-enforced mismatch in {pool_args:?}"
            );
        }
    }

    fn make_outbox_record(
        job_id: JobId,
        attempt: u32,
        epoch: u64,
        reason: ExitReason,
        result: BlobId,
    ) -> (ExitOutboxKey, ExitOutboxRecord) {
        let key = (job_id, Attempt(attempt), PlacementEpoch(epoch));
        let rec = ExitOutboxRecord {
            record: ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id,
                reason,
                worker_id: 1,
                epoch: PlacementEpoch(epoch),
                attempt: Attempt(attempt),
                exit_code: 0,
                exited_at_unix_ms: 1_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result,
        };
        (key, rec)
    }

    #[test]
    fn exit_outbox_scheduler_sends_new_entries_once_without_resending_unacked() {
        let mut sched =
            ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
        let mut outbox = HashMap::new();
        let t0 = Instant::now();
        let mut total_sent = 0usize;

        for i in 1..=10u64 {
            let (k, r) =
                make_outbox_record(JobId::new(1, i), 1, 1, ExitReason::Exited, BlobId::ZERO);
            outbox.insert(k, r);
            let now = t0 + Duration::from_millis(i * 10);
            let (due, next_wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, now);
            assert_eq!(
                due.len(),
                1,
                "adding exit #{i} must send only the new exit, not re-send unacked exits"
            );
            assert_eq!(due[0].record.job_id, JobId::new(1, i));
            assert_eq!(
                next_wakeup,
                Some(t0 + Duration::from_millis(10) + EXIT_OUTBOX_RETRY_INTERVAL),
                "earliest wakeup must remain the oldest unacked entry's deadline"
            );
            total_sent += due.len();
        }
        assert_eq!(total_sent, 10);

        // Multiple simultaneously due entries must be returned in deterministic key order.
        let mut sched_order =
            ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
        let mut unordered = HashMap::new();
        for &(id, attempt, epoch) in &[
            (JobId::new(1, 3), 1, 1),
            (JobId::new(1, 1), 2, 1),
            (JobId::new(1, 1), 1, 2),
            (JobId::new(1, 1), 1, 1),
            (JobId::new(1, 2), 1, 1),
        ] {
            let (k, r) = make_outbox_record(id, attempt, epoch, ExitReason::Exited, BlobId::ZERO);
            unordered.insert(k, r);
        }
        let (due, _) = sched_order.poll_due(&unordered, LeaseTerm(1), 0, t0);
        let keys: Vec<_> = due
            .iter()
            .map(|r| (r.record.job_id, r.record.attempt.0, r.record.epoch.0))
            .collect();
        assert_eq!(
            keys,
            vec![
                (JobId::new(1, 1), 1, 1),
                (JobId::new(1, 1), 1, 2),
                (JobId::new(1, 1), 2, 1),
                (JobId::new(1, 2), 1, 1),
                (JobId::new(1, 3), 1, 1),
            ]
        );
    }

    #[test]
    fn exit_outbox_scheduler_exponential_backoff_and_cap() {
        let mut sched =
            ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
        let mut outbox = HashMap::new();
        let t0 = Instant::now();

        let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
        outbox.insert(k1, r1);
        let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
        assert_eq!(due, vec![r1]);
        assert_eq!(wakeup, Some(t0 + Duration::from_millis(250)));

        // Insert a second exit 100ms later; only exit 2 is due.
        let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
        outbox.insert(k2, r2);
        let (due, wakeup) =
            sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(100));
        assert_eq!(due, vec![r2]);
        assert_eq!(wakeup, Some(t0 + Duration::from_millis(250)));

        // 1ms before exit 1's first retry: nothing due.
        let (due, wakeup) =
            sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(249));
        assert!(due.is_empty());
        assert_eq!(wakeup, Some(t0 + Duration::from_millis(250)));

        // At +250ms: only exit 1 is due, and next wakeup is exit 2 at +350ms.
        let (due, wakeup) =
            sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(250));
        assert_eq!(due, vec![r1]);
        assert_eq!(wakeup, Some(t0 + Duration::from_millis(350)));

        // Remove exit 2 so we can trace exit 1's exact backoff sequence:
        // 250ms (already fired) -> +500ms (750) -> +1s (1750) -> +2s (3750) -> +4s (7750) -> +4s (11750).
        outbox.remove(&k2);
        let expected_fire_ms = [750u64, 1_750, 3_750, 7_750, 11_750];
        let expected_next_ms = [1_750u64, 3_750, 7_750, 11_750, 15_750];
        for (&fire_ms, &next_ms) in expected_fire_ms.iter().zip(expected_next_ms.iter()) {
            let (due_before, wakeup_before) = sched.poll_due(
                &outbox,
                LeaseTerm(1),
                0,
                t0 + Duration::from_millis(fire_ms - 1),
            );
            assert!(
                due_before.is_empty(),
                "must not fire early at {fire_ms}-1ms"
            );
            assert_eq!(wakeup_before, Some(t0 + Duration::from_millis(fire_ms)));

            let (due_at, wakeup_at) = sched.poll_due(
                &outbox,
                LeaseTerm(1),
                0,
                t0 + Duration::from_millis(fire_ms),
            );
            assert_eq!(due_at, vec![r1], "must fire at {fire_ms}ms");
            assert_eq!(wakeup_at, Some(t0 + Duration::from_millis(next_ms)));
        }
    }

    #[test]
    fn exit_outbox_scheduler_rewrite_in_place_sends_immediately_and_resets_backoff() {
        let mut sched =
            ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
        let mut outbox = HashMap::new();
        let t0 = Instant::now();

        let manifest = BlobId::new(BlobTag(1), [0xAB; 32]);
        let (k1, r1_moved) =
            make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Moved, manifest);
        let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
        outbox.insert(k1, r1_moved);
        outbox.insert(k2, r2);

        let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
        assert_eq!(due, vec![r1_moved, r2]);

        // Advance both entries through 2 retries so next retry is 1s away (at +1750ms).
        let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(250));
        assert_eq!(due, vec![r1_moved, r2]);
        let (due, wakeup) =
            sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(750));
        assert_eq!(due, vec![r1_moved, r2]);
        assert_eq!(wakeup, Some(t0 + Duration::from_millis(1_750)));

        // Rewrite k1 in place from Moved -> Killed at +800ms.
        let (_, r1_killed) =
            make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Killed, BlobId::ZERO);
        outbox.insert(k1, r1_killed);

        let (due, wakeup) =
            sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(800));
        assert_eq!(
            due,
            vec![r1_killed],
            "rewritten entry must be sent immediately without re-sending unrelated entry"
        );
        assert_eq!(
            wakeup,
            Some(t0 + Duration::from_millis(1_050)),
            "rewritten entry must reset backoff to initial 250ms"
        );

        // Confirm k1 retries at +1050ms while k2 is still waiting until +1750ms.
        let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(1_049));
        assert!(due.is_empty());
        let (due, wakeup) =
            sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(1_050));
        assert_eq!(due, vec![r1_killed]);
        assert_eq!(wakeup, Some(t0 + Duration::from_millis(1_550)));
    }

    #[test]
    fn exit_outbox_scheduler_lease_term_and_flush_gen_reset_schedule() {
        let mut sched =
            ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
        let mut outbox = HashMap::new();
        let t0 = Instant::now();

        let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
        let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
        outbox.insert(k1, r1);
        outbox.insert(k2, r2);

        let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
        assert_eq!(due, vec![r1, r2]);

        // Same lease term & flush_gen shortly after: nothing due.
        let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(10));
        assert!(due.is_empty());

        // Lease term advances -> all pending entries immediately due with fresh backoff.
        let (due, wakeup) =
            sched.poll_due(&outbox, LeaseTerm(2), 0, t0 + Duration::from_millis(20));
        assert_eq!(due, vec![r1, r2]);
        assert_eq!(wakeup, Some(t0 + Duration::from_millis(270)));

        // Explicit flush_gen bump (drain / reclaim) -> all pending entries immediately due.
        let (due, wakeup) =
            sched.poll_due(&outbox, LeaseTerm(2), 1, t0 + Duration::from_millis(30));
        assert_eq!(due, vec![r1, r2]);
        assert_eq!(wakeup, Some(t0 + Duration::from_millis(280)));
    }

    #[test]
    fn exit_outbox_scheduler_prunes_acked_entries() {
        let mut sched =
            ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
        let mut outbox = HashMap::new();
        let t0 = Instant::now();

        let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
        let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
        outbox.insert(k1, r1);
        let _ = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
        outbox.insert(k2, r2);
        let _ = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(100));
        assert_eq!(sched.tracked_len(), 2);

        // Ack k1: pruned from scheduler, next wakeup becomes k2's deadline (+350ms).
        outbox.remove(&k1);
        let (due, wakeup) =
            sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(120));
        assert!(due.is_empty());
        assert_eq!(sched.tracked_len(), 1);
        assert_eq!(wakeup, Some(t0 + Duration::from_millis(350)));

        // Ack k2: scheduler becomes completely empty and next_wakeup is None.
        outbox.remove(&k2);
        let (due, wakeup) =
            sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(130));
        assert!(due.is_empty());
        assert_eq!(sched.tracked_len(), 0);
        assert_eq!(wakeup, None);
    }

    #[test]
    fn exit_outbox_flusher_live_no_resend_on_new_exit_and_resends_on_lease_term_and_reconnect() {
        let tmp = TestTempDir::new("rvisor-unit-outbox-flusher");
        let shared = make_test_shared(
            &tmp,
            test_worker_state(30_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client1 = TcpStream::connect(addr).unwrap();
        let (mut server1, _) = listener.accept().unwrap();
        server1
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let writer1 = Arc::new(FrameWriter::with_protocol_version(
            client1,
            PROTOCOL_VERSION,
        ));

        let flusher1 = thread::spawn({
            let shared = Arc::clone(&shared);
            let writer = Arc::clone(&writer1);
            move || run_exit_outbox_flusher(shared, writer)
        });

        let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
        let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);

        // 1. Enqueue exit 1 (unacked) -> receive exactly exit 1.
        {
            let mut state = shared.state.lock().unwrap();
            state.exit_outbox.insert(k1, r1);
        }
        shared.outbox_cv.notify_all();
        let (_, msg1) = read_worker_frame(&mut server1).unwrap().unwrap();
        match msg1 {
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.lease_term, LeaseTerm(1));
                assert_eq!(rep.record.job_id, JobId::new(1, 1));
            }
            other => panic!("expected ExitReport for job 1, got {other:?}"),
        }

        // 2. Enqueue exit 2 immediately while exit 1 is still unacked ->
        //    must receive ONLY exit 2, NOT a duplicate exit 1.
        {
            let mut state = shared.state.lock().unwrap();
            state.exit_outbox.insert(k2, r2);
        }
        shared.outbox_cv.notify_all();
        let (_, msg2) = read_worker_frame(&mut server1).unwrap().unwrap();
        match msg2 {
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.lease_term, LeaseTerm(1));
                assert_eq!(rep.record.job_id, JobId::new(1, 2));
            }
            other => panic!("expected ExitReport for job 2, got {other:?}"),
        }

        // Verify no extra frame arrived within 80ms (well under the 250ms retry interval).
        server1
            .set_read_timeout(Some(Duration::from_millis(80)))
            .unwrap();
        let extra = read_worker_frame(&mut server1);
        assert!(
            matches!(
                extra,
                Err(ref e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut
            ),
            "must not re-send exit 1 when exit 2 arrives, got {extra:?}"
        );

        // 3. Advance lease_term -> flusher must immediately re-send BOTH exits under LeaseTerm(2).
        server1
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        {
            let mut state = shared.state.lock().unwrap();
            state.lease_term = LeaseTerm(2);
        }
        shared.outbox_cv.notify_all();
        let mut resent = Vec::new();
        for _ in 0..2 {
            let (_, msg) = read_worker_frame(&mut server1).unwrap().unwrap();
            match msg {
                WorkerMessage::ExitReport(rep) => {
                    assert_eq!(rep.lease_term, LeaseTerm(2));
                    resent.push(rep.record.job_id);
                }
                other => panic!("expected ExitReport after lease term bump, got {other:?}"),
            }
        }
        assert_eq!(resent, vec![JobId::new(1, 1), JobId::new(1, 2)]);

        // 4. Simulate reconnect: close connection 1 so flusher 1 exits on next send/shutdown,
        //    then spawn a new flusher on connection 2 -> must immediately send BOTH unacked exits.
        writer1.shutdown();
        drop(server1);
        {
            let mut state = shared.state.lock().unwrap();
            state.outbox_flush_gen = state.outbox_flush_gen.wrapping_add(1);
        }
        shared.outbox_cv.notify_all();
        flusher1.join().unwrap();

        let client2 = TcpStream::connect(addr).unwrap();
        let (mut server2, _) = listener.accept().unwrap();
        server2
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let writer2 = Arc::new(FrameWriter::with_protocol_version(
            client2,
            PROTOCOL_VERSION,
        ));
        let flusher2 = thread::spawn({
            let shared = Arc::clone(&shared);
            let writer = Arc::clone(&writer2);
            move || run_exit_outbox_flusher(shared, writer)
        });

        let mut reconnected = Vec::new();
        for _ in 0..2 {
            let (_, msg) = read_worker_frame(&mut server2).unwrap().unwrap();
            match msg {
                WorkerMessage::ExitReport(rep) => {
                    assert_eq!(rep.lease_term, LeaseTerm(2));
                    reconnected.push(rep.record.job_id);
                }
                other => panic!("expected ExitReport after reconnect, got {other:?}"),
            }
        }
        assert_eq!(reconnected, vec![JobId::new(1, 1), JobId::new(1, 2)]);

        // Clean shutdown.
        shared.shutdown.store(true, Ordering::Release);
        {
            let mut state = shared.state.lock().unwrap();
            state.shutdown = true;
        }
        shared.outbox_cv.notify_all();
        writer2.shutdown();
        flusher2.join().unwrap();
    }

    #[test]
    fn inbound_peer_authorized_enforces_mtls_spiffe_role_matrix() {
        let tmp = TestTempDir::new("rvisor-worker-mtls-authz");
        let shared = make_test_shared(
            &tmp,
            test_worker_state(30_000, 5_000),
            Arc::new(LocalSnapshotBackend),
            None,
        );

        let term_req = TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(0, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 100,
        };
        let term = WorkerMessage::TerminateRequest(term_req);
        let auth_term = WorkerMessage::AuthenticatedTerminateRequest(
            rvisor_protocol::AuthenticatedTerminateRequest {
                req: term_req,
                auth: [0u8; 32],
            },
        );
        let snap_req = SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(0, 1),
            epoch: PlacementEpoch(1),
            mode: rvisor_protocol::SnapshotMode::Fork,
            parts: rvisor_protocol::SnapshotParts::FILESYSTEM,
        };
        let snap = WorkerMessage::SnapshotRequest(snap_req);
        let auth_snap = WorkerMessage::AuthenticatedSnapshotRequest(
            rvisor_protocol::AuthenticatedSnapshotRequest {
                req: snap_req,
                auth: [0u8; 32],
            },
        );
        let exec = WorkerMessage::ExecRequest(rvisor_protocol::WorkerExecRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(0, 1),
            epoch: PlacementEpoch(1),
            request_id: [0; 16],
            issued_unix_ms: 1,
            exec: rvisor_protocol::WardenExec {
                argv: vec!["/bin/true".into()],
                env: Vec::new(),
                workdir: None,
                timeout_ms: 1000,
            },
            auth: [0u8; 32],
        });
        let console_attach = WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(0, 1),
            epoch: PlacementEpoch(1),
            offset: 0,
            auth: [0u8; 32],
        });
        let console_read = WorkerMessage::ConsoleReadRequest(ConsoleReadRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(0, 1),
            epoch: PlacementEpoch(1),
            offset: 0,
            max_len: 64,
            auth: [0u8; 32],
        });

        let control_msgs = [&term, &auth_term, &snap, &auth_snap, &exec];
        let console_msgs = [&console_attach, &console_read];

        for role in [SvidRoleKind::Api, SvidRoleKind::Scheduler] {
            for msg in control_msgs.iter().chain(console_msgs.iter()) {
                assert!(
                    shared.inbound_peer_authorized(Peer::Mtls(role), None, msg),
                    "{role:?} must be authorized for {msg:?}"
                );
            }
        }
        for msg in &console_msgs {
            assert!(
                shared.inbound_peer_authorized(Peer::Mtls(SvidRoleKind::Edge), None, msg),
                "Edge must be authorized for {msg:?}"
            );
        }
        for msg in &control_msgs {
            assert!(
                !shared.inbound_peer_authorized(Peer::Mtls(SvidRoleKind::Edge), None, msg),
                "Edge must be denied {msg:?}"
            );
        }
        for role in [
            SvidRoleKind::Worker,
            SvidRoleKind::Log,
            SvidRoleKind::Autoscaler,
        ] {
            for msg in control_msgs.iter().chain(console_msgs.iter()) {
                assert!(
                    !shared.inbound_peer_authorized(Peer::Mtls(role), None, msg),
                    "{role:?} must be denied {msg:?}"
                );
            }
        }
    }

    #[test]
    fn remove_job_dir_removes_nested_tree_and_never_follows_dir_symlinks() {
        let tmp = TestTempDir::new("rvisor-2552-nested-symlink");
        let outside = tmp.0.join("outside");
        let job_dir = tmp.0.join("s-1-1-1.d");
        fs::create_dir_all(&outside).unwrap();
        let sentinel = outside.join("keep.txt");
        fs::write(&sentinel, b"must survive").unwrap();

        fs::create_dir_all(job_dir.join("a/b/c")).unwrap();
        fs::write(job_dir.join("top.txt"), b"top").unwrap();
        fs::write(job_dir.join("a/b/c/deep.txt"), b"deep").unwrap();
        std::os::unix::fs::symlink(&outside, job_dir.join("a/link-out")).unwrap();

        remove_job_dir(&job_dir);
        assert!(!job_dir.exists(), "job_dir should be fully removed");
        assert_eq!(
            fs::read(&sentinel).unwrap(),
            b"must survive",
            "symlink target outside job_dir must remain untouched"
        );
    }

    #[test]
    fn remove_job_dir_skips_mount_on_root_and_nested_mount_and_logs() {
        let tmp = TestTempDir::new("rvisor-2552-mount-boundary");

        // 1. Mount directly on `job_dir`: must not descend or delete any file inside it.
        let root_mnt = tmp.0.join("s-1-2-1.d");
        fs::create_dir_all(root_mnt.join("sub")).unwrap();
        fs::write(root_mnt.join("keep.txt"), b"root-mount-data").unwrap();
        fs::write(root_mnt.join("sub/nested.txt"), b"nested-data").unwrap();
        let mut log = Vec::new();
        let left =
            remove_dir_same_mount_with(&root_mnt, &mut log, &|p| p == root_mnt.as_path()).unwrap();
        assert!(left, "root mount must report left_any=true");
        assert_eq!(
            fs::read(root_mnt.join("keep.txt")).unwrap(),
            b"root-mount-data"
        );
        assert_eq!(
            fs::read(root_mnt.join("sub/nested.txt")).unwrap(),
            b"nested-data"
        );
        let log_str = String::from_utf8(log).unwrap();
        assert!(
            log_str.contains(&root_mnt.display().to_string()),
            "expected log to name skipped root mount, got: {log_str}"
        );

        // 2. Nested mount at `job_dir/mnt`: siblings are cleaned, mounted subtree stays intact.
        let job_dir = tmp.0.join("s-1-3-1.d");
        let nested_mnt = job_dir.join("mnt");
        fs::create_dir_all(job_dir.join("clean-sub")).unwrap();
        fs::write(job_dir.join("sibling.txt"), b"delete-me").unwrap();
        fs::write(job_dir.join("clean-sub/file.txt"), b"delete-me").unwrap();
        fs::create_dir_all(nested_mnt.join("inner")).unwrap();
        fs::write(nested_mnt.join("protected.txt"), b"mount-data").unwrap();
        fs::write(nested_mnt.join("inner/deep.txt"), b"deep-mount-data").unwrap();

        let mut log2 = Vec::new();
        let left2 = remove_dir_same_mount_with(&job_dir, &mut log2, &|p| p == nested_mnt.as_path())
            .unwrap();
        assert!(left2, "nested mount must report left_any=true");
        assert!(!job_dir.join("sibling.txt").exists());
        assert!(!job_dir.join("clean-sub").exists());
        assert_eq!(
            fs::read(nested_mnt.join("protected.txt")).unwrap(),
            b"mount-data"
        );
        assert_eq!(
            fs::read(nested_mnt.join("inner/deep.txt")).unwrap(),
            b"deep-mount-data"
        );
        let log2_str = String::from_utf8(log2).unwrap();
        assert!(
            log2_str.contains(&nested_mnt.display().to_string()),
            "expected log to name skipped nested mount, got: {log2_str}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remove_job_dir_bind_mount_helper_2552() {
        let Ok(target) = std::env::var("RVISOR_TEST_2552_REMOVE_TARGET") else {
            return;
        };
        remove_job_dir(Path::new(&target));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remove_job_dir_respects_real_linux_bind_mount() {
        let probe = std::process::Command::new("unshare")
            .args(["-r", "-m", "true"])
            .status();
        if !matches!(probe, Ok(s) if s.success()) {
            eprintln!(
                "skipping real bind-mount test: unprivileged user+mount namespace unavailable"
            );
            return;
        }

        let tmp = TestTempDir::new("rvisor-2552-real-bind");
        let backing = tmp.0.join("backing");
        fs::create_dir_all(&backing).unwrap();
        fs::write(backing.join("precious.txt"), b"never-delete").unwrap();

        let exe = std::env::current_exe().expect("current_exe");

        // 1. Bind mount directly ON job_dir (same filesystem, different mnt_id via statx).
        let root_job = tmp.0.join("s-1-a-1.d");
        fs::create_dir_all(&root_job).unwrap();
        let status = std::process::Command::new("unshare")
            .args([
                "-r",
                "-m",
                "sh",
                "-c",
                r#"set -eu; mount --bind "$1" "$2"; RVISOR_TEST_2552_REMOVE_TARGET="$2" "$3" --exact worker::tests::remove_job_dir_bind_mount_helper_2552 --nocapture"#,
                "sh",
            ])
            .arg(&backing)
            .arg(&root_job)
            .arg(&exe)
            .status()
            .expect("run unshare root bind mount test");
        assert!(
            status.success(),
            "root bind mount helper failed: {status:?}"
        );
        assert_eq!(
            fs::read(backing.join("precious.txt")).unwrap(),
            b"never-delete",
            "remove_job_dir emptied a bind mount placed on job_dir itself"
        );

        // 2. Bind mount INSIDE job_dir/mnt: sibling removed, bind-mounted backing untouched.
        let nested_job = tmp.0.join("s-1-b-1.d");
        let nested_mnt = nested_job.join("mnt");
        fs::create_dir_all(&nested_mnt).unwrap();
        fs::write(nested_job.join("sibling.txt"), b"remove-me").unwrap();
        let status2 = std::process::Command::new("unshare")
            .args([
                "-r",
                "-m",
                "sh",
                "-c",
                r#"set -eu; mount --bind "$1" "$2"; RVISOR_TEST_2552_REMOVE_TARGET="$3" "$4" --exact worker::tests::remove_job_dir_bind_mount_helper_2552 --nocapture"#,
                "sh",
            ])
            .arg(&backing)
            .arg(&nested_mnt)
            .arg(&nested_job)
            .arg(&exe)
            .status()
            .expect("run unshare nested bind mount test");
        assert!(
            status2.success(),
            "nested bind mount helper failed: {status2:?}"
        );
        assert!(
            !nested_job.join("sibling.txt").exists(),
            "sibling outside bind mount should be removed"
        );
        assert_eq!(
            fs::read(backing.join("precious.txt")).unwrap(),
            b"never-delete",
            "remove_job_dir emptied a bind mount nested inside job_dir"
        );
    }
}
