//! Core `rvisor-infra-scheduler` v0 server, 1-RTT worker join, multiplexed
//! `"RVSP"` / `"RVSC"` listener, built-in placement loop, refusal retry,
//! asynchronous readiness, safe `CancelRequest` re-placement, and exit acks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::rpc::{CONTROL_FRAME_MAGIC, WorkerSummary};
use rvisor_infra_log::{
    ReadyReport, ShardLog, ShardLogConfig, SharedShardLog, SyncMode, handle_control_stream,
};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, CancelRequest, CancelResponse, CancelStatus, CreateMode,
    DrainRequest, DrainResponse, ExitReport, FRAME_MAGIC, HostProbe, JobCreateRequest, JobId,
    JobLimits, JoinResponse, LeaderTerm, LeaseTerm, PlacementEpoch, PlacementRecord, ReadyOutcome,
    RefusalReason, RequestId, ShardId, SpawnAdmitReply, SpawnBatch, SpawnItem, SpawnMode,
    SpawnReadyEvent, SpawnSource, TerminateRequest, TerminateResponse, WorkerId, WorkerMessage,
    negotiate_protocol_version,
};

use crate::filter::{PlacementCandidate, select_worker};
use crate::log_handle::{ExitAppendResult, LogHandle, PlacementAppendResult, RemoteLogHandle};
use crate::wire::{
    ACTIVE_IO_TIMEOUT, WorkerFrameWriter, read_leading_magic, read_worker_frame_after_magic,
    read_worker_frame_polling,
};

/// Default monotonic worker lease duration (30 seconds).
pub const DEFAULT_LEASE_DURATION_MS: u64 = 30_000;

/// Default monotonic worker fence margin (5 seconds, strictly shorter than lease).
pub const DEFAULT_FENCE_MARGIN_MS: u64 = 5_000;

/// Default worker telemetry cadence advertised in [`JoinResponse`].
pub const DEFAULT_TELEMETRY_INTERVAL_MS: u32 = 5_000;

/// Default upper bound on concurrent accepted TCP connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(5);
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const EMBEDDED_POLL_WAIT_MS: u64 = 500;
const REMOTE_POLL_WAIT_MS: u64 = 100;
const MAX_REMEMBERED_IDENTITIES: usize = 16_384;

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
#[derive(Clone, Debug)]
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
        Ok(())
    }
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

struct WorkerEntry {
    worker_id: WorkerId,
    identity: String,
    listen_addr: String,
    probe: HostProbe,
    lease_term: LeaseTerm,
    lease_expires_at: Option<Instant>,
    draining: bool,
    used_cpu_millis: u32,
    used_memory_mib: u32,
    active_jobs: u32,
    writer: Arc<WorkerFrameWriter>,
}

impl WorkerEntry {
    fn free_cpu_millis(&self) -> u32 {
        self.probe
            .total_cpu_millis
            .saturating_sub(self.used_cpu_millis)
    }

    fn free_memory_mib(&self) -> u32 {
        self.probe
            .total_memory_mib
            .saturating_sub(self.used_memory_mib)
    }

    fn reserve(&mut self, limits: JobLimits) {
        self.used_cpu_millis = self.used_cpu_millis.saturating_add(limits.cpu_millis);
        self.used_memory_mib = self.used_memory_mib.saturating_add(limits.memory_mib);
        self.active_jobs = self.active_jobs.saturating_add(1);
    }

    fn release(&mut self, limits: JobLimits) {
        self.used_cpu_millis = self.used_cpu_millis.saturating_sub(limits.cpu_millis);
        self.used_memory_mib = self.used_memory_mib.saturating_sub(limits.memory_mib);
        self.active_jobs = self.active_jobs.saturating_sub(1);
    }

    fn to_summary(&self) -> WorkerSummary {
        WorkerSummary {
            worker_id: self.worker_id,
            identity: self.identity.clone(),
            listen_addr: self.listen_addr.clone(),
            arch: self.probe.arch,
            lease_term: self.lease_term,
            total_cpu_millis: self.probe.total_cpu_millis,
            free_cpu_millis: self.free_cpu_millis(),
            total_memory_mib: self.probe.total_memory_mib,
            free_memory_mib: self.free_memory_mib(),
            reclaimable: self.probe.reclaimable,
            draining: self.draining,
            active_jobs: self.active_jobs,
        }
    }

