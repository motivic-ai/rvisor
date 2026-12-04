use super::*;

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum SyncSendOutcome {
    /// All batches for this object succeeded over the link.
    Ok,
    /// Failed after testing the link with a connectivity error (`Io`/`Timeout`/`Draining`).
    ConnectivityFailed,
    /// Failed after testing the link with a non-connectivity peer error (or after an earlier batch
    /// already tested the link).
    PeerError,
    /// Failed locally before reaching the peer (e.g. single entry exceeds max frame size).
    LocalFailed,
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum ApplySlotStatus {
    Waiting,
    Ready,
    Failed,
    /// The writer was answered `Timeout` and has gone; the log still tracks the entry.
    Parked,
}

/// A write whose wait for its commit ran out while its entry was still in the log. It keeps its
/// place and its closure: if the entry commits after all, the closure runs in its turn, and the
/// object does not fall behind the log (#1991).
struct ParkedWrite {
    log: Arc<dyn DataLog>,
    sync_tok: u64,
    applied_index: Arc<Mutex<u64>>,
}

impl ParkedWrite {
    /// Ask the log once more. A commit moves the service's applied index as an acknowledged
    /// write would, so a later sync from the log does not apply the entry again.
    fn poll(&self) -> UnresolvedSync {
        let outcome = self.log.poll_unresolved(self.sync_tok);
        if let UnresolvedSync::Committed(index) = outcome {
            let mut applied = self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
            if index > *applied {
                *applied = index;
            }
        }
        outcome
    }
}

impl Drop for ParkedWrite {
    fn drop(&mut self) {
        self.log.forget_unresolved(self.sync_tok);
    }
}

pub(super) struct PendingApplySlot {
    pub(super) order_key: u64,
    pub(super) sync_tok: u64,
    generation: u64,
    pub(super) status: ApplySlotStatus,
    apply: Option<Box<dyn FnOnce() + Send>>,
    parked: Option<ParkedWrite>,
}

pub(super) struct ApplyQueueInner {
    stopping: bool,
    discarded: bool,
    next_order_key: u64,
    pub(super) slots: VecDeque<PendingApplySlot>,
    pub(super) waiters: usize,
    /// Listed in the service's `ApplyQueues` for as long as a slot is parked.
    watched: bool,
}

pub(super) fn apply_or_abort<R>(target: impl FnOnce() -> String, apply: impl FnOnce() -> R) -> R {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(apply)).unwrap_or_else(|_| {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr().lock(),
            "durable apply panicked for {}",
            target()
        );
        std::process::abort()
    })
}

const APPLY_STARTED: u64 = 1 << 32;

/// Per-object ordered post-sync apply queue enabling local WAL group-commit and Raft pipelining
/// across concurrent threads on the SAME object while strictly guaranteeing:
/// 1. In-memory state is NEVER mutated before commit/fdatasync succeeds, AND
/// 2. Concurrent durable mutations apply to memory in EXACT log submission order!
pub(super) struct DurableApplyQueue {
    pub(super) registry: Weak<ApplyQueues>,
    pub(super) inner: Mutex<ApplyQueueInner>,
    pending_count: AtomicUsize,
    /// Durable applies on this object: the number running in the low half, the number ever
    /// started above it. Not decremented on unwind so an aborting apply stays visible to
    /// exporters until `apply_or_abort` aborts the process.
    apply_state: AtomicU64,
    object_id: u64,
    /// A slot was refused before append and slots made under its generation may remain.
    pub(super) refused: AtomicBool,
    cv: Condvar,
}

impl DurableApplyQueue {
    pub(super) fn new(registry: &Arc<ApplyQueues>, object_id: u64) -> Arc<Self> {
        Arc::new(Self {
            registry: Arc::downgrade(registry),
            inner: Mutex::new(ApplyQueueInner {
                stopping: false,
                discarded: false,
                next_order_key: 1,
                slots: VecDeque::new(),
                waiters: 0,
                watched: false,
            }),
            pending_count: AtomicUsize::new(0),
            apply_state: AtomicU64::new(0),
            object_id,
            refused: AtomicBool::new(false),
            cv: Condvar::new(),
        })
    }

