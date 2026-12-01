//! Thread-safe shared log state, TCP [`LogServer`], [`LogClient`], and
//! [`handle_control_stream`] multiplexer helper for `rvisor-infra-log`.
//!
//! Per the control-plane boundary, the request log is the interface between
//! `rvisor-infra-api`, `rvisor-infra-scheduler`, and `rvisor-infra-registry`:
//! - API appends creates/resumes, waits for readiness, queries placements and
//!   worker directory entries, and talks directly to workers for `terminate`.
//! - Scheduler follows pending creates via long-poll, commits placements and
//!   exits, updates ephemeral readiness, and maintains worker directory entries.
//! - Registry queries live job blob roots at GC mark time.

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_svid::{MtlsClientStream, MtlsServerStream, MtlsTransportError};
use rvisor_protocol::{
    Attempt, BlobId, Digest, ExitRecord, JobCreateRequest, JobId, LeaderTerm, PlacementEpoch,
    PlacementKind, PlacementRecord, ShardId, TenantId, WireError, WorkerId,
};

use crate::error::LogError;
use crate::log::{
    CompactionStats, CreateOutcome, ExitOutcome, JobState, LiveJobRoot, PlacementOutcome,
    ShardCapabilities, ShardLog, ShardStateMachineVersion,
};
use crate::mtls::{
    LogMtlsConfig, LogMtlsConnector, LogMtlsError, LogMtlsListener, VerifiedLogPeer,
};
use crate::rpc::{
    CONTROL_FRAME_MAGIC, ControlMessage, JobSummary, PendingCreate, RpcError, WorkerSummary,
    read_control_frame, read_frame_after_magic, write_control_frame,
};
use crate::util::FastBuildHasher;

const MAX_CONCURRENT_CLIENTS: usize = 128;
const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(5);
const IDLE_READ_POLL: Duration = Duration::from_millis(50);
const ACTIVE_IO_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of pending creates returned in a single [`PendingCreatesBatch`].
///
/// Each encoded [`PendingCreate`] is 218 bytes, so 4,096 items serialize to
/// ~893 KiB — safely below `MAX_CONTROL_FRAME_PAYLOAD` (16 MiB). When more
/// pending items exist, `PendingCreatesBatch::log_index` is set to the last
/// returned item's `log_index` so callers paginate through the backlog without
/// skipping entries.
pub const MAX_POLL_PENDING_BATCH: usize = 4096;

/// Server-side upper bound on client-supplied `wait_ms` for long-poll RPCs
/// (`PollPendingCreates` and `WaitReady`). Prevents dead peers from pinning
/// handler threads indefinitely and prevents `u64::MAX` from overflowing
/// `Instant::checked_add` into an unintended 0 ms poll.
pub const MAX_LONG_POLL_WAIT_MS: u64 = 30_000;

/// Ephemeral readiness or spawn failure report passed to [`SharedShardLog::report_ready`]
/// and [`LogClient::report_ready`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadyReport {
    pub job_id: JobId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub ready: bool,
    pub control_endpoint: String,
    pub error_code: i32,
    pub error_message: String,
}

/// Result of [`LogClient::poll_pending_creates`] / [`SharedShardLog::poll_pending_creates`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingCreatesBatch {
    pub log_index: u64,
    pub leader_term: LeaderTerm,
    pub items: Vec<PendingCreate>,
}

/// Result of [`LogClient::wait_ready`] / [`SharedShardLog::wait_ready`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobReadyStatus {
    pub found: bool,
    pub job_id: JobId,
    pub state: JobState,
    pub placement: Option<PlacementRecord>,
    pub ready: bool,
    pub control_endpoint: String,
    pub failed_code: i32,
    pub failed_message: String,
    pub exit: Option<ExitRecord>,
    pub exit_count: u64,
}

/// Result of [`LogClient::query_job`] / [`SharedShardLog::query_job`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobQueryStatus {
    pub found: bool,
    pub job_id: JobId,
    pub state: JobState,
    pub create_request: Option<JobCreateRequest>,
    pub placement: Option<PlacementRecord>,
    pub ready: bool,
    pub control_endpoint: String,
    pub failed_code: i32,
    pub failed_message: String,
    pub exit: Option<ExitRecord>,
    pub exit_count: u64,
    pub last_snapshot: Option<Digest>,
    pub last_snapshot_incarnation: u64,
    pub incarnation: u64,
    pub result: Option<BlobId>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ReadinessEntry {
    attempt: Attempt,
    epoch: PlacementEpoch,
    ready: bool,
    control_endpoint: String,
    error_code: i32,
    error_message: String,
}

struct LogState {
    log: ShardLog,
    readiness: HashMap<u64, ReadinessEntry, FastBuildHasher>,
    workers: HashMap<WorkerId, WorkerSummary, FastBuildHasher>,
    shutdown: bool,
}

struct SharedInner {
    state: Mutex<LogState>,
    pending_cv: Condvar,
    ready_cv: Condvar,
}

/// Thread-safe, `Arc`-backed wrapper around [`ShardLog`] with condition-variable
/// notifications for pending creates and job readiness, plus an ephemeral worker
/// directory.
///
/// Embeddable directly inside `rvisor-infra-scheduler` (for colocated G1
/// multiplexing) or served standalone via [`LogServer`].
#[derive(Clone)]
pub struct SharedShardLog {
    inner: Arc<SharedInner>,
}

impl SharedShardLog {
    /// Wrap a [`ShardLog`] for concurrent access and RPC serving.
    pub fn new(log: ShardLog) -> Self {
        Self {
            inner: Arc::new(SharedInner {
                state: Mutex::new(LogState {
                    log,
                    readiness: HashMap::with_hasher(FastBuildHasher::new()),
                    workers: HashMap::with_hasher(FastBuildHasher::new()),
                    shutdown: false,
                }),
                pending_cv: Condvar::new(),
                ready_cv: Condvar::new(),
            }),
        }
    }

    /// Signal shutdown so blocked long-poll waiters and idle RPC handlers wake promptly.
    pub fn signal_shutdown(&self) {
        let mut guard = self.lock_state();
        guard.shutdown = true;
        self.inner.pending_cv.notify_all();
        self.inner.ready_cv.notify_all();
    }

    /// Returns `true` if [`Self::signal_shutdown`] has been called.
    pub fn is_shutdown(&self) -> bool {
        self.lock_state().shutdown
    }

