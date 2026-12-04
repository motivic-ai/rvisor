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

use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_svid::{MtlsClientStream, MtlsServerStream, MtlsTransportError};
use rvisor_protocol::{
    Attempt, BlobId, Digest, ExitRecord, JobCreateRequest, JobId, JobTier, LeaderTerm,
    PlacementEpoch, PlacementKind, PlacementRecord, PreemptionOutcome, ShardId, TenantId,
    WireError, WorkerId,
};

use crate::error::LogError;
use crate::log::{
    CompactionStats, CreateOutcome, ExitOutcome, JobState, LiveJobRoot, PlacementOutcome,
    ShardCapabilities, ShardLog, ShardStateMachineVersion, StagedBatch,
};
use crate::mtls::{
    LogMtlsConfig, LogMtlsConnector, LogMtlsError, LogMtlsListener, VerifiedLogPeer,
};
use crate::raft::{CreateBatchItem, NodeId, RaftError, ReplicatedShardLog};
use crate::rpc::{
    CONTROL_FRAME_MAGIC, ControlMessage, JobSummary, PendingCreate, RpcError, WorkerSummary,
    read_control_frame, read_frame_after_magic, write_control_frame,
};
use crate::util::{FastBuildHasher, SlowWriteGate};
#[cfg(test)]
use crate::wal::SyncHook;
use crate::wal::{WalPayload, WalStorage};

/// WAL write/sync duration above which [`SharedShardLog`] prints a slow-write line.
pub const SLOW_WAL_WRITE_BOUND: Duration = Duration::from_millis(100);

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

impl JobQueryStatus {
    /// The snapshot taken in the job's current incarnation. A resume starts a new incarnation,
    /// and the snapshot it started from is not a snapshot of that one.
    pub fn current_snapshot(&self) -> Option<Digest> {
        self.last_snapshot
            .filter(|_| self.last_snapshot_incarnation == self.incarnation)
    }
}

/// Result of [`LogClient::query_job_location`] / [`SharedShardLog::query_job_location`] (Issue #2247):
/// the shard serving the read, the job's create request and current placement (when found), and
/// the hosting worker's registration (when placed and registered on that shard).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobLocation {
    pub shard_id: ShardId,
    pub found: bool,
    pub job_id: JobId,
    pub create_request: Option<JobCreateRequest>,
    pub placement: Option<PlacementRecord>,
    pub worker: Option<WorkerSummary>,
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

enum WriteOp {
    Create {
        leader_term: Option<LeaderTerm>,
        request: JobCreateRequest,
        now_unix_ms: u64,
    },
    Placement {
        leader_term: LeaderTerm,
        record: PlacementRecord,
    },
    PlacementBatch {
        items: Vec<(LeaderTerm, PlacementRecord)>,
    },
    Exit {
        leader_term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    },
}

enum WriteOutput {
    Create(Result<CreateOutcome, LogError>),
    Placement(Result<PlacementOutcome, LogError>),
    PlacementBatch(Vec<Result<PlacementOutcome, LogError>>),
    Exit(Result<ExitOutcome, LogError>),
}

struct WriteCoord {
    leader_active: bool,
    next_id: u64,
    queue: Vec<(u64, WriteOp)>,
    abandoned: HashSet<u64, FastBuildHasher>,
    completed: HashMap<u64, WriteOutput, FastBuildHasher>,
    slow_gate: SlowWriteGate,
}

impl WriteCoord {
    fn complete(&mut self, id: u64, output: WriteOutput) {
        if !self.abandoned.remove(&id) {
            self.completed.insert(id, output);
        }
    }
}

#[derive(Copy, Clone)]
struct SlowBatch {
    elapsed: Duration,
    now: Instant,
    records: usize,
    ops: usize,
}

fn format_slow_wal_batch_line(
    shard_id: ShardId,
    elapsed: Duration,
    records: usize,
    ops: usize,
    waiting: usize,
    suppressed: u64,
) -> String {
    let ms = elapsed.as_millis();
    if suppressed == 0 {
        format!(
            "rvisor-infra-log: shard {shard_id} slow wal batch: {ms} ms (records={records} ops={ops} waiting={waiting})"
        )
    } else {
        format!(
            "rvisor-infra-log: shard {shard_id} slow wal batch: {ms} ms (records={records} ops={ops} waiting={waiting} suppressed={suppressed})"
        )
    }
}

fn format_slow_wal_op_line(
    shard_id: ShardId,
    op: &str,
    elapsed: Duration,
    waiting: usize,
    suppressed: u64,
) -> String {
    let ms = elapsed.as_millis();
    if suppressed == 0 {
        format!("rvisor-infra-log: shard {shard_id} slow wal {op}: {ms} ms (waiting={waiting})")
    } else {
        format!(
            "rvisor-infra-log: shard {shard_id} slow wal {op}: {ms} ms (waiting={waiting} suppressed={suppressed})"
        )
    }
}

#[cfg(test)]
type BatchExecHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ApplyHookPoint {
    BeforeApply,
    AfterRecord,
}

#[cfg(test)]
type BatchApplyHook = Arc<dyn Fn(ApplyHookPoint) + Send + Sync>;

#[cfg(test)]
type SlowWriteHook = Arc<dyn Fn(String) + Send + Sync>;

struct SharedInner {
    shard_id: ShardId,
    state: Mutex<LogState>,
    wal: Mutex<Option<WalStorage>>,
    wal_sync_count: Option<Arc<AtomicU64>>,
    write_coord: Mutex<WriteCoord>,
    write_cv: Condvar,
    pending_cv: Condvar,
    ready_cv: Condvar,
    diagnostic_sink: Arc<Mutex<Option<crate::util::SlowWriteSink>>>,
    #[cfg(test)]
    batch_exec_hook: Mutex<Option<BatchExecHook>>,
    #[cfg(test)]
    batch_apply_hook: Mutex<Option<BatchApplyHook>>,
    #[cfg(test)]
    slow_write_bound_ns: AtomicU64,
    #[cfg(test)]
    slow_write_hook: Mutex<Option<SlowWriteHook>>,
}

impl SharedInner {
    fn poison_wal(&self) {
        let mut wal = self.wal.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(w) = wal.as_mut() {
            w.poison("writer panicked after touching WAL");
        }
    }

    #[inline]
    fn slow_write_bound(&self) -> Duration {
        #[cfg(test)]
        {
            Duration::from_nanos(self.slow_write_bound_ns.load(Ordering::Relaxed))
        }
        #[cfg(not(test))]
        {
            SLOW_WAL_WRITE_BOUND
        }
    }

    fn emit_slow_line(&self, line: String) {
        #[cfg(test)]
        {
            let hook = self
                .slow_write_hook
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            if let Some(hook) = hook {
                hook(line);
                return;
            }
        }
        let sink = self
            .diagnostic_sink
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        match sink {
            Some(sink) => sink(&line),
            None => eprintln!("{line}"),
        }
    }
}

fn clone_wal_io_error(err: &LogError) -> LogError {
    match err {
        LogError::Io(io_err) => LogError::Io(io::Error::new(io_err.kind(), io_err.to_string())),
        other => LogError::Io(io::Error::other(other.to_string())),
    }
}

#[derive(Copy, Clone)]
enum PendingOpKind {
    Create,
    Placement,
    PlacementBatch(usize),
    Exit,
}

struct BatchLeaderGuard<'a> {
    inner: &'a SharedInner,
    pending_ids: Vec<(u64, PendingOpKind)>,
    wal_touched: bool,
    disarmed: bool,
}

impl<'a> BatchLeaderGuard<'a> {
    fn new(inner: &'a SharedInner, leader_id: u64, batch: &[(u64, WriteOp)]) -> Self {
        let pending_ids = batch
            .iter()
            .filter(|(id, _)| *id != leader_id)
            .map(|(id, op)| {
                let kind = match op {
                    WriteOp::Create { .. } => PendingOpKind::Create,
                    WriteOp::Placement { .. } => PendingOpKind::Placement,
                    WriteOp::PlacementBatch { items } => PendingOpKind::PlacementBatch(items.len()),
                    WriteOp::Exit { .. } => PendingOpKind::Exit,
                };
                (*id, kind)
            })
            .collect();
        Self {
            inner,
            pending_ids,
            wal_touched: false,
            disarmed: false,
        }
    }

    fn set_wal_touched(&mut self, touched: bool) {
        self.wal_touched = touched;
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for BatchLeaderGuard<'_> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        if self.wal_touched {
            self.inner.poison_wal();
        }
        let mut coord = self
            .inner
            .write_coord
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for &(id, kind) in &self.pending_ids {
            let err = || LogError::Io(io::Error::other("group-commit leader panicked"));
            let out = match kind {
                PendingOpKind::Create => WriteOutput::Create(Err(err())),
                PendingOpKind::Placement => WriteOutput::Placement(Err(err())),
                PendingOpKind::PlacementBatch(count) => {
                    WriteOutput::PlacementBatch((0..count).map(|_| Err(err())).collect())
                }
                PendingOpKind::Exit => WriteOutput::Exit(Err(err())),
            };
            coord.complete(id, out);
        }
        coord.leader_active = false;
        self.inner.write_cv.notify_all();
    }
}

struct SoloLeaderGuard<'a> {
    inner: &'a SharedInner,
    wal_touched: bool,
    slow_op: Option<(&'static str, Duration, Instant)>,
}

impl SoloLeaderGuard<'_> {
    fn set_wal_touched(&mut self, touched: bool) {
        self.wal_touched = touched;
    }

    fn record_if_slow(&mut self, op: &'static str, elapsed: Duration, now: Instant) {
        if elapsed > self.inner.slow_write_bound() {
            self.slow_op = Some((op, elapsed, now));
        }
    }
}

impl Drop for SoloLeaderGuard<'_> {
    fn drop(&mut self) {
        if self.wal_touched {
            self.inner.poison_wal();
        }
        let slow_emit = {
            let mut coord = self
                .inner
                .write_coord
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let slow_emit = self.slow_op.and_then(|(op, elapsed, now)| {
                let waiting = coord.queue.len();
                coord
                    .slow_gate
                    .check(elapsed, now)
                    .map(|emit| (op, elapsed, waiting, emit.suppressed))
            });
            coord.leader_active = false;
            self.inner.write_cv.notify_all();
            slow_emit
        };
        if let Some((op, elapsed, waiting, suppressed)) = slow_emit {
            let line =
                format_slow_wal_op_line(self.inner.shard_id, op, elapsed, waiting, suppressed);
            self.inner.emit_slow_line(line);
        }
    }
}

/// Thread-safe, `Arc`-backed wrapper around [`ShardLog`] with condition-variable
/// notifications for pending creates and job readiness, plus an ephemeral worker
/// directory.
///
/// Durable writes coalesce through a leader-follower group-commit queue so WAL
/// I/O and `fdatasync` execute outside `state` and never block concurrent readers.
///
/// After a failed WAL rollback, a failed WAL rotation, or a writer that panicked
/// after touching the WAL, storage becomes poisoned: every subsequent write is
/// refused with an I/O error until the log is reopened (which in this process
/// requires a restart), while reads continue to work.
///
/// Embeddable directly inside `rvisor-infra-scheduler` (for colocated G1
/// multiplexing) or served standalone via [`LogServer`].
#[derive(Clone)]
pub struct SharedShardLog {
    inner: Arc<SharedInner>,
}

/// An exit already ordered against other group writes. Dropping it gives up its answer.
pub struct PendingExit<'a> {
    log: &'a SharedShardLog,
    id: Option<u64>,
}

impl PendingExit<'_> {
    pub fn wait(mut self) -> Result<ExitOutcome, LogError> {
        match self.log.wait_for_write(self.id.take().unwrap()) {
            WriteOutput::Exit(res) => res,
            _ => unreachable!("Exit op always yields Exit output"),
        }
    }
}

impl Drop for PendingExit<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let mut coord = self.log.lock_coord();
            if coord.completed.remove(&id).is_none() {
                coord.abandoned.insert(id);
            }
        }
    }
}

impl SharedShardLog {
    /// Wrap a [`ShardLog`] for concurrent access and RPC serving.
    pub fn new(mut log: ShardLog) -> Self {
        let shard_id = log.shard_id();
        let mut wal = log.take_wal();
        let wal_sync_count = wal.as_ref().map(WalStorage::sync_counter);
        let diagnostic_sink = Arc::new(Mutex::new(None));
        if let Some(w) = wal.as_mut() {
            w.set_diagnostic_sink(Arc::clone(&diagnostic_sink));
        }
        Self {
            inner: Arc::new(SharedInner {
                shard_id,
                state: Mutex::new(LogState {
                    log,
                    readiness: HashMap::with_hasher(FastBuildHasher::new()),
                    workers: HashMap::with_hasher(FastBuildHasher::new()),
                    shutdown: false,
                }),
                wal: Mutex::new(wal),
                wal_sync_count,
                write_coord: Mutex::new(WriteCoord {
                    leader_active: false,
                    next_id: 1,
                    queue: Vec::new(),
                    abandoned: HashSet::default(),
                    completed: HashMap::with_hasher(FastBuildHasher::new()),
                    slow_gate: SlowWriteGate::new(SLOW_WAL_WRITE_BOUND),
                }),
                write_cv: Condvar::new(),
                pending_cv: Condvar::new(),
                ready_cv: Condvar::new(),
                diagnostic_sink,
                #[cfg(test)]
                batch_exec_hook: Mutex::new(None),
                #[cfg(test)]
                batch_apply_hook: Mutex::new(None),
                #[cfg(test)]
                slow_write_bound_ns: AtomicU64::new(
                    u64::try_from(SLOW_WAL_WRITE_BOUND.as_nanos()).unwrap_or(u64::MAX),
                ),
                #[cfg(test)]
                slow_write_hook: Mutex::new(None),
            }),
        }
    }

    /// Route slow-WAL-write and WAL-poison diagnostic lines to `sink` instead of printing to
    /// stderr on the writing thread (Issue #2348). Passing `None` restores the default stderr
    /// output used by standalone log servers.
    pub fn set_diagnostic_sink(&self, sink: Option<crate::util::SlowWriteSink>) {
        *self
            .inner
            .diagnostic_sink
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = sink;
    }