    #[inline]
    pub(super) fn pending_count(&self) -> usize {
        self.pending_count.load(Ordering::Acquire)
    }

    /// `None` while a durable apply on this object is in flight or unwinding. An export is whole
    /// if it reads the same mark before and after reading this object's state.
    #[inline]
    pub(super) fn apply_mark(&self) -> Option<u64> {
        let mark = self.apply_state.load(Ordering::Acquire);
        mark.is_multiple_of(APPLY_STARTED).then_some(mark)
    }

    #[inline]
    fn apply_started(&self) {
        self.apply_state
            .fetch_add(APPLY_STARTED | 1, Ordering::AcqRel);
    }

    #[inline]
    fn apply_finished(&self) {
        self.apply_state.fetch_sub(1, Ordering::AcqRel);
    }

    pub(super) fn last_order_key(&self) -> Option<u64> {
        if self.pending_count() == 0 {
            return None;
        }
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.slots.back().map(|s| s.order_key)
    }

    pub(super) fn apply<R>(&self, f: impl FnOnce() -> R) -> R {
        apply_or_abort(
            || format!("object {}", self.object_id),
            || {
                self.apply_started();
                let res = f();
                // Not a drop guard: an apply that unwinds stays counted until the abort.
                self.apply_finished();
                res
            },
        )
    }

    /// The generation a new slot is made under, and whether it has a predecessor to depend on.
    pub(super) fn submission_generation(&self, log: &dyn DataLog) -> (u64, Option<u64>) {
        if self.pending_count() != 0 {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            // A finished front is always drained before the queue lock is released.
            if let Some(front) = inner.slots.front() {
                return (front.generation, Some(front.generation));
            }
        }
        (log.refusal_generation(), None)
    }