    fn reset_shutdown(&self) {
        self.lock_state().shutdown = false;
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, LogState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Return `(shard_id, leader_term, log_index)`.
    pub fn ping(&self) -> (ShardId, LeaderTerm, u64) {
        let guard = self.lock_state();
        (
            guard.log.shard_id(),
            guard.log.leader_term(),
            guard.log.log_index(),
        )
    }

    /// O(1) lookup of a job's current live [`PlacementRecord`].
    pub fn placement(&self, job_id: JobId) -> Option<PlacementRecord> {
        self.lock_state().log.placement(job_id)
    }

    /// Advance the shard's [`LeaderTerm`] to a strictly higher term.
    pub fn advance_leader_term(
        &self,
        new_term: LeaderTerm,
    ) -> Result<Vec<PlacementRecord>, LogError> {
        self.lock_state().log.advance_leader_term(new_term)
    }

    /// Flush buffered WAL writes to the OS page cache.
    pub fn flush(&self) -> Result<(), LogError> {
        self.lock_state().log.flush()
    }

    /// Flush and `fdatasync` buffered WAL writes.
    pub fn sync(&self) -> Result<(), LogError> {
        self.lock_state().log.sync()
    }

    /// Compact the shard log at `now_unix_ms`.
    pub fn compact(&self, now_unix_ms: u64) -> Result<CompactionStats, LogError> {
        self.lock_state().log.compact(now_unix_ms)
    }

    /// Append a create or resume request.
    ///
    /// When `leader_term` is `None`, uses the shard's current leader term
    /// (convenient for single-node G1 API ingest); `Some(term)` enforces
    /// strict leader-term fencing.
    pub fn append_create(
        &self,
        leader_term: Option<LeaderTerm>,
        request: JobCreateRequest,
        now_unix_ms: u64,
    ) -> Result<CreateOutcome, LogError> {
        let mut guard = self.lock_state();
        let term = leader_term.unwrap_or_else(|| guard.log.leader_term());
        let outcome = guard.log.append_create(term, request, now_unix_ms)?;
        if !outcome.deduplicated {
            guard.readiness.remove(&outcome.job_id.sequence);
            self.inner.pending_cv.notify_all();
        }
        Ok(outcome)
    }

    /// Commit a [`PlacementRecord`] under strict `leader_term` fencing.
    pub fn append_placement(
        &self,
        leader_term: LeaderTerm,
        record: PlacementRecord,
    ) -> Result<PlacementOutcome, LogError> {
        let mut guard = self.lock_state();
        let outcome = guard.log.append_placement(leader_term, record)?;
        if record.kind == PlacementKind::Assigned {
            let stale_readiness = guard
                .readiness
                .get(&record.job_id.sequence)
                .is_some_and(|r| r.attempt != record.attempt || r.epoch != record.epoch);
            if stale_readiness {
                guard.readiness.remove(&record.job_id.sequence);
            }
            self.inner.ready_cv.notify_all();
        }
        Ok(outcome)
    }

    /// Commit an [`ExitRecord`] under strict `leader_term` fencing.
    pub fn append_exit(
        &self,
        leader_term: LeaderTerm,
        record: ExitRecord,
    ) -> Result<ExitOutcome, LogError> {
        self.append_exit_with_result(leader_term, record, None)
    }

    /// Commit an [`ExitRecord`] together with an optional result blob under strict `leader_term`
    /// fencing.
    pub fn append_exit_with_result(
        &self,
        leader_term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<ExitOutcome, LogError> {
        let mut guard = self.lock_state();
        let outcome = guard
            .log
            .append_exit_with_result(leader_term, record, result)?;
        if matches!(outcome, ExitOutcome::Recorded { .. }) {
            self.inner.ready_cv.notify_all();
        }
        Ok(outcome)
    }

    /// Long-poll for pending create/resume items committed with `log_index > after_log_index`.
    ///
    /// Returns immediately if matching pending items already exist (capped at
    /// [`MAX_POLL_PENDING_BATCH`] items with a pagination cursor in `log_index`),
    /// otherwise blocks on a condition variable for up to
    /// `wait_ms.min(MAX_LONG_POLL_WAIT_MS)` milliseconds until a new create/resume
    /// commits or shutdown is signaled.
    pub fn poll_pending_creates(&self, after_log_index: u64, wait_ms: u64) -> PendingCreatesBatch {
        let mut guard = self.lock_state();
        let clamped_wait_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait_ms == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(clamped_wait_ms))
        };

        loop {
            let (items, cursor) =
                collect_pending_creates(&guard.log, after_log_index, MAX_POLL_PENDING_BATCH);
            if !items.is_empty() || guard.shutdown {
                return PendingCreatesBatch {
                    log_index: cursor,
                    leader_term: guard.log.leader_term(),
                    items,
                };
            }
            let Some(dl) = deadline else {
                return PendingCreatesBatch {
                    log_index: cursor,
                    leader_term: guard.log.leader_term(),
                    items,
                };
            };
            let now = Instant::now();
            if now >= dl {
                return PendingCreatesBatch {
                    log_index: cursor,
                    leader_term: guard.log.leader_term(),
                    items,
                };
            }
            let (next_guard, wait_res) = self
                .inner
                .pending_cv
                .wait_timeout(guard, dl.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next_guard;
            if wait_res.timed_out() {
                let (items, cursor) =
                    collect_pending_creates(&guard.log, after_log_index, MAX_POLL_PENDING_BATCH);
                return PendingCreatesBatch {
                    log_index: cursor,
                    leader_term: guard.log.leader_term(),
                    items,
                };
            }
        }
    }

    /// Update ephemeral readiness/failure state for a job's active placement
    /// `(attempt, epoch)` and wake any [`Self::wait_ready`] waiters immediately.
    pub fn report_ready(&self, report: ReadyReport) {
        let mut guard = self.lock_state();
        let matches_current = guard
            .log
            .job(report.job_id)
            .and_then(|e| e.current_placement)
            .is_some_and(|p| p.attempt == report.attempt && p.epoch == report.epoch);
        if matches_current {
            guard.readiness.insert(
                report.job_id.sequence,
                ReadinessEntry {
                    attempt: report.attempt,
                    epoch: report.epoch,
                    ready: report.ready,
                    control_endpoint: report.control_endpoint,
                    error_code: report.error_code,
                    error_message: report.error_message,
                },
            );
            self.inner.ready_cv.notify_all();
        }
    }

    /// Wait up to `wait_ms.min(MAX_LONG_POLL_WAIT_MS)` milliseconds until
    /// `job_id` reports ready, reports a spawn failure, or records a terminal exit.
    pub fn wait_ready(&self, job_id: JobId, wait_ms: u64) -> JobReadyStatus {
        let mut guard = self.lock_state();
        let clamped_wait_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait_ms == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(clamped_wait_ms))
        };