    /// Return whether a custom diagnostic sink is currently installed on this shard log.
    pub fn has_diagnostic_sink(&self) -> bool {
        self.inner
            .diagnostic_sink
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    #[doc(hidden)]
    pub fn wal_sync_count(&self) -> u64 {
        self.inner
            .wal_sync_count
            .as_ref()
            .map_or(0, |count| count.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub(crate) fn set_wal_sync_hook(&self, hook: Option<SyncHook>) {
        let _solo = self.acquire_solo_write();
        let mut wal = self.lock_wal();
        if let Some(w) = wal.as_mut() {
            w.set_sync_hook(hook);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_wal_post_rename_hook(&self, hook: Option<SyncHook>) {
        let _solo = self.acquire_solo_write();
        let mut wal = self.lock_wal();
        if let Some(w) = wal.as_mut() {
            w.set_post_wal_rename_hook(hook);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_batch_exec_hook(&self, hook: Option<BatchExecHook>) {
        let _solo = self.acquire_solo_write();
        *self
            .inner
            .batch_exec_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = hook;
    }

    #[cfg(test)]
    fn set_batch_apply_hook(&self, hook: Option<BatchApplyHook>) {
        let _solo = self.acquire_solo_write();
        *self
            .inner
            .batch_apply_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = hook;
    }

    #[cfg(test)]
    fn set_slow_write_bound(&self, bound: Duration) {
        let _solo = self.acquire_solo_write();
        self.inner.slow_write_bound_ns.store(
            u64::try_from(bound.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        self.inner
            .write_coord
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .slow_gate
            .set_bound(bound);
    }

    #[cfg(test)]
    fn set_slow_write_interval(&self, interval: Duration) {
        let _solo = self.acquire_solo_write();
        self.inner
            .write_coord
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .slow_gate
            .set_interval(interval);
    }

    #[cfg(test)]
    fn set_slow_write_hook(&self, hook: Option<SlowWriteHook>) {
        let _solo = self.acquire_solo_write();
        *self
            .inner
            .slow_write_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = hook;
    }

    #[cfg(test)]
    pub(crate) fn wait_for_queued_writes(&self, expected: usize) {
        let mut coord = self
            .inner
            .write_coord
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        while coord.queue.len() < expected {
            coord = self
                .inner
                .write_cv
                .wait(coord)
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    #[cfg(test)]
    pub(crate) fn completed_len(&self) -> usize {
        self.inner
            .write_coord
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .completed
            .len()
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

    fn lock_wal(&self) -> std::sync::MutexGuard<'_, Option<WalStorage>> {
        self.inner
            .wal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn acquire_solo_write(&self) -> SoloLeaderGuard<'_> {
        let mut coord = self
            .inner
            .write_coord
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        while coord.leader_active {
            coord = self
                .inner
                .write_cv
                .wait(coord)
                .unwrap_or_else(|p| p.into_inner());
        }
        coord.leader_active = true;
        drop(coord);
        SoloLeaderGuard {
            inner: &self.inner,
            wal_touched: false,
            slow_op: None,
        }
    }

    fn lock_coord(&self) -> std::sync::MutexGuard<'_, WriteCoord> {
        self.inner
            .write_coord
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn submit_group_write(&self, op: WriteOp) -> WriteOutput {
        self.wait_for_write(self.queue_write(op))
    }

    fn queue_write(&self, op: WriteOp) -> u64 {
        let mut coord = self.lock_coord();
        let my_id = coord.next_id;
        coord.next_id = coord.next_id.wrapping_add(1);
        coord.queue.push((my_id, op));
        #[cfg(test)]
        self.inner.write_cv.notify_all();
        my_id
    }

    fn wait_for_write(&self, my_id: u64) -> WriteOutput {
        let mut coord = self.lock_coord();
        loop {
            if let Some(out) = coord.completed.remove(&my_id) {
                return out;
            }
            if !coord.leader_active {
                coord.leader_active = true;
                let batch = std::mem::take(&mut coord.queue);
                drop(coord);

                let mut guard = BatchLeaderGuard::new(&self.inner, my_id, &batch);
                let (results, slow_batch) = self.execute_write_batch(batch, &mut guard);

                let (my_out, slow_emit) = {
                    let mut coord = self
                        .inner
                        .write_coord
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    let slow_emit = slow_batch.and_then(|slow| {
                        let waiting = coord.queue.len();
                        coord
                            .slow_gate
                            .check(slow.elapsed, slow.now)
                            .map(|emit| (slow, waiting, emit.suppressed))
                    });
                    let mut my_out = None;
                    for (id, out) in results {
                        if id == my_id {
                            my_out = Some(out);
                        } else {
                            coord.complete(id, out);
                        }
                    }
                    coord.leader_active = false;
                    guard.disarm();
                    self.inner.write_cv.notify_all();
                    (my_out, slow_emit)
                };
                if let Some((slow, waiting, suppressed)) = slow_emit {
                    let line = format_slow_wal_batch_line(
                        self.inner.shard_id,
                        slow.elapsed,
                        slow.records,
                        slow.ops,
                        waiting,
                        suppressed,
                    );
                    self.inner.emit_slow_line(line);
                }
                return my_out.expect("leader batch must contain its own request");
            }
            coord = self
                .inner
                .write_cv
                .wait(coord)
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    fn execute_write_batch(
        &self,
        batch: Vec<(u64, WriteOp)>,
        leader_guard: &mut BatchLeaderGuard<'_>,
    ) -> (Vec<(u64, WriteOutput)>, Option<SlowBatch>) {
        let mut wal_guard = self.lock_wal();
        #[cfg(test)]
        {
            let hook = self
                .inner
                .batch_exec_hook
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }

        if let Some(wal) = wal_guard.as_ref()
            && let Err(io_err) = wal.check_poisoned()
        {
            return (
                batch
                    .into_iter()
                    .map(|(id, op)| {
                        let out = match op {
                            WriteOp::Create { .. } => {
                                WriteOutput::Create(Err(clone_wal_io_error(&io_err)))
                            }
                            WriteOp::Placement { .. } => {
                                WriteOutput::Placement(Err(clone_wal_io_error(&io_err)))
                            }
                            WriteOp::PlacementBatch { items } => WriteOutput::PlacementBatch(
                                (0..items.len())
                                    .map(|_| Err(clone_wal_io_error(&io_err)))
                                    .collect(),
                            ),
                            WriteOp::Exit { .. } => {
                                WriteOutput::Exit(Err(clone_wal_io_error(&io_err)))
                            }
                        };
                        (id, out)
                    })
                    .collect(),
                None,
            );
        }

        let ops = batch.len();

        // Phase 1: Stage and validate all queued writes under a short `state` lock without
        // mutating committed in-memory state.
        enum StagedDeps {
            Single(bool),
            Batch(Vec<bool>),
        }
        let (mut staged_results, staged_deps, records) = {
            let state = self.lock_state();
            let mut staged = StagedBatch::new(&state.log);
            let mut results = Vec::with_capacity(batch.len());
            let mut deps = Vec::with_capacity(batch.len());

            for (id, op) in batch {
                let (out, dep) = match op {
                    WriteOp::Create {
                        leader_term,
                        request,
                        now_unix_ms,
                    } => {
                        let saw_staged = staged.has_records();
                        (
                            WriteOutput::Create(
                                staged
                                    .stage_create(leader_term, request, now_unix_ms)
                                    .map(|(outcome, _)| outcome),
                            ),
                            StagedDeps::Single(saw_staged),
                        )
                    }
                    WriteOp::Placement {
                        leader_term,
                        record,
                    } => {
                        let saw_staged = staged.has_records();
                        (
                            WriteOutput::Placement(
                                staged
                                    .stage_placement(leader_term, record)
                                    .map(|(outcome, _)| outcome),
                            ),
                            StagedDeps::Single(saw_staged),
                        )
                    }
                    WriteOp::PlacementBatch { items } => {
                        let mut outs = Vec::with_capacity(items.len());
                        let mut item_deps = Vec::with_capacity(items.len());
                        for (leader_term, record) in items {
                            item_deps.push(staged.has_records());
                            outs.push(
                                staged
                                    .stage_placement(leader_term, record)
                                    .map(|(outcome, _)| outcome),
                            );
                        }
                        (
                            WriteOutput::PlacementBatch(outs),
                            StagedDeps::Batch(item_deps),
                        )
                    }
                    WriteOp::Exit {
                        leader_term,
                        record,
                        result,
                    } => {
                        let saw_staged = staged.has_records();
                        (
                            WriteOutput::Exit(
                                staged
                                    .stage_exit_with_result(leader_term, record, result)
                                    .map(|(outcome, _)| outcome),
                            ),
                            StagedDeps::Single(saw_staged),
                        )
                    }
                };
                results.push((id, out));
                deps.push(dep);
            }
            (results, deps, staged.into_records())
        };

        // Phase 2: Persist all staged WAL records in one write + single `fdatasync`
        // WITHOUT holding `state`, so concurrent readers never stall on disk I/O.
        let mut slow_batch = None;
        if !records.is_empty()
            && let Some(wal) = wal_guard.as_mut()
        {
            leader_guard.set_wal_touched(true);
            let start = Instant::now();
            let wal_res = wal.append_batch(&records);
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(start);
            if elapsed > self.inner.slow_write_bound() {
                slow_batch = Some(SlowBatch {
                    elapsed,
                    now,
                    records: records.len(),
                    ops,
                });
            }
            if let Err(io_err) = wal_res {
                leader_guard.set_wal_touched(false);
                for ((_, out), dep) in staged_results.iter_mut().zip(staged_deps) {
                    match (out, dep) {
                        (WriteOutput::Create(res), StagedDeps::Single(saw_staged))
                            if res.is_ok() || saw_staged =>
                        {
                            *res = Err(clone_wal_io_error(&io_err));
                        }
                        (WriteOutput::Placement(res), StagedDeps::Single(saw_staged))
                            if res.is_ok() || saw_staged =>
                        {
                            *res = Err(clone_wal_io_error(&io_err));
                        }
                        (WriteOutput::PlacementBatch(items), StagedDeps::Batch(item_deps)) => {
                            for (item, saw_staged) in items.iter_mut().zip(item_deps) {
                                if item.is_ok() || saw_staged {
                                    *item = Err(clone_wal_io_error(&io_err));
                                }
                            }
                        }
                        (WriteOutput::Exit(res), StagedDeps::Single(saw_staged))
                            if res.is_ok() || saw_staged =>
                        {
                            *res = Err(clone_wal_io_error(&io_err));
                        }
                        _ => {}
                    }
                }
                return (staged_results, slow_batch);
            }
        }

        // Phase 3: Apply the durable records to in-memory `ShardLog` under a short `state`
        // lock and wake long-poll waiters.
        if !records.is_empty() {
            #[cfg(test)]
            let apply_hook = self
                .inner
                .batch_apply_hook
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            #[cfg(test)]
            if let Some(hook) = apply_hook.as_ref() {
                hook(ApplyHookPoint::BeforeApply);
            }

            let mut guard = self.lock_state();
            let mut notify_pending = false;
            let mut notify_ready = false;
            for record in &records {
                guard.log.apply_wal_record_committed(record);
                match &record.payload {
                    WalPayload::Create {
                        assigned_job_id, ..
                    } => {
                        guard.readiness.remove(&assigned_job_id.sequence);
                        notify_pending = true;
                    }
                    WalPayload::Placement(rec) => {
                        if rec.kind == PlacementKind::Assigned {
                            let stale_readiness = guard
                                .readiness
                                .get(&rec.job_id.sequence)
                                .is_some_and(|r| r.attempt != rec.attempt || r.epoch != rec.epoch);
                            if stale_readiness {
                                guard.readiness.remove(&rec.job_id.sequence);
                            }
                            notify_ready = true;
                        }
                    }
                    WalPayload::Exit { .. } => {
                        notify_ready = true;
                    }
                    _ => {}
                }
                #[cfg(test)]
                if let Some(hook) = apply_hook.as_ref() {
                    hook(ApplyHookPoint::AfterRecord);
                }
            }
            leader_guard.set_wal_touched(false);
            if notify_pending {
                self.inner.pending_cv.notify_all();
            }
            if notify_ready {
                self.inner.ready_cv.notify_all();
            }
        }

        (staged_results, slow_batch)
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
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_ref() {
            wal.check_poisoned()?;
        }
        let rec = self.lock_state().log.prepare_term_advance(new_term)?;
        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let start = Instant::now();
            let res = wal.append(&rec);
            let now = Instant::now();
            solo.record_if_slow(
                "advance_leader_term",
                now.saturating_duration_since(start),
                now,
            );
            if let Err(err) = res {
                solo.set_wal_touched(false);
                return Err(err);
            }
        }
        let aborted = self
            .lock_state()
            .log
            .apply_term_advance_committed(rec.log_index, new_term);
        solo.set_wal_touched(false);
        Ok(aborted)
    }

    /// Flush buffered WAL writes to the OS page cache.
    pub fn flush(&self) -> Result<(), LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let res = wal.flush();
            solo.set_wal_touched(false);
            res?;
        }
        Ok(())
    }

    /// Flush and `fdatasync` buffered WAL writes.
    pub fn sync(&self) -> Result<(), LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let start = Instant::now();
            let res = wal.sync();
            let now = Instant::now();
            solo.record_if_slow("sync", now.saturating_duration_since(start), now);
            solo.set_wal_touched(false);
            res?;
        }
        Ok(())
    }

    /// Compact the shard log at `now_unix_ms`.
    pub fn compact(&self, now_unix_ms: u64) -> Result<CompactionStats, LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_ref() {
            wal.check_poisoned()?;
        }
        if wal_guard.is_some() {
            let (snapshot_bytes, term) = self
                .lock_state()
                .log
                .prepare_compact_snapshot(now_unix_ms)?;
            if let Some(wal) = wal_guard.as_mut() {
                solo.set_wal_touched(true);
                let start = Instant::now();
                let res = wal.write_snapshot_and_rotate(&snapshot_bytes, term);
                let now = Instant::now();
                solo.record_if_slow("compact", now.saturating_duration_since(start), now);
                if let Err(err) = res {
                    solo.set_wal_touched(false);
                    return Err(err);
                }
            }
        }
        let stats = self.lock_state().log.finish_compact(now_unix_ms);
        solo.set_wal_touched(false);
        Ok(stats)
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
        match self.submit_group_write(WriteOp::Create {
            leader_term,
            request,
            now_unix_ms,
        }) {
            WriteOutput::Create(res) => res,
            _ => unreachable!("Create op always yields Create output"),
        }
    }

    /// Commit a [`PlacementRecord`] under strict `leader_term` fencing.
    pub fn append_placement(
        &self,
        leader_term: LeaderTerm,
        record: PlacementRecord,
    ) -> Result<PlacementOutcome, LogError> {
        match self.submit_group_write(WriteOp::Placement {
            leader_term,
            record,
        }) {
            WriteOutput::Placement(res) => res,
            _ => unreachable!("Placement op always yields Placement output"),
        }
    }

    /// Commit a batch of [`PlacementRecord`]s in a single group-commit WAL sync.
    pub fn append_placements(
        &self,
        items: Vec<(LeaderTerm, PlacementRecord)>,
    ) -> Vec<Result<PlacementOutcome, LogError>> {
        if items.is_empty() {
            return Vec::new();
        }
        match self.submit_group_write(WriteOp::PlacementBatch { items }) {
            WriteOutput::PlacementBatch(res) => res,
            _ => unreachable!("PlacementBatch op always yields PlacementBatch output"),
        }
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
        self.submit_exit(leader_term, record, result).wait()
    }

    pub fn submit_exit(
        &self,
        leader_term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> PendingExit<'_> {
        let id = self.queue_write(WriteOp::Exit {
            leader_term,
            record,
            result,
        });
        PendingExit {
            log: self,
            id: Some(id),
        }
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

    /// Query the shard identity, create request, current placement, and hosting worker of
    /// `job_id` under a single lock acquisition (Issue #2247).
    pub fn query_job_location(&self, job_id: JobId) -> JobLocation {
        let guard = self.lock_state();
        let shard_id = guard.log.shard_id();
        match guard.log.job(job_id) {
            Some(entry) => {
                let placement = entry.current_placement;
                let worker = placement.and_then(|p| guard.workers.get(&p.worker_id).cloned());
                JobLocation {
                    shard_id,
                    found: true,
                    job_id,
                    create_request: Some(entry.create_request),
                    placement,
                    worker,
                }
            }
            None => JobLocation {
                shard_id,
                found: false,
                job_id,
                create_request: None,
                placement: None,
                worker: None,
            },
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
                tier: entry
                    .create_request
                    .flags
                    .tier()
                    .unwrap_or(JobTier::OnDemand),
                preemption_outcome: entry
                    .create_request
                    .flags
                    .preemption_outcome()
                    .unwrap_or(PreemptionOutcome::Move),
                cpu_millis: entry.create_request.cpu_millis,
                memory_mib: entry.create_request.memory_mib,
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
    pub fn record_manifest_owner(
        &self,
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    ) -> Result<(), LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_ref() {
            wal.check_poisoned()?;
        }
        let rec = {
            let guard = self.lock_state();
            let term = guard.log.leader_term();
            guard
                .log
                .prepare_record_manifest_owner(term, job_id, manifest, capture_incarnation)?
        };
        let Some(rec) = rec else {
            return Ok(());
        };
        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let start = Instant::now();
            let res = wal.append(&rec);
            let now = Instant::now();
            solo.record_if_slow(
                "record_manifest_owner",
                now.saturating_duration_since(start),
                now,
            );
            if let Err(err) = res {
                solo.set_wal_touched(false);
                return Err(err);
            }
        }
        self.lock_state().log.apply_wal_record_committed(&rec);
        solo.set_wal_touched(false);
        Ok(())
    }

    /// Remove `(tenant_id, manifest)` ownership and clear `last_snapshot` on matching jobs
    /// belonging to `tenant_id`. Returns `Ok(true)` if anything was removed, `Ok(false)` if
    /// already absent (idempotent).
    pub fn remove_manifest_owner(
        &self,
        tenant_id: TenantId,
        manifest: Digest,
    ) -> Result<bool, LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_ref() {
            wal.check_poisoned()?;
        }
        let rec = {
            let guard = self.lock_state();
            let term = guard.log.leader_term();
            guard
                .log
                .prepare_remove_manifest_owner(term, tenant_id, manifest)?
        };
        let Some(rec) = rec else {
            return Ok(false);
        };
        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let start = Instant::now();
            let res = wal.append(&rec);
            let now = Instant::now();
            solo.record_if_slow(
                "remove_manifest_owner",
                now.saturating_duration_since(start),
                now,
            );
            if let Err(err) = res {
                solo.set_wal_touched(false);
                return Err(err);
            }
        }
        self.lock_state().log.apply_wal_record_committed(&rec);
        solo.set_wal_touched(false);
        Ok(true)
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
        let _solo = self.acquire_solo_write();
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
            ControlMessage::RecordManifestOwner {
                job_id,
                manifest,
                capture_incarnation,
            } => ControlMessage::RecordManifestOwnerReply {
                error: self
                    .record_manifest_owner(job_id, manifest, capture_incarnation)
                    .err()
                    .map(|e| e.to_string()),
            },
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
            ControlMessage::QueryJobLocation { job_id } => {
                let loc = self.query_job_location(job_id);
                ControlMessage::QueryJobLocationReply {
                    shard_id: loc.shard_id,
                    found: loc.found,
                    job_id: loc.job_id,
                    create_request: loc.create_request,
                    placement: loc.placement,
                    worker: loc.worker,
                }
            }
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
            | ControlMessage::RemoveManifestOwnerReply { .. }
            | ControlMessage::QueryJobLocationReply { .. }
            | ControlMessage::Error { .. } => {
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
    effective_state_and_endpoint_with_readiness(&guard.readiness, entry)
}

fn effective_state_and_endpoint_with_readiness(
    readiness: &HashMap<u64, ReadinessEntry, FastBuildHasher>,
    entry: &crate::log::JobEntry,
) -> (JobState, String) {
    match entry.state {
        JobState::Placed => {
            if let Some(cur) = entry.current_placement
                && let Some(r) = readiness.get(&entry.job_id.sequence)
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
                && let Some(r) = readiness.get(&entry.job_id.sequence)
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
    snapshot_ready_status_with_readiness(&guard.log, &guard.readiness, job_id)
}

fn snapshot_ready_status_with_readiness(
    log: &ShardLog,
    readiness: &HashMap<u64, ReadinessEntry, FastBuildHasher>,
    job_id: JobId,
) -> (JobReadyStatus, bool) {
    let Some(entry) = log.job(job_id) else {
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
                && let Some(r) = readiness.get(&entry.job_id.sequence)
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
                && let Some(r) = readiness.get(&entry.job_id.sequence)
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

struct ReplicatedEphemeralState {
    readiness: HashMap<u64, ReadinessEntry, FastBuildHasher>,
    workers: HashMap<WorkerId, WorkerSummary, FastBuildHasher>,
    shutdown: bool,
}

struct ReplicatedLogServiceInner {
    replicated: Arc<ReplicatedShardLog>,
    peer_rpc_addrs: HashMap<NodeId, SocketAddr>,
    ephemeral: Mutex<ReplicatedEphemeralState>,
    pending_cv: Condvar,
    ready_cv: Condvar,
}

#[derive(Clone)]
struct ReplicatedLogService {
    inner: Arc<ReplicatedLogServiceInner>,
}

impl ReplicatedLogService {
    fn new(
        replicated: Arc<ReplicatedShardLog>,
        peer_rpc_addrs: HashMap<NodeId, SocketAddr>,
    ) -> Self {
        Self {
            inner: Arc::new(ReplicatedLogServiceInner {
                replicated,
                peer_rpc_addrs,
                ephemeral: Mutex::new(ReplicatedEphemeralState {
                    readiness: HashMap::with_hasher(FastBuildHasher::new()),
                    workers: HashMap::with_hasher(FastBuildHasher::new()),
                    shutdown: false,
                }),
                pending_cv: Condvar::new(),
                ready_cv: Condvar::new(),
            }),
        }
    }

    fn replicated(&self) -> &Arc<ReplicatedShardLog> {
        &self.inner.replicated
    }

    fn lock_ephemeral(&self) -> std::sync::MutexGuard<'_, ReplicatedEphemeralState> {
        self.inner
            .ephemeral
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn signal_shutdown(&self) {
        let mut guard = self.lock_ephemeral();
        guard.shutdown = true;
        self.inner.pending_cv.notify_all();
        self.inner.ready_cv.notify_all();
    }

    fn reset_shutdown(&self) {
        self.lock_ephemeral().shutdown = false;
    }

    fn is_shutdown(&self) -> bool {
        self.lock_ephemeral().shutdown
    }

    fn format_raft_error(&self, err: RaftError) -> String {
        match err {
            RaftError::NotLeader {
                leader_hint,
                current_term,
            } => {
                if let Some(hint_id) = leader_hint
                    && let Some(rpc_addr) = self.inner.peer_rpc_addrs.get(&hint_id)
                {
                    return format!(
                        "not leader (term={}, hint=Some({hint_id}), leader_rpc={rpc_addr})",
                        current_term.0
                    );
                }
                RaftError::NotLeader {
                    leader_hint,
                    current_term,
                }
                .to_string()
            }
            RaftError::StaleLeaderTerm { expected, actual } => LogError::StaleLeaderTerm {
                current: actual,
                got: expected,
            }
            .to_string(),
            other => other.to_string(),
        }
    }

    fn read_shard_log<T: Send + 'static>(
        &self,
        f: impl FnOnce(&ShardLog) -> T + Send + 'static,
    ) -> Result<T, RaftError> {
        self.inner
            .replicated
            .node()
            .linearizable_query(move |sm| f(sm.shard_log()))
    }

    fn handle_control_message(&self, msg: ControlMessage) -> Result<ControlMessage, RpcError> {
        let reply = match msg {
            ControlMessage::Ping => {
                let shard_id = self.inner.replicated.shard_id();
                let leader_term = self.inner.replicated.leader_term();
                let log_index = self
                    .inner
                    .replicated
                    .node()
                    .query_state(|sm| sm.shard_log().log_index())
                    .unwrap_or_else(|_| self.inner.replicated.applied_index());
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
            } => {
                match self.inner.replicated.append_creates_in_term(
                    leader_term,
                    now_unix_ms,
                    vec![request],
                ) {
                    Ok(batch) => match batch.items.into_iter().next() {
                        Some(CreateBatchItem::Created(job_id)) => {
                            let log_index = self
                                .inner
                                .replicated
                                .node()
                                .query_state(move |sm| {
                                    sm.shard_log()
                                        .job(job_id)
                                        .map_or(batch.log_index, |e| e.updated_log_index)
                                })
                                .unwrap_or(batch.log_index);
                            self.inner.pending_cv.notify_all();
                            ControlMessage::AppendCreateReply {
                                outcome: Some(CreateOutcome {
                                    job_id,
                                    deduplicated: false,
                                    log_index,
                                }),
                                error: None,
                            }
                        }
                        Some(CreateBatchItem::Deduplicated(job_id)) => {
                            let log_index = self
                                .inner
                                .replicated
                                .node()
                                .query_state(move |sm| {
                                    sm.shard_log()
                                        .job(job_id)
                                        .map_or(batch.log_index, |e| e.updated_log_index)
                                })
                                .unwrap_or(batch.log_index);
                            ControlMessage::AppendCreateReply {
                                outcome: Some(CreateOutcome {
                                    job_id,
                                    deduplicated: true,
                                    log_index,
                                }),
                                error: None,
                            }
                        }
                        Some(CreateBatchItem::Error(err)) => ControlMessage::AppendCreateReply {
                            outcome: None,
                            error: Some(err),
                        },
                        None => ControlMessage::AppendCreateReply {
                            outcome: None,
                            error: Some("empty create batch reply".into()),
                        },
                    },
                    Err(err) => ControlMessage::AppendCreateReply {
                        outcome: None,
                        error: Some(self.format_raft_error(err)),
                    },
                }
            }
            ControlMessage::AppendPlacement {
                leader_term,
                record,
            } => match self
                .inner
                .replicated
                .append_placement_in_term(Some(leader_term), record)
            {
                Ok(outcome) => ControlMessage::AppendPlacementReply {
                    outcome: Some(outcome),
                    error: None,
                },
                Err(err) => ControlMessage::AppendPlacementReply {
                    outcome: None,
                    error: Some(self.format_raft_error(err)),
                },
            },
            ControlMessage::AppendExit {
                leader_term,
                record,
                result,
            } => match self.inner.replicated.append_exit_with_result_in_term(
                Some(leader_term),
                record,
                result,
            ) {
                Ok(outcome) => {
                    self.inner.ready_cv.notify_all();
                    ControlMessage::AppendExitReply {
                        outcome: Some(outcome),
                        error: None,
                    }
                }
                Err(err) => ControlMessage::AppendExitReply {
                    outcome: None,
                    error: Some(self.format_raft_error(err)),
                },
            },
            ControlMessage::PollPendingCreates {
                after_log_index,
                wait_ms,
            } => {
                let clamped_wait_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
                let deadline = if clamped_wait_ms == 0 {
                    None
                } else {
                    Instant::now().checked_add(Duration::from_millis(clamped_wait_ms))
                };
                loop {
                    let (items, cursor) = match self.read_shard_log(move |log| {
                        collect_pending_creates(log, after_log_index, MAX_POLL_PENDING_BATCH)
                    }) {
                        Ok(v) => v,
                        Err(err) => {
                            return Ok(ControlMessage::Error {
                                message: self.format_raft_error(err),
                            });
                        }
                    };
                    if !items.is_empty() || self.is_shutdown() {
                        break ControlMessage::PollPendingCreatesReply {
                            log_index: cursor,
                            leader_term: self.inner.replicated.leader_term(),
                            items,
                        };
                    }
                    let Some(dl) = deadline else {
                        break ControlMessage::PollPendingCreatesReply {
                            log_index: cursor,
                            leader_term: self.inner.replicated.leader_term(),
                            items,
                        };
                    };
                    let now = Instant::now();
                    if now >= dl {
                        break ControlMessage::PollPendingCreatesReply {
                            log_index: cursor,
                            leader_term: self.inner.replicated.leader_term(),
                            items,
                        };
                    }
                    let wait_slice = dl
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(25));
                    let guard = self.lock_ephemeral();
                    if guard.shutdown {
                        break ControlMessage::PollPendingCreatesReply {
                            log_index: cursor,
                            leader_term: self.inner.replicated.leader_term(),
                            items,
                        };
                    }
                    let _ = self
                        .inner
                        .pending_cv
                        .wait_timeout(guard, wait_slice)
                        .unwrap_or_else(|p| p.into_inner());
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
                let matches_current = self
                    .inner
                    .replicated
                    .node()
                    .query_state(move |sm| {
                        sm.shard_log()
                            .job(job_id)
                            .and_then(|e| e.current_placement)
                            .is_some_and(|p| p.attempt == attempt && p.epoch == epoch)
                    })
                    .unwrap_or(false);
                if matches_current {
                    let mut guard = self.lock_ephemeral();
                    guard.readiness.insert(
                        job_id.sequence,
                        ReadinessEntry {
                            attempt,
                            epoch,
                            ready,
                            control_endpoint,
                            error_code,
                            error_message,
                        },
                    );
                    self.inner.ready_cv.notify_all();
                }
                ControlMessage::Ack
            }
            ControlMessage::WaitReady { job_id, wait_ms } => {
                let clamped_wait_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
                let deadline = if clamped_wait_ms == 0 {
                    None
                } else {
                    Instant::now().checked_add(Duration::from_millis(clamped_wait_ms))
                };
                let st = loop {
                    let readiness_snapshot = self.lock_ephemeral().readiness.clone();
                    let (status, done) = match self.read_shard_log(move |log| {
                        snapshot_ready_status_with_readiness(log, &readiness_snapshot, job_id)
                    }) {
                        Ok(v) => v,
                        Err(err) => {
                            return Ok(ControlMessage::Error {
                                message: self.format_raft_error(err),
                            });
                        }
                    };
                    if done || self.is_shutdown() {
                        break status;
                    }
                    let Some(dl) = deadline else {
                        break status;
                    };
                    let now = Instant::now();
                    if now >= dl {
                        break status;
                    }
                    let wait_slice = dl
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(25));
                    let guard = self.lock_ephemeral();
                    if guard.shutdown {
                        break status;
                    }
                    let _ = self
                        .inner
                        .ready_cv
                        .wait_timeout(guard, wait_slice)
                        .unwrap_or_else(|p| p.into_inner());
                };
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
                let readiness_snapshot = self.lock_ephemeral().readiness.clone();
                let st = match self.read_shard_log(move |log| {
                    let (status, _) =
                        snapshot_ready_status_with_readiness(log, &readiness_snapshot, job_id);
                    let (
                        create_request,
                        last_snapshot,
                        last_snapshot_incarnation,
                        incarnation,
                        result,
                    ) = match log.job(job_id) {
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
                }) {
                    Ok(st) => st,
                    Err(err) => {
                        return Ok(ControlMessage::Error {
                            message: self.format_raft_error(err),
                        });
                    }
                };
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
            ControlMessage::ListJobs => {
                let readiness_snapshot = self.lock_ephemeral().readiness.clone();
                let jobs = match self.read_shard_log(move |log| {
                    let mut summaries = Vec::with_capacity(log.job_count());
                    for entry in log.jobs() {
                        let (state, control_endpoint) =
                            effective_state_and_endpoint_with_readiness(&readiness_snapshot, entry);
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
                            tier: entry
                                .create_request
                                .flags
                                .tier()
                                .unwrap_or(rvisor_protocol::JobTier::OnDemand),
                            preemption_outcome: entry
                                .create_request
                                .flags
                                .preemption_outcome()
                                .unwrap_or(rvisor_protocol::PreemptionOutcome::Move),
                            cpu_millis: entry.create_request.cpu_millis,
                            memory_mib: entry.create_request.memory_mib,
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
                }) {
                    Ok(jobs) => jobs,
                    Err(err) => {
                        return Ok(ControlMessage::Error {
                            message: self.format_raft_error(err),
                        });
                    }
                };
                ControlMessage::ListJobsReply { jobs }
            }
            ControlMessage::RegisterWorker { worker } => {
                self.lock_ephemeral()
                    .workers
                    .insert(worker.worker_id, worker);
                ControlMessage::Ack
            }
            ControlMessage::UnregisterWorker { worker_id } => {
                self.lock_ephemeral().workers.remove(&worker_id);
                ControlMessage::Ack
            }
            ControlMessage::ListWorkers => {
                let mut workers: Vec<WorkerSummary> =
                    self.lock_ephemeral().workers.values().cloned().collect();
                workers.sort_unstable_by_key(|w| w.worker_id);
                ControlMessage::ListWorkersReply { workers }
            }
            ControlMessage::LiveJobRoots => {
                let roots = match self.read_shard_log(|log| {
                    let mut roots = log.live_job_roots();
                    roots.sort_unstable_by_key(|r| {
                        (r.job_id, r.manifest_blob, r.spec_blob, r.result_blob)
                    });
                    roots
                }) {
                    Ok(roots) => roots,
                    Err(err) => {
                        return Ok(ControlMessage::Error {
                            message: self.format_raft_error(err),
                        });
                    }
                };
                ControlMessage::LiveJobRootsReply { roots }
            }
            ControlMessage::RecordManifestOwner {
                job_id,
                manifest,
                capture_incarnation,
            } => ControlMessage::RecordManifestOwnerReply {
                error: self
                    .inner
                    .replicated
                    .record_manifest_owner(job_id, manifest, capture_incarnation)
                    .err()
                    .map(|e| self.format_raft_error(e)),
            },
            ControlMessage::ManifestOwned {
                tenant_id,
                manifest,
            } => {
                let owned = match self
                    .read_shard_log(move |log| log.manifest_owned(tenant_id, &manifest))
                {
                    Ok(owned) => owned,
                    Err(err) => {
                        return Ok(ControlMessage::Error {
                            message: self.format_raft_error(err),
                        });
                    }
                };
                ControlMessage::ManifestOwnedReply { owned }
            }
            ControlMessage::GetShardCapabilities => {
                let caps = self.inner.replicated.capabilities();
                ControlMessage::ShardCapabilitiesReply {
                    supported_version: caps.supported_version,
                    effective_version: caps.effective_version,
                }
            }
            ControlMessage::RemoveManifestOwner {
                tenant_id,
                manifest,
            } => match self
                .inner
                .replicated
                .remove_manifest_owner(tenant_id, manifest)
            {
                Ok(removed) => ControlMessage::RemoveManifestOwnerReply {
                    removed,
                    error: None,
                },
                Err(err) => ControlMessage::RemoveManifestOwnerReply {
                    removed: false,
                    error: Some(self.format_raft_error(err)),
                },
            },
            ControlMessage::QueryJobLocation { job_id } => {
                let (shard_id, found, create_request, placement) =
                    match self.read_shard_log(move |log| {
                        let shard_id = log.shard_id();
                        match log.job(job_id) {
                            Some(e) => {
                                (shard_id, true, Some(e.create_request), e.current_placement)
                            }
                            None => (shard_id, false, None, None),
                        }
                    }) {
                        Ok(res) => res,
                        Err(err) => {
                            return Ok(ControlMessage::Error {
                                message: self.format_raft_error(err),
                            });
                        }
                    };
                let worker = placement
                    .and_then(|p| self.lock_ephemeral().workers.get(&p.worker_id).cloned());
                ControlMessage::QueryJobLocationReply {
                    shard_id,
                    found,
                    job_id,
                    create_request,
                    placement,
                    worker,
                }
            }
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
            | ControlMessage::RemoveManifestOwnerReply { .. }
            | ControlMessage::QueryJobLocationReply { .. }
            | ControlMessage::Error { .. } => {
                return Err(RpcError::Wire(WireError::InvalidField(
                    "unexpected_control_request",
                )));
            }
        };
        Ok(reply)
    }
}

#[derive(Clone)]
enum LogServerBackend {
    Single(SharedShardLog),
    Replicated(ReplicatedLogService),
}

impl LogServerBackend {
    fn reset_shutdown(&self) {
        match self {
            Self::Single(log) => log.reset_shutdown(),
            Self::Replicated(svc) => svc.reset_shutdown(),
        }
    }

    fn signal_shutdown(&self) {
        match self {
            Self::Single(log) => log.signal_shutdown(),
            Self::Replicated(svc) => svc.signal_shutdown(),
        }
    }

    fn is_shutdown(&self) -> bool {
        match self {
            Self::Single(log) => log.is_shutdown(),
            Self::Replicated(svc) => svc.is_shutdown(),
        }
    }

    fn handle_control_message(&self, msg: ControlMessage) -> Result<ControlMessage, RpcError> {
        match self {
            Self::Single(log) => log.handle_control_message(msg),
            Self::Replicated(svc) => svc.handle_control_message(msg),
        }
    }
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
    let backend = LogServerBackend::Single(shared_log.clone());
    handle_control_stream_inner(LogServerIo::Plain(stream), magic_already_read, &backend)
}

/// Serve a persistent `"RVSC"` control stream over an authenticated mTLS 1.3
/// [`MtlsServerStream`] until client EOF, protocol error, or [`SharedShardLog::signal_shutdown`].
pub fn handle_control_stream_mtls(
    stream: MtlsServerStream,
    magic_already_read: bool,
    shared_log: &SharedShardLog,
) -> Result<(), RpcError> {
    let backend = LogServerBackend::Single(shared_log.clone());
    handle_control_stream_inner(
        LogServerIo::Mtls(Box::new(stream)),
        magic_already_read,
        &backend,
    )
}

fn handle_control_stream_inner(
    mut stream: LogServerIo,
    magic_already_read: bool,
    backend: &LogServerBackend,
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
                if backend.is_shutdown() {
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

        let reply = backend.handle_control_message(msg)?;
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
    backend: LogServerBackend,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    active_clients: Arc<(Mutex<usize>, Condvar)>,
}

impl LogServer {
    /// Bind a TCP listener on `addr` (e.g. `"127.0.0.1:0"`) and start serving `shared_log`.
    pub fn bind(addr: impl ToSocketAddrs, shared_log: SharedShardLog) -> std::io::Result<Self> {
        Self::bind_backend(addr, LogServerBackend::Single(shared_log))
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
        Self::bind_backend_with_mtls(addr, LogServerBackend::Single(shared_log), mtls_config)
    }

    /// Bind a TCP listener on `addr` and start serving a Raft-replicated [`ReplicatedShardLog`].
    ///
    /// `peer_rpc_addrs` maps peer [`NodeId`]s to their client `"RVSC"` RPC addresses so
    /// `NotLeader` replies can include a `leader_rpc=<addr>` redirect hint.
    pub fn bind_replicated(
        addr: impl ToSocketAddrs,
        replicated_log: Arc<ReplicatedShardLog>,
        peer_rpc_addrs: HashMap<NodeId, SocketAddr>,
    ) -> std::io::Result<Self> {
        Self::bind_backend(
            addr,
            LogServerBackend::Replicated(ReplicatedLogService::new(replicated_log, peer_rpc_addrs)),
        )
    }

    /// Bind an mTLS 1.3 TCP listener on `addr` and start serving a Raft-replicated
    /// [`ReplicatedShardLog`] only to SPIFFE-authenticated peers permitted by `mtls_config`.
    pub fn bind_replicated_with_mtls(
        addr: impl ToSocketAddrs,
        replicated_log: Arc<ReplicatedShardLog>,
        peer_rpc_addrs: HashMap<NodeId, SocketAddr>,
        mtls_config: LogMtlsConfig,
    ) -> std::io::Result<Self> {
        Self::bind_backend_with_mtls(
            addr,
            LogServerBackend::Replicated(ReplicatedLogService::new(replicated_log, peer_rpc_addrs)),
            mtls_config,
        )
    }

    fn bind_backend(addr: impl ToSocketAddrs, backend: LogServerBackend) -> std::io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        backend.reset_shutdown();

        let stop = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new((Mutex::new(0usize), Condvar::new()));

        let accept_stop = Arc::clone(&stop);
        let accept_backend = backend.clone();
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

                            let client_backend = accept_backend.clone();
                            let client_slots = Arc::clone(&accept_clients);
                            let spawn_res = thread::Builder::new()
                                .name("rvisor-log-client".into())
                                .spawn(move || {
                                    let _slot = ClientSlotGuard {
                                        active_clients: client_slots,
                                    };
                                    if stream.set_nonblocking(false).is_ok() {
                                        let _ = handle_control_stream_inner(
                                            LogServerIo::Plain(stream),
                                            false,
                                            &client_backend,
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
            backend,
            stop,
            accept_thread: Some(accept_thread),
            active_clients,
        })
    }

    fn bind_backend_with_mtls(
        addr: impl ToSocketAddrs,
        backend: LogServerBackend,
        mtls_config: LogMtlsConfig,
    ) -> std::io::Result<Self> {
        let mtls_listener =
            Arc::new(LogMtlsListener::bind(addr, mtls_config).map_err(mtls_error_to_io)?);
        let local_addr = mtls_listener.local_addr()?;
        mtls_listener.tcp_listener().set_nonblocking(true)?;
        backend.reset_shutdown();

        let stop = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new((Mutex::new(0usize), Condvar::new()));

        let accept_stop = Arc::clone(&stop);
        let accept_backend = backend.clone();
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

                            let client_backend = accept_backend.clone();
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
                                        let _ = handle_control_stream_inner(
                                            LogServerIo::Mtls(Box::new(tls_stream)),
                                            false,
                                            &client_backend,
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
            backend,
            stop,
            accept_thread: Some(accept_thread),
            active_clients,
        })
    }

    /// Return the bound local socket address (useful when bound to port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Access the underlying single-node [`SharedShardLog`].
    ///
    /// Panics if this server was created with [`Self::bind_replicated`] or
    /// [`Self::bind_replicated_with_mtls`]; use [`Self::try_shared_log`] or
    /// [`Self::replicated_log`] when the backend mode is dynamic.
    pub fn shared_log(&self) -> &SharedShardLog {
        self.try_shared_log()
            .expect("LogServer::shared_log called on a replicated LogServer")
    }

    /// Access the underlying single-node [`SharedShardLog`], if this server is in single-node mode.
    pub fn try_shared_log(&self) -> Option<&SharedShardLog> {
        match &self.backend {
            LogServerBackend::Single(log) => Some(log),
            LogServerBackend::Replicated(_) => None,
        }
    }

    /// Access the underlying [`ReplicatedShardLog`], if this server is in Raft-replicated mode.
    pub fn replicated_log(&self) -> Option<&Arc<ReplicatedShardLog>> {
        match &self.backend {
            LogServerBackend::Single(_) => None,
            LogServerBackend::Replicated(svc) => Some(svc.replicated()),
        }
    }

    /// Stop accepting new connections, wake all blocked handlers, and wait for
    /// active client threads to finish.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.backend.signal_shutdown();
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

    fn check_error_reply(reply: ControlMessage) -> Result<ControlMessage, RpcError> {
        match reply {
            ControlMessage::Error { message } => Err(RpcError::Io(io::Error::other(message))),
            other => Ok(other),
        }
    }

    /// Ping the log server and return `(shard_id, leader_term, log_index)`.
    pub fn ping(&mut self) -> Result<(ShardId, LeaderTerm, u64), RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::Ping)?)? {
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
        match Self::check_error_reply(self.round_trip(&ControlMessage::AppendCreate {
            leader_term,
            request,
            now_unix_ms,
        })?)? {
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
        match Self::check_error_reply(self.round_trip(&ControlMessage::AppendPlacement {
            leader_term,
            record,
        })?)? {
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
        match Self::check_error_reply(self.round_trip(&ControlMessage::AppendExit {
            leader_term,
            record,
            result,
        })?)? {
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
        match Self::check_error_reply(self.round_trip_with_extra_wait(
            &ControlMessage::PollPendingCreates {
                after_log_index,
                wait_ms,
            },
            wait_ms,
        )?)? {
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
        match Self::check_error_reply(self.round_trip(&ControlMessage::ReportReady {
            job_id: report.job_id,
            attempt: report.attempt,
            epoch: report.epoch,
            ready: report.ready,
            control_endpoint: report.control_endpoint,
            error_code: report.error_code,
            error_message: report.error_message,
        })?)? {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "report_ready_reply",
            ))),
        }
    }

    /// Wait up to `wait_ms` milliseconds for `job_id` to become ready, fail, or exit.
    pub fn wait_ready(&mut self, job_id: JobId, wait_ms: u64) -> Result<JobReadyStatus, RpcError> {
        match Self::check_error_reply(
            self.round_trip_with_extra_wait(
                &ControlMessage::WaitReady { job_id, wait_ms },
                wait_ms,
            )?,
        )? {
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
        match Self::check_error_reply(self.round_trip(&ControlMessage::QueryJob { job_id })?)? {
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

    /// Query the shard identity, create request, placement, and hosting worker of `job_id`
    /// in one round trip (Issue #2247).
    pub fn query_job_location(&mut self, job_id: JobId) -> Result<JobLocation, RpcError> {
        match Self::check_error_reply(
            self.round_trip(&ControlMessage::QueryJobLocation { job_id })?,
        )? {
            ControlMessage::QueryJobLocationReply {
                shard_id,
                found,
                job_id: reply_job_id,
                create_request,
                placement,
                worker,
            } => {
                if reply_job_id != job_id {
                    return Err(RpcError::Wire(WireError::InvalidField(
                        "query_job_location_reply.job_id",
                    )));
                }
                Ok(JobLocation {
                    shard_id,
                    found,
                    job_id: reply_job_id,
                    create_request,
                    placement,
                    worker,
                })
            }
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "query_job_location_reply",
            ))),
        }
    }

    /// List all jobs tracked in this shard.
    pub fn list_jobs(&mut self) -> Result<Vec<JobSummary>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::ListJobs)?)? {
            ControlMessage::ListJobsReply { jobs } => Ok(jobs),
            _ => Err(RpcError::Wire(WireError::InvalidField("list_jobs_reply"))),
        }
    }

    /// Register or update a worker in the server's ephemeral worker directory.
    pub fn register_worker(&mut self, worker: WorkerSummary) -> Result<(), RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::RegisterWorker { worker })?)?
        {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "register_worker_reply",
            ))),
        }
    }

    /// Unregister a worker from the server's ephemeral worker directory.
    pub fn unregister_worker(&mut self, worker_id: WorkerId) -> Result<(), RpcError> {
        match Self::check_error_reply(
            self.round_trip(&ControlMessage::UnregisterWorker { worker_id })?,
        )? {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "unregister_worker_reply",
            ))),
        }
    }

    /// List all workers currently registered in the server's worker directory.
    pub fn list_workers(&mut self) -> Result<Vec<WorkerSummary>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::ListWorkers)?)? {
            ControlMessage::ListWorkersReply { workers } => Ok(workers),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "list_workers_reply",
            ))),
        }
    }

    /// Query manifest/spec blob roots for every live job (for registry GC mark).
    pub fn live_job_roots(&mut self) -> Result<Vec<LiveJobRoot>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::LiveJobRoots)?)? {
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
        capture_incarnation: u64,
    ) -> Result<Result<(), String>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::RecordManifestOwner {
            job_id,
            manifest,
            capture_incarnation,
        })?)? {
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
        match Self::check_error_reply(self.round_trip(&ControlMessage::ManifestOwned {
            tenant_id,
            manifest,
        })?)? {
            ControlMessage::ManifestOwnedReply { owned } => Ok(owned),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "manifest_owned_reply",
            ))),
        }
    }

    /// Query the shard server's supported and effective state-machine versions.
    pub fn get_shard_capabilities(&mut self) -> Result<ShardCapabilities, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::GetShardCapabilities)?)? {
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
        match Self::check_error_reply(self.round_trip(&ControlMessage::RemoveManifestOwner {
            tenant_id,
            manifest,
        })?)? {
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

#[cfg(test)]
mod group_commit_tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    use rvisor_protocol::{
        AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
        HashAlgorithm, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
        PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
    };

    use super::*;
    use crate::ShardLog;

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempWalDir(PathBuf);

    impl TempWalDir {
        fn new(label: &str) -> Self {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("rvisor-log-gc-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp wal dir");
            Self(path)
        }
    }

    impl Drop for TempWalDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open_durable_shard_log(dir: &TempWalDir) -> ShardLog {
        ShardLog::open(&dir.0, 0, LeaderTerm(1)).expect("open durable shard log")
    }

    fn make_create(req_byte: u8) -> JobCreateRequest {
        JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 1,
            request_id: [req_byte; 16],
            manifest_digest: [0x11; 32],
            spec_digest: [0x22; 32],
            cpu_millis: 500,
            memory_mib: 256,
            deadline_unix_ms: 100_000,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                PreemptionOutcome::Stop,
                false,
            ),
            policy_id: 0,
            affinity_hint: AffinityHint {
                worker_id: 0,
                az_id: 0,
                region_id: 0,
                flags: 0,
            },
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
    fn readers_do_not_block_on_wal_sync_and_see_no_uncommitted_write() {
        let dir = TempWalDir::new("readers");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            if calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                enter_hook.wait();
                release_hook.wait();
            }
            Ok(())
        })));

        let writer_log = shared.clone();
        let writer = std::thread::spawn(move || {
            writer_log
                .append_create(Some(LeaderTerm(1)), make_create(1), 100)
                .expect("append_create")
        });

        // Wait until the writer is deterministically inside WAL fdatasync.
        enter.wait();

        // Reads must complete without blocking on the in-flight WAL sync and must not
        // observe the uncommitted job.
        let (shard_id, term, committed_index) = shared.ping();
        assert_eq!(shard_id, 0);
        assert_eq!(term, LeaderTerm(1));
        assert_eq!(committed_index, 0);
        assert!(shared.list_jobs().is_empty());
        assert!(shared.list_workers().is_empty());
        assert!(shared.query_job(JobId::new(0, 1)).create_request.is_none());

        // Let the WAL sync finish; the job becomes visible only after commit.
        release.wait();
        let outcome = writer.join().expect("writer thread");
        assert!(!outcome.deduplicated);
        assert!(shared.query_job(outcome.job_id).create_request.is_some());
        assert_eq!(shared.list_jobs().len(), 1);
    }

    #[test]
    fn concurrent_writes_coalesce_into_single_wal_sync() {
        let dir = TempWalDir::new("coalesce");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        // Pre-create three jobs so concurrent placements and an exit can share the batch.
        let seed_a = shared
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("seed_a")
            .job_id;
        let seed_b = shared
            .append_create(Some(LeaderTerm(1)), make_create(2), 100)
            .expect("seed_b")
            .job_id;
        let seed_c = shared
            .append_create(Some(LeaderTerm(1)), make_create(3), 100)
            .expect("seed_c")
            .job_id;
        shared
            .append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(seed_c, 3, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
            )
            .expect("seed_c placement");

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            let n = sync_calls_hook.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                enter_hook.wait();
                release_hook.wait();
            }
            Ok(())
        })));

        // Start leader write #1 and hold it inside fdatasync.
        let leader_log = shared.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(10), 200)
                .expect("leader create")
        });
        enter.wait();

        // Enqueue 5 concurrent writers while leader #1 is syncing:
        // - 2 distinct creates + 1 duplicate request_id create (same-batch dedup)
        // - 1 batched append_placements covering seed_a and seed_b
        // - 1 append_exit_with_result for seed_c
        let mut create_handles = Vec::new();
        for req_byte in [11u8, 12u8, 12u8] {
            let log = shared.clone();
            create_handles.push(std::thread::spawn(move || {
                log.append_create(Some(LeaderTerm(1)), make_create(req_byte), 201)
                    .expect("follower create")
            }));
        }
        let place_log = shared.clone();
        let place_handle = std::thread::spawn(move || {
            place_log.append_placements(vec![
                (
                    LeaderTerm(1),
                    PlacementRecord::assigned(
                        seed_a,
                        1,
                        Attempt(1),
                        PlacementEpoch(1),
                        1,
                        1,
                        1_000,
                    ),
                ),
                (
                    LeaderTerm(1),
                    PlacementRecord::assigned(
                        seed_b,
                        2,
                        Attempt(1),
                        PlacementEpoch(1),
                        1,
                        1,
                        1_000,
                    ),
                ),
            ])
        });
        let exit_log = shared.clone();
        let exit_handle = std::thread::spawn(move || {
            exit_log
                .append_exit_with_result(
                    LeaderTerm(1),
                    ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id: seed_c,
                        reason: ExitReason::Exited,
                        worker_id: 3,
                        epoch: PlacementEpoch(1),
                        attempt: Attempt(1),
                        exit_code: 0,
                        exited_at_unix_ms: 250,
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    },
                    None,
                )
                .expect("follower exit")
        });

        // Deterministically wait until all 5 concurrent writers are queued behind leader #1.
        shared.wait_for_queued_writes(5);
        release.wait();

        let _ = leader.join().expect("leader join");
        let create_outs: Vec<_> = create_handles
            .into_iter()
            .map(|h| h.join().expect("create join"))
            .collect();
        let place_outs = place_handle.join().expect("place join");
        let exit_out = exit_handle.join().expect("exit join");

        // All 5 concurrent writers must have coalesced into ONE WAL sync (total = 2).
        assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
        assert_eq!(create_outs[1].job_id, create_outs[2].job_id);
        assert!(create_outs[1].deduplicated ^ create_outs[2].deduplicated);
        assert_eq!(place_outs.len(), 2);
        assert!(place_outs.iter().all(|r| r.is_ok()));
        assert!(matches!(exit_out, ExitOutcome::Recorded { .. }));

        // Reopen WAL from disk and verify every record replayed cleanly.
        drop(shared);
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
        assert_eq!(reopened.list_jobs().len(), 6);
        assert!(reopened.query_job(seed_a).placement.is_some());
        assert!(reopened.query_job(seed_b).placement.is_some());
        assert!(reopened.query_job(seed_c).exit.is_some());
    }

    #[test]
    fn wal_sync_failure_rolls_back_entire_group_commit_batch() {
        let dir = TempWalDir::new("rollback");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            match sync_calls_hook.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    enter_hook.wait();
                    release_hook.wait();
                    Ok(())
                }
                1 => Err(std::io::Error::other("injected sync failure")),
                _ => Ok(()),
            }
        })));

        let leader_log = shared.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(1), 100)
                .expect("leader create must succeed")
        });
        enter.wait();

        let mut followers = Vec::new();
        for req_byte in [2u8, 3u8, 3u8] {
            let log = shared.clone();
            followers.push(std::thread::spawn(move || {
                log.append_create(Some(LeaderTerm(1)), make_create(req_byte), 101)
            }));
        }
        shared.wait_for_queued_writes(3);
        release.wait();

        let leader_out = leader.join().expect("leader join");
        for handle in followers {
            let res = handle.join().expect("follower join");
            assert!(
                matches!(res, Err(LogError::Io(_))),
                "expected Io error on failed batch, got {res:?}"
            );
        }

        // Only leader's job is committed in memory; failed batch did not leak.
        let jobs = shared.list_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_id, leader_out.job_id);

        // Subsequent writes succeed cleanly after WAL rollback, and reopening matches.
        let after = shared
            .append_create(Some(LeaderTerm(1)), make_create(2), 102)
            .expect("retry after failed batch");
        assert!(!after.deduplicated);
        assert_ne!(after.job_id, leader_out.job_id);

        drop(shared);
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
        assert_eq!(reopened.list_jobs().len(), 2);
    }

    #[test]
    fn failed_group_write_converts_errors_derived_from_rolled_back_staged_state_to_io_error() {
        let dir = TempWalDir::new("failed-staged-err");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));
        let _ = shared
            .advance_leader_term(LeaderTerm(2))
            .expect("advance to term 2");

        let job_id = shared
            .append_create(Some(LeaderTerm(2)), make_create(1), 100)
            .expect("seed job")
            .job_id;
        shared
            .append_placement(
                LeaderTerm(2),
                PlacementRecord {
                    record_version: RECORD_VERSION,
                    kind: PlacementKind::Assigned,
                    job_id,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    worker_id: 1,
                    placed_at_unix_ms: 101,
                    network_id: 0,
                    egress_block: 0,
                },
            )
            .expect("seed epoch-1 placement");

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            match sync_calls_hook.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    enter_hook.wait();
                    release_hook.wait();
                    Ok(())
                }
                1 => Err(std::io::Error::other("injected sync failure")),
                _ => Ok(()),
            }
        })));

        // Sync 0 holds the group-commit leader while we enqueue the failing group in strict order.
        let leader_log = shared.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(2)), make_create(2), 102)
                .expect("leader create succeeds")
        });
        enter.wait();

        // 1. Pre-staged validation error (no WAL record staged yet): must stay StaleLeaderTerm.
        let stale_term_log = shared.clone();
        let stale_term_op = std::thread::spawn(move || {
            stale_term_log.append_exit(
                LeaderTerm(1),
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    reason: ExitReason::Exited,
                    worker_id: 1,
                    epoch: PlacementEpoch(1),
                    attempt: Attempt(1),
                    exit_code: 0,
                    exited_at_unix_ms: 103,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
        });
        shared.wait_for_queued_writes(1);

        // 2. Epoch-2 placement (stages a WAL record, later rolled back on sync failure).
        let placement_log = shared.clone();
        let placement_op = std::thread::spawn(move || {
            placement_log.append_placement(
                LeaderTerm(2),
                PlacementRecord {
                    record_version: RECORD_VERSION,
                    kind: PlacementKind::Assigned,
                    job_id,
                    attempt: Attempt(2),
                    epoch: PlacementEpoch(2),
                    worker_id: 2,
                    placed_at_unix_ms: 104,
                    network_id: 0,
                    egress_block: 0,
                },
            )
        });
        shared.wait_for_queued_writes(2);

        // 3. Valid epoch-1 exit staged AFTER the epoch-2 placement: Phase 1 saw StaleExit
        // against staged epoch 2, so on rollback it MUST become Io, not StaleExit.
        let exit_record = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Exited,
            worker_id: 1,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 105,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let exit_log = shared.clone();
        let exit_op = std::thread::spawn(move || exit_log.append_exit(LeaderTerm(2), exit_record));
        shared.wait_for_queued_writes(3);

        // 4. PlacementBatch whose item fails against earlier staged state also becomes Io.
        let batch_log = shared.clone();
        let batch_op = std::thread::spawn(move || {
            batch_log.append_placements(vec![(
                LeaderTerm(2),
                PlacementRecord {
                    record_version: RECORD_VERSION,
                    kind: PlacementKind::Assigned,
                    job_id,
                    attempt: Attempt(2),
                    epoch: PlacementEpoch(1),
                    worker_id: 1,
                    placed_at_unix_ms: 106,
                    network_id: 0,
                    egress_block: 0,
                },
            )])
        });
        shared.wait_for_queued_writes(4);

        release.wait();
        let _ = leader.join().expect("leader join");

        let stale_term_res = stale_term_op.join().expect("stale_term join");
        assert!(
            matches!(stale_term_res, Err(LogError::StaleLeaderTerm { .. })),
            "pre-staged validation error must remain StaleLeaderTerm, got {stale_term_res:?}"
        );
        let placement_res = placement_op.join().expect("placement join");
        assert!(
            matches!(placement_res, Err(LogError::Io(_))),
            "staged placement must return Io on sync failure, got {placement_res:?}"
        );
        let exit_res = exit_op.join().expect("exit join");
        assert!(
            matches!(exit_res, Err(LogError::Io(_))),
            "exit evaluated against rolled-back epoch-2 placement must return Io (not StaleExit), got {exit_res:?}"
        );
        let batch_res = batch_op.join().expect("batch join");
        assert_eq!(batch_res.len(), 1);
        assert!(
            matches!(batch_res[0], Err(LogError::Io(_))),
            "batch item evaluated against rolled-back staged state must return Io, got {:?}",
            batch_res[0]
        );

        // Committed placement is still epoch 1, so retrying the epoch-1 exit succeeds cleanly.
        assert_eq!(
            shared.placement(job_id).map(|p| p.epoch),
            Some(PlacementEpoch(1))
        );
        shared
            .append_exit(LeaderTerm(2), exit_record)
            .expect("retry of valid epoch-1 exit must succeed after rollback");
    }

    #[test]
    fn leader_panic_answers_follower_placement_batch_with_per_item_errors_and_recovers() {
        let dir = TempWalDir::new("leader-panic");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let mut group_a = Vec::new();
        let mut group_b = Vec::new();
        for i in 1u8..=3 {
            group_a.push(
                shared
                    .append_create(Some(LeaderTerm(1)), make_create(i), 100)
                    .expect("seed group_a")
                    .job_id,
            );
            group_b.push(
                shared
                    .append_create(Some(LeaderTerm(1)), make_create(i + 10), 100)
                    .expect("seed group_b")
                    .job_id,
            );
        }

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                enter_hook.wait();
                release_hook.wait();
            }
            Ok(())
        })));

        let exec_calls = Arc::new(AtomicUsize::new(0));
        let exec_calls_hook = Arc::clone(&exec_calls);
        shared.set_batch_exec_hook(Some(Arc::new(move || {
            if exec_calls_hook.fetch_add(1, Ordering::SeqCst) == 1 {
                panic!("injected batch leader panic");
            }
        })));

        let leader_log = shared.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(50), 200)
                .expect("leader create")
        });
        enter.wait();

        let make_batch = |jobs: &[JobId], worker_id: u64| {
            jobs.iter()
                .map(|&job_id| {
                    (
                        LeaderTerm(1),
                        PlacementRecord::assigned(
                            job_id,
                            worker_id,
                            Attempt(1),
                            PlacementEpoch(1),
                            1,
                            1,
                            1_000,
                        ),
                    )
                })
                .collect::<Vec<_>>()
        };

        let log_a = shared.clone();
        let items_a = make_batch(&group_a, 1);
        let handle_a = std::thread::spawn(move || log_a.append_placements(items_a));

        let log_b = shared.clone();
        let items_b = make_batch(&group_b, 2);
        let handle_b = std::thread::spawn(move || log_b.append_placements(items_b));

        shared.wait_for_queued_writes(2);
        release.wait();

        let _ = leader.join().expect("leader join");
        let res_a = handle_a.join();
        let res_b = handle_b.join();

        let follower_results = match (res_a, res_b) {
            (Err(_), Ok(follower)) | (Ok(follower), Err(_)) => follower,
            (Ok(_), Ok(_)) => panic!("expected one batch leader thread to panic"),
            (Err(_), Err(_)) => panic!("expected follower thread not to panic"),
        };

        assert_eq!(follower_results.len(), 3);
        for res in &follower_results {
            assert!(
                matches!(res, Err(LogError::Io(_))),
                "expected Io error per item on leader panic, got {res:?}"
            );
        }
        assert_eq!(
            shared.completed_len(),
            0,
            "panicking leader must not leave an unreachable completed entry for its own id"
        );

        for &job_id in group_a.iter().chain(group_b.iter()) {
            assert!(shared.query_job(job_id).placement.is_none());
        }

        // Next batch works cleanly after the panic.
        let mut retry_items = make_batch(&group_a, 1);
        retry_items.extend(make_batch(&group_b, 2));
        let retry_res = shared.append_placements(retry_items);
        assert_eq!(retry_res.len(), 6);
        assert!(retry_res.iter().all(|r| r.is_ok()));

        drop(shared);
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
        assert_eq!(reopened.list_jobs().len(), 7);
        for &job_id in group_a.iter().chain(group_b.iter()) {
            assert!(reopened.query_job(job_id).placement.is_some());
        }
    }

    #[test]
    fn submitted_exits_share_a_sync_and_match_serial_appends() {
        let dir = TempWalDir::new("submitted");
        let log = SharedShardLog::new(open_durable_shard_log(&dir));
        let serial = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let [a, b, abandoned, unclaimed] = [1, 2, 3, 4].map(|n| {
            let rec = placed_exit(&log, n);
            assert_eq!(placed_exit(&serial, n), rec);
            rec
        });
        let mut stale = b;
        stale.epoch = PlacementEpoch(2);
        let records = [a, stale, b, a];
        let before = log.wal_sync_count();
        let pending = records.map(|r| log.submit_exit(LeaderTerm(1), r, None));
        drop(log.submit_exit(LeaderTerm(1), abandoned, None));
        let unclaimed_answer = log.submit_exit(LeaderTerm(1), unclaimed, None);
        for (handle, r) in pending.into_iter().zip(records) {
            let expected = serial.append_exit(LeaderTerm(1), r);
            assert_eq!(format!("{:?}", handle.wait()), format!("{expected:?}"));
        }
        assert_eq!(log.wal_sync_count() - before, 1);
        drop(unclaimed_answer);
        assert_eq!(log.completed_len(), 0);
        drop(log);
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
        for rec in [a, b, abandoned, unclaimed] {
            assert_eq!(reopened.query_job(rec.job_id).exit, Some(rec));
        }
    }

    #[test]
    fn same_batch_conflicting_placements_reject_second_with_stale_epoch() {
        let dir = TempWalDir::new("overlay-conflict-place");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let job_id = shared
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("seed job")
            .job_id;

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                enter_hook.wait();
                release_hook.wait();
            }
            Ok(())
        })));

        let leader_log = shared.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(10), 200)
                .expect("leader create")
        });
        enter.wait();

        let p1 = PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
        let p2 = PlacementRecord::assigned(job_id, 2, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);

        let log1 = shared.clone();
        let h1 = std::thread::spawn(move || log1.append_placement(LeaderTerm(1), p1));
        shared.wait_for_queued_writes(1);

        let log2 = shared.clone();
        let h2 = std::thread::spawn(move || log2.append_placement(LeaderTerm(1), p2));
        shared.wait_for_queued_writes(2);

        release.wait();

        let _ = leader.join().expect("leader join");
        let out1 = h1.join().expect("first placement join");
        let out2 = h2.join().expect("second placement join");

        assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
        let committed = out1.expect("first placement must commit");
        assert_eq!(committed.record.worker_id, 1);
        assert_eq!(committed.next_epoch, PlacementEpoch(2));
        assert!(
            matches!(
                out2,
                Err(LogError::StalePlacementEpoch {
                    job_id: got_job,
                    expected_min: PlacementEpoch(2),
                    got: PlacementEpoch(1),
                }) if got_job == job_id
            ),
            "second conflicting placement must fail with StalePlacementEpoch, got {out2:?}"
        );

        let status = shared.query_job(job_id);
        assert_eq!(status.placement, Some(p1));

        drop(shared);
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
        assert_eq!(reopened.query_job(job_id).placement, Some(p1));
    }

    #[test]
    fn same_batch_placement_and_exit_match_separate_batches() {
        let dir_batched = TempWalDir::new("overlay-place-exit-batched");
        let batched = SharedShardLog::new(open_durable_shard_log(&dir_batched));
        let dir_sep = TempWalDir::new("overlay-place-exit-separate");
        let separate = SharedShardLog::new(open_durable_shard_log(&dir_sep));

        let job_batched = batched
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("seed batched")
            .job_id;
        let job_sep = separate
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("seed separate")
            .job_id;
        assert_eq!(job_batched, job_sep);

        let placement =
            PlacementRecord::assigned(job_batched, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
        let exit = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: job_batched,
            reason: ExitReason::Exited,
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 300,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        batched.set_wal_sync_hook(Some(Arc::new(move || {
            if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                enter_hook.wait();
                release_hook.wait();
            }
            Ok(())
        })));

        let leader_log = batched.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(10), 200)
                .expect("leader create")
        });
        enter.wait();

        let place_log = batched.clone();
        let h_place =
            std::thread::spawn(move || place_log.append_placement(LeaderTerm(1), placement));
        batched.wait_for_queued_writes(1);

        let exit_log = batched.clone();
        let h_exit =
            std::thread::spawn(move || exit_log.append_exit_with_result(LeaderTerm(1), exit, None));
        batched.wait_for_queued_writes(2);

        release.wait();

        let _ = leader.join().expect("leader join");
        let place_out = h_place.join().expect("place join").expect("place commits");
        let exit_out = h_exit.join().expect("exit join").expect("exit commits");

        assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
        assert_eq!(place_out.record, placement);
        assert!(matches!(
            exit_out,
            ExitOutcome::Recorded { exit_count: 1, .. }
        ));

        // Run the identical sequence in separate batches on the reference log.
        separate
            .append_create(Some(LeaderTerm(1)), make_create(10), 200)
            .expect("separate leader create");
        separate
            .append_placement(LeaderTerm(1), placement)
            .expect("separate placement");
        separate
            .append_exit_with_result(LeaderTerm(1), exit, None)
            .expect("separate exit");

        assert_eq!(batched.ping(), separate.ping());
        assert_eq!(batched.query_job(job_batched), separate.query_job(job_sep));
        assert_eq!(batched.list_jobs(), separate.list_jobs());

        drop(batched);
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir_batched));
        assert_eq!(reopened.query_job(job_batched), separate.query_job(job_sep));
    }

    #[test]
    fn same_batch_resume_conflict_and_placement_use_job_overlay() {
        // Fresh `CreateMode::Create` + placement cannot occur through the public API because
        // `JobId` is assigned by `ShardLog` during staging and returned only after Phase 3 commits.
        // `CreateMode::Resume`, however, targets an already-known stopped `JobId`, so a resume, a
        // conflicting second resume, and a placement for the resumed job can all share one batch.
        let dir_batched = TempWalDir::new("overlay-resume-batched");
        let batched = SharedShardLog::new(open_durable_shard_log(&dir_batched));
        let dir_sep = TempWalDir::new("overlay-resume-separate");
        let separate = SharedShardLog::new(open_durable_shard_log(&dir_sep));

        let seed = |log: &SharedShardLog| {
            let job_id = log
                .append_create(Some(LeaderTerm(1)), make_create(1), 100)
                .expect("create")
                .job_id;
            log.append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
            )
            .expect("initial placement");
            log.append_exit(
                LeaderTerm(1),
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    reason: ExitReason::Moved,
                    worker_id: 1,
                    epoch: PlacementEpoch(1),
                    attempt: Attempt(1),
                    exit_code: 0,
                    exited_at_unix_ms: 150,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
            .expect("initial exit");
            job_id
        };

        let job_id = seed(&batched);
        assert_eq!(seed(&separate), job_id);

        let make_resume = |req_byte: u8| JobCreateRequest {
            request_id: [req_byte; 16],
            flags: CreateFlags::new(
                CreateMode::Resume,
                JobTier::OnDemand,
                PreemptionOutcome::Stop,
                false,
            ),
            job_id,
            ..make_create(req_byte)
        };
        let resume_1 = make_resume(20);
        let resume_2 = make_resume(21);
        let placement_2 =
            PlacementRecord::assigned(job_id, 2, Attempt(2), PlacementEpoch(2), 1, 1, 1_000);

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        batched.set_wal_sync_hook(Some(Arc::new(move || {
            if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                enter_hook.wait();
                release_hook.wait();
            }
            Ok(())
        })));

        let leader_log = batched.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(10), 200)
                .expect("leader create")
        });
        enter.wait();

        let log_r1 = batched.clone();
        let h_r1 =
            std::thread::spawn(move || log_r1.append_create(Some(LeaderTerm(1)), resume_1, 201));
        batched.wait_for_queued_writes(1);

        let log_r2 = batched.clone();
        let h_r2 =
            std::thread::spawn(move || log_r2.append_create(Some(LeaderTerm(1)), resume_2, 202));
        batched.wait_for_queued_writes(2);

        let log_p2 = batched.clone();
        let h_p2 = std::thread::spawn(move || log_p2.append_placement(LeaderTerm(1), placement_2));
        batched.wait_for_queued_writes(3);

        release.wait();

        let _ = leader.join().expect("leader join");
        let out_r1 = h_r1.join().expect("resume 1 join");
        let out_r2 = h_r2.join().expect("resume 2 join");
        let out_p2 = h_p2.join().expect("placement 2 join");

        assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
        let r1 = out_r1.expect("first resume must commit");
        assert_eq!(r1.job_id, job_id);
        assert!(!r1.deduplicated);
        assert!(
            matches!(out_r2, Err(LogError::JobAlreadyLive(got)) if got == job_id),
            "second resume in same batch must fail with JobAlreadyLive, got {out_r2:?}"
        );
        let p2 = out_p2.expect("placement of resumed job in same batch must commit");
        assert_eq!(p2.record, placement_2);
        assert_eq!(p2.next_epoch, PlacementEpoch(3));

        // Compare against running the same accepted operations in separate batches.
        separate
            .append_create(Some(LeaderTerm(1)), make_create(10), 200)
            .expect("separate leader create");
        separate
            .append_create(Some(LeaderTerm(1)), resume_1, 201)
            .expect("separate resume");
        separate
            .append_placement(LeaderTerm(1), placement_2)
            .expect("separate placement");

        assert_eq!(batched.ping(), separate.ping());
        assert_eq!(batched.query_job(job_id), separate.query_job(job_id));
        assert_eq!(batched.query_job(job_id).incarnation, 2);

        drop(batched);
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir_batched));
        assert_eq!(reopened.query_job(job_id), separate.query_job(job_id));
    }

    fn assert_poisoned_io<T: std::fmt::Debug>(res: &Result<T, LogError>, label: &str) {
        match res {
            Err(LogError::Io(err)) => {
                assert!(
                    err.to_string().contains("poisoned"),
                    "{label}: expected poisoned Io error, got: {err}"
                );
            }
            other => panic!("{label}: expected poisoned Io error, got: {other:?}"),
        }
    }

    fn run_post_wal_panic_case(
        label: &str,
        panic_between_write_and_sync: bool,
        apply_hook: Option<BatchApplyHook>,
        expect_first_applied_in_mem: bool,
    ) {
        let dir = TempWalDir::new(label);
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let seed_job = shared
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("seed job")
            .job_id;
        assert_eq!(seed_job, JobId::new(0, 1));

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            match sync_calls_hook.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    enter_hook.wait();
                    release_hook.wait();
                    Ok(())
                }
                1 if panic_between_write_and_sync => {
                    panic!("injected panic between WAL write and sync");
                }
                _ => Ok(()),
            }
        })));
        shared.set_batch_apply_hook(apply_hook);

        let leader_log = shared.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(10), 200)
                .expect("leader create")
        });
        enter.wait();

        // Queue two creates in deterministic order so batch #2 always has two records:
        // record 0 -> JobId(0, 3) (request_id [20; 16]), record 1 -> JobId(0, 4) ([21; 16]).
        let log_a = shared.clone();
        let handle_a = std::thread::spawn(move || {
            log_a.append_create(Some(LeaderTerm(1)), make_create(20), 201)
        });
        shared.wait_for_queued_writes(1);

        let log_b = shared.clone();
        let handle_b = std::thread::spawn(move || {
            log_b.append_create(Some(LeaderTerm(1)), make_create(21), 202)
        });
        shared.wait_for_queued_writes(2);

        release.wait();

        let leader_job = leader.join().expect("leader join").job_id;
        assert_eq!(leader_job, JobId::new(0, 2));

        let res_a = handle_a.join();
        let res_b = handle_b.join();
        let follower_res = match (res_a, res_b) {
            (Err(_), Ok(follower)) | (Ok(follower), Err(_)) => follower,
            (Ok(a), Ok(b)) => panic!("expected batch #2 leader to panic, got {a:?} and {b:?}"),
            (Err(_), Err(_)) => panic!("expected follower not to panic"),
        };
        assert!(
            matches!(follower_res, Err(LogError::Io(_))),
            "follower of panicked batch must get Io error, got {follower_res:?}"
        );
        assert_eq!(
            shared.completed_len(),
            0,
            "panicking leader must not leave an unreachable completed entry for its own id"
        );

        let job_3 = JobId::new(0, 3);
        let job_4 = JobId::new(0, 4);

        // Reads keep working after the panic (including when `state` was held during apply).
        assert!(shared.query_job(seed_job).found);
        assert!(shared.query_job(leader_job).found);
        assert_eq!(shared.query_job(job_3).found, expect_first_applied_in_mem);
        if expect_first_applied_in_mem {
            assert_eq!(
                shared
                    .query_job(job_3)
                    .create_request
                    .expect("job_3 request")
                    .request_id,
                [20; 16]
            );
        }
        assert!(!shared.query_job(job_4).found);

        // Subsequent writes must be refused with the poisoned Io error — including
        // no-record writes that Phase 1 staging would otherwise deduplicate or reject.
        let next_create = shared.append_create(Some(LeaderTerm(1)), make_create(99), 300);
        let dedup_create = shared.append_create(Some(LeaderTerm(1)), make_create(1), 300);
        let next_place = shared.append_placements(vec![(
            LeaderTerm(1),
            PlacementRecord::assigned(seed_job, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )]);
        let future_term_place = shared.append_placement(
            LeaderTerm(99),
            PlacementRecord::assigned(seed_job, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        );
        let unplaced_exit = shared.append_exit(
            LeaderTerm(1),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: JobId::new(0, 999),
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: 300,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        );
        let seed_after = shared.query_job(seed_job);

        drop(shared);
        let reopen_res = ShardLog::open(&dir.0, 0, LeaderTerm(1));

        assert_poisoned_io(
            &next_create,
            &format!(
                "append_create after panic (reopen err={:?})",
                reopen_res.as_ref().err()
            ),
        );
        assert_poisoned_io(&dedup_create, "deduplicated append_create after panic");
        assert_eq!(next_place.len(), 1);
        assert_poisoned_io(&next_place[0], "append_placements after panic");
        assert_poisoned_io(
            &future_term_place,
            "future-term append_placement after panic",
        );
        assert_poisoned_io(&unplaced_exit, "non-live append_exit after panic");
        assert!(seed_after.found);
        assert!(seed_after.placement.is_none());

        // Reopen succeeds cleanly and replays the committed prefix plus both complete
        // CRC-valid records from batch #2, with neither refused post-panic write present.
        let reopened = SharedShardLog::new(
            reopen_res.expect("reopen after poisoned WAL must succeed without corruption"),
        );
        assert_eq!(reopened.ping(), (0, LeaderTerm(1), 4));
        assert_eq!(reopened.list_jobs().len(), 4);
        assert!(reopened.query_job(seed_job).placement.is_none());
        assert_eq!(
            reopened
                .query_job(job_3)
                .create_request
                .expect("job_3 replayed")
                .request_id,
            [20; 16]
        );
        assert_eq!(
            reopened
                .query_job(job_4)
                .create_request
                .expect("job_4 replayed")
                .request_id,
            [21; 16]
        );
        assert!(!reopened.query_job(JobId::new(0, 5)).found);
    }

    #[test]
    fn leader_panic_between_write_and_sync_poisons_wal_until_reopen() {
        run_post_wal_panic_case("panic-write-sync", true, None, false);
    }

    #[test]
    fn leader_panic_between_sync_and_apply_poisons_wal_until_reopen() {
        let before_apply_calls = Arc::new(AtomicUsize::new(0));
        let hook: BatchApplyHook = Arc::new(move |point| {
            if point == ApplyHookPoint::BeforeApply
                && before_apply_calls.fetch_add(1, Ordering::SeqCst) == 1
            {
                panic!("injected panic between WAL sync and Phase 3 apply");
            }
        });
        run_post_wal_panic_case("panic-sync-apply", false, Some(hook), false);
    }

    #[test]
    fn leader_panic_during_apply_poisons_wal_until_reopen() {
        let batches_started = Arc::new(AtomicUsize::new(0));
        let records_applied = Arc::new(AtomicUsize::new(0));
        let hook: BatchApplyHook = Arc::new(move |point| match point {
            ApplyHookPoint::BeforeApply => {
                batches_started.fetch_add(1, Ordering::SeqCst);
                records_applied.store(0, Ordering::SeqCst);
            }
            ApplyHookPoint::AfterRecord
                if batches_started.load(Ordering::SeqCst) == 2
                    && records_applied.fetch_add(1, Ordering::SeqCst) == 0 =>
            {
                panic!("injected panic during Phase 3 apply after first record");
            }
            ApplyHookPoint::AfterRecord => {}
        });
        run_post_wal_panic_case("panic-during-apply", false, Some(hook), true);
    }

    #[test]
    fn solo_leader_panic_between_write_and_sync_poisons_wal_until_reopen() {
        let dir = TempWalDir::new("solo-panic-write-sync");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let seed_job = shared
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("seed job")
            .job_id;

        let sync_calls = Arc::new(AtomicUsize::new(0));
        shared.set_wal_sync_hook(Some(Arc::new(move || {
            if sync_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("injected solo panic between WAL write and sync");
            }
            Ok(())
        })));

        let solo_log = shared.clone();
        let solo_handle = std::thread::spawn(move || solo_log.advance_leader_term(LeaderTerm(2)));
        assert!(solo_handle.join().is_err(), "solo leader must panic");

        // Reads still answer with the pre-panic in-memory state.
        assert_eq!(shared.ping(), (0, LeaderTerm(1), 1));
        assert!(shared.query_job(seed_job).found);

        // Subsequent writes (both group-commit and solo) are refused with poisoned Io error.
        let next_create = shared.append_create(Some(LeaderTerm(1)), make_create(2), 200);
        let next_term = shared.advance_leader_term(LeaderTerm(3));

        drop(shared);
        let reopen_res = ShardLog::open(&dir.0, 0, LeaderTerm(1));

        assert_poisoned_io(
            &next_create,
            &format!(
                "append_create after solo panic (reopen err={:?})",
                reopen_res.as_ref().err()
            ),
        );
        assert_poisoned_io(&next_term, "advance_leader_term after solo panic");

        // Reopen succeeds and replays seed_job (log_index 1) plus the complete CRC-valid
        // TermAdvance(2) frame (log_index 2).
        let reopened =
            SharedShardLog::new(reopen_res.expect("reopen after poisoned solo panic must succeed"));
        assert_eq!(reopened.ping(), (0, LeaderTerm(2), 2));
        assert_eq!(reopened.list_jobs().len(), 1);
    }

    #[test]
    fn compact_rotate_failure_after_wal_rename_poisons_wal_until_reopen() {
        let dir = TempWalDir::new("compact-post-wal-rename");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let job1 = shared
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("create job1")
            .job_id;
        let job2 = shared
            .append_create(Some(LeaderTerm(1)), make_create(2), 100)
            .expect("create job2")
            .job_id;
        let p1 = PlacementRecord::assigned(job1, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
        shared
            .append_placement(LeaderTerm(1), p1)
            .expect("place job1");
        assert_eq!(shared.ping(), (0, LeaderTerm(1), 3));

        // Fail once right after `fs::rename(&wal_tmp, &wal_path)` has unlinked the old `wal.log`.
        let fired = Arc::new(AtomicBool::new(false));
        let fired_hook = Arc::clone(&fired);
        shared.set_wal_post_rename_hook(Some(Arc::new(move || {
            if !fired_hook.swap(true, Ordering::SeqCst) {
                return Err(io::Error::other("injected post-WAL-rename failure"));
            }
            Ok(())
        })));

        let compact_err = shared
            .compact(500)
            .expect_err("compact must return rotate error");
        assert!(
            matches!(compact_err, LogError::Io(_)),
            "expected Io error from failed rotate, got {compact_err:?}"
        );
        assert!(fired.load(Ordering::SeqCst));

        // Subsequent writes, sync, and compact must all return the poisoned Io error.
        let next_create = shared.append_create(Some(LeaderTerm(1)), make_create(99), 600);
        let next_place = shared.append_placements(vec![(
            LeaderTerm(1),
            PlacementRecord::assigned(job2, 20, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )]);
        let next_sync = shared.sync();
        // Inspect disk state before `next_compact` so an unpoisoned second compact
        // cannot mask writes silently lost to the unlinked WAL inode.
        let present_before_second_compact = ShardLog::open(&dir.0, 0, LeaderTerm(1))
            .expect("reopen after post-rotate writes")
            .job(JobId::new(0, 3))
            .is_some();
        let next_compact = shared.compact(600);

        // Reads continue to answer with the pre-compaction state.
        let ping_after = shared.ping();
        let job1_after = shared.query_job(job1);
        let job2_after = shared.query_job(job2);

        drop(shared);
        let reopened = SharedShardLog::new(
            ShardLog::open(&dir.0, 0, LeaderTerm(1))
                .expect("reopen after failed rotate must succeed"),
        );

        assert_poisoned_io(
            &next_create,
            &format!(
                "append_create after failed rotate (present_after_reopen={present_before_second_compact})"
            ),
        );
        assert_eq!(next_place.len(), 1);
        assert_poisoned_io(&next_place[0], "append_placements after failed rotate");
        assert_poisoned_io(&next_sync, "sync after failed rotate");
        assert_poisoned_io(&next_compact, "compact after failed rotate");

        assert_eq!(ping_after, (0, LeaderTerm(1), 3));
        assert!(job1_after.found);
        assert_eq!(job1_after.placement, Some(p1));
        assert!(job2_after.found);
        assert!(job2_after.placement.is_none());

        // Reopen shows exactly the state at compaction: every record committed before it, nothing after.
        assert_eq!(reopened.ping(), (0, LeaderTerm(1), 3));
        assert_eq!(reopened.list_jobs().len(), 2);
        assert_eq!(reopened.query_job(job1).placement, Some(p1));
        assert!(reopened.query_job(job2).found);
        assert!(reopened.query_job(job2).placement.is_none());
        assert!(!reopened.query_job(JobId::new(0, 3)).found);
    }

    #[test]
    fn compact_failure_before_wal_rename_keeps_storage_usable_and_replays_new_writes() {
        let dir = TempWalDir::new("compact-pre-wal-rename");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let job1 = shared
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("create job1")
            .job_id;
        let job2 = shared
            .append_create(Some(LeaderTerm(1)), make_create(2), 100)
            .expect("create job2")
            .job_id;

        // Block creation of `wal.log.tmp` so `snapshot.bin` is written and atomically renamed,
        // then rotation fails before `fs::rename(&wal_tmp, &wal_path)`.
        let wal_tmp = dir.0.join(crate::wal::WAL_TMP_NAME);
        std::fs::create_dir(&wal_tmp).expect("create wal.log.tmp dir blocker");

        let compact_err = shared
            .compact(500)
            .expect_err("compact must fail before WAL rename");
        assert!(
            matches!(compact_err, LogError::Io(_)),
            "expected Io error, got {compact_err:?}"
        );
        assert!(
            dir.0.join(crate::wal::SNAPSHOT_FILE_NAME).is_file(),
            "snapshot.bin must have been renamed before the failure"
        );
        std::fs::remove_dir(&wal_tmp).expect("remove wal.log.tmp dir blocker");

        // Storage stays usable: later writes append to the live unrotated `wal.log`.
        let job3 = shared
            .append_create(Some(LeaderTerm(1)), make_create(3), 600)
            .expect("create job3 after pre-WAL-rename failure")
            .job_id;
        let p3 = PlacementRecord::assigned(job3, 30, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
        shared
            .append_placement(LeaderTerm(1), p3)
            .expect("place job3 after pre-WAL-rename failure");

        drop(shared);

        // Reopen loads `snapshot.bin` (at log_index 2), skips unrotated WAL records 1..=2,
        // and replays post-failure records 3..=4.
        let reopened = SharedShardLog::new(
            ShardLog::open(&dir.0, 0, LeaderTerm(1))
                .expect("reopen with snapshot + unrotated WAL + post-failure tail must succeed"),
        );
        assert_eq!(reopened.ping(), (0, LeaderTerm(1), 4));
        assert_eq!(reopened.list_jobs().len(), 3);
        assert!(reopened.query_job(job1).found);
        assert!(reopened.query_job(job2).found);
        assert_eq!(reopened.query_job(job3).placement, Some(p3));
    }

    fn count_wal_exit_records(dir: &TempWalDir) -> usize {
        let loaded = WalStorage::open_and_load(
            dir.0.clone(),
            0,
            LeaderTerm(1),
            crate::SyncMode::Always,
            64 * 1024,
        )
        .expect("load wal records");
        loaded
            .wal_records
            .iter()
            .filter(|r| matches!(r.payload, WalPayload::Exit { .. }))
            .count()
    }

    #[test]
    fn same_batch_api_and_worker_stop_exits_deduplicate_and_record_manifest_once() {
        let dir = TempWalDir::new("stop-manifest-dedup");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let job_id = shared
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("seed create")
            .job_id;
        shared
            .append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
            )
            .expect("seed placement");

        let m2_digest = [0x22; 32];
        let m2 = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            m2_digest,
        );
        let api_exit = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Moved,
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 210,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let worker_exit = ExitRecord {
            exited_at_unix_ms: 211,
            ..api_exit
        };

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                enter_hook.wait();
                release_hook.wait();
            }
            Ok(())
        })));

        let leader_log = shared.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(10), 200)
                .expect("leader create")
        });
        enter.wait();

        let api_log = shared.clone();
        let api_handle = std::thread::spawn(move || {
            api_log
                .append_exit_with_result(LeaderTerm(1), api_exit, Some(m2))
                .expect("api stop exit")
        });
        shared.wait_for_queued_writes(1);

        let worker_log = shared.clone();
        let worker_handle = std::thread::spawn(move || {
            worker_log
                .append_exit_with_result(LeaderTerm(1), worker_exit, Some(m2))
                .expect("worker stop exit")
        });
        shared.wait_for_queued_writes(2);

        release.wait();

        let _ = leader.join().expect("leader join");
        let out_api = api_handle.join().expect("api join");
        let out_worker = worker_handle.join().expect("worker join");

        // Both stop exits coalesced into one group-commit sync after the leader create.
        assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
        assert!(
            matches!(
                (&out_api, &out_worker),
                (
                    ExitOutcome::Recorded {
                        exit_count: 1,
                        log_index: 4,
                        ..
                    },
                    ExitOutcome::Deduplicated { exit_count: 1, .. }
                ) | (
                    ExitOutcome::Deduplicated { exit_count: 1, .. },
                    ExitOutcome::Recorded {
                        exit_count: 1,
                        log_index: 4,
                        ..
                    }
                )
            ),
            "expected one Recorded and one Deduplicated, got api={out_api:?}, worker={out_worker:?}"
        );

        let q = shared.query_job(job_id);
        assert_eq!(q.state, JobState::Exited);
        assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
        assert_eq!(q.exit_count, 1);
        assert_eq!(q.incarnation, 1);
        assert_eq!(q.last_snapshot, Some(m2_digest));
        assert_eq!(q.last_snapshot_incarnation, q.incarnation);
        assert_eq!(q.result, None);
        assert!(shared.manifest_owned(1, &m2_digest));
        assert_eq!(shared.ping(), (0, LeaderTerm(1), 4));

        drop(shared);
        assert_eq!(
            count_wal_exit_records(&dir),
            1,
            "deduplicated stop exit must produce one exit record in the WAL, not two"
        );
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
        assert_eq!(reopened.ping(), (0, LeaderTerm(1), 4));
        assert_eq!(reopened.query_job(job_id), q);
        assert!(reopened.manifest_owned(1, &m2_digest));
    }

    #[test]
    fn same_batch_stop_exit_then_killed_exit_matches_separate_batches() {
        let dir_batched = TempWalDir::new("stop-then-killed-batched");
        let batched = SharedShardLog::new(open_durable_shard_log(&dir_batched));
        let dir_sep = TempWalDir::new("stop-then-killed-separate");
        let separate = SharedShardLog::new(open_durable_shard_log(&dir_sep));

        let seed = |log: &SharedShardLog| {
            let job_id = log
                .append_create(Some(LeaderTerm(1)), make_create(1), 100)
                .expect("seed create")
                .job_id;
            log.append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
            )
            .expect("seed placement");
            job_id
        };
        let job_id = seed(&batched);
        assert_eq!(seed(&separate), job_id);

        let m2_digest = [0x44; 32];
        let m2 = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            m2_digest,
        );
        let moved_exit = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Moved,
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 210,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let killed_exit = ExitRecord {
            reason: ExitReason::Killed,
            exit_code: 137,
            exited_at_unix_ms: 215,
            ..moved_exit
        };

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        batched.set_wal_sync_hook(Some(Arc::new(move || {
            if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                enter_hook.wait();
                release_hook.wait();
            }
            Ok(())
        })));

        let leader_log = batched.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(10), 200)
                .expect("leader create")
        });
        enter.wait();

        let moved_log = batched.clone();
        let moved_handle = std::thread::spawn(move || {
            moved_log
                .append_exit_with_result(LeaderTerm(1), moved_exit, Some(m2))
                .expect("batched moved exit")
        });
        batched.wait_for_queued_writes(1);

        let killed_log = batched.clone();
        let killed_handle = std::thread::spawn(move || {
            killed_log
                .append_exit_with_result(LeaderTerm(1), killed_exit, None)
                .expect("batched killed exit")
        });
        batched.wait_for_queued_writes(2);

        release.wait();

        let _ = leader.join().expect("leader join");
        let out_moved_batched = moved_handle.join().expect("moved join");
        let out_killed_batched = killed_handle.join().expect("killed join");
        assert_eq!(sync_calls.load(Ordering::SeqCst), 2);

        // Run the same sequence in separate batches on `separate`.
        separate
            .append_create(Some(LeaderTerm(1)), make_create(10), 200)
            .expect("separate leader create");
        let out_moved_sep = separate
            .append_exit_with_result(LeaderTerm(1), moved_exit, Some(m2))
            .expect("separate moved exit");
        let out_killed_sep = separate
            .append_exit_with_result(LeaderTerm(1), killed_exit, None)
            .expect("separate killed exit");

        assert_eq!(out_moved_batched, out_moved_sep);
        assert_eq!(out_killed_batched, out_killed_sep);
        assert_eq!(batched.ping(), separate.ping());
        assert_eq!(batched.query_job(job_id), separate.query_job(job_id));
        assert_eq!(
            batched.manifest_owned(1, &m2_digest),
            separate.manifest_owned(1, &m2_digest)
        );
        assert!(batched.manifest_owned(1, &m2_digest));
        assert_eq!(batched.live_job_roots(), separate.live_job_roots());

        let q = batched.query_job(job_id);
        assert_eq!(q.state, JobState::Exited);
        assert_eq!(q.exit, Some(killed_exit));
        assert_eq!(q.last_snapshot, Some(m2_digest));
        assert_eq!(q.last_snapshot_incarnation, 1);
        assert_eq!(q.result, None);

        drop(batched);
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir_batched));
        assert_eq!(reopened.ping(), separate.ping());
        assert_eq!(reopened.query_job(job_id), separate.query_job(job_id));
        assert!(reopened.manifest_owned(1, &m2_digest));
        assert_eq!(reopened.live_job_roots(), separate.live_job_roots());
    }

    #[test]
    fn same_batch_refused_exit_result_fails_without_wal_record_beside_valid_create() {
        let dir = TempWalDir::new("refused-exit-beside-create");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let job_id = shared
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("seed create")
            .job_id;
        let placement =
            PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000);
        shared
            .append_placement(LeaderTerm(1), placement)
            .expect("seed placement");

        // Reference un-batched ShardLog with identical state to compare refusal errors.
        let mut unbatched = ShardLog::in_memory(0, LeaderTerm(1));
        let u_job = unbatched
            .append_create(LeaderTerm(1), make_create(1), 100)
            .expect("unbatched create")
            .job_id;
        assert_eq!(u_job, job_id);
        unbatched
            .append_placement(LeaderTerm(1), placement)
            .expect("unbatched placement");

        let valid_manifest = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0x55; 32],
        );
        let wrong_class_blob = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            [0x66; 32],
        );
        let killed_with_manifest = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Killed,
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 137,
            exited_at_unix_ms: 210,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let moved_with_data_class = ExitRecord {
            reason: ExitReason::Moved,
            exit_code: 0,
            exited_at_unix_ms: 211,
            ..killed_with_manifest
        };

        let expected_killed_err = unbatched
            .append_exit_with_result(LeaderTerm(1), killed_with_manifest, Some(valid_manifest))
            .expect_err("unbatched Killed+manifest must fail");
        let expected_data_err = unbatched
            .append_exit_with_result(LeaderTerm(1), moved_with_data_class, Some(wrong_class_blob))
            .expect_err("unbatched Moved+DataClass must fail");

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                enter_hook.wait();
                release_hook.wait();
            }
            Ok(())
        })));

        let leader_log = shared.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(10), 200)
                .expect("leader create")
        });
        enter.wait();

        let killed_log = shared.clone();
        let killed_handle = std::thread::spawn(move || {
            killed_log.append_exit_with_result(
                LeaderTerm(1),
                killed_with_manifest,
                Some(valid_manifest),
            )
        });
        shared.wait_for_queued_writes(1);

        let data_log = shared.clone();
        let data_handle = std::thread::spawn(move || {
            data_log.append_exit_with_result(
                LeaderTerm(1),
                moved_with_data_class,
                Some(wrong_class_blob),
            )
        });
        shared.wait_for_queued_writes(2);

        let create_log = shared.clone();
        let create_handle = std::thread::spawn(move || {
            create_log.append_create(Some(LeaderTerm(1)), make_create(20), 212)
        });
        shared.wait_for_queued_writes(3);

        release.wait();

        let _ = leader.join().expect("leader join");
        let killed_res = killed_handle.join().expect("killed join");
        let data_res = data_handle.join().expect("data join");
        let create_res = create_handle.join().expect("create join");

        assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
        let killed_err = killed_res.expect_err("batched Killed+manifest must fail");
        assert_eq!(killed_err.to_string(), expected_killed_err.to_string());
        assert!(matches!(
            killed_err,
            LogError::UnexpectedExitResult {
                job_id: j,
                kind: JobKind::Sandbox,
                reason: ExitReason::Killed,
            } if j == job_id
        ));

        let data_err = data_res.expect_err("batched Moved+DataClass must fail");
        assert_eq!(data_err.to_string(), expected_data_err.to_string());
        assert!(matches!(
            data_err,
            LogError::Wire(WireError::InvalidField(
                "exit.result must be a sha256 index blob"
            ))
        ));

        let created = create_res.expect("valid create in same batch must succeed");
        assert!(!created.deduplicated);
        assert_eq!(created.log_index, 4);
        assert_eq!(shared.ping(), (0, LeaderTerm(1), 4));

        let q = shared.query_job(job_id);
        assert_eq!(q.state, JobState::Placed);
        assert_eq!(q.placement, Some(placement));
        assert!(q.exit.is_none());
        assert!(q.last_snapshot.is_none());
        assert!(!shared.manifest_owned(1, &valid_manifest.digest));
        assert!(!shared.manifest_owned(1, &wrong_class_blob.digest));

        drop(shared);
        assert_eq!(
            count_wal_exit_records(&dir),
            0,
            "refused exits must not write any exit record to the WAL"
        );
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
        assert_eq!(reopened.ping(), (0, LeaderTerm(1), 4));
        assert_eq!(reopened.query_job(job_id).state, JobState::Placed);
        assert!(reopened.query_job(job_id).exit.is_none());
        assert!(reopened.query_job(job_id).last_snapshot.is_none());
        assert!(!reopened.manifest_owned(1, &valid_manifest.digest));
        assert!(!reopened.manifest_owned(1, &wrong_class_blob.digest));
        assert!(reopened.query_job(created.job_id).found);
    }

    fn run_stop_manifest_post_wal_panic_case(
        label: &str,
        panic_between_write_and_sync: bool,
        apply_hook: Option<BatchApplyHook>,
    ) {
        let dir = TempWalDir::new(label);
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let job_id = shared
            .append_create(Some(LeaderTerm(1)), make_create(1), 100)
            .expect("seed create")
            .job_id;
        shared
            .append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
            )
            .expect("seed placement");

        let m2_digest = [0x77; 32];
        let m2 = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            m2_digest,
        );
        let moved_exit = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Moved,
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 210,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            match sync_calls_hook.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    enter_hook.wait();
                    release_hook.wait();
                    Ok(())
                }
                1 if panic_between_write_and_sync => {
                    panic!("injected panic between WAL write and sync on stop exit");
                }
                _ => Ok(()),
            }
        })));
        shared.set_batch_apply_hook(apply_hook);

        let leader_log = shared.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(10), 200)
                .expect("leader create")
        });
        enter.wait();

        let exit_log = shared.clone();
        let exit_handle = std::thread::spawn(move || {
            exit_log.append_exit_with_result(LeaderTerm(1), moved_exit, Some(m2))
        });
        shared.wait_for_queued_writes(1);

        let create_log = shared.clone();
        let create_handle = std::thread::spawn(move || {
            create_log.append_create(Some(LeaderTerm(1)), make_create(21), 211)
        });
        shared.wait_for_queued_writes(2);
        let pending = shared.submit_exit(LeaderTerm(1), moved_exit, Some(m2));
        drop(shared.submit_exit(LeaderTerm(1), moved_exit, Some(m2)));

        release.wait();

        let _ = leader.join().expect("leader join");
        let res_exit = exit_handle.join();
        let res_create = create_handle.join();
        match (res_exit, res_create) {
            (Err(_), Ok(follower)) => {
                assert!(
                    matches!(follower, Err(LogError::Io(_))),
                    "follower create must receive Io error, got {follower:?}"
                );
            }
            (Ok(follower), Err(_)) => {
                assert!(
                    matches!(follower, Err(LogError::Io(_))),
                    "follower exit must receive Io error, got {follower:?}"
                );
            }
            (Ok(a), Ok(b)) => panic!("expected batch #2 leader to panic, got {a:?} and {b:?}"),
            (Err(_), Err(_)) => panic!("expected follower not to panic"),
        }
        assert!(matches!(pending.wait(), Err(LogError::Io(_))));
        assert_eq!(shared.completed_len(), 0);
        assert!(shared.lock_coord().abandoned.is_empty());

        // WAL must be poisoned for subsequent group-commit and solo writes.
        let post_create = shared.append_create(Some(LeaderTerm(1)), make_create(99), 300);
        let post_exit = shared.append_exit_with_result(LeaderTerm(1), moved_exit, Some(m2));
        let post_owner = shared.record_manifest_owner(job_id, [0x88; 32], 1);
        assert_poisoned_io(&post_create, "append_create after stop-exit panic");
        assert_poisoned_io(&post_exit, "append_exit after stop-exit panic");
        assert_poisoned_io(&post_owner, "record_manifest_owner after stop-exit panic");

        drop(shared);
        let reopened = SharedShardLog::new(
            ShardLog::open(&dir.0, 0, LeaderTerm(1))
                .expect("reopen after poisoned stop-exit panic must succeed"),
        );

        let q = reopened.query_job(job_id);
        let owned = reopened.manifest_owned(1, &m2_digest);
        let has_exit = q.state == JobState::Exited && q.exit == Some(moved_exit);
        let has_snap = q.last_snapshot == Some(m2_digest) && q.last_snapshot_incarnation == 1;
        assert!(
            (has_exit && has_snap && owned) || (!has_exit && !has_snap && !owned),
            "reopen must show owner, last_snapshot, and exit all together or none: \
             has_exit={has_exit}, has_snap={has_snap}, owned={owned}, q={q:?}"
        );
        // Because the panic happened after wal.append_batch wrote the complete CRC-valid
        // batch, reopen recovers the exit, last_snapshot, and ownership atomically together.
        assert!(has_exit && has_snap && owned);
        assert_eq!(q.result, None);
        assert!(reopened.query_job(JobId::new(0, 3)).found);
        assert!(!reopened.manifest_owned(1, &[0x88; 32]));
        assert!(!reopened.query_job(JobId::new(0, 4)).found);
    }

    #[test]
    fn leader_panic_after_wal_write_with_stop_manifest_exit_poisons_and_reopens_atomically() {
        run_stop_manifest_post_wal_panic_case("panic-stop-write-sync", true, None);

        let before_apply_calls = Arc::new(AtomicUsize::new(0));
        let hook: BatchApplyHook = Arc::new(move |point| {
            if point == ApplyHookPoint::BeforeApply
                && before_apply_calls.fetch_add(1, Ordering::SeqCst) == 1
            {
                panic!("injected panic between WAL sync and Phase 3 apply on stop exit");
            }
        });
        run_stop_manifest_post_wal_panic_case("panic-stop-sync-apply", false, Some(hook));
    }

    fn placed_exit(shared: &SharedShardLog, n: u8) -> ExitRecord {
        let mut req = make_create(n);
        req.kind = JobKind::ImageBuild;
        req.manifest_digest = [0u8; 32];
        req.spec_digest = [0x42; 32];
        let job_id = shared
            .append_create(Some(LeaderTerm(1)), req, 100)
            .expect("seed image build")
            .job_id;
        shared
            .append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
            )
            .expect("seed placement");

        ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Killed,
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: -9,
            exited_at_unix_ms: 210,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        }
    }

    #[test]
    fn deduplicated_exit_in_a_failed_wal_group_returns_io() {
        let dir = TempWalDir::new("dedup-failed-wal");
        let log = SharedShardLog::new(open_durable_shard_log(&dir));
        let rec = placed_exit(&log, 1);
        let first = log.submit_exit(LeaderTerm(1), rec, None);
        let repeat = log.submit_exit(LeaderTerm(1), rec, None);
        log.set_wal_sync_hook(Some(Arc::new(|| {
            Err(io::Error::other("injected sync failure"))
        })));
        assert!(matches!(first.wait(), Err(LogError::Io(_))));
        assert!(matches!(repeat.wait(), Err(LogError::Io(_))));
        assert!(log.query_job(rec.job_id).exit.is_none());
    }

    #[test]
    fn same_batch_repeat_exit_with_unusable_result_deduplicates_without_wal_write() {
        let dir = TempWalDir::new("repeat-exit-unusable-result");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let killed = placed_exit(&shared, 1);
        let job_id = killed.job_id;
        assert!(matches!(
            shared
                .append_exit_with_result(LeaderTerm(1), killed, None)
                .expect("record killed"),
            ExitOutcome::Recorded {
                exit_count: 1,
                log_index: 3,
                ..
            }
        ));

        let wrong_class = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            [0x33; 32],
        );
        let zero_digest = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0u8; 32],
        );
        let repeat_1 = ExitRecord {
            reason: ExitReason::Exited,
            exit_code: 0,
            exited_at_unix_ms: 211,
            ..killed
        };
        let repeat_2 = ExitRecord {
            exited_at_unix_ms: 212,
            ..repeat_1
        };

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                enter_hook.wait();
                release_hook.wait();
            }
            Ok(())
        })));

        let leader_log = shared.clone();
        let leader = std::thread::spawn(move || {
            leader_log
                .append_create(Some(LeaderTerm(1)), make_create(10), 200)
                .expect("leader create")
        });
        enter.wait();

        let r1_log = shared.clone();
        let r1_handle = std::thread::spawn(move || {
            r1_log
                .append_exit_with_result(LeaderTerm(1), repeat_1, Some(wrong_class))
                .expect("staged wrong-class repeat must deduplicate")
        });
        shared.wait_for_queued_writes(1);

        let r2_log = shared.clone();
        let r2_handle = std::thread::spawn(move || {
            r2_log
                .append_exit_with_result(LeaderTerm(1), repeat_2, Some(zero_digest))
                .expect("staged zero-digest repeat must deduplicate")
        });
        shared.wait_for_queued_writes(2);

        let c_log = shared.clone();
        let c_handle = std::thread::spawn(move || {
            c_log
                .append_create(Some(LeaderTerm(1)), make_create(11), 220)
                .expect("batched create")
        });
        shared.wait_for_queued_writes(3);

        release.wait();

        let _ = leader.join().expect("leader join");
        let out_1 = r1_handle.join().expect("r1 join");
        let out_2 = r2_handle.join().expect("r2 join");
        let c_out = c_handle.join().expect("c join");

        assert_eq!(sync_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            out_1,
            ExitOutcome::Deduplicated {
                record: killed,
                exit_count: 1,
            }
        );
        assert_eq!(
            out_2,
            ExitOutcome::Deduplicated {
                record: killed,
                exit_count: 1,
            }
        );
        // Only leader create (4) and batched create (5) advanced log_index.
        assert_eq!(c_out.log_index, 5);
        assert_eq!(shared.ping(), (0, LeaderTerm(1), 5));

        let q = shared.query_job(job_id);
        assert_eq!(q.state, JobState::Exited);
        assert_eq!(q.exit, Some(killed));
        assert_eq!(q.result, None);

        drop(shared);
        assert_eq!(
            count_wal_exit_records(&dir),
            1,
            "staged repeats with unusable results must not write new exit records to the WAL"
        );
        let reopened = SharedShardLog::new(open_durable_shard_log(&dir));
        assert_eq!(reopened.ping(), (0, LeaderTerm(1), 5));
        assert_eq!(reopened.query_job(job_id), q);
    }

    #[test]
    fn format_slow_wal_lines_include_all_fields_and_suppressed() {
        assert_eq!(
            format_slow_wal_batch_line(3, Duration::from_millis(142), 16, 4, 9, 0),
            "rvisor-infra-log: shard 3 slow wal batch: 142 ms (records=16 ops=4 waiting=9)"
        );
        assert_eq!(
            format_slow_wal_batch_line(3, Duration::from_millis(215), 8, 2, 5, 7),
            "rvisor-infra-log: shard 3 slow wal batch: 215 ms (records=8 ops=2 waiting=5 suppressed=7)"
        );
        assert_eq!(
            format_slow_wal_op_line(1, "compact", Duration::from_millis(180), 2, 0),
            "rvisor-infra-log: shard 1 slow wal compact: 180 ms (waiting=2)"
        );
        assert_eq!(
            format_slow_wal_op_line(1, "sync", Duration::from_millis(120), 0, 3),
            "rvisor-infra-log: shard 1 slow wal sync: 120 ms (waiting=0 suppressed=3)"
        );
    }

    #[test]
    fn slow_write_batch_emits_once_with_record_op_and_waiting_counts() {
        let dir = TempWalDir::new("slow-batch");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));
        shared.set_slow_write_bound(Duration::from_secs(60));

        let mut seeded = Vec::new();
        for req_byte in [1u8, 2, 3] {
            seeded.push(
                shared
                    .append_create(Some(LeaderTerm(1)), make_create(req_byte), 100)
                    .expect("seed create")
                    .job_id,
            );
        }

        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_hook = Arc::clone(&lines);
        shared.set_slow_write_bound(Duration::from_millis(5));
        shared.set_slow_write_hook(Some(Arc::new(move |line| {
            lines_hook
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(line);
        })));

        let enter = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let enter_hook = Arc::clone(&enter);
        let release_hook = Arc::clone(&release);
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_hook = Arc::clone(&sync_calls);

        shared.set_wal_sync_hook(Some(Arc::new(move || {
            if sync_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                enter_hook.wait();
                release_hook.wait();
                thread::sleep(Duration::from_millis(15));
            }
            Ok(())
        })));

        let leader_log = shared.clone();
        let placements: Vec<(LeaderTerm, PlacementRecord)> = seeded
            .into_iter()
            .enumerate()
            .map(|(i, job_id)| {
                (
                    LeaderTerm(1),
                    PlacementRecord::assigned(
                        job_id,
                        (i + 1) as u64,
                        Attempt(1),
                        PlacementEpoch(1),
                        1,
                        1,
                        0,
                    ),
                )
            })
            .collect();
        let leader = thread::spawn(move || leader_log.append_placements(placements));

        enter.wait();

        let mut followers = Vec::new();
        for req_byte in [10u8, 11] {
            let log = shared.clone();
            followers.push(thread::spawn(move || {
                log.append_create(Some(LeaderTerm(1)), make_create(req_byte), 200)
                    .expect("follower create")
            }));
        }
        shared.wait_for_queued_writes(2);

        release.wait();

        let placement_results = leader.join().expect("leader join");
        assert_eq!(placement_results.len(), 3);
        for res in placement_results {
            assert!(res.is_ok());
        }
        for h in followers {
            let _ = h.join().expect("follower join");
        }

        let captured = lines.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(captured.len(), 1, "expected exactly one line: {captured:?}");
        let line = &captured[0];
        let rest = line
            .strip_prefix("rvisor-infra-log: shard 0 slow wal batch: ")
            .unwrap_or_else(|| panic!("unexpected line prefix: {line}"));
        let ms_str = rest
            .strip_suffix(" ms (records=3 ops=1 waiting=2)")
            .unwrap_or_else(|| panic!("unexpected line suffix: {line}"));
        let ms: u64 = ms_str
            .parse()
            .unwrap_or_else(|_| panic!("expected integer ms in: {line}"));
        assert!(ms >= 15, "expected ms >= 15, got {ms} in {line}");
    }

    #[test]
    fn slow_solo_write_emits_once_naming_operation() {
        let dir = TempWalDir::new("slow-solo");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));

        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_hook = Arc::clone(&lines);
        shared.set_slow_write_bound(Duration::from_millis(5));
        shared.set_slow_write_hook(Some(Arc::new(move |line| {
            lines_hook
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(line);
        })));
        shared.set_wal_sync_hook(Some(Arc::new(|| {
            thread::sleep(Duration::from_millis(15));
            Ok(())
        })));

        shared
            .advance_leader_term(LeaderTerm(2))
            .expect("advance_leader_term");
        shared.sync().expect("sync");

        let captured = lines.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            captured.len(),
            1,
            "expected one rate-limited line: {captured:?}"
        );
        let line = &captured[0];
        let rest = line
            .strip_prefix("rvisor-infra-log: shard 0 slow wal advance_leader_term: ")
            .unwrap_or_else(|| panic!("unexpected line prefix: {line}"));
        let ms_str = rest
            .strip_suffix(" ms (waiting=0)")
            .unwrap_or_else(|| panic!("unexpected line suffix: {line}"));
        let ms: u64 = ms_str
            .parse()
            .unwrap_or_else(|_| panic!("expected integer ms in: {line}"));
        assert!(ms >= 15, "expected ms >= 15, got {ms} in {line}");
    }

    /// Each of the five writes that take the log alone is timed under its own name. With a
    /// bound of one nanosecond and no rate limit, every one that reaches the WAL prints.
    #[test]
    fn every_solo_write_is_timed_under_its_name() {
        let dir = TempWalDir::new("slow-solo-each");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));
        let job_id = shared
            .append_create(None, make_create(1), 1)
            .expect("create")
            .job_id;

        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_hook = Arc::clone(&lines);
        shared.set_slow_write_bound(Duration::from_nanos(1));
        shared.set_slow_write_interval(Duration::ZERO);
        shared.set_slow_write_hook(Some(Arc::new(move |line| {
            lines_hook
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(line);
        })));

        shared
            .advance_leader_term(LeaderTerm(2))
            .expect("advance_leader_term");
        shared
            .record_manifest_owner(job_id, [0x77; 32], 1)
            .expect("record_manifest_owner");
        assert!(
            shared
                .remove_manifest_owner(1, [0x77; 32])
                .expect("remove_manifest_owner")
        );
        shared.sync().expect("sync");
        shared.compact(1).expect("compact");

        let captured = lines.lock().unwrap_or_else(|p| p.into_inner());
        for op in [
            "advance_leader_term",
            "record_manifest_owner",
            "remove_manifest_owner",
            "sync",
            "compact",
        ] {
            let prefix = format!("rvisor-infra-log: shard 0 slow wal {op}: ");
            assert!(
                captured.iter().any(|line| line.starts_with(&prefix)),
                "no line for {op}: {captured:?}"
            );
        }
    }

    #[test]
    fn diagnostic_sink_receives_slow_wal_writes_and_wal_poison_notices() {
        let dir = TempWalDir::new("diagnostic-sink-2348");
        let shared = SharedShardLog::new(open_durable_shard_log(&dir));
        assert!(!shared.has_diagnostic_sink());

        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_sink = Arc::clone(&lines);
        shared.set_diagnostic_sink(Some(Arc::new(move |line: &str| {
            lines_sink
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(line.to_owned());
        })));
        assert!(shared.has_diagnostic_sink());

        shared.set_slow_write_bound(Duration::from_nanos(1));
        shared.set_slow_write_interval(Duration::ZERO);

        shared
            .append_create(None, make_create(1), 1)
            .expect("group-commit create");
        shared
            .advance_leader_term(LeaderTerm(2))
            .expect("solo term advance");

        // Trigger a WAL poison via a writer panic inside WAL sync.
        shared.set_wal_sync_hook(Some(Arc::new(|| {
            panic!("injected sync panic for diagnostic sink test");
        })));
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = shared.append_create(Some(LeaderTerm(2)), make_create(2), 2);
        }));
        assert!(panic_res.is_err(), "expected injected sync panic");

        let captured = lines.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            captured
                .iter()
                .any(|l| l.starts_with("rvisor-infra-log: shard 0 slow wal batch: ")),
            "expected slow wal batch line in diagnostic sink: {captured:?}"
        );
        assert!(
            captured
                .iter()
                .any(|l| l.starts_with("rvisor-infra-log: shard 0 slow wal advance_leader_term: ")),
            "expected slow wal solo line in diagnostic sink: {captured:?}"
        );
        assert!(
            captured
                .iter()
                .any(|l| l.starts_with("rvisor-infra-log: shard 0 WAL poisoned (")),
            "expected WAL poison notice in diagnostic sink: {captured:?}"
        );

        shared.set_diagnostic_sink(None);
        assert!(!shared.has_diagnostic_sink());
    }
}

