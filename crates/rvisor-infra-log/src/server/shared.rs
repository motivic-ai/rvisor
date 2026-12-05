use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, BlobId, Digest, ExitReason, ExitRecord, GpuClass, GroupFateSharing, JobCreateRequest,
    JobGroupSpec, JobId, LeaderTerm, PlacementEpoch, PlacementKind, PlacementRecord, ShardId,
    WorkerId,
};

use super::SLOW_WAL_WRITE_BOUND;
use crate::error::LogError;
use crate::log::{
    CompactionStats, CreateOutcome, ExitOutcome, JobGroupState, PlacementOutcome, ShardLog,
    StagedBatch,
};
use crate::rpc::WorkerSummary;
use crate::util::{FastBuildHasher, SlowWriteGate};
#[cfg(test)]
use crate::wal::SyncHook;
use crate::wal::{WalPayload, WalStorage};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ReadinessEntry {
    pub(super) attempt: Attempt,
    pub(super) epoch: PlacementEpoch,
    pub(super) ready: bool,
    pub(super) control_endpoint: String,
    pub(super) error_code: i32,
    pub(super) error_message: String,
}

pub(super) struct LogState {
    pub(super) log: ShardLog,
    pub(super) readiness: HashMap<u64, ReadinessEntry, FastBuildHasher>,
    pub(super) workers: HashMap<WorkerId, WorkerSummary, FastBuildHasher>,
    pub(super) job_gpu_classes: HashMap<u64, GpuClass, FastBuildHasher>,
    pub(super) snapshot_gpu_classes: HashMap<Digest, GpuClass, FastBuildHasher>,
    pub(super) shutdown: bool,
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

pub(super) struct WriteCoord {
    leader_active: bool,
    next_id: u64,
    queue: Vec<(u64, WriteOp)>,
    pub(super) abandoned: HashSet<u64, FastBuildHasher>,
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

pub(super) fn format_slow_wal_batch_line(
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

pub(super) fn format_slow_wal_op_line(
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
pub(super) enum ApplyHookPoint {
    BeforeApply,
    AfterRecord,
}

#[cfg(test)]
pub(super) type BatchApplyHook = Arc<dyn Fn(ApplyHookPoint) + Send + Sync>;

#[cfg(test)]
type SlowWriteHook = Arc<dyn Fn(String) + Send + Sync>;

pub(super) struct SharedInner {
    shard_id: ShardId,
    pub(super) state: Mutex<LogState>,
    wal: Mutex<Option<WalStorage>>,
    wal_sync_count: Option<Arc<AtomicU64>>,
    write_coord: Mutex<WriteCoord>,
    write_cv: Condvar,
    pub(super) pending_cv: Condvar,
    pub(super) ready_cv: Condvar,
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

pub(super) struct SoloLeaderGuard<'a> {
    inner: &'a SharedInner,
    wal_touched: bool,
    slow_op: Option<(&'static str, Duration, Instant)>,
}

impl SoloLeaderGuard<'_> {
    pub(super) fn set_wal_touched(&mut self, touched: bool) {
        self.wal_touched = touched;
    }

    pub(super) fn record_if_slow(&mut self, op: &'static str, elapsed: Duration, now: Instant) {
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
    pub(super) inner: Arc<SharedInner>,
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
                    job_gpu_classes: HashMap::with_hasher(FastBuildHasher::new()),
                    snapshot_gpu_classes: HashMap::with_hasher(FastBuildHasher::new()),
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
    pub(super) fn set_batch_apply_hook(&self, hook: Option<BatchApplyHook>) {
        let _solo = self.acquire_solo_write();
        *self
            .inner
            .batch_apply_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = hook;
    }

    #[cfg(test)]
    pub(super) fn set_slow_write_bound(&self, bound: Duration) {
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
    pub(super) fn set_slow_write_interval(&self, interval: Duration) {
        let _solo = self.acquire_solo_write();
        self.inner
            .write_coord
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .slow_gate
            .set_interval(interval);
    }

    #[cfg(test)]
    pub(super) fn set_slow_write_hook(&self, hook: Option<SlowWriteHook>) {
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

    pub(super) fn reset_shutdown(&self) {
        self.lock_state().shutdown = false;
    }

    pub(super) fn lock_state(&self) -> std::sync::MutexGuard<'_, LogState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn lock_wal(&self) -> std::sync::MutexGuard<'_, Option<WalStorage>> {
        self.inner
            .wal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn acquire_solo_write(&self) -> SoloLeaderGuard<'_> {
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

    pub(super) fn lock_coord(&self) -> std::sync::MutexGuard<'_, WriteCoord> {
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

    /// Atomically commit all `N` placements for a `JobGroup` gang (`#2901`).
    ///
    /// Pre-validates leader term and every member record before touching WAL or in-memory
    /// state; if any member fails validation or WAL append fails, zero jobs are placed.
    pub fn append_gang_placement(
        &self,
        leader_term: LeaderTerm,
        group_id: u64,
        placements: &[PlacementRecord],
    ) -> Result<Vec<PlacementOutcome>, LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_ref() {
            wal.check_poisoned()?;
        }
        let wal_records =
            self.lock_state()
                .log
                .prepare_gang_placement(leader_term, group_id, placements)?;

        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let start = Instant::now();
            let res = wal.append_batch(&wal_records);
            let now = Instant::now();
            solo.record_if_slow(
                "append_gang_placement",
                now.saturating_duration_since(start),
                now,
            );
            if let Err(err) = res {
                solo.set_wal_touched(false);
                return Err(err);
            }
        }

        let outcomes = {
            let mut guard = self.lock_state();
            let outcomes = guard.log.apply_gang_placement_committed(&wal_records);
            for outcome in &outcomes {
                let rec = outcome.record;
                let stale_readiness = guard
                    .readiness
                    .get(&rec.job_id.sequence)
                    .is_some_and(|r| r.attempt != rec.attempt || r.epoch != rec.epoch);
                if stale_readiness {
                    guard.readiness.remove(&rec.job_id.sequence);
                }
            }
            outcomes
        };
        solo.set_wal_touched(false);
        self.inner.ready_cv.notify_all();
        Ok(outcomes)
    }

    /// Durably record the baked Vivid CPU generation tag and fail-closed `machine_view_digest`
    /// captured for a Vivid snapshot manifest (`#2156`).
    pub fn record_snapshot_vivid_view(
        &self,
        manifest: Digest,
        view: super::VividSnapshotView,
    ) -> Result<(), LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_ref() {
            wal.check_poisoned()?;
        }
        let wal_record = self
            .lock_state()
            .log
            .prepare_record_snapshot_vivid_view(manifest, view)?;

        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let start = Instant::now();
            let res = wal.append(&wal_record);
            let now = Instant::now();
            solo.record_if_slow(
                "record_snapshot_vivid_view",
                now.saturating_duration_since(start),
                now,
            );
            if let Err(err) = res {
                solo.set_wal_touched(false);
                return Err(err);
            }
        }

        let crate::wal::WalPayload::RecordSnapshotVividView {
            manifest,
            cpu_tag,
            machine_view_digest,
        } = wal_record.payload
        else {
            unreachable!()
        };
        self.lock_state()
            .log
            .apply_record_snapshot_vivid_view_committed(
                wal_record.log_index,
                manifest,
                super::VividSnapshotView {
                    cpu_tag,
                    machine_view_digest,
                },
            );
        solo.set_wal_touched(false);
        Ok(())
    }

    /// Durably register a `JobGroup` and its ordered member `JobId`s on this shard.
    pub fn register_group(
        &self,
        spec: JobGroupSpec,
        member_job_ids: Vec<JobId>,
    ) -> Result<(), LogError> {
        self.register_group_at(spec, member_job_ids, 0)
    }

    /// Durably register a `JobGroup` with an explicit `created_unix_ms` timestamp.
    pub fn register_group_at(
        &self,
        spec: JobGroupSpec,
        member_job_ids: Vec<JobId>,
        created_unix_ms: u64,
    ) -> Result<(), LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_ref() {
            wal.check_poisoned()?;
        }
        let wal_record =
            self.lock_state()
                .log
                .prepare_register_group(spec, member_job_ids, created_unix_ms)?;

        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let start = Instant::now();
            let res = wal.append(&wal_record);
            let now = Instant::now();
            solo.record_if_slow("register_group", now.saturating_duration_since(start), now);
            if let Err(err) = res {
                solo.set_wal_touched(false);
                return Err(err);
            }
        }

        let crate::wal::WalPayload::RegisterGroup {
            spec,
            member_job_ids,
            created_unix_ms,
        } = wal_record.payload
        else {
            unreachable!()
        };
        let res = self.lock_state().log.apply_register_group_committed(
            wal_record.log_index,
            spec,
            member_job_ids,
            created_unix_ms,
        );
        solo.set_wal_touched(false);
        res
    }

    /// Durably remove a registered `JobGroup`. Returns `true` if the group existed.
    pub fn remove_group(&self, group_id: u64) -> Result<bool, LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_ref() {
            wal.check_poisoned()?;
        }
        let Some(wal_record) = self.lock_state().log.prepare_remove_group(group_id)? else {
            return Ok(false);
        };

        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let start = Instant::now();
            let res = wal.append(&wal_record);
            let now = Instant::now();
            solo.record_if_slow("remove_group", now.saturating_duration_since(start), now);
            if let Err(err) = res {
                solo.set_wal_touched(false);
                return Err(err);
            }
        }

        let removed = self
            .lock_state()
            .log
            .apply_remove_group_committed(wal_record.log_index, group_id);
        solo.set_wal_touched(false);
        Ok(removed)
    }

    /// List registered `JobGroup`s, optionally filtered by `tenant_id`.
    pub fn list_groups(&self, tenant_id: Option<rvisor_protocol::ProjectId>) -> Vec<JobGroupState> {
        self.lock_state().log.list_groups(tenant_id)
    }

    /// Return `(group_id, rank)` if `job_id` belongs to a registered `JobGroup`.
    pub fn group_of_job(&self, job_id: JobId) -> Option<(u64, u16)> {
        self.lock_state().log.group_of_job(job_id)
    }

    /// Return the current materialized state of `group_id` and its members.
    pub fn group_members(&self, group_id: u64) -> Option<JobGroupState> {
        self.lock_state().log.group_members(group_id)
    }

    /// Determine whether `job_id` exiting with `reason` triggers group fate-sharing.
    pub fn peers_to_act_on_exit(
        &self,
        job_id: JobId,
        reason: ExitReason,
    ) -> Option<(GroupFateSharing, Vec<JobId>)> {
        self.lock_state().log.peers_to_act_on_exit(job_id, reason)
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
}