        loop {
            let (status, done) = snapshot_ready_status(&guard, job_id);
            if done || guard.shutdown {
                return status;
            }
            let Some(dl) = deadline else {
                return status;
            };
            let now = Instant::now();
            if now >= dl {
                return status;
            }
            let (next_guard, wait_res) = self
                .inner
                .ready_cv
                .wait_timeout(guard, dl.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next_guard;
            if wait_res.timed_out() {
                return snapshot_ready_status(&guard, job_id).0;
            }
        }
    }

    /// Query full status and create request for `job_id` without blocking.
    pub fn query_job(&self, job_id: JobId) -> JobQueryStatus {
        let guard = self.lock_state();
        let (status, _) = snapshot_ready_status(&guard, job_id);
        let (create_request, last_snapshot, last_snapshot_incarnation, incarnation, result) =
            match guard.log.job(job_id) {
                Some(e) => (
                    Some(e.create_request),
                    e.last_snapshot,
                    e.last_snapshot_incarnation,
                    e.incarnation,
                    e.result,
                ),
                None => (None, None, 0, 0, None),
            };
        JobQueryStatus {
            found: status.found,
            job_id: status.job_id,
            state: status.state,
            create_request,
            placement: status.placement,
            ready: status.ready,
            control_endpoint: status.control_endpoint,
            failed_code: status.failed_code,
            failed_message: status.failed_message,
            exit: status.exit,
            exit_count: status.exit_count,
            last_snapshot,
            last_snapshot_incarnation,
            incarnation,
            result,
        }
    }

    /// Return summaries of all tracked jobs sorted by [`JobId`].
    pub fn list_jobs(&self) -> Vec<JobSummary> {
        let guard = self.lock_state();
        let mut summaries = Vec::with_capacity(guard.log.job_count());
        for entry in guard.log.jobs() {
            let (state, control_endpoint) = effective_state_and_endpoint(&guard, entry);
            let (worker_id, attempt, epoch) = if let Some(p) = entry.current_placement {
                (p.worker_id, p.attempt, p.epoch)
            } else if let Some(e) = entry.last_exit {
                (e.worker_id, e.attempt, e.epoch)
            } else {
                (0, Attempt(0), PlacementEpoch(0))
            };
            summaries.push(JobSummary {
                job_id: entry.job_id,
                tenant_id: entry.create_request.tenant_id,
                runtime: entry.create_request.runtime,
                state,
                worker_id,
                attempt,
                epoch,
                control_endpoint,
                exit_code: entry.last_exit.map(|e| e.exit_code),
                exit_reason: entry.last_exit.map(|e| e.reason),
            });
        }
        summaries.sort_unstable_by_key(|s| s.job_id);
        summaries
    }

    /// Insert or update a worker entry in the ephemeral worker directory.
    pub fn register_worker(&self, worker: WorkerSummary) {
        self.lock_state().workers.insert(worker.worker_id, worker);
    }

    /// Remove a worker entry from the ephemeral worker directory.
    pub fn unregister_worker(&self, worker_id: WorkerId) {
        self.lock_state().workers.remove(&worker_id);
    }

    /// List all registered workers sorted by [`WorkerId`].
    pub fn list_workers(&self) -> Vec<WorkerSummary> {
        let guard = self.lock_state();
        let mut workers: Vec<WorkerSummary> = guard.workers.values().cloned().collect();
        workers.sort_unstable_by_key(|w| w.worker_id);
        workers
    }

    /// Return manifest/spec/result blob roots for every live job, stopped job with a snapshot,
    /// job with a recorded result, and owner-recorded snapshot manifest, sorted deterministically.
    pub fn live_job_roots(&self) -> Vec<LiveJobRoot> {
        let guard = self.lock_state();
        let mut roots = guard.log.live_job_roots();
        roots.sort_unstable_by_key(|r| (r.job_id, r.manifest_blob, r.spec_blob, r.result_blob));
        roots
    }

    /// Record `manifest` as a snapshot of `job_id`, owned by the job's tenant (idempotent).
    pub fn record_manifest_owner(&self, job_id: JobId, manifest: Digest) -> Result<(), LogError> {
        let mut guard = self.lock_state();
        let term = guard.log.leader_term();
        guard
            .log
            .record_manifest_owner(term, job_id, manifest)
            .map(|_| ())
    }

    /// Remove `(tenant_id, manifest)` ownership and clear `last_snapshot` on matching jobs
    /// belonging to `tenant_id`. Returns `Ok(true)` if anything was removed, `Ok(false)` if
    /// already absent (idempotent).
    pub fn remove_manifest_owner(
        &self,
        tenant_id: TenantId,
        manifest: Digest,
    ) -> Result<bool, LogError> {
        let mut guard = self.lock_state();
        let term = guard.log.leader_term();
        guard.log.remove_manifest_owner(term, tenant_id, manifest)
    }

    /// Whether `manifest` is a recorded snapshot of one of `tenant_id`'s jobs.
    pub fn manifest_owned(&self, tenant_id: TenantId, manifest: &Digest) -> bool {
        self.lock_state().log.manifest_owned(tenant_id, manifest)
    }

    /// Return this shard's supported and effective state-machine capabilities.
    pub fn capabilities(&self) -> ShardCapabilities {
        self.lock_state().log.capabilities()
    }

    /// Update the shard's effective state-machine version.
    pub fn set_state_machine_version(&self, version: ShardStateMachineVersion) {
        self.lock_state().log.set_state_machine_version(version);
    }