    pub(super) fn enqueue(
        &self,
        sync_tok: u64,
        generation: u64,
        apply: Box<dyn FnOnce() + Send>,
    ) -> Result<u64, DataError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.discarded {
            return Err(DataError::Timeout(
                "service stopped during durable admission".into(),
            ));
        }
        let order_key = guard.next_order_key;
        guard.next_order_key += 1;
        guard.slots.push_back(PendingApplySlot {
            order_key,
            sync_tok,
            generation,
            status: ApplySlotStatus::Waiting,
            apply: Some(apply),
            parked: None,
        });
        self.pending_count.fetch_add(1, Ordering::Release);
        Ok(order_key)
    }

    /// Pop every slot at the front whose outcome is known and apply the committed ones in
    /// order. A missing receipt stops the drain even if another slot already has its receipt.
    fn drain_front(&self, guard: &mut ApplyQueueInner, synced_tok: u64) {
        let mut drained = 0usize;
        while let Some(front) = guard.slots.front_mut() {
            let was_parked = front.status == ApplySlotStatus::Parked;
            let mut parked_index = 0;
            if was_parked {
                let outcome = front
                    .parked
                    .as_ref()
                    .map_or(UnresolvedSync::Lost, ParkedWrite::poll);
                front.status = match outcome {
                    UnresolvedSync::Pending => break,
                    UnresolvedSync::Committed(index) => {
                        parked_index = index;
                        ApplySlotStatus::Ready
                    }
                    UnresolvedSync::Lost => {
                        // An abandoned handle may also have been refused before append.
                        self.refused.store(true, Ordering::Release);
                        ApplySlotStatus::Failed
                    }
                };
            }
            let synced = front.sync_tok > 0 && front.sync_tok <= synced_tok;
            if front.status == ApplySlotStatus::Waiting && !synced {
                break;
            }
            let mut item = guard.slots.pop_front().unwrap();
            drained += 1;
            if item.status != ApplySlotStatus::Failed
                && let Some(apply_fn) = item.apply.take()
            {
                let registry = was_parked.then(|| self.registry.upgrade()).flatten();
                if let Some(registry) = &registry {
                    registry.parked_apply_started();
                }
                self.apply(apply_fn);
                // Not a drop guard: an apply that unwinds stays counted until the abort.
                if let Some(registry) = &registry {
                    registry.parked_apply_finished(parked_index);
                }
            }
        }
        if drained > 0 {
            self.pending_count.fetch_sub(drained, Ordering::Release);
            if guard.watched
                && !guard
                    .slots
                    .iter()
                    .any(|slot| slot.status == ApplySlotStatus::Parked)
                && let Some(registry) = self.registry.upgrade()
            {
                registry.remove(self);
                guard.watched = false;
            }
            if guard.waiters > 0 {
                self.cv.notify_all();
            }
        }
    }

    /// Wait for a drain by another thread. Nothing wakes a waiter when a parked write at the
    /// front resolves, so with one there the wait is short and the caller asks again.
    fn wait_for_drain<'a>(
        &self,
        mut guard: MutexGuard<'a, ApplyQueueInner>,
        remaining: Option<Duration>,
    ) -> MutexGuard<'a, ApplyQueueInner> {
        let parked_front = guard
            .slots
            .front()
            .is_some_and(|f| f.status == ApplySlotStatus::Parked);
        guard.waiters += 1;
        let timeout = if parked_front {
            Some(
                remaining
                    .unwrap_or(Duration::MAX)
                    .min(Duration::from_millis(1)),
            )
        } else {
            remaining
        };
        guard = if let Some(timeout) = timeout {
            self.cv
                .wait_timeout(guard, timeout)
                .unwrap_or_else(|e| e.into_inner())
                .0
        } else {
            self.cv.wait(guard).unwrap_or_else(|e| e.into_inner())
        };
        guard.waiters -= 1;
        guard
    }

    /// Leave a write whose wait ran out in its place, with the means to learn its outcome.
    fn park(self: &Arc<Self>, order_key: u64, parked: ParkedWrite, registry: &Arc<ApplyQueues>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.slots.iter_mut().find(|s| s.order_key == order_key) {
            slot.status = ApplySlotStatus::Parked;
            slot.parked = Some(parked);
            self.cv.notify_all();
            if !guard.watched {
                registry.watch(self);
                guard.watched = true;
            }
            self.drain_front(&mut guard, 0);
        }
    }

    pub(super) fn wake_waiters(&self) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.waiters > 0 {
            self.cv.notify_all();
        }
    }

    pub(super) fn stop_waits(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.stopping = true;
        self.cv.notify_all();
    }

    pub(super) fn discard(&self, log: &dyn DataLog) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.stopping = true;
        guard.discarded = true;
        for slot in guard.slots.drain(..) {
            if slot.status == ApplySlotStatus::Waiting && slot.sync_tok != 0 {
                log.forget_unresolved(slot.sync_tok);
            }
        }
        self.pending_count.store(0, Ordering::Release);
        if std::mem::take(&mut guard.watched)
            && let Some(registry) = self.registry.upgrade()
        {
            registry.remove(self);
        }
        self.cv.notify_all();
    }

    /// One-shot monotonic drain for logs with monotonic `sync_tok` (`LocalWalDataLog`):
    /// the first thread woken after `fdatasync` drains ALL front slots whose `sync_tok <= synced_tok`
    /// in exact ascending `order_key` order without waiting for other threads to wake from the OS!
    pub(super) fn drain_synced(&self, my_order_key: u64, synced_tok: u64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.drain_front(&mut guard, synced_tok);
        !guard.slots.iter().any(|s| s.order_key == my_order_key)
    }

    pub(super) fn mark_and_drain_nonblocking(&self, order_key: u64, committed: bool) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.slots.iter_mut().find(|s| s.order_key == order_key) {
            slot.status = if committed {
                ApplySlotStatus::Ready
            } else {
                ApplySlotStatus::Failed
            };
            if !committed {
                slot.apply = None;
                if guard.waiters != 0 {
                    self.cv.notify_all();
                }
            }
        }
        self.drain_front(&mut guard, 0);
        !guard.slots.iter().any(|s| s.order_key == order_key)
    }

    pub(super) fn wait_drained(&self, order_key: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            self.drain_front(&mut guard, 0);
            // Graceful shutdown lets admitted writers deliver their receipts in order. A
            // parked predecessor can outlive shutdown; final discard wakes every waiter.
            if !guard.slots.iter().any(|s| s.order_key == order_key)
                || (guard.stopping
                    && guard
                        .slots
                        .front()
                        .is_some_and(|s| s.status == ApplySlotStatus::Parked))
            {
                return;
            }
            guard = self.wait_for_drain(guard, None);
        }
    }

    pub(super) fn finish_and_drain(&self, order_key: u64, committed: bool) {
        if !self.mark_and_drain_nonblocking(order_key, committed) {
            self.wait_drained(order_key);
        }
    }

    /// A read captures a finite tail. Only an actor round orders a parked receipt against it.
    pub(super) fn wait_in_flight(&self, read_log: Option<&dyn DataLog>) -> Result<(), DataError> {
        if self.pending_count() == 0 {
            return Ok(());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(target) = guard.slots.back().map(|s| s.order_key) else {
            return Ok(());
        };
        let mut actor_round = read_log;
        loop {
            if guard.stopping {
                return Err(DataError::Draining("service is shutting down".into()));
            }
            self.drain_front(&mut guard, 0);
            match guard.slots.front() {
                Some(f) if f.order_key <= target && f.status == ApplySlotStatus::Parked => {
                    let Some(log) = actor_round.take() else {
                        return Ok(());
                    };
                    drop(guard);
                    log.actor_read_index()?;
                    guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                }
                Some(f) if f.order_key <= target => guard = self.wait_for_drain(guard, None),
                _ => return Ok(()),
            }
        }
    }

    /// Drain any already-completed front slots without blocking and return `true` if the queue is
    /// now empty.
    pub(super) fn try_drain_empty(&self) -> bool {
        if self.pending_count() == 0 {
            return true;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.drain_front(&mut guard, 0);
        guard.slots.is_empty()
    }

    pub(super) fn wait_empty(&self, service: &DataService) -> Result<(), DataError> {
        if self.pending_count() == 0 {
            return Ok(());
        }
        self.wait_until(
            service,
            Instant::now() + service.log.proposal_timeout(),
            |inner| inner.slots.is_empty(),
        )
    }

    pub(super) fn wait_until(
        &self,
        service: &DataService,
        deadline: Instant,
        done: impl Fn(&ApplyQueueInner) -> bool,
    ) -> Result<(), DataError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || service.is_shutdown() {
                return Err(DataError::Timeout(
                    "waiting for a preceding durable write".into(),
                ));
            }
            self.drain_front(&mut guard, 0);
            if done(&guard) {
                return Ok(());
            }
            guard = self.wait_for_drain(
                guard,
                Some(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
}

/// The objects with a parked write. Nobody may touch such an object again before the write
/// commits, and a consumer may already be asleep waiting for it, so the reaper's tick asks for
/// the outcomes.
#[derive(Default)]
pub(super) struct ApplyQueues {
    // A session can unlink an object while a writer still owns its entry. Track entry lifetime
    // independently of catalog membership for forced sync and shutdown.
    pub(super) live: Mutex<HashMap<u64, Weak<ObjectEntry>>>,
    queues: Mutex<HashMap<usize, Arc<DurableApplyQueue>>>,
    /// Applies of writes that were parked: the number running in the low half, the number ever
    /// started above it. Drains on different objects can overlap.
    parked_applies: AtomicU64,
    /// Highest log index of a parked write applied since the last restore.
    pub(super) parked_index: AtomicU64,
    restores: AtomicU64,
}

const PARKED_APPLY_STARTED: u64 = 1 << 32;

impl ApplyQueues {
    /// `None` while a parked write is being applied. An export is whole if it read this before
    /// and reads the same value after.
    pub(super) fn parked_apply_mark(&self) -> Option<u64> {
        let mark = self.parked_applies.load(Ordering::Acquire);
        mark.is_multiple_of(PARKED_APPLY_STARTED).then_some(mark)
    }

    #[cfg(test)]
    pub(super) fn collect_deltas<T>(&self, collect: impl FnOnce() -> T) -> Option<T> {
        let mark = self.parked_apply_mark()?;
        let deltas = collect();
        #[cfg(test)]
        if let Some(pause) = parked_export::AFTER_COLLECT.take() {
            pause();
        }
        (self.parked_apply_mark() == Some(mark)).then_some(deltas)
    }

    pub(super) fn collect_deltas_for<T>(
        &self,
        queue: &DurableApplyQueue,
        collect: impl FnOnce() -> T,
    ) -> Option<T> {
        let parked_mark = self.parked_apply_mark()?;
        let entry_mark = queue.apply_mark()?;
        let deltas = collect();
        #[cfg(test)]
        if let Some(pause) = parked_export::AFTER_COLLECT.take() {
            pause();
        }
        (self.parked_apply_mark() == Some(parked_mark) && queue.apply_mark() == Some(entry_mark))
            .then_some(deltas)
    }

    pub(super) fn parked_apply_started(&self) {
        self.parked_applies
            .fetch_add(PARKED_APPLY_STARTED | 1, Ordering::AcqRel);
    }

    pub(super) fn parked_apply_finished(&self, index: u64) {
        self.parked_index.fetch_max(index, Ordering::AcqRel);
        self.parked_applies.fetch_sub(1, Ordering::AcqRel);
    }

    /// A restore replaced the image. A capture that began before it holds the old bodies, so
    /// the restore is counted before the floor is lowered.
    pub(super) fn image_replaced(&self) {
        self.restores.fetch_add(1, Ordering::AcqRel);
        self.parked_index.store(0, Ordering::Release);
    }

    /// As `parked_apply_mark`, and refused while any write is parked: its entry may be below the
    /// index the image is labelled with.
    pub(super) fn snapshot_mark(&self) -> Result<(u64, u64), DataError> {
        let queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        self.parked_apply_mark()
            .filter(|_| queues.is_empty())
            .map(|mark| (mark, self.restores.load(Ordering::Acquire)))
            .ok_or_else(|| DataError::Timeout("snapshot deferred for a parked write".into()))
    }

    pub(super) fn live_entries(&self) -> Vec<Arc<ObjectEntry>> {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(Weak::upgrade)
            .collect()
    }

    fn watch(&self, queue: &Arc<DurableApplyQueue>) {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(Arc::as_ptr(queue).addr(), Arc::clone(queue));
    }

    fn remove(&self, queue: &DurableApplyQueue) {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&std::ptr::from_ref(queue).addr());
    }

    pub(super) fn queues(&self) -> Vec<Arc<DurableApplyQueue>> {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    pub(super) fn poll(&self) {
        for q in self.queues() {
            let mut guard = q.inner.lock().unwrap_or_else(|e| e.into_inner());
            q.drain_front(&mut guard, 0);
        }
    }
}

pub(super) struct PipelinedWalPayload<'a> {
    pub(super) prefix: &'a [u8],
    pub(super) payload: &'a [u8],
}

#[must_use = "a pending write holds a slot in its object's apply queue and a handle in the log until `finish_pipelined_commit` takes it"]
pub(super) enum PipelinedEnqueue<'a, R> {
    Immediate(R),
    Pending {
        reservation: ApplyReservation<'a>,
        sync_tok: u64,
        result_cell: Arc<(AtomicBool, Mutex<Option<R>>)>,
    },
}

/// Owns the reservation from insertion through handoff to the receipt waiter.
pub(super) struct ApplyReservation<'a> {
    pub(super) service: &'a DataService,
    pub(super) queue: Cow<'a, Arc<DurableApplyQueue>>,
    pub(super) order_key: u64,
    pub(super) submitted: Option<u64>,
    pub(super) armed: bool,
}