    fn as_candidate(&self) -> PlacementCandidate<'_> {
        PlacementCandidate {
            worker_id: self.worker_id,
            probe: &self.probe,
            connected: true,
            draining: self.draining,
            lease_expires_at: self.lease_expires_at,
            free_cpu_millis: self.free_cpu_millis(),
            free_memory_mib: self.free_memory_mib(),
            active_jobs: self.active_jobs,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum JobPhase {
    Pending,
    Placed,
    Exited,
}

#[derive(Clone, Debug)]
struct ActivePlacement {
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    worker_lease_expires_at: Option<Instant>,
    attempt: Attempt,
    epoch: PlacementEpoch,
    limits: JobLimits,
    reserved: bool,
    admitted: bool,
    ready: bool,
    control_endpoint: Option<String>,
}

struct TrackedJob {
    create_log_index: u64,
    request: JobCreateRequest,
    next_attempt: u32,
    next_epoch: PlacementEpoch,
    excluded_workers: HashSet<WorkerId>,
    phase: JobPhase,
    queued: bool,
    active_placement: Option<ActivePlacement>,
}

struct DispatchItem {
    job_id: JobId,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    leader_term: LeaderTerm,
    writer: Arc<WorkerFrameWriter>,
    placement_record: PlacementRecord,
    spawn_item: SpawnItem,
}

struct SchedulerState {
    leader_term: LeaderTerm,
    shutdown: bool,
    schedule_gen: u64,
    workers: HashMap<WorkerId, WorkerEntry>,
    identity_to_worker_id: HashMap<String, WorkerId>,
    jobs: HashMap<JobId, TrackedJob>,
    pending_queue: VecDeque<JobId>,
    pending_cancels: HashMap<(WorkerId, RequestId, Attempt), Arc<ReplySlot<CancelStatus>>>,
    pending_drains: HashMap<(WorkerId, u64), Arc<ReplySlot<DrainResponse>>>,
    pending_terminates: HashMap<(WorkerId, u64), Arc<ReplySlot<TerminateResponse>>>,
}

impl SchedulerState {
    fn new(initial_leader_term: LeaderTerm) -> Self {
        Self {
            leader_term: initial_leader_term,
            shutdown: false,
            schedule_gen: 0,
            workers: HashMap::new(),
            identity_to_worker_id: HashMap::new(),
            jobs: HashMap::new(),
            pending_queue: VecDeque::new(),
            pending_cancels: HashMap::new(),
            pending_drains: HashMap::new(),
            pending_terminates: HashMap::new(),
        }
    }

    fn bump_schedule_gen(&mut self) {
        self.schedule_gen = self.schedule_gen.wrapping_add(1);
    }

    fn enqueue_pending_back(&mut self, job_id: JobId) {
        if let Some(job) = self.jobs.get_mut(&job_id)
            && job.phase == JobPhase::Pending
            && !job.queued
        {
            job.queued = true;
            self.pending_queue.push_back(job_id);
            self.bump_schedule_gen();
        }
    }

    fn enqueue_pending_front(&mut self, job_id: JobId) {
        if let Some(job) = self.jobs.get_mut(&job_id)
            && job.phase == JobPhase::Pending
            && !job.queued
        {
            job.queued = true;
            self.pending_queue.push_front(job_id);
            self.bump_schedule_gen();
        }
    }

    fn release_active_reservation(
        &mut self,
        worker_id: WorkerId,
        limits: JobLimits,
    ) -> Option<WorkerSummary> {
        let summary = if let Some(worker) = self.workers.get_mut(&worker_id) {
            worker.release(limits);
            Some(worker.to_summary())
        } else {
            None
        };
        if summary.is_some() {
            self.bump_schedule_gen();
        }
        summary
    }

    fn compute_live_usage_for_worker(&self, worker_id: WorkerId) -> (u32, u32, u32) {
        let mut cpu = 0u32;
        let mut mem = 0u32;
        let mut count = 0u32;
        for job in self.jobs.values() {
            if let Some(active) = &job.active_placement
                && active.worker_id == worker_id
                && active.reserved
            {
                cpu = cpu.saturating_add(active.limits.cpu_millis);
                mem = mem.saturating_add(active.limits.memory_mib);
                count = count.saturating_add(1);
            }
        }
        (cpu, mem, count)
    }

    fn prune_inactive_identities_if_needed(&mut self) {
        if self.identity_to_worker_id.len() <= MAX_REMEMBERED_IDENTITIES {
            return;
        }
        let active_ids: HashSet<WorkerId> = self.workers.keys().copied().collect();
        self.identity_to_worker_id
            .retain(|_, wid| active_ids.contains(wid));
    }

    /// Walk `pending_queue` once and optimistically reserve & prepare dispatches for
    /// every pending job that currently has an eligible worker.
    ///
    /// Jobs with no currently eligible worker stay in `pending_queue` without
    /// head-of-line blocking other pending jobs behind them.
    fn prepare_dispatches(&mut self, now: Instant) -> Vec<DispatchItem> {
        let queue_len = self.pending_queue.len();
        if queue_len == 0 || self.workers.is_empty() {
            return Vec::new();
        }

        let mut dispatches = Vec::new();
        for _ in 0..queue_len {
            let Some(job_id) = self.pending_queue.pop_front() else {
                break;
            };
            let Some((request, excluded)) = self.jobs.get(&job_id).and_then(|j| {
                if j.phase == JobPhase::Pending {
                    Some((j.request, j.excluded_workers.clone()))
                } else {
                    None
                }
            }) else {
                if let Some(j) = self.jobs.get_mut(&job_id) {
                    j.queued = false;
                }
                continue;
            };

            let picked = select_worker(
                self.workers.values().map(WorkerEntry::as_candidate),
                &request,
                &excluded,
                now,
            );

            let Some(worker_id) = picked else {
                // Keep in queue for future worker joins or capacity releases without
                // stalling later items (e.g., Spot jobs behind a waiting General job).
                self.pending_queue.push_back(job_id);
                continue;
            };

            let limits = JobLimits {
                cpu_millis: request.cpu_millis,
                memory_mib: request.memory_mib,
            };
            let leader_term = self.leader_term;

            let (lease_term, worker_lease_expires_at, writer) = {
                let worker = self
                    .workers
                    .get_mut(&worker_id)
                    .expect("selected worker exists");
                worker.reserve(limits);
                (
                    worker.lease_term,
                    worker.lease_expires_at,
                    Arc::clone(&worker.writer),
                )
            };

            let job = self.jobs.get_mut(&job_id).expect("tracked job exists");
            let attempt = Attempt(job.next_attempt);
            job.next_attempt = job.next_attempt.saturating_add(1).max(1);
            let epoch = job.next_epoch;
            job.next_epoch = PlacementEpoch(epoch.0.saturating_add(1));
            job.queued = false;
            job.phase = JobPhase::Placed;
            job.active_placement = Some(ActivePlacement {
                worker_id,
                lease_term,
                worker_lease_expires_at,
                attempt,
                epoch,
                limits,
                reserved: true,
                admitted: false,
                ready: false,
                control_endpoint: None,
            });

            let placement_record =
                PlacementRecord::assigned(job_id, worker_id, attempt, epoch, 0, 0);
            let spawn_item = build_spawn_item(job_id, &request, attempt, epoch);

            dispatches.push(DispatchItem {
                job_id,
                worker_id,
                lease_term,
                leader_term,
                writer,
                placement_record,
                spawn_item,
            });
        }
        dispatches
    }
}

struct SchedulerShared {
    lease_duration_ms: u64,
    fence_margin_ms: u64,
    telemetry_interval_ms: u32,
    max_connections: usize,
    log: LogHandle,
    state: Mutex<SchedulerState>,
    placement_cv: Condvar,
    stop: AtomicBool,
    next_worker_id: AtomicU64,
    next_lease_term: AtomicU64,
    next_corr_id: AtomicU64,
    active_connections: Arc<(Mutex<usize>, Condvar)>,
}

impl SchedulerShared {
    fn lock_state(&self) -> MutexGuard<'_, SchedulerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next_correlation_id(&self) -> u64 {
        self.next_corr_id.fetch_add(1, Ordering::Relaxed)
    }

    fn is_shutdown(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn execute_dispatches(&self, dispatches: Vec<DispatchItem>) {
        // Group committed SpawnItems by (worker_id, lease_term, leader_term) so
        // multiple placements onto the same worker ship in one SpawnBatch.
        struct WorkerBatch {
            worker_id: WorkerId,
            lease_term: LeaseTerm,
            leader_term: LeaderTerm,
            writer: Arc<WorkerFrameWriter>,
            items: Vec<SpawnItem>,
        }

        let mut batches: Vec<WorkerBatch> = Vec::new();
        let mut updated_workers: HashSet<WorkerId> = HashSet::new();
        let mut need_leader_refresh = false;

        for dispatch in dispatches {
            if self.is_shutdown() {
                break;
            }
            match self
                .log
                .append_placement(dispatch.leader_term, dispatch.placement_record)
            {
                PlacementAppendResult::Committed(outcome) => {
                    {
                        let mut state = self.lock_state();
                        if let Some(job) = state.jobs.get_mut(&dispatch.job_id)
                            && outcome.next_epoch > job.next_epoch
                        {
                            job.next_epoch = outcome.next_epoch;
                        }
                    }
                    updated_workers.insert(dispatch.worker_id);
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
                            writer: dispatch.writer,
                            items: vec![dispatch.spawn_item],
                        });
                    }
                }
                PlacementAppendResult::JobNotLive(_) => {
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.placement_record.attempt,
                        dispatch.placement_record.epoch,
                        true,
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
                PlacementAppendResult::LeaderTermMismatch(_) => {
                    need_leader_refresh = true;
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.placement_record.attempt,
                        dispatch.placement_record.epoch,
                        false,
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
                PlacementAppendResult::StaleEpoch(_) | PlacementAppendResult::Error(_) => {
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.placement_record.attempt,
                        dispatch.placement_record.epoch,
                        false,
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
            }
        }

        if need_leader_refresh && let Ok((_, term, _)) = self.log.ping() {
            let mut state = self.lock_state();
            if term > state.leader_term {
                state.leader_term = term;
                state.bump_schedule_gen();
                self.placement_cv.notify_all();
            }
        }

        // Refresh worker directory capacity for workers that received committed placements.
        if !updated_workers.is_empty() {
            let summaries: Vec<WorkerSummary> = {
                let state = self.lock_state();
                updated_workers
                    .into_iter()
                    .filter_map(|wid| state.workers.get(&wid).map(WorkerEntry::to_summary))
                    .collect()
            };
            for summary in summaries {
                let _ = self.log.register_worker(summary);
            }
        }

        // Push SpawnBatch frames over each worker's persistent connection.
        // Per safe re-placement rules, if the send fails after log commit, do NOT
        // immediately re-place while the worker's monotonic lease is still live.
        for batch in batches {
            let msg = WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: batch.leader_term,
                lease_term: batch.lease_term,
                items: batch.items,
            });
            let corr = self.next_correlation_id();
            if batch.writer.send(&msg, corr).is_err() {
                batch.writer.shutdown();
            }
        }
    }