    /// Dispatch one incoming [`ControlMessage`] request and construct its reply.
    pub fn handle_control_message(&self, msg: ControlMessage) -> Result<ControlMessage, RpcError> {
        let reply = match msg {
            ControlMessage::Ping => {
                let (shard_id, leader_term, log_index) = self.ping();
                ControlMessage::Pong {
                    shard_id,
                    leader_term,
                    log_index,
                }
            }
            ControlMessage::AppendCreate {
                leader_term,
                request,
                now_unix_ms,
            } => match self.append_create(leader_term, request, now_unix_ms) {
                Ok(outcome) => ControlMessage::AppendCreateReply {
                    outcome: Some(outcome),
                    error: None,
                },
                Err(err) => ControlMessage::AppendCreateReply {
                    outcome: None,
                    error: Some(err.to_string()),
                },
            },
            ControlMessage::AppendPlacement {
                leader_term,
                record,
            } => match self.append_placement(leader_term, record) {
                Ok(outcome) => ControlMessage::AppendPlacementReply {
                    outcome: Some(outcome),
                    error: None,
                },
                Err(err) => ControlMessage::AppendPlacementReply {
                    outcome: None,
                    error: Some(err.to_string()),
                },
            },
            ControlMessage::AppendExit {
                leader_term,
                record,
                result,
            } => match self.append_exit_with_result(leader_term, record, result) {
                Ok(outcome) => ControlMessage::AppendExitReply {
                    outcome: Some(outcome),
                    error: None,
                },
                Err(err) => ControlMessage::AppendExitReply {
                    outcome: None,
                    error: Some(err.to_string()),
                },
            },
            ControlMessage::PollPendingCreates {
                after_log_index,
                wait_ms,
            } => {
                let batch = self.poll_pending_creates(after_log_index, wait_ms);
                ControlMessage::PollPendingCreatesReply {
                    log_index: batch.log_index,
                    leader_term: batch.leader_term,
                    items: batch.items,
                }
            }
            ControlMessage::ReportReady {
                job_id,
                attempt,
                epoch,
                ready,
                control_endpoint,
                error_code,
                error_message,
            } => {
                self.report_ready(ReadyReport {
                    job_id,
                    attempt,
                    epoch,
                    ready,
                    control_endpoint,
                    error_code,
                    error_message,
                });
                ControlMessage::Ack
            }
            ControlMessage::WaitReady { job_id, wait_ms } => {
                let st = self.wait_ready(job_id, wait_ms);
                ControlMessage::WaitReadyReply {
                    found: st.found,
                    job_id: st.job_id,
                    state: st.state,
                    placement: st.placement,
                    ready: st.ready,
                    control_endpoint: st.control_endpoint,
                    failed_code: st.failed_code,
                    failed_message: st.failed_message,
                    exit: st.exit,
                    exit_count: st.exit_count,
                }
            }
            ControlMessage::QueryJob { job_id } => {
                let st = self.query_job(job_id);
                ControlMessage::QueryJobReply {
                    found: st.found,
                    job_id: st.job_id,
                    state: st.state,
                    create_request: st.create_request,
                    placement: st.placement,
                    ready: st.ready,
                    control_endpoint: st.control_endpoint,
                    failed_code: st.failed_code,
                    failed_message: st.failed_message,
                    exit: st.exit,
                    exit_count: st.exit_count,
                    last_snapshot: st.last_snapshot,
                    last_snapshot_incarnation: st.last_snapshot_incarnation,
                    incarnation: st.incarnation,
                    result: st.result,
                }
            }
            ControlMessage::ListJobs => ControlMessage::ListJobsReply {
                jobs: self.list_jobs(),
            },
            ControlMessage::RegisterWorker { worker } => {
                self.register_worker(worker);
                ControlMessage::Ack
            }
            ControlMessage::UnregisterWorker { worker_id } => {
                self.unregister_worker(worker_id);
                ControlMessage::Ack
            }
            ControlMessage::ListWorkers => ControlMessage::ListWorkersReply {
                workers: self.list_workers(),
            },
            ControlMessage::LiveJobRoots => ControlMessage::LiveJobRootsReply {
                roots: self.live_job_roots(),
            },
            ControlMessage::RecordManifestOwner { job_id, manifest } => {
                ControlMessage::RecordManifestOwnerReply {
                    error: self
                        .record_manifest_owner(job_id, manifest)
                        .err()
                        .map(|e| e.to_string()),
                }
            }
            ControlMessage::ManifestOwned {
                tenant_id,
                manifest,
            } => ControlMessage::ManifestOwnedReply {
                owned: self.manifest_owned(tenant_id, &manifest),
            },
            ControlMessage::GetShardCapabilities => {
                let caps = self.capabilities();
                ControlMessage::ShardCapabilitiesReply {
                    supported_version: caps.supported_version,
                    effective_version: caps.effective_version,
                }
            }
            ControlMessage::RemoveManifestOwner {
                tenant_id,
                manifest,
            } => match self.remove_manifest_owner(tenant_id, manifest) {
                Ok(removed) => ControlMessage::RemoveManifestOwnerReply {
                    removed,
                    error: None,
                },
                Err(err) => ControlMessage::RemoveManifestOwnerReply {
                    removed: false,
                    error: Some(err.to_string()),
                },
            },
            ControlMessage::Pong { .. }
            | ControlMessage::Ack
            | ControlMessage::AppendCreateReply { .. }
            | ControlMessage::AppendPlacementReply { .. }
            | ControlMessage::AppendExitReply { .. }
            | ControlMessage::PollPendingCreatesReply { .. }
            | ControlMessage::WaitReadyReply { .. }
            | ControlMessage::QueryJobReply { .. }
            | ControlMessage::ListJobsReply { .. }
            | ControlMessage::ListWorkersReply { .. }
            | ControlMessage::LiveJobRootsReply { .. }
            | ControlMessage::RecordManifestOwnerReply { .. }
            | ControlMessage::ManifestOwnedReply { .. }
            | ControlMessage::ShardCapabilitiesReply { .. }
            | ControlMessage::RemoveManifestOwnerReply { .. } => {
                return Err(RpcError::Wire(WireError::InvalidField(
                    "unexpected_control_request",
                )));
            }
        };
        Ok(reply)
    }
}

fn collect_pending_creates(
    log: &ShardLog,
    after_log_index: u64,
    max_items: usize,
) -> (Vec<PendingCreate>, u64) {
    let mut items = Vec::new();
    for entry in log.jobs() {
        if entry.state == JobState::Pending && entry.updated_log_index > after_log_index {
            items.push(PendingCreate {
                job_id: entry.job_id,
                log_index: entry.updated_log_index,
                request: entry.create_request,
                next_epoch: entry.next_epoch,
            });
        }
    }
    items.sort_unstable_by_key(|item| (item.log_index, item.job_id));
    if items.len() > max_items && max_items > 0 {
        items.truncate(max_items);
        let cursor = items.last().map_or(log.log_index(), |item| item.log_index);
        (items, cursor)
    } else {
        (items, log.log_index())
    }
}

fn effective_state_and_endpoint(
    guard: &LogState,
    entry: &crate::log::JobEntry,
) -> (JobState, String) {
    match entry.state {
        JobState::Placed => {
            if let Some(cur) = entry.current_placement
                && let Some(r) = guard.readiness.get(&entry.job_id.sequence)
                && r.attempt == cur.attempt
                && r.epoch == cur.epoch
            {
                let state = if r.ready {
                    JobState::Running
                } else {
                    JobState::Placed
                };
                return (state, r.control_endpoint.clone());
            }
            (JobState::Placed, String::new())
        }
        JobState::Exited => {
            if let Some(exit) = entry.last_exit
                && let Some(r) = guard.readiness.get(&entry.job_id.sequence)
                && r.attempt == exit.attempt
                && r.epoch == exit.epoch
            {
                return (JobState::Exited, r.control_endpoint.clone());
            }
            (JobState::Exited, String::new())
        }
        other => (other, String::new()),
    }
}