impl ApplyReservation<'_> {
    pub(super) fn park(&self, sync_tok: u64) {
        self.queue.park(
            self.order_key,
            ParkedWrite {
                log: self.service.log.clone(),
                applied_index: self.service.applied_index.clone(),
                sync_tok,
            },
            &self.service.apply_queues,
        );
    }
}

impl Drop for ApplyReservation<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(token) = self.submitted {
            if self.service.log.is_unresolved(token) {
                self.park(token);
                return;
            }
            // Logs without pollable handles finish synchronously on abandonment.
            let receipt = self.service.log.wait_synced_index(token);
            if let Ok(index) = receipt {
                if self.service.log.is_replicated() {
                    self.service.set_applied_index(index);
                }
                self.queue.mark_and_drain_nonblocking(self.order_key, true);
                return;
            } else if self.service.log.is_unresolved(token) {
                self.park(token);
                return;
            }
        }
        self.queue.mark_and_drain_nonblocking(self.order_key, false);
    }
}

pub(super) struct OwnedFastPathPin {
    entry: Arc<ObjectEntry>,
    seqs: Vec<u64>,
    active: bool,
}

impl OwnedFastPathPin {
    pub(super) fn new(entry: Arc<ObjectEntry>, seqs: Vec<u64>) -> Self {
        let active = !seqs.is_empty();
        Self {
            entry,
            seqs,
            active,
        }
    }