    fn rollback_failed_commit(
        &self,
        job_id: JobId,
        worker_id: WorkerId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        mark_exited: bool,
    ) -> Option<WorkerSummary> {
        let mut state = self.lock_state();
        let release_limits = {
            let job = state.jobs.get_mut(&job_id)?;
            let matches = job.active_placement.as_ref().is_some_and(|a| {
                a.worker_id == worker_id && a.attempt == attempt && a.epoch == epoch
            });
            if !matches {
                return None;
            }
            let active = job.active_placement.take().expect("checked above");
            if mark_exited {
                job.phase = JobPhase::Exited;
                job.queued = false;
            } else {
                job.phase = JobPhase::Pending;
            }
            if active.reserved {
                Some(active.limits)
            } else {
                None
            }
        };

        let summary =
            release_limits.and_then(|limits| state.release_active_reservation(worker_id, limits));
        if !mark_exited {
            state.enqueue_pending_back(job_id);
        }
        self.placement_cv.notify_all();
        summary
    }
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

/// Running `rvisor-infra-scheduler` v0 server with clean RAII shutdown.
pub struct SchedulerServer {
    addr: SocketAddr,
    shared: Arc<SchedulerShared>,
    accept_thread: Option<JoinHandle<()>>,
    poller_thread: Option<JoinHandle<()>>,
    placer_thread: Option<JoinHandle<()>>,
}

impl SchedulerServer {
    /// Start the scheduler server, binding `--listen` and launching the accept,
    /// log-poller, and placement threads.
    pub fn start(config: SchedulerConfig) -> io::Result<Self> {
        config.validate()?;

        let (log_handle, initial_leader_term) = match config.log_mode {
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
                let (_, term, _) = shared_log.ping();
                (LogHandle::Embedded(shared_log), term)
            }
            LogMode::EmbeddedInMemory {
                shard_id,
                leader_term,
            } => {
                let shard_log = ShardLog::in_memory(shard_id, leader_term);
                let shared_log = SharedShardLog::new(shard_log);
                let (_, term, _) = shared_log.ping();
                (LogHandle::Embedded(shared_log), term)
            }
            LogMode::EmbeddedShared(shared_log) => {
                let (_, term, _) = shared_log.ping();
                (LogHandle::Embedded(shared_log), term)
            }
            LogMode::Remote { addr } => {
                let (remote, (_, term, _)) = RemoteLogHandle::connect(&addr)?;
                (LogHandle::Remote(remote), term)
            }
        };