fn snapshot_ready_status(guard: &LogState, job_id: JobId) -> (JobReadyStatus, bool) {
    let Some(entry) = guard.log.job(job_id) else {
        return (
            JobReadyStatus {
                found: false,
                job_id,
                state: JobState::Pending,
                placement: None,
                ready: false,
                control_endpoint: String::new(),
                failed_code: 0,
                failed_message: String::new(),
                exit: None,
                exit_count: 0,
            },
            true,
        );
    };

    let mut state = entry.state;
    let mut ready = false;
    let mut control_endpoint = String::new();
    let mut failed_code = 0i32;
    let mut failed_message = String::new();
    let mut done = false;

    match entry.state {
        JobState::Placed => {
            if let Some(cur) = entry.current_placement
                && let Some(r) = guard.readiness.get(&entry.job_id.sequence)
                && r.attempt == cur.attempt
                && r.epoch == cur.epoch
            {
                control_endpoint = r.control_endpoint.clone();
                if r.ready {
                    state = JobState::Running;
                    ready = true;
                } else {
                    failed_code = r.error_code;
                    failed_message = r.error_message.clone();
                }
                done = true;
            }
        }
        JobState::Running => {
            ready = true;
            done = true;
        }
        JobState::Exited => {
            if let Some(exit) = entry.last_exit
                && let Some(r) = guard.readiness.get(&entry.job_id.sequence)
                && r.attempt == exit.attempt
                && r.epoch == exit.epoch
            {
                control_endpoint = r.control_endpoint.clone();
                if !r.ready {
                    failed_code = r.error_code;
                    failed_message = r.error_message.clone();
                }
            }
            done = true;
        }
        JobState::Pending => {}
    }

    (
        JobReadyStatus {
            found: true,
            job_id: entry.job_id,
            state,
            placement: entry.current_placement,
            ready,
            control_endpoint,
            failed_code,
            failed_message,
            exit: entry.last_exit,
            exit_count: entry.exit_count,
        },
        done,
    )
}

enum LogServerIo {
    Plain(TcpStream),
    Mtls(Box<MtlsServerStream>),
}

impl LogServerIo {
    fn tcp_stream(&self) -> &TcpStream {
        match self {
            Self::Plain(stream) => stream,
            Self::Mtls(stream) => stream.get_ref(),
        }
    }
}

impl Read for LogServerIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Mtls(stream) => stream.read(buf),
        }
    }
}

impl Write for LogServerIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Mtls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Mtls(stream) => stream.flush(),
        }
    }
}

enum LogClientIo {
    Plain(TcpStream),
    Mtls(Box<MtlsClientStream>),
}

impl LogClientIo {
    fn tcp_stream(&self) -> &TcpStream {
        match self {
            Self::Plain(stream) => stream,
            Self::Mtls(stream) => stream.get_ref(),
        }
    }
}

impl Read for LogClientIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Mtls(stream) => stream.read(buf),
        }
    }
}

impl Write for LogClientIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Mtls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Mtls(stream) => stream.flush(),
        }
    }
}

fn mtls_error_to_io(err: LogMtlsError) -> io::Error {
    match err {
        LogMtlsError::Io(e) | LogMtlsError::Transport(MtlsTransportError::Io(e)) => e,
        other => io::Error::other(other),
    }
}

/// Serve a persistent `"RVSC"` control stream until client EOF, protocol error,
/// or [`SharedShardLog::signal_shutdown`].
///
/// Set `magic_already_read = true` when the caller has already read the leading
/// 4 magic bytes (`b"RVSC"`) to multiplex worker (`b"RVSP"`) and log client
/// connections on the same TCP listener.
pub fn handle_control_stream(
    stream: TcpStream,
    magic_already_read: bool,
    shared_log: &SharedShardLog,
) -> Result<(), RpcError> {
    handle_control_stream_inner(LogServerIo::Plain(stream), magic_already_read, shared_log)
}

/// Serve a persistent `"RVSC"` control stream over an authenticated mTLS 1.3
/// [`MtlsServerStream`] until client EOF, protocol error, or [`SharedShardLog::signal_shutdown`].
pub fn handle_control_stream_mtls(
    stream: MtlsServerStream,
    magic_already_read: bool,
    shared_log: &SharedShardLog,
) -> Result<(), RpcError> {
    handle_control_stream_inner(
        LogServerIo::Mtls(Box::new(stream)),
        magic_already_read,
        shared_log,
    )
}

fn handle_control_stream_inner(
    mut stream: LogServerIo,
    magic_already_read: bool,
    shared_log: &SharedShardLog,
) -> Result<(), RpcError> {
    let _ = stream.tcp_stream().set_nodelay(true);
    let _ = stream
        .tcp_stream()
        .set_write_timeout(Some(ACTIVE_IO_TIMEOUT));
    let mut first_has_magic = magic_already_read;

    loop {
        let (hdr, msg) = if first_has_magic {
            first_has_magic = false;
            let _ = stream
                .tcp_stream()
                .set_read_timeout(Some(ACTIVE_IO_TIMEOUT));
            read_frame_after_magic(&mut stream, CONTROL_FRAME_MAGIC)?
        } else {
            let _ = stream.tcp_stream().set_read_timeout(Some(IDLE_READ_POLL));
            let mut first_byte = [0u8; 1];
            loop {
                if shared_log.is_shutdown() {
                    return Ok(());
                }
                match stream.read(&mut first_byte) {
                    Ok(0) => return Ok(()),
                    Ok(_) => break,
                    Err(err)
                        if matches!(
                            err.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(err) => return Err(RpcError::Io(err)),
                }
            }
            let _ = stream
                .tcp_stream()
                .set_read_timeout(Some(ACTIVE_IO_TIMEOUT));
            let mut rest_magic = [0u8; 3];
            stream.read_exact(&mut rest_magic)?;
            let magic = [first_byte[0], rest_magic[0], rest_magic[1], rest_magic[2]];
            read_frame_after_magic(&mut stream, magic)?
        };

        let reply = shared_log.handle_control_message(msg)?;
        write_control_frame(&mut stream, hdr.correlation_id, &reply)?;
    }
}

struct ClientSlotGuard {
    active_clients: Arc<(Mutex<usize>, Condvar)>,
}

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.active_clients;
        let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
        *count = count.saturating_sub(1);
        cv.notify_all();
    }
}