#[cfg(test)]
mod replicated_service_tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_protocol::{
        AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
        HashAlgorithm, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
        PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
    };

    use super::*;
    use crate::raft::{ClusterConfig, NodeId, RaftConfig, ReplicatedShardLog, WalDurability};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-log-repl-svc-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_create(seed: u8) -> JobCreateRequest {
        let mut req_id = [0u8; 16];
        req_id[0] = seed;
        req_id[15] = seed.wrapping_mul(17).wrapping_add(3);
        JobCreateRequest {
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 42,
            request_id: req_id,
            manifest_digest: [0x11; 32],
            spec_digest: [0x22; 32],
            cpu_millis: 500,
            memory_mib: 256,
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            deadline_unix_ms: 1_900_000_000_000,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                PreemptionOutcome::Stop,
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

    struct TestCluster {
        _dir: TempDir,
        nodes: Vec<Arc<ReplicatedShardLog>>,
        servers: Vec<LogServer>,
        rpc_addrs: Vec<SocketAddr>,
    }

    impl TestCluster {
        fn start(label: &str, op_timeout: Duration) -> Self {
            let dir = TempDir::new(label);
            let mut bound_raft = Vec::with_capacity(3);
            let mut peers = Vec::with_capacity(3);
            for i in 0..3u64 {
                let id = i + 1;
                let b = ReplicatedShardLog::bind_ephemeral().expect("bind raft ephemeral");
                peers.push((id, b.addr));
                bound_raft.push(b);
            }
            let initial_cluster = ClusterConfig::voters_only(peers);

            // Reserve 3 distinct loopback RPC addresses first so peer_rpc_addrs is populated.
            let rpc_listeners: Vec<TcpListener> = (0..3)
                .map(|_| TcpListener::bind("127.0.0.1:0").expect("bind rpc probe"))
                .collect();
            let rpc_addrs: Vec<SocketAddr> = rpc_listeners
                .iter()
                .map(|l| l.local_addr().expect("local_addr"))
                .collect();
            drop(rpc_listeners);

            let mut peer_rpc_addrs: HashMap<NodeId, SocketAddr> = HashMap::new();
            for (i, addr) in rpc_addrs.iter().enumerate() {
                peer_rpc_addrs.insert((i as u64) + 1, *addr);
            }

            let mut nodes = Vec::with_capacity(3);
            let mut servers = Vec::with_capacity(3);
            for (i, b) in bound_raft.into_iter().enumerate() {
                let id = (i as u64) + 1;
                let mut cfg = RaftConfig::new(
                    id,
                    initial_cluster.clone(),
                    WalDurability::WriteOnly,
                    Some(dir.0.join(format!("node-{id}"))),
                );
                cfg.default_timeout = op_timeout;
                let node = Arc::new(
                    ReplicatedShardLog::spawn(3, cfg, Some(b)).expect("spawn replicated shard"),
                );
                let server = LogServer::bind_replicated(
                    rpc_addrs[i],
                    Arc::clone(&node),
                    peer_rpc_addrs.clone(),
                )
                .expect("bind replicated log server");
                nodes.push(node);
                servers.push(server);
            }

            Self {
                _dir: dir,
                nodes,
                servers,
                rpc_addrs,
            }
        }

        fn wait_leader(&self, timeout: Duration) -> usize {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if let Some(idx) = self.nodes.iter().position(|n| n.is_leader()) {
                    // Wait until at least one follower also learns the leader_id for hint checks.
                    let leader_id = (idx as u64) + 1;
                    let follower_knows = self
                        .nodes
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| *i != idx)
                        .all(|(_, n)| n.leader_id() == Some(leader_id));
                    if follower_knows {
                        return idx;
                    }
                }
                thread::sleep(Duration::from_millis(15));
            }
            panic!("timed out waiting for Raft leader election");
        }
    }

    impl Drop for TestCluster {
        fn drop(&mut self) {
            self.servers.clear();
            for n in &self.nodes {
                n.shutdown();
            }
        }
    }

    #[test]
    fn replicated_follower_rejects_all_linearizable_read_rpcs_with_not_leader() {
        let cluster = TestCluster::start("follower-reads", Duration::from_secs(2));
        let leader_idx = cluster.wait_leader(Duration::from_secs(5));
        let follower_idx = (leader_idx + 1) % 3;

        let mut leader_client =
            LogClient::connect(cluster.rpc_addrs[leader_idx], Duration::from_secs(2))
                .expect("connect leader");
        let created = leader_client
            .append_create(None, make_create(1), 1_700_000_000_000)
            .expect("append_create rpc")
            .expect("append_create committed");
        let manifest = [0xAB; 32];
        leader_client
            .record_manifest_owner(created.job_id, manifest, 0)
            .expect("record_manifest_owner rpc")
            .expect("record_manifest_owner committed");

        // Confirm the leader sees the job, live roots, and manifest ownership.
        assert!(
            leader_client
                .query_job(created.job_id)
                .expect("leader query_job")
                .found
        );
        assert_eq!(
            leader_client.list_jobs().expect("leader list_jobs").len(),
            1
        );
        assert!(
            !leader_client
                .live_job_roots()
                .expect("leader live_job_roots")
                .is_empty()
        );
        assert!(
            leader_client
                .manifest_owned(42, manifest)
                .expect("leader manifest_owned")
        );

        // Wait until the follower has applied the committed entries locally so any
        // accidental fallback to local `query_state` would return stale `Ok(...)` data!
        let leader_applied = cluster.nodes[leader_idx].applied_index();
        let deadline = Instant::now() + Duration::from_secs(3);
        while cluster.nodes[follower_idx].applied_index() < leader_applied
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            cluster.nodes[follower_idx].applied_index() >= leader_applied,
            "follower must have applied committed entries before testing follower read rejection"
        );

        let expected_hint = format!("leader_rpc={}", cluster.rpc_addrs[leader_idx]);
        let mut follower_client =
            LogClient::connect(cluster.rpc_addrs[follower_idx], Duration::from_secs(2))
                .expect("connect follower");

        let assert_not_leader = |op: &str, res: Result<(), RpcError>| {
            let err = res
                .expect_err(&format!(
                    "{op} on follower must return Err(NotLeader), never Ok(...)"
                ))
                .to_string();
            assert!(
                err.contains("not leader"),
                "{op} error must mention not leader, got: {err}"
            );
            assert!(
                err.contains(&expected_hint),
                "{op} error must contain {expected_hint}, got: {err}"
            );
        };

        assert_not_leader(
            "query_job",
            follower_client.query_job(created.job_id).map(|_| ()),
        );
        assert_not_leader("list_jobs", follower_client.list_jobs().map(|_| ()));
        assert_not_leader(
            "live_job_roots",
            follower_client.live_job_roots().map(|_| ()),
        );
        assert_not_leader(
            "manifest_owned",
            follower_client.manifest_owned(42, manifest).map(|_| ()),
        );
        assert_not_leader(
            "poll_pending_creates",
            follower_client.poll_pending_creates(0, 50).map(|_| ()),
        );
        assert_not_leader(
            "wait_ready",
            follower_client.wait_ready(created.job_id, 50).map(|_| ()),
        );
    }

    #[test]
    fn replicated_stopped_and_partitioned_nodes_never_swallow_read_errors() {
        let cluster = TestCluster::start("stopped-partitioned", Duration::from_millis(350));
        let leader_idx = cluster.wait_leader(Duration::from_secs(5));
        let follower_idx = (leader_idx + 1) % 3;

        let mut leader_client =
            LogClient::connect(cluster.rpc_addrs[leader_idx], Duration::from_secs(3))
                .expect("connect leader");
        let created = leader_client
            .append_create(None, make_create(2), 1_700_000_000_000)
            .expect("append_create rpc")
            .expect("append_create committed");
        let manifest = [0xCD; 32];
        leader_client
            .record_manifest_owner(created.job_id, manifest, 0)
            .expect("record_manifest_owner rpc")
            .expect("record_manifest_owner committed");

        // 1. Partition the leader from the quorum: linearizable reads must fail with an
        //    error rather than returning `found: false` or empty `LiveJobRoots`!
        cluster.nodes[leader_idx].set_partitioned(true);
        assert!(
            leader_client.query_job(created.job_id).is_err(),
            "partitioned leader must fail query_job instead of returning found: false"
        );
        assert!(
            leader_client.list_jobs().is_err(),
            "partitioned leader must fail list_jobs instead of returning empty vec"
        );
        assert!(
            leader_client.live_job_roots().is_err(),
            "partitioned leader must fail live_job_roots instead of returning empty vec"
        );
        assert!(
            leader_client.manifest_owned(42, manifest).is_err(),
            "partitioned leader must fail manifest_owned instead of returning false"
        );
        assert!(
            leader_client.poll_pending_creates(0, 0).is_err(),
            "partitioned leader must fail poll_pending_creates instead of returning empty batch"
        );
        assert!(
            leader_client.wait_ready(created.job_id, 0).is_err(),
            "partitioned leader must fail wait_ready instead of returning found: false"
        );

        // 2. Shut down the follower's Raft node while its RPC server is still bound:
        //    every read RPC must return Err(NodeStopped) instead of a fabricated empty reply!
        cluster.nodes[follower_idx].shutdown();
        let mut stopped_client =
            LogClient::connect(cluster.rpc_addrs[follower_idx], Duration::from_secs(2))
                .expect("connect stopped node rpc");
        for (op, res) in [
            (
                "query_job",
                stopped_client.query_job(created.job_id).map(|_| ()),
            ),
            ("list_jobs", stopped_client.list_jobs().map(|_| ())),
            (
                "live_job_roots",
                stopped_client.live_job_roots().map(|_| ()),
            ),
            (
                "manifest_owned",
                stopped_client.manifest_owned(42, manifest).map(|_| ()),
            ),
            (
                "poll_pending_creates",
                stopped_client.poll_pending_creates(0, 0).map(|_| ()),
            ),
            (
                "wait_ready",
                stopped_client.wait_ready(created.job_id, 0).map(|_| ()),
            ),
        ] {
            let err = res
                .expect_err(&format!(
                    "{op} on stopped node must return an error, never a fabricated empty reply"
                ))
                .to_string();
            assert!(
                err.contains("stopped") || err.contains("not leader"),
                "{op} on stopped node returned unexpected error: {err}"
            );
        }
    }

    #[test]
    fn replicated_wait_ready_returns_error_when_leadership_lost() {
        let cluster = TestCluster::start("wait-ready-loss", Duration::from_millis(300));
        let leader_idx = cluster.wait_leader(Duration::from_secs(5));

        let mut leader_client =
            LogClient::connect(cluster.rpc_addrs[leader_idx], Duration::from_secs(2))
                .expect("connect leader");
        let created = leader_client
            .append_create(None, make_create(3), 1_700_000_000_000)
            .expect("append_create rpc")
            .expect("append_create committed");
        drop(leader_client);

        let leader_addr = cluster.rpc_addrs[leader_idx];
        let job_id = created.job_id;
        let waiter = thread::spawn(move || {
            let mut client =
                LogClient::connect(leader_addr, Duration::from_secs(3)).expect("connect waiter");
            client.wait_ready(job_id, 5_000)
        });

        // Give the waiter a moment to enter the WaitReady poll loop, then shut down the leader.
        thread::sleep(Duration::from_millis(80));
        cluster.nodes[leader_idx].shutdown();

        let res = waiter.join().expect("waiter thread panicked");
        assert!(
            res.is_err(),
            "wait_ready must return Err when leadership/node is lost while waiting, got: {res:?}"
        );
    }

    #[test]
    fn replicated_expected_term_fencing_rejects_stale_writes() {
        let cluster = TestCluster::start("expected-term", Duration::from_secs(2));
        let leader_idx = cluster.wait_leader(Duration::from_secs(5));

        let mut leader_client =
            LogClient::connect(cluster.rpc_addrs[leader_idx], Duration::from_secs(2))
                .expect("connect leader");
        let (_, current_term, _) = leader_client.ping().expect("ping leader");
        let stale_term = LeaderTerm(current_term.0 + 99);

        let create_err = leader_client
            .append_create(Some(stale_term), make_create(4), 1_700_000_000_000)
            .expect("append_create rpc")
            .expect_err("stale leader_term on append_create must be rejected");
        assert!(
            create_err.contains("stale leader term"),
            "unexpected create error: {create_err}"
        );

        let created = leader_client
            .append_create(Some(current_term), make_create(4), 1_700_000_000_000)
            .expect("append_create rpc")
            .expect("append_create with current term must commit");

        let placement = PlacementRecord::assigned(
            created.job_id,
            1,
            Attempt(1),
            PlacementEpoch(1),
            1,
            1,
            1_000,
        );
        let placement_err = leader_client
            .append_placement(stale_term, placement)
            .expect("append_placement rpc")
            .expect_err("stale leader_term on append_placement must be rejected");
        assert!(
            placement_err.contains("stale leader term"),
            "unexpected placement error: {placement_err}"
        );

        let exit = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: created.job_id,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            exit_code: 0,
            reason: ExitReason::Exited,
            exited_at_unix_ms: 1_700_000_001_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let exit_err = leader_client
            .append_exit(stale_term, exit)
            .expect("append_exit rpc")
            .expect_err("stale leader_term on append_exit must be rejected");
        assert!(
            exit_err.contains("stale leader term"),
            "unexpected exit error: {exit_err}"
        );
    }
}