        let listener = bind_tcp_fast(&config.listen)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let shared = Arc::new(SchedulerShared {
            lease_duration_ms: config.lease_duration_ms,
            fence_margin_ms: config.fence_margin_ms,
            telemetry_interval_ms: config.telemetry_interval_ms,
            max_connections: config.max_connections,
            log: log_handle,
            state: Mutex::new(SchedulerState::new(initial_leader_term)),
            placement_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            next_worker_id: AtomicU64::new(1),
            next_lease_term: AtomicU64::new(1),
            next_corr_id: AtomicU64::new(1),
            active_connections: Arc::new((Mutex::new(0usize), Condvar::new())),
        });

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
            .spawn(move || run_accept_loop(listener, accept_shared))
        {
            Ok(h) => h,
            Err(err) => {
                stop_shared(&shared);
                let _ = poller_thread.join();
                let _ = placer_thread.join();
                return Err(err);
            }
        };

        Ok(Self {
            addr: local_addr,
            shared,
            accept_thread: Some(accept_thread),
            poller_thread: Some(poller_thread),
            placer_thread: Some(placer_thread),
        })
    }

    /// Return the bound TCP listener address (resolved when bound to port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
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
            .map(WorkerEntry::to_summary)
            .collect();
        list.sort_unstable_by_key(|w| w.worker_id);
        list
    }

    /// Look up the current live [`PlacementRecord`] for `job_id` in the backing log.
    pub fn placement(&self, job_id: JobId) -> Result<Option<PlacementRecord>, String> {
        self.shared.log.placement(job_id)
    }

    /// Safely attempt to cancel a job's active placement before re-placement.
    ///
    /// Sends [`WorkerMessage::CancelRequest`] to the currently assigned worker and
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
                attempt: Attempt,
                epoch: PlacementEpoch,
            },
            DisconnectedLeaseLive {
                worker_id: WorkerId,
                attempt: Attempt,
                epoch: PlacementEpoch,
                lease_expires_at: Option<Instant>,
            },
            SendCancel {
                worker_id: WorkerId,
                attempt: Attempt,
                epoch: PlacementEpoch,
                request_id: RequestId,
                lease_expires_at: Option<Instant>,
                writer: Arc<WorkerFrameWriter>,
                req: CancelRequest,
                slot: Arc<ReplySlot<CancelStatus>>,
            },
        }

        let plan = {
            let mut state = self.shared.lock_state();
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

            if active.worker_lease_expires_at.is_some_and(|exp| now >= exp) {
                CancelPlan::LeaseAlreadyExpired {
                    worker_id: active.worker_id,
                    attempt: active.attempt,
                    epoch: active.epoch,
                }
            } else if let Some(worker) = state
                .workers
                .get(&active.worker_id)
                .filter(|w| w.lease_term == active.lease_term)
            {
                let writer = Arc::clone(&worker.writer);
                let slot = ReplySlot::new();
                state.pending_cancels.insert(
                    (active.worker_id, request_id, active.attempt),
                    Arc::clone(&slot),
                );
                CancelPlan::SendCancel {
                    worker_id: active.worker_id,
                    attempt: active.attempt,
                    epoch: active.epoch,
                    request_id,
                    lease_expires_at: active.worker_lease_expires_at,
                    writer,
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
                    attempt: active.attempt,
                    epoch: active.epoch,
                    lease_expires_at: active.worker_lease_expires_at,
                }
            }
        };

        match plan {
            CancelPlan::LeaseAlreadyExpired {
                worker_id,
                attempt,
                epoch,
            } => Ok(self.requeue_after_cancel_or_expiry(
                job_id,
                worker_id,
                attempt,
                epoch,
                CancelPlacementOutcome::LeaseExpiredAndRequeued,
            )),
            CancelPlan::DisconnectedLeaseLive {
                worker_id,
                attempt,
                epoch,
                lease_expires_at,
            } => {
                // Worker is gone, but its monotonic lease is still live. Wait up to
                // `min(call_deadline, lease_expires_at)` before deciding.
                if let Some(exp) = lease_expires_at
                    && exp <= call_deadline
                {
                    while !self.shared.is_shutdown() {
                        let now = Instant::now();
                        if now >= exp {
                            return Ok(self.requeue_after_cancel_or_expiry(
                                job_id,
                                worker_id,
                                attempt,
                                epoch,
                                CancelPlacementOutcome::LeaseExpiredAndRequeued,
                            ));
                        }
                        thread::sleep(
                            exp.saturating_duration_since(now)
                                .min(Duration::from_millis(10)),
                        );
                    }
                }
                Ok(CancelPlacementOutcome::TimedOutLeaseLive)
            }
            CancelPlan::SendCancel {
                worker_id,
                attempt,
                epoch,
                request_id,
                lease_expires_at,
                writer,
                req,
                slot,
            } => {
                let corr = self.shared.next_correlation_id();
                let send_ok = writer
                    .send(&WorkerMessage::CancelRequest(req), corr)
                    .is_ok();

                let wait_deadline = match lease_expires_at {
                    Some(exp) => call_deadline.min(exp),
                    None => call_deadline,
                };
                let status = if send_ok {
                    slot.wait_until(wait_deadline, &self.shared.stop)
                } else {
                    None
                };

                {
                    let mut state = self.shared.lock_state();
                    state
                        .pending_cancels
                        .remove(&(worker_id, request_id, attempt));
                }

                match status {
                    Some(CancelStatus::Cancelled) => Ok(self.requeue_after_cancel_or_expiry(
                        job_id,
                        worker_id,
                        attempt,
                        epoch,
                        CancelPlacementOutcome::CancelledAndRequeued,
                    )),
                    Some(CancelStatus::Running) => Ok(CancelPlacementOutcome::AlreadyRunning),
                    Some(CancelStatus::Exited) => Ok(CancelPlacementOutcome::AlreadyExited),
                    None => {
                        if lease_expires_at.is_some_and(|exp| Instant::now() >= exp) {
                            Ok(self.requeue_after_cancel_or_expiry(
                                job_id,
                                worker_id,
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
        attempt: Attempt,
        epoch: PlacementEpoch,
        outcome: CancelPlacementOutcome,
    ) -> CancelPlacementOutcome {
        let (requeued, summary) = {
            let mut state = self.shared.lock_state();
            let release_limits = {
                let Some(job) = state.jobs.get_mut(&job_id) else {
                    return CancelPlacementOutcome::NotPlaced;
                };
                let matches = job.active_placement.as_ref().is_some_and(|a| {
                    a.worker_id == worker_id && a.attempt == attempt && a.epoch == epoch
                });
                if !matches {
                    return if job.phase == JobPhase::Exited {
                        CancelPlacementOutcome::AlreadyExited
                    } else {
                        CancelPlacementOutcome::NotPlaced
                    };
                }
                let active = job.active_placement.take().expect("checked above");
                job.excluded_workers.insert(worker_id);
                job.phase = JobPhase::Pending;
                if active.reserved {
                    Some(active.limits)
                } else {
                    None
                }
            };

            let summary = release_limits
                .and_then(|limits| state.release_active_reservation(worker_id, limits));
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
        let (writer, lease_term, summary, slot) = {
            let mut state = self.shared.lock_state();
            let Some(worker) = state.workers.get_mut(&worker_id) else {
                return Ok(None);
            };
            worker.draining = true;
            let writer = Arc::clone(&worker.writer);
            let lease_term = worker.lease_term;
            let summary = worker.to_summary();
            let slot = ReplySlot::new();
            state
                .pending_drains
                .insert((worker_id, corr), Arc::clone(&slot));
            (writer, lease_term, summary, slot)
        };

        let _ = self.shared.log.register_worker(summary);
        let send_res = writer.send(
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
            state.pending_drains.remove(&(worker_id, corr));
        }
        Ok(resp)
    }

    /// Forward a [`TerminateRequest`] for `job_id` to its currently hosting worker.
    pub fn terminate_job(
        &self,
        job_id: JobId,
        grace_ms: u32,
        timeout: Duration,
    ) -> Result<Option<TerminateResponse>, String> {
        let corr = self.shared.next_correlation_id();
        let (worker_id, writer, req, slot) = {
            let mut state = self.shared.lock_state();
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
                .filter(|w| w.lease_term == active.lease_term)
            else {
                return Ok(None);
            };
            let writer = Arc::clone(&worker.writer);
            let slot = ReplySlot::new();
            state
                .pending_terminates
                .insert((active.worker_id, corr), Arc::clone(&slot));
            (
                active.worker_id,
                writer,
                TerminateRequest {
                    leader_term,
                    lease_term: active.lease_term,
                    job_id,
                    epoch: active.epoch,
                    grace_ms,
                },
                slot,
            )
        };

        let send_res = writer.send(&WorkerMessage::TerminateRequest(req), corr);
        let resp = if send_res.is_ok() {
            slot.wait_until(Instant::now() + timeout, &self.shared.stop)
        } else {
            None
        };
        {
            let mut state = self.shared.lock_state();
            state.pending_terminates.remove(&(worker_id, corr));
        }
        Ok(resp)
    }

    /// Stop accepting connections, wake all background threads and worker sessions,
    /// and join cleanly. Idempotent.
    pub fn shutdown(&mut self) {
        stop_shared(&self.shared);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.poller_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.placer_thread.take() {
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
    }
}

impl Drop for SchedulerServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn stop_shared(shared: &SchedulerShared) {
    shared.stop.store(true, Ordering::Release);
    shared.log.signal_shutdown();

    let (writers, cancels, drains, terminates) = {
        let mut state = shared.lock_state();
        state.shutdown = true;
        let writers: Vec<Arc<WorkerFrameWriter>> = state
            .workers
            .values()
            .map(|w| Arc::clone(&w.writer))
            .collect();
        let cancels: Vec<Arc<ReplySlot<CancelStatus>>> =
            state.pending_cancels.values().cloned().collect();
        let drains: Vec<Arc<ReplySlot<DrainResponse>>> =
            state.pending_drains.values().cloned().collect();
        let terminates: Vec<Arc<ReplySlot<TerminateResponse>>> =
            state.pending_terminates.values().cloned().collect();
        (writers, cancels, drains, terminates)
    };

    shared.placement_cv.notify_all();
    for writer in writers {
        writer.shutdown();
    }
    for slot in cancels {
        slot.disconnect();
    }
    for slot in drains {
        slot.disconnect();
    }
    for slot in terminates {
        slot.disconnect();
    }
}

fn run_accept_loop(listener: TcpListener, shared: Arc<SchedulerShared>) {
    while !shared.is_shutdown() {
        match listener.accept() {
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
                let spawn_res = thread::Builder::new()
                    .name("rvisor-sched-conn".into())
                    .spawn(move || {
                        let _slot = ConnSlotGuard {
                            active_connections: conn_slots,
                        };
                        handle_accepted_stream(stream, conn_shared);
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

fn handle_accepted_stream(mut stream: TcpStream, shared: Arc<SchedulerShared>) {
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(ACTIVE_IO_TIMEOUT));

    let Ok(Some(magic)) = read_leading_magic(&mut stream, &shared.stop) else {
        return;
    };

    if magic == FRAME_MAGIC {
        handle_worker_connection(stream, shared);
    } else if magic == CONTROL_FRAME_MAGIC
        && let Some(shared_log) = shared.log.embedded()
    {
        let _ = handle_control_stream(stream, true, shared_log);
    }
    // In standalone `--log` mode or on unrecognized magic, drop stream cleanly.
}

fn handle_worker_connection(mut stream: TcpStream, shared: Arc<SchedulerShared>) {
    // 1. First frame after `b"RVSP"` MUST be `WorkerMessage::JoinRequest`.
    let Ok((hdr, WorkerMessage::JoinRequest(join_req))) =
        read_worker_frame_after_magic(&mut stream, FRAME_MAGIC)
    else {
        return;
    };

    // 2. Negotiate protocol version; reject incompatible workers cleanly without registering.
    let Some(negotiated_version) =
        negotiate_protocol_version(join_req.min_protocol_version, join_req.max_protocol_version)
    else {
        return;
    };

    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let writer = Arc::new(WorkerFrameWriter::with_protocol_version(
        write_half,
        negotiated_version,
    ));
    let _ = writer.set_write_timeout(Some(ACTIVE_IO_TIMEOUT));

    // 3. Assign unique non-zero WorkerId and strictly monotonic LeaseTerm.
    let lease_term = LeaseTerm(shared.next_lease_term.fetch_add(1, Ordering::Relaxed));
    let now = Instant::now();
    let lease_expires_at = now.checked_add(Duration::from_millis(shared.lease_duration_ms));

    let (worker_id, initial_usage) = {
        let mut state = shared.lock_state();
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
        let usage = state.compute_live_usage_for_worker(wid);
        (wid, usage)
    };

    let tunnel_key = generate_tunnel_key(worker_id, lease_term);
    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: negotiated_version,
        worker_id,
        lease_term,
        lease_duration_ms: shared.lease_duration_ms,
        fence_margin_ms: shared.fence_margin_ms,
        tunnel_key,
        telemetry_interval_ms: shared.telemetry_interval_ms,
    });

    let entry = WorkerEntry {
        worker_id,
        identity: join_req.identity,
        listen_addr: join_req.listen_addr,
        probe: join_req.probe,
        lease_term,
        lease_expires_at,
        draining: false,
        used_cpu_millis: initial_usage.0,
        used_memory_mib: initial_usage.1,
        active_jobs: initial_usage.2,
        writer: Arc::clone(&writer),
    };
    let initial_summary = entry.to_summary();

    // Register in the log's worker directory BEFORE sending JoinResponse so a caller
    // querying `list_workers()` immediately after JoinResponse observes the worker.
    let _ = shared.log.register_worker(initial_summary);

    // Hold the writer's serialization lock while inserting the worker into the active
    // scheduler table and writing `JoinResponse`, guaranteeing that `JoinResponse` is
    // strictly frame #1 on the wire even if a concurrent placement immediately picks
    // this worker.
    let mut superseded_writer: Option<Arc<WorkerFrameWriter>> = None;
    let send_res = writer.send_with_pre_hook(&join_resp, hdr.correlation_id, || {
        let mut state = shared.lock_state();
        if let Some(old) = state.workers.insert(worker_id, entry) {
            superseded_writer = Some(old.writer);
        }
        state.bump_schedule_gen();
    });

    if let Some(old_writer) = superseded_writer {
        old_writer.shutdown();
    }

    if send_res.is_err() {
        cleanup_worker_disconnect(&shared, worker_id, lease_term);
        return;
    }

    // Wake placement loop immediately so queued pending creates place onto this worker
    // in microseconds (never waiting for periodic telemetry).
    shared.placement_cv.notify_all();

    // 4. Persistent bidirectional reader loop for worker replies and exit reports.
    loop {
        if shared.is_shutdown() {
            break;
        }
        let frame = match read_worker_frame_polling(&mut stream, &shared.stop) {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(_) => break,
        };
        let (frame_hdr, msg) = frame;
        match msg {
            WorkerMessage::SpawnAdmitReply(reply) => {
                handle_spawn_admit_reply(&shared, worker_id, lease_term, reply);
            }
            WorkerMessage::SpawnReadyEvent(ev) => {
                handle_spawn_ready_event(&shared, worker_id, ev);
            }
            WorkerMessage::ExitReport(report) => {
                handle_exit_report(&shared, &writer, frame_hdr.correlation_id, report);
            }
            WorkerMessage::CancelResponse(resp) => {
                handle_cancel_response(&shared, worker_id, resp);
            }
            WorkerMessage::DrainResponse(resp) => {
                handle_drain_response(&shared, worker_id, frame_hdr.correlation_id, resp);
            }
            WorkerMessage::TerminateResponse(resp) => {
                handle_terminate_response(&shared, worker_id, frame_hdr.correlation_id, resp);
            }
            _ => {
                // Ignore unexpected message directions on an established worker session.
            }
        }
    }

    cleanup_worker_disconnect(&shared, worker_id, lease_term);
}

fn cleanup_worker_disconnect(shared: &SchedulerShared, worker_id: WorkerId, lease_term: LeaseTerm) {
    let (removed, cancels, drains, terminates) = {
        let mut state = shared.lock_state();
        let matches = state
            .workers
            .get(&worker_id)
            .is_some_and(|w| w.lease_term == lease_term);
        if !matches {
            // Connection was already superseded by a newer JoinRequest with a higher LeaseTerm.
            return;
        }
        state.workers.remove(&worker_id);

        let cancels: Vec<Arc<ReplySlot<CancelStatus>>> = state
            .pending_cancels
            .iter()
            .filter(|((wid, _, _), _)| *wid == worker_id)
            .map(|(_, slot)| Arc::clone(slot))
            .collect();
        let drains: Vec<Arc<ReplySlot<DrainResponse>>> = state
            .pending_drains
            .iter()
            .filter(|((wid, _), _)| *wid == worker_id)
            .map(|(_, slot)| Arc::clone(slot))
            .collect();
        let terminates: Vec<Arc<ReplySlot<TerminateResponse>>> = state
            .pending_terminates
            .iter()
            .filter(|((wid, _), _)| *wid == worker_id)
            .map(|(_, slot)| Arc::clone(slot))
            .collect();
        (true, cancels, drains, terminates)
    };

    for slot in cancels {
        slot.disconnect();
    }
    for slot in drains {
        slot.disconnect();
    }
    for slot in terminates {
        slot.disconnect();
    }

    if removed && !shared.is_shutdown() {
        let _ = shared.log.unregister_worker(worker_id);
    }
}

fn handle_spawn_admit_reply(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    reply: SpawnAdmitReply,
) {
    let mut updated_summary: Option<WorkerSummary> = None;
    let mut need_leader_refresh = false;

    {
        let mut state = shared.lock_state();
        let Some(job) = state.jobs.get_mut(&reply.job_id) else {
            return;
        };
        if job.request.request_id != reply.request_id {
            return;
        }
        let matches = job
            .active_placement
            .as_ref()
            .is_some_and(|a| a.worker_id == worker_id && a.attempt == reply.attempt);
        if !matches {
            return;
        }

        match reply.decision {
            AdmitDecision::Admitted => {
                if let Some(active) = job.active_placement.as_mut() {
                    active.admitted = true;
                }
            }
            AdmitDecision::Refused(reason) => {
                let active = job.active_placement.take().expect("checked above");
                if reason != RefusalReason::StaleLeaderTerm {
                    job.excluded_workers.insert(worker_id);
                } else {
                    need_leader_refresh = true;
                }
                job.phase = JobPhase::Pending;

                if let Some(worker) = state
                    .workers
                    .get_mut(&worker_id)
                    .filter(|w| w.lease_term == lease_term)
                {
                    if active.reserved {
                        worker.release(active.limits);
                    }
                    if reason == RefusalReason::Draining {
                        worker.draining = true;
                    }
                    if reason == RefusalReason::StaleLeaseTerm {
                        worker.lease_expires_at = Some(Instant::now());
                    }
                    updated_summary = Some(worker.to_summary());
                }

                state.enqueue_pending_front(reply.job_id);
                shared.placement_cv.notify_all();
            }
        }
    }

    if need_leader_refresh && let Ok((_, term, _)) = shared.log.ping() {
        let mut state = shared.lock_state();
        if term > state.leader_term {
            state.leader_term = term;
            state.bump_schedule_gen();
            shared.placement_cv.notify_all();
        }
    }

    if let Some(summary) = updated_summary {
        let _ = shared.log.register_worker(summary);
    }
}

fn handle_spawn_ready_event(shared: &SchedulerShared, worker_id: WorkerId, ev: SpawnReadyEvent) {
    let (report, updated_summary) = {
        let mut state = shared.lock_state();
        let Some(job) = state.jobs.get_mut(&ev.job_id) else {
            return;
        };
        if job.request.request_id != ev.request_id {
            return;
        }
        let matches = job.active_placement.as_ref().is_some_and(|a| {
            a.worker_id == worker_id && a.attempt == ev.attempt && a.epoch == ev.epoch
        });
        if !matches {
            // Ignore stale readiness events from superseded attempts or epochs.
            return;
        }

        match ev.outcome {
            ReadyOutcome::Ready { control_endpoint } => {
                if let Some(active) = job.active_placement.as_mut() {
                    active.admitted = true;
                    active.ready = true;
                    active.control_endpoint = Some(control_endpoint.clone());
                }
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
                let release_limits = job.active_placement.as_mut().and_then(|active| {
                    if active.reserved {
                        active.reserved = false;
                        Some(active.limits)
                    } else {
                        None
                    }
                });
                let summary = release_limits
                    .and_then(|limits| state.release_active_reservation(worker_id, limits));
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

    let _ = shared.log.report_ready(report);
    if let Some(summary) = updated_summary {
        let _ = shared.log.register_worker(summary);
    }
}

fn handle_exit_report(
    shared: &SchedulerShared,
    writer: &WorkerFrameWriter,
    correlation_id: u64,
    report: ExitReport,
) {
    let leader_term = shared.lock_state().leader_term;
    let rec = report.record;

    let (should_ack, updated_summary) = match shared.log.append_exit(leader_term, rec) {
        ExitAppendResult::Recorded { .. } => {
            let summary = {
                let mut state = shared.lock_state();
                let release_limits = state.jobs.get_mut(&rec.job_id).and_then(|job| {
                    let matches = job.active_placement.as_ref().is_some_and(|a| {
                        a.worker_id == rec.worker_id
                            && a.attempt == rec.attempt
                            && a.epoch == rec.epoch
                    });
                    if matches {
                        let active = job.active_placement.take().expect("checked above");
                        job.phase = JobPhase::Exited;
                        job.queued = false;
                        if active.reserved {
                            Some(active.limits)
                        } else {
                            None
                        }
                    } else {
                        job.phase = JobPhase::Exited;
                        job.queued = false;
                        job.active_placement = None;
                        None
                    }
                });
                let summary = release_limits
                    .and_then(|limits| state.release_active_reservation(rec.worker_id, limits));
                if summary.is_some() {
                    shared.placement_cv.notify_all();
                }
                summary
            };
            (true, summary)
        }
        ExitAppendResult::Deduplicated { .. } => {
            // Do not double-free capacity on duplicate exit reports.
            (true, None)
        }
        ExitAppendResult::NonTerminalMoved { .. } => {
            let summary = {
                let mut state = shared.lock_state();
                let release_limits = state.jobs.get_mut(&rec.job_id).and_then(|job| {
                    job.active_placement.as_mut().and_then(|a| {
                        if a.worker_id == rec.worker_id
                            && a.attempt == rec.attempt
                            && a.epoch == rec.epoch
                            && a.reserved
                        {
                            a.reserved = false;
                            Some(a.limits)
                        } else {
                            None
                        }
                    })
                });
                let summary = release_limits
                    .and_then(|limits| state.release_active_reservation(rec.worker_id, limits));
                if summary.is_some() {
                    shared.placement_cv.notify_all();
                }
                summary
            };
            (true, summary)
        }
        ExitAppendResult::StalePlacement => {
            // Obsolete attempt/epoch: ack so worker retires its outbox entry cleanly,
            // without touching the newer live placement.
            (true, None)
        }
        ExitAppendResult::StaleLeaderTerm => {
            if let Ok((_, term, _)) = shared.log.ping() {
                let mut state = shared.lock_state();
                if term > state.leader_term {
                    state.leader_term = term;
                }
            }
            (false, None)
        }
        ExitAppendResult::Error(_) => (false, None),
    };

    if let Some(summary) = updated_summary {
        let _ = shared.log.register_worker(summary);
    }

    if should_ack {
        let ack = WorkerMessage::ExitAck {
            job_id: rec.job_id,
            attempt: rec.attempt,
            epoch: rec.epoch,
        };
        let _ = writer.send(&ack, correlation_id);
    }
}

fn handle_cancel_response(shared: &SchedulerShared, worker_id: WorkerId, resp: CancelResponse) {
    let slot = {
        let state = shared.lock_state();
        state
            .pending_cancels
            .get(&(worker_id, resp.request_id, resp.attempt))
            .cloned()
    };
    if let Some(slot) = slot {
        slot.deliver(resp.status);
    }
}

fn handle_drain_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    correlation_id: u64,
    resp: DrainResponse,
) {
    let (slot, summary) = {
        let mut state = shared.lock_state();
        let summary = if resp.accepted {
            state.workers.get_mut(&worker_id).map(|w| {
                w.draining = true;
                w.to_summary()
            })
        } else {
            None
        };
        let slot = state
            .pending_drains
            .get(&(worker_id, correlation_id))
            .cloned();
        (slot, summary)
    };
    if let Some(summary) = summary {
        let _ = shared.log.register_worker(summary);
    }
    if let Some(slot) = slot {
        slot.deliver(resp);
    }
}

fn handle_terminate_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    correlation_id: u64,
    resp: TerminateResponse,
) {
    let slot = {
        let state = shared.lock_state();
        state
            .pending_terminates
            .get(&(worker_id, correlation_id))
            .cloned()
    };
    if let Some(slot) = slot {
        slot.deliver(resp);
    }
}

fn run_log_poller(shared: Arc<SchedulerShared>) {
    let mut after_log_index: u64 = 0;
    let poll_wait_ms = if shared.log.is_embedded() {
        EMBEDDED_POLL_WAIT_MS
    } else {
        REMOTE_POLL_WAIT_MS
    };

    while !shared.is_shutdown() {
        match shared
            .log
            .poll_pending_creates(after_log_index, poll_wait_ms)
        {
            Ok(batch) => {
                if batch.log_index > after_log_index {
                    after_log_index = batch.log_index;
                }
                let mut woke = false;
                {
                    let mut state = shared.lock_state();
                    if batch.leader_term > state.leader_term {
                        state.leader_term = batch.leader_term;
                        state.bump_schedule_gen();
                        woke = true;
                    }
                    for item in batch.items {
                        let should_insert = match state.jobs.get(&item.job_id) {
                            None => true,
                            Some(existing) => item.log_index > existing.create_log_index,
                        };
                        if !should_insert {
                            continue;
                        }
                        state.jobs.insert(
                            item.job_id,
                            TrackedJob {
                                create_log_index: item.log_index,
                                request: item.request,
                                next_attempt: 1,
                                next_epoch: item.next_epoch.max(PlacementEpoch(1)),
                                excluded_workers: HashSet::new(),
                                phase: JobPhase::Pending,
                                queued: false,
                                active_placement: None,
                            },
                        );
                        state.enqueue_pending_back(item.job_id);
                        woke = true;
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
    }
}

fn run_placement_loop(shared: Arc<SchedulerShared>) {
    loop {
        let dispatches = {
            let mut state = shared.lock_state();
            loop {
                if state.shutdown {
                    return;
                }
                let dispatches = state.prepare_dispatches(Instant::now());
                if !dispatches.is_empty() {
                    break dispatches;
                }
                let wait = if state.pending_queue.is_empty() {
                    Duration::from_millis(200)
                } else {
                    Duration::from_millis(20)
                };
                let (next, _) = shared
                    .placement_cv
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|e| e.into_inner());
                state = next;
            }
        };

        shared.execute_dispatches(dispatches);
    }
}

fn build_spawn_item(
    job_id: JobId,
    req: &JobCreateRequest,
    attempt: Attempt,
    epoch: PlacementEpoch,
) -> SpawnItem {
    let spec_blob = if req.spec_digest != [0u8; 32] {
        BlobId::new(req.blob_tag, req.spec_digest)
    } else {
        BlobId::ZERO
    };
    let source = if req.manifest_digest != [0u8; 32] {
        SpawnSource::Manifest {
            manifest: BlobId::new(req.blob_tag, req.manifest_digest),
            spec: spec_blob,
        }
    } else {
        SpawnSource::ColdBoot { spec: spec_blob }
    };
    let mode = match req.flags.mode() {
        CreateMode::Create => SpawnMode::Clone,
        CreateMode::Resume => SpawnMode::Resume,
    };

    SpawnItem {
        request_id: req.request_id,
        job_id,
        attempt,
        epoch,
        source,
        mode,
        limits: JobLimits {
            cpu_millis: req.cpu_millis,
            memory_mib: req.memory_mib,
        },
        deadline_unix_ms: req.deadline_unix_ms,
    }
}

fn bind_tcp_fast(addr: &str) -> io::Result<TcpListener> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        TcpListener::bind(sock)
    } else {
        TcpListener::bind(addr)
    }
}

fn generate_tunnel_key(worker_id: WorkerId, lease_term: LeaseTerm) -> [u8; 32] {
    let mut key = [0u8; 32];
    if let Ok(mut urandom) = File::open("/dev/urandom")
        && urandom.read_exact(&mut key).is_ok()
    {
        return key;
    }

    // Pure-Rust fallback if `/dev/urandom` is unavailable.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mut state = nanos
        ^ worker_id.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ lease_term.0.wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ u64::from(std::process::id());
    for chunk in key.as_chunks_mut::<8>().0 {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        *chunk = z.to_le_bytes();
    }
    key
}