/// Threaded TCP server exposing [`SharedShardLog`] over the `"RVSC"` binary RPC protocol.
///
/// Supports ephemeral port binding (`127.0.0.1:0`), bounded concurrent client
/// threads, socket read/write timeouts, and clean shutdown on [`Drop`].
pub struct LogServer {
    addr: SocketAddr,
    shared_log: SharedShardLog,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    active_clients: Arc<(Mutex<usize>, Condvar)>,
}

impl LogServer {
    /// Bind a TCP listener on `addr` (e.g. `"127.0.0.1:0"`) and start serving `shared_log`.
    pub fn bind(addr: impl ToSocketAddrs, shared_log: SharedShardLog) -> std::io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        shared_log.reset_shutdown();

        let stop = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new((Mutex::new(0usize), Condvar::new()));

        let accept_stop = Arc::clone(&stop);
        let accept_log = shared_log.clone();
        let accept_clients = Arc::clone(&active_clients);

        let accept_thread = thread::Builder::new()
            .name("rvisor-log-accept".into())
            .spawn(move || {
                while !accept_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let (lock, _) = &*accept_clients;
                            let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                            if *count >= MAX_CONCURRENT_CLIENTS {
                                drop(count);
                                drop(stream);
                                continue;
                            }
                            *count += 1;
                            drop(count);

                            let client_log = accept_log.clone();
                            let client_slots = Arc::clone(&accept_clients);
                            let spawn_res = thread::Builder::new()
                                .name("rvisor-log-client".into())
                                .spawn(move || {
                                    let _slot = ClientSlotGuard {
                                        active_clients: client_slots,
                                    };
                                    if stream.set_nonblocking(false).is_ok() {
                                        let _ = handle_control_stream(stream, false, &client_log);
                                    }
                                });
                            if spawn_res.is_err() {
                                let (lock, cv) = &*accept_clients;
                                let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                                *count = count.saturating_sub(1);
                                cv.notify_all();
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(ACCEPT_POLL_SLEEP);
                        }
                        Err(_) => {
                            if accept_stop.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(ACCEPT_POLL_SLEEP);
                        }
                    }
                }
            })?;

        Ok(Self {
            addr: local_addr,
            shared_log,
            stop,
            accept_thread: Some(accept_thread),
            active_clients,
        })
    }

    /// Bind an mTLS 1.3 TCP listener on `addr` (e.g. `"127.0.0.1:0"`) and start serving
    /// `shared_log` only to SPIFFE-authenticated peers permitted by `mtls_config`.
    ///
    /// TLS 1.3 handshakes and [`crate::verify_log_peer`] authorization execute on each
    /// connection's worker thread so slow or malicious peers cannot block the accept loop.
    pub fn bind_with_mtls(
        addr: impl ToSocketAddrs,
        shared_log: SharedShardLog,
        mtls_config: LogMtlsConfig,
    ) -> std::io::Result<Self> {
        let mtls_listener =
            Arc::new(LogMtlsListener::bind(addr, mtls_config).map_err(mtls_error_to_io)?);
        let local_addr = mtls_listener.local_addr()?;
        mtls_listener.tcp_listener().set_nonblocking(true)?;
        shared_log.reset_shutdown();

        let stop = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new((Mutex::new(0usize), Condvar::new()));

        let accept_stop = Arc::clone(&stop);
        let accept_log = shared_log.clone();
        let accept_clients = Arc::clone(&active_clients);

        let accept_thread = thread::Builder::new()
            .name("rvisor-log-accept".into())
            .spawn(move || {
                while !accept_stop.load(Ordering::Acquire) {
                    match mtls_listener.tcp_listener().accept() {
                        Ok((stream, _peer)) => {
                            let (lock, _) = &*accept_clients;
                            let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                            if *count >= MAX_CONCURRENT_CLIENTS {
                                drop(count);
                                drop(stream);
                                continue;
                            }
                            *count += 1;
                            drop(count);

                            let client_log = accept_log.clone();
                            let client_slots = Arc::clone(&accept_clients);
                            let worker_listener = Arc::clone(&mtls_listener);
                            let spawn_res = thread::Builder::new()
                                .name("rvisor-log-client".into())
                                .spawn(move || {
                                    let _slot = ClientSlotGuard {
                                        active_clients: client_slots,
                                    };
                                    if stream.set_nonblocking(false).is_ok()
                                        && let Ok((tls_stream, _verified_peer)) =
                                            worker_listener.accept_stream(stream)
                                    {
                                        let _ = handle_control_stream_mtls(
                                            tls_stream,
                                            false,
                                            &client_log,
                                        );
                                    }
                                });
                            if spawn_res.is_err() {
                                let (lock, cv) = &*accept_clients;
                                let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                                *count = count.saturating_sub(1);
                                cv.notify_all();
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(ACCEPT_POLL_SLEEP);
                        }
                        Err(_) => {
                            if accept_stop.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(ACCEPT_POLL_SLEEP);
                        }
                    }
                }
            })?;

        Ok(Self {
            addr: local_addr,
            shared_log,
            stop,
            accept_thread: Some(accept_thread),
            active_clients,
        })
    }

    /// Return the bound local socket address (useful when bound to port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Access the underlying [`SharedShardLog`].
    pub fn shared_log(&self) -> &SharedShardLog {
        &self.shared_log
    }

    /// Stop accepting new connections, wake all blocked handlers, and wait for
    /// active client threads to finish.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.shared_log.signal_shutdown();
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let (lock, cv) = &*self.active_clients;
        let deadline = Instant::now() + SHUTDOWN_JOIN_TIMEOUT;
        let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_count, wait_res) = cv
                .wait_timeout(count, deadline.saturating_duration_since(now))
                .unwrap_or_else(|p| p.into_inner());
            count = next_count;
            if wait_res.timed_out() {
                break;
            }
        }
    }
}

impl Drop for LogServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Typed synchronous TCP client speaking the `"RVSC"` log client protocol (plaintext or mTLS 1.3).
pub struct LogClient {
    stream: LogClientIo,
    peer: Option<Box<VerifiedLogPeer>>,
    timeout: Duration,
    next_correlation_id: u64,
}