    pub(super) fn commit(mut self) {
        self.active = false;
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.commit_fast_path_seqs(&self.seqs);
    }
}

impl Drop for OwnedFastPathPin {
    fn drop(&mut self) {
        if !self.active || self.seqs.is_empty() {
            return;
        }
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.unpin_fast_path_seqs(&self.seqs);
    }
}

pub(super) struct OwnedAckPin {
    entry: Arc<ObjectEntry>,
    clock: Arc<dyn Clock>,
    dids: Vec<u64>,
    seqs: Vec<u64>,
    active: bool,
}

impl OwnedAckPin {
    pub(super) fn new(
        entry: Arc<ObjectEntry>,
        clock: Arc<dyn Clock>,
        (dids, seqs): (Vec<u64>, Vec<u64>),
    ) -> Self {
        let active = !seqs.is_empty();
        Self {
            entry,
            clock,
            dids,
            seqs,
            active,
        }
    }

    pub(super) fn commit(mut self) -> u32 {
        self.active = false;
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.commit_ack_dids_and_seqs_raw(&self.dids, &self.seqs)
    }
}

impl Drop for OwnedAckPin {
    fn drop(&mut self) {
        if !self.active || self.dids.is_empty() {
            return;
        }
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.unpin_ack_dids(&self.dids, self.clock.as_ref());
    }
}

pub(super) struct OwnedExpireFlushGuard {
    entry: Arc<ObjectEntry>,
    seqs: Vec<u64>,
    active: bool,
}

impl OwnedExpireFlushGuard {
    pub(super) fn new(entry: Arc<ObjectEntry>, seqs: Vec<u64>) -> Self {
        let active = !seqs.is_empty();
        Self {
            entry,
            seqs,
            active,
        }
    }

    pub(super) fn commit(mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.commit_expire_seqs_and_unclaim(&self.seqs);
        #[cfg(test)]
        if let Some(pause) = parked_export::AFTER_EXPIRY.take() {
            pause();
        }
    }
}

impl Drop for OwnedExpireFlushGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.unclaim_expire_flush();
    }
}