impl LogClient {
    /// Connect to a [`LogServer`] (or multiplexed `rvisor-infra-scheduler`) with `timeout`.
    pub fn connect(addr: impl ToSocketAddrs, timeout: Duration) -> Result<Self, RpcError> {
        let mut last_err = None;
        for sa in addr.to_socket_addrs()? {
            match TcpStream::connect_timeout(&sa, timeout) {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    stream.set_read_timeout(Some(timeout))?;
                    stream.set_write_timeout(Some(timeout))?;
                    return Ok(Self {
                        stream: LogClientIo::Plain(stream),
                        peer: None,
                        timeout,
                        next_correlation_id: 1,
                    });
                }
                Err(err) => last_err = Some(err),
            }
        }
        Err(RpcError::Io(last_err.unwrap_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidInput, "no socket addresses resolved")
        })))
    }

    /// Connect to an mTLS-enabled [`LogServer`] using `connector` and TLS SNI `server_name`
    /// (for example [`crate::DEFAULT_LOG_TLS_SERVER_NAME`]), applying `timeout` to connect,
    /// TLS handshake, and subsequent RPC read/write operations.
    pub fn connect_with_mtls(
        addr: SocketAddr,
        timeout: Duration,
        connector: &LogMtlsConnector,
        server_name: &str,
    ) -> Result<Self, RpcError> {
        let (stream, peer) = connector
            .clone()
            .with_connect_timeout(timeout)
            .with_handshake_timeout(timeout)
            .connect_with_server_name(addr, server_name)
            .map_err(|err| RpcError::Io(mtls_error_to_io(err)))?;
        let _ = stream.get_ref().set_nodelay(true);
        stream.get_ref().set_read_timeout(Some(timeout))?;
        stream.get_ref().set_write_timeout(Some(timeout))?;
        Ok(Self {
            stream: LogClientIo::Mtls(Box::new(stream)),
            peer: Some(Box::new(peer)),
            timeout,
            next_correlation_id: 1,
        })
    }

    /// Returns the authenticated server peer metadata when connected via [`Self::connect_with_mtls`].
    pub fn verified_peer(&self) -> Option<&VerifiedLogPeer> {
        self.peer.as_deref()
    }

    /// Send a raw [`ControlMessage`] and read the correlated reply.
    pub fn round_trip(&mut self, msg: &ControlMessage) -> Result<ControlMessage, RpcError> {
        let corr = self.next_correlation_id;
        self.next_correlation_id = self.next_correlation_id.wrapping_add(1).max(1);
        write_control_frame(&mut self.stream, corr, msg)?;
        let (hdr, reply) = read_control_frame(&mut self.stream)?;
        if hdr.correlation_id != corr {
            return Err(RpcError::Wire(WireError::InvalidField("correlation_id")));
        }
        Ok(reply)
    }

    fn round_trip_with_extra_wait(
        &mut self,
        msg: &ControlMessage,
        wait_ms: u64,
    ) -> Result<ControlMessage, RpcError> {
        let clamped_wait_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let extended = self
            .timeout
            .saturating_add(Duration::from_millis(clamped_wait_ms));
        self.stream.tcp_stream().set_read_timeout(Some(extended))?;
        let res = self.round_trip(msg);
        let _ = self
            .stream
            .tcp_stream()
            .set_read_timeout(Some(self.timeout));
        res
    }

    /// Ping the log server and return `(shard_id, leader_term, log_index)`.
    pub fn ping(&mut self) -> Result<(ShardId, LeaderTerm, u64), RpcError> {
        match self.round_trip(&ControlMessage::Ping)? {
            ControlMessage::Pong {
                shard_id,
                leader_term,
                log_index,
            } => Ok((shard_id, leader_term, log_index)),
            _ => Err(RpcError::Wire(WireError::InvalidField("unexpected_reply"))),
        }
    }

    /// Append a [`JobCreateRequest`]. Returns `Ok(Ok(outcome))` on commit or
    /// `Ok(Err(message))` when the shard log rejected the request.
    pub fn append_create(
        &mut self,
        leader_term: Option<LeaderTerm>,
        request: JobCreateRequest,
        now_unix_ms: u64,
    ) -> Result<Result<CreateOutcome, String>, RpcError> {
        match self.round_trip(&ControlMessage::AppendCreate {
            leader_term,
            request,
            now_unix_ms,
        })? {
            ControlMessage::AppendCreateReply {
                outcome: Some(out),
                error: None,
            } => Ok(Ok(out)),
            ControlMessage::AppendCreateReply {
                outcome: None,
                error: Some(err),
            } => Ok(Err(err)),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "append_create_reply",
            ))),
        }
    }

    /// Append a [`PlacementRecord`] under strict `leader_term` fencing.
    pub fn append_placement(
        &mut self,
        leader_term: LeaderTerm,
        record: PlacementRecord,
    ) -> Result<Result<PlacementOutcome, String>, RpcError> {
        match self.round_trip(&ControlMessage::AppendPlacement {
            leader_term,
            record,
        })? {
            ControlMessage::AppendPlacementReply {
                outcome: Some(out),
                error: None,
            } => Ok(Ok(out)),
            ControlMessage::AppendPlacementReply {
                outcome: None,
                error: Some(err),
            } => Ok(Err(err)),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "append_placement_reply",
            ))),
        }
    }

    /// Append an [`ExitRecord`] under strict `leader_term` fencing.
    pub fn append_exit(
        &mut self,
        leader_term: LeaderTerm,
        record: ExitRecord,
    ) -> Result<Result<ExitOutcome, String>, RpcError> {
        self.append_exit_with_result(leader_term, record, None)
    }

    /// Append an [`ExitRecord`] together with an optional result blob under strict `leader_term`
    /// fencing.
    pub fn append_exit_with_result(
        &mut self,
        leader_term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<Result<ExitOutcome, String>, RpcError> {
        match self.round_trip(&ControlMessage::AppendExit {
            leader_term,
            record,
            result,
        })? {
            ControlMessage::AppendExitReply {
                outcome: Some(out),
                error: None,
            } => Ok(Ok(out)),
            ControlMessage::AppendExitReply {
                outcome: None,
                error: Some(err),
            } => Ok(Err(err)),
            _ => Err(RpcError::Wire(WireError::InvalidField("append_exit_reply"))),
        }
    }

    /// Long-poll for pending creates committed after `after_log_index`.
    pub fn poll_pending_creates(
        &mut self,
        after_log_index: u64,
        wait_ms: u64,
    ) -> Result<PendingCreatesBatch, RpcError> {
        match self.round_trip_with_extra_wait(
            &ControlMessage::PollPendingCreates {
                after_log_index,
                wait_ms,
            },
            wait_ms,
        )? {
            ControlMessage::PollPendingCreatesReply {
                log_index,
                leader_term,
                items,
            } => Ok(PendingCreatesBatch {
                log_index,
                leader_term,
                items,
            }),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "poll_pending_creates_reply",
            ))),
        }
    }

    /// Report ephemeral readiness or spawn failure for a job placement.
    pub fn report_ready(&mut self, report: ReadyReport) -> Result<(), RpcError> {
        match self.round_trip(&ControlMessage::ReportReady {
            job_id: report.job_id,
            attempt: report.attempt,
            epoch: report.epoch,
            ready: report.ready,
            control_endpoint: report.control_endpoint,
            error_code: report.error_code,
            error_message: report.error_message,
        })? {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "report_ready_reply",
            ))),
        }
    }

    /// Wait up to `wait_ms` milliseconds for `job_id` to become ready, fail, or exit.
    pub fn wait_ready(&mut self, job_id: JobId, wait_ms: u64) -> Result<JobReadyStatus, RpcError> {
        match self
            .round_trip_with_extra_wait(&ControlMessage::WaitReady { job_id, wait_ms }, wait_ms)?
        {
            ControlMessage::WaitReadyReply {
                found,
                job_id,
                state,
                placement,
                ready,
                control_endpoint,
                failed_code,
                failed_message,
                exit,
                exit_count,
            } => Ok(JobReadyStatus {
                found,
                job_id,
                state,
                placement,
                ready,
                control_endpoint,
                failed_code,
                failed_message,
                exit,
                exit_count,
            }),
            _ => Err(RpcError::Wire(WireError::InvalidField("wait_ready_reply"))),
        }
    }

    /// Query full status and create request for `job_id`.
    pub fn query_job(&mut self, job_id: JobId) -> Result<JobQueryStatus, RpcError> {
        match self.round_trip(&ControlMessage::QueryJob { job_id })? {
            ControlMessage::QueryJobReply {
                found,
                job_id,
                state,
                create_request,
                placement,
                ready,
                control_endpoint,
                failed_code,
                failed_message,
                exit,
                exit_count,
                last_snapshot,
                last_snapshot_incarnation,
                incarnation,
                result,
            } => Ok(JobQueryStatus {
                found,
                job_id,
                state,
                create_request,
                placement,
                ready,
                control_endpoint,
                failed_code,
                failed_message,
                exit,
                exit_count,
                last_snapshot,
                last_snapshot_incarnation,
                incarnation,
                result,
            }),
            _ => Err(RpcError::Wire(WireError::InvalidField("query_job_reply"))),
        }
    }

    /// List all jobs tracked in this shard.
    pub fn list_jobs(&mut self) -> Result<Vec<JobSummary>, RpcError> {
        match self.round_trip(&ControlMessage::ListJobs)? {
            ControlMessage::ListJobsReply { jobs } => Ok(jobs),
            _ => Err(RpcError::Wire(WireError::InvalidField("list_jobs_reply"))),
        }
    }

    /// Register or update a worker in the server's ephemeral worker directory.
    pub fn register_worker(&mut self, worker: WorkerSummary) -> Result<(), RpcError> {
        match self.round_trip(&ControlMessage::RegisterWorker { worker })? {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "register_worker_reply",
            ))),
        }
    }

    /// Unregister a worker from the server's ephemeral worker directory.
    pub fn unregister_worker(&mut self, worker_id: WorkerId) -> Result<(), RpcError> {
        match self.round_trip(&ControlMessage::UnregisterWorker { worker_id })? {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "unregister_worker_reply",
            ))),
        }
    }

    /// List all workers currently registered in the server's worker directory.
    pub fn list_workers(&mut self) -> Result<Vec<WorkerSummary>, RpcError> {
        match self.round_trip(&ControlMessage::ListWorkers)? {
            ControlMessage::ListWorkersReply { workers } => Ok(workers),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "list_workers_reply",
            ))),
        }
    }

    /// Query manifest/spec blob roots for every live job (for registry GC mark).
    pub fn live_job_roots(&mut self) -> Result<Vec<LiveJobRoot>, RpcError> {
        match self.round_trip(&ControlMessage::LiveJobRoots)? {
            ControlMessage::LiveJobRootsReply { roots } => Ok(roots),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "live_job_roots_reply",
            ))),
        }
    }

    /// Record `manifest` as a snapshot of `job_id`, owned by the job's tenant.
    pub fn record_manifest_owner(
        &mut self,
        job_id: JobId,
        manifest: Digest,
    ) -> Result<Result<(), String>, RpcError> {
        match self.round_trip(&ControlMessage::RecordManifestOwner { job_id, manifest })? {
            ControlMessage::RecordManifestOwnerReply { error } => Ok(error.map_or(Ok(()), Err)),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "record_manifest_owner_reply",
            ))),
        }
    }

    /// Whether `manifest` is a recorded snapshot of one of `tenant_id`'s jobs.
    pub fn manifest_owned(
        &mut self,
        tenant_id: TenantId,
        manifest: Digest,
    ) -> Result<bool, RpcError> {
        match self.round_trip(&ControlMessage::ManifestOwned {
            tenant_id,
            manifest,
        })? {
            ControlMessage::ManifestOwnedReply { owned } => Ok(owned),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "manifest_owned_reply",
            ))),
        }
    }

    /// Query the shard server's supported and effective state-machine versions.
    pub fn get_shard_capabilities(&mut self) -> Result<ShardCapabilities, RpcError> {
        match self.round_trip(&ControlMessage::GetShardCapabilities)? {
            ControlMessage::ShardCapabilitiesReply {
                supported_version,
                effective_version,
            } => Ok(ShardCapabilities {
                supported_version,
                effective_version,
            }),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "shard_capabilities_reply",
            ))),
        }
    }

    /// Remove `(tenant_id, manifest)` ownership and clear `last_snapshot` on matching jobs
    /// of `tenant_id`. Returns `Ok(Ok(true))` if removed, `Ok(Ok(false))` if already absent,
    /// or `Ok(Err(message))` if the shard log rejected the request.
    pub fn remove_manifest_owner(
        &mut self,
        tenant_id: TenantId,
        manifest: Digest,
    ) -> Result<Result<bool, String>, RpcError> {
        match self.round_trip(&ControlMessage::RemoveManifestOwner {
            tenant_id,
            manifest,
        })? {
            ControlMessage::RemoveManifestOwnerReply {
                removed,
                error: None,
            } => Ok(Ok(removed)),
            ControlMessage::RemoveManifestOwnerReply {
                removed: false,
                error: Some(err),
            } => Ok(Err(err)),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "remove_manifest_owner_reply",
            ))),
        }
    }
}

/// Probe a shard peer's `"RVSC"` endpoint for its [`ShardCapabilities`], failing closed to
/// [`ShardCapabilities::V1`] if the peer is unreachable, closes the connection (as an N-1
/// server does on unknown `GetShardCapabilities`), or returns a wire error.
pub fn probe_shard_capabilities(addr: impl ToSocketAddrs, timeout: Duration) -> ShardCapabilities {
    let Ok(mut client) = LogClient::connect(addr, timeout) else {
        return ShardCapabilities::V1;
    };
    client
        .get_shard_capabilities()
        .unwrap_or(ShardCapabilities::V1)
}
