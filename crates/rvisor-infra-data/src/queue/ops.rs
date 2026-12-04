use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rvisor_blob::BlobId;

use super::{
    DEFAULT_QUEUE_VISIBILITY_TTL_MS, FastPathPin, QueueEntry, QueueInner, QueueObject,
    SelectedReady, put_stamp,
};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{BinWriter, MAX_DATA_FRAME_LEN, QueuePutResp};
use crate::ring::MAX_LONG_POLL_WAIT_MS;
use crate::service::MutationCheck;
use crate::util::{Clock, FastBuildHasher};

type ResolvedSpilled = (Vec<u64>, HashMap<u64, Vec<u8>, FastBuildHasher>, usize);

#[inline]
fn effective_frame_budget(max_bytes: u32) -> usize {
    let cap = MAX_DATA_FRAME_LEN as usize;
    if max_bytes == 0 {
        cap
    } else {
        (max_bytes as usize).min(cap)
    }
}

fn resolve_spilled_batch(
    peeked: Vec<(u64, StoredValue)>,
    spiller: &BlobSpiller,
    frame_budget: usize,
) -> Result<ResolvedSpilled, DataError> {
    let mut resolved_map: HashMap<u64, Vec<u8>, FastBuildHasher> =
        HashMap::with_capacity_and_hasher(peeked.len(), FastBuildHasher::new());
    let mut resolved_order = Vec::with_capacity(peeked.len());
    let mut actual_wire = 4usize;
    for (seq, val) in peeked {
        let bytes = spiller.resolve_to_vec(&val)?;
        let item_wire = 24usize.saturating_add(bytes.len());
        if !resolved_order.is_empty() && actual_wire.saturating_add(item_wire) > frame_budget {
            break;
        }
        if actual_wire.saturating_add(item_wire) > frame_budget {
            return Err(DataError::InvalidFrame(format!(
                "queue entry {seq} resolved payload exceeds max frame size"
            )));
        }
        actual_wire = actual_wire.saturating_add(item_wire);
        resolved_order.push(seq);
        resolved_map.insert(seq, bytes);
    }
    Ok((resolved_order, resolved_map, actual_wire))
}

impl QueueObject {
    /// Size in bytes of an in-memory queue entry (for memory accounting and benchmarks).
    pub const fn entry_size() -> usize {
        std::mem::size_of::<QueueEntry>()
    }

    pub fn new(single_reader: bool, default_visibility_ms: u64, capacity_hint: u64) -> Self {
        let vis = if default_visibility_ms == 0 {
            DEFAULT_QUEUE_VISIBILITY_TTL_MS
        } else {
            default_visibility_ms
        };
        let cap = usize::try_from(capacity_hint)
            .unwrap_or(4096)
            .clamp(64, 8192);
        Self {
            inner: Mutex::new(QueueInner {
                single_reader,
                default_visibility_ms: vis,
                next_seq: 0,
                next_delivery_id: 1,
                ready: VecDeque::with_capacity(cap),
                front_unsorted: 0,
                in_flight: HashMap::with_hasher(FastBuildHasher::new()),
                in_flight_by_seq: None,
                last_peek_ms: 0,
                expirations: BTreeMap::new(),
                wait_expirations: BTreeMap::new(),
                tombstones: HashSet::with_hasher(FastBuildHasher::new()),
                max_reaped_ms: 0,
                total_enqueued: 0,
                total_acked: 0,
                total_redelivered: 0,
                total_expired: 0,
                pending_expired_seqs: HashSet::with_hasher(FastBuildHasher::new()),
                expire_flush_in_flight: false,
                pinned_ready_seqs: HashSet::with_hasher(FastBuildHasher::new()),
                pinned_in_flight_dids: HashMap::with_hasher(FastBuildHasher::new()),
                wal_tracked: false,
                waiters: 0,
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    pub fn close_and_wake(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.closed = true;
        self.cv.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    pub(crate) fn has_waiters(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).waiters > 0
    }

    pub fn wake_waiters(&self) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.waiters > 0 {
            self.cv.notify_all();
        }
    }

    /// Collect all live spilled [`BlobId`]s in both ready and in-flight entries (GC roots).
    pub fn collect_live_blobs(&self, out: &mut HashSet<BlobId>) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for entry in &g.ready {
            if !g.tombstones.is_empty() && g.tombstones.contains(&entry.seq) {
                continue;
            }
            if let Some(id) = entry.payload.blob_id() {
                out.insert(id);
            }
        }
        for inf in g.in_flight.values() {
            if let Some(id) = inf.entry.payload.blob_id() {
                out.insert(id);
            }
        }
    }

    /// Reserve a contiguous range of `count` sequence numbers and compute the absolute expiry
    /// timestamp without exposing entries in `ready` yet (used by durable `QueuePut` so
    /// `WAL_CMD_QUEUE_PUT_V2` records the exact `first_seq` and `expire_at_ms`).
    pub fn reserve_put(&self, count: u64, max_wait_ms: u64, now_ms: u64) -> (u64, u64) {
        self.try_reserve_put(count, max_wait_ms, now_ms)
            .expect("queue sequence range exhausted")
    }

    pub(crate) fn try_reserve_put(
        &self,
        count: u64,
        max_wait_ms: u64,
        now_ms: u64,
    ) -> Result<(u64, u64), DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let first_seq = g.next_seq;
        let next_seq = first_seq
            .checked_add(count)
            .ok_or_else(|| DataError::InvalidArgument("queue sequence range exhausted".into()))?;
        g.next_seq = next_seq;
        let expire_at_ms = if max_wait_ms == 0 {
            0
        } else {
            g.effective_now_ms(now_ms).saturating_add(max_wait_ms)
        };
        Ok((first_seq, expire_at_ms))
    }

    /// Commit a durable batch of items at an explicit `first_seq` and `expire_at_ms` after its
    /// WAL record commits on the live leader.
    pub fn commit_put_batch(
        &self,
        first_seq: u64,
        expire_at_ms: u64,
        items: Vec<StoredValue>,
        clock: &dyn Clock,
    ) -> QueuePutResp {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.wal_tracked = true;
        let now_ms = clock.now_unix_ms();
        g.maybe_drop_idle_peek_index(now_ms);
        if items.is_empty() {
            g.reap_wait_expired_locked(now_ms);
            return QueuePutResp {
                first_seq,
                last_seq: first_seq,
                backlog: g.live_ready_len() as u64,
            };
        }
        let end_seq = g.push_ready_batch(first_seq, expire_at_ms, put_stamp(now_ms), items);
        g.reap_wait_expired_locked(now_ms);
        let backlog = g.live_ready_len() as u64;
        if g.available_ready_len() > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        QueuePutResp {
            first_seq,
            last_seq: end_seq - 1,
            backlog,
        }
    }

    /// Replay a `WAL_CMD_QUEUE_PUT_V2` record deterministically during WAL recovery or Raft state
    /// machine apply. Does not reap expired messages because a later WAL record may ack them.
    pub fn replay_put_batch(
        &self,
        first_seq: u64,
        expire_at_ms: u64,
        items: Vec<StoredValue>,
        now_ms: u64,
    ) {
        self.replay_put_with_expiry(first_seq, expire_at_ms, items, now_ms, &[]);
    }

    pub(crate) fn replay_put_with_expiry(
        &self,
        first_seq: u64,
        expire_at_ms: u64,
        items: Vec<StoredValue>,
        now_ms: u64,
        expired: &[u64],
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.replay_expired(expired);
        g.wal_tracked = true;
        if !items.is_empty() {
            g.push_ready_batch(first_seq, expire_at_ms, put_stamp(now_ms), items);
        }
    }

    /// Enqueue a batch of payloads under one mutex acquisition (non-durable hot path).
    pub fn put_batch(
        &self,
        items: Vec<StoredValue>,
        max_wait_ms: u64,
        clock: &dyn Clock,
    ) -> QueuePutResp {
        self.put_batch_checked(MutationCheck::default(), items, max_wait_ms, clock)
            .expect("queue sequence range exhausted")
    }

    pub(crate) fn put_batch_checked(
        &self,
        check: MutationCheck<'_>,
        items: Vec<StoredValue>,
        max_wait_ms: u64,
        clock: &dyn Clock,
    ) -> Result<QueuePutResp, DataError> {
        let mut g = check.locked(|| self.inner.lock().unwrap_or_else(|e| e.into_inner()))?;
        let now_ms = clock.now_unix_ms();
        g.maybe_drop_idle_peek_index(now_ms);
        if items.is_empty() {
            g.reap_wait_expired_locked(now_ms);
            return Ok(QueuePutResp {
                first_seq: g.next_seq,
                last_seq: g.next_seq,
                backlog: g.live_ready_len() as u64,
            });
        }
        let first_seq = g.next_seq;
        if first_seq.checked_add(items.len() as u64).is_none() {
            return Err(DataError::InvalidArgument(
                "queue sequence range exhausted".into(),
            ));
        }
        let expire_at_ms = if max_wait_ms == 0 {
            0
        } else {
            g.effective_now_ms(now_ms).saturating_add(max_wait_ms)
        };
        let end_seq = g.push_ready_batch(first_seq, expire_at_ms, put_stamp(now_ms), items);
        g.reap_wait_expired_locked(now_ms);
        let backlog = g.live_ready_len() as u64;
        if g.available_ready_len() > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        Ok(QueuePutResp {
            first_seq,
            last_seq: end_seq - 1,
            backlog,
        })
    }

    fn wait_until_available_locked<'a>(
        &'a self,
        mut g: MutexGuard<'a, QueueInner>,
        deadline: Option<Instant>,
        clock: &dyn Clock,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        swept: &mut bool,
    ) -> Result<MutexGuard<'a, QueueInner>, DataError> {
        loop {
            *swept |= g.reap_if_needed(clock);
            if g.available_ready_len() > 0 || g.closed || shutdown.load(Ordering::Relaxed) {
                return Ok(g);
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(DataError::Cancelled("queue get cancelled".into()));
            }
            let Some(dl) = deadline else {
                return Ok(g);
            };
            let now_inst = Instant::now();
            if now_inst >= dl {
                return Ok(g);
            }
            let mut wait_dur = dl.saturating_duration_since(now_inst);
            if let Some(next_exp) = g.next_expiry_ms() {
                let now_ms = clock.now_unix_ms();
                let until_exp = Duration::from_millis(next_exp.saturating_sub(now_ms).max(1));
                if until_exp < wait_dur {
                    wait_dur = until_exp;
                }
            }
            g.waiters += 1;
            let (next_g, _) = self
                .cv
                .wait_timeout(g, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            g = next_g;
            g.waiters -= 1;
        }
    }

    /// Block until at least one live unpinned item is ready (or closed / shutdown / deadline /
    /// cancelled).
    pub fn wait_for_ready(
        &self,
        deadline: Instant,
        clock: &dyn Clock,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
    ) -> Result<bool, DataError> {
        self.wait_for_ready_tracking_sweep(deadline, clock, shutdown, cancel, &mut false)
    }

    pub(crate) fn wait_for_ready_tracking_sweep(
        &self,
        deadline: Instant,
        clock: &dyn Clock,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        swept: &mut bool,
    ) -> Result<bool, DataError> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let g =
            self.wait_until_available_locked(g, Some(deadline), clock, shutdown, cancel, swept)?;
        Ok(g.available_ready_len() > 0)
    }

    /// Peek fast-path (`single_reader` / `auto_ack`) items, pin them against expiry and
    /// concurrent delivery, and encode them into `out` WITHOUT popping them from `ready`
    /// (caller commits `WAL_CMD_QUEUE_ACK_SEQS` first, then calls [`Self::commit_fast_path_pop`]).
    /// Dropping the returned [`FastPathPin`] without committing automatically unpins the items
    /// and restores their `wait_expirations` entries.
    pub fn peek_fast_path_into_writer(
        &self,
        max_items: u32,
        clock: &dyn Clock,
        spiller: &BlobSpiller,
        out: &mut BinWriter,
    ) -> Result<FastPathPin<'_>, DataError> {
        self.peek_fast_path_tracking_sweep(max_items, 0, clock, spiller, out, &mut false)
    }

    pub(crate) fn peek_fast_path_tracking_sweep(
        &self,
        max_items: u32,
        max_bytes: u32,
        clock: &dyn Clock,
        spiller: &BlobSpiller,
        out: &mut BinWriter,
        swept: &mut bool,
    ) -> Result<FastPathPin<'_>, DataError> {
        let limit = (max_items as usize).max(1);
        let frame_budget = effective_frame_budget(max_bytes);

        loop {
            let deferred_spilled: Vec<(u64, StoredValue)>;
            {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                *swept |= g.reap_if_needed(clock);
                if g.closed || g.available_ready_len() == 0 {
                    return Ok(FastPathPin::new(self, Vec::new()));
                }
                let (selection, wire_bytes, any_spilled) =
                    g.select_ready_prefix(limit, frame_budget)?;
                if !any_spilled {
                    let count = match &selection {
                        SelectedReady::Prefix(c) => *c,
                        SelectedReady::Indices(v) => v.len(),
                    };
                    let mut peeked_seqs = Vec::with_capacity(count);
                    out.reserve(wire_bytes);
                    out.write_u32(count as u32);
                    let mut emit_and_pin = |idx: usize, g: &mut QueueInner| {
                        let item = &g.ready[idx];
                        let (seq, exp) = (item.seq, item.expire_at_ms);
                        peeked_seqs.push(seq);
                        out.write_u64(0);
                        out.write_u64(seq);
                        out.write_u32(item.attempts + 1);
                        if let Some(slice) = item.payload.as_inline_slice() {
                            out.write_bytes(slice);
                        }
                        g.remove_wait_expiry(exp, seq);
                        g.pinned_ready_seqs.insert(seq);
                    };
                    match selection {
                        SelectedReady::Prefix(c) => (0..c).for_each(|i| emit_and_pin(i, &mut g)),
                        SelectedReady::Indices(v) => {
                            v.into_iter().for_each(|i| emit_and_pin(i, &mut g))
                        }
                    }
                    return Ok(FastPathPin::new(self, peeked_seqs));
                }
                deferred_spilled = g.clone_selected_spilled(selection);
            }

            let (resolved_order, mut resolved_map, actual_wire) =
                resolve_spilled_batch(deferred_spilled, spiller, frame_budget)?;

            // Re-acquire lock, re-reap entries that expired while resolving blobs, and pin only
            // the entries that are still live and unpinned in `ready`.
            let mut pinned_items: Vec<(u64, u32, Vec<u8>)> =
                Vec::with_capacity(resolved_order.len());
            let mut peeked_seqs = Vec::with_capacity(resolved_order.len());
            {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                *swept |= g.reap_if_needed(clock);
                if g.closed {
                    return Ok(FastPathPin::new(self, Vec::new()));
                }
                for seq in resolved_order {
                    if g.is_skipped(seq) {
                        continue;
                    }
                    let Some(item) = g.ready.iter().find(|e| e.seq == seq) else {
                        continue;
                    };
                    let (attempts, exp) = (item.attempts + 1, item.expire_at_ms);
                    g.remove_wait_expiry(exp, seq);
                    g.pinned_ready_seqs.insert(seq);
                    peeked_seqs.push(seq);
                    pinned_items.push((seq, attempts, resolved_map.remove(&seq).unwrap()));
                }
                if pinned_items.is_empty() {
                    if g.available_ready_len() > 0 {
                        continue;
                    }
                    return Ok(FastPathPin::new(self, Vec::new()));
                }
            }

            out.reserve(actual_wire);
            out.write_u32(pinned_items.len() as u32);
            for (seq, attempts, bytes) in pinned_items {
                out.write_u64(0);
                out.write_u64(seq);
                out.write_u32(attempts);
                out.write_bytes(&bytes);
            }
            return Ok(FastPathPin::new(self, peeked_seqs));
        }
    }

    /// Pop previously peeked and WAL-committed fast-path sequences from `ready`.
    pub fn commit_fast_path_pop(&self, mut pin: FastPathPin<'_>) {
        pin.active = false;
        self.commit_fast_path_seqs(&pin.seqs);
    }

    pub(crate) fn commit_fast_path_seqs(&self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut remaining_fallback: Option<HashSet<u64, FastBuildHasher>> = None;
        for &seq in seqs {
            g.pinned_ready_seqs.remove(&seq);
            g.drain_front_tombstones();
            if g.ready.front().is_some_and(|e| e.seq == seq) {
                let item = g.pop_ready_front().unwrap();
                g.remove_wait_expiry(item.expire_at_ms, item.seq);
                g.total_acked += 1;
            } else {
                remaining_fallback
                    .get_or_insert_with(|| HashSet::with_hasher(FastBuildHasher::new()))
                    .insert(seq);
            }
        }
        if let Some(set) = remaining_fallback {
            for seq in set {
                if let Some(idx) = g.find_ready_index(seq) {
                    if idx == 0 {
                        let item = g.pop_ready_front().unwrap();
                        g.remove_wait_expiry(item.expire_at_ms, item.seq);
                        if !g.tombstones.remove(&seq) {
                            g.total_acked += 1;
                        }
                    } else if !g.tombstones.contains(&seq) {
                        let exp = g.ready[idx].expire_at_ms;
                        g.remove_wait_expiry(exp, seq);
                        g.tombstones.insert(seq);
                        g.total_acked += 1;
                    }
                }
            }
        }
        g.drain_front_tombstones();
        g.maybe_compact_ready();
    }

    pub(crate) fn unpin_fast_path_seqs(&self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut unpinned: HashSet<u64, FastBuildHasher> =
            HashSet::with_capacity_and_hasher(seqs.len(), FastBuildHasher::new());
        for &seq in seqs {
            if g.pinned_ready_seqs.remove(&seq) {
                unpinned.insert(seq);
            }
        }
        if !unpinned.is_empty() {
            let mut remaining = unpinned.len();
            let QueueInner {
                ready,
                tombstones,
                wait_expirations,
                ..
            } = &mut *g;
            for entry in ready.iter() {
                if unpinned.contains(&entry.seq) {
                    if entry.expire_at_ms != 0 && !tombstones.contains(&entry.seq) {
                        wait_expirations.insert((entry.expire_at_ms, entry.seq), ());
                    }
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
            if g.available_ready_len() > 0 && g.waiters > 0 {
                self.cv.notify_all();
            }
        }
    }

    /// Dequeue up to `max_items` messages, using the zero-claim single-reader fast path whenever
    /// `single_reader == true || auto_ack == true`, and encode directly into `out`.
    ///
    /// Resolves any spilled blobs BEFORE popping or claiming entries so a blob read error never
    /// loses messages. Returns the delivery IDs left in flight (none on the fast path).
    #[allow(clippy::too_many_arguments)]
    pub fn get_into_writer(
        &self,
        consumer_id: &str,
        max_items: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
        clock: &dyn Clock,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        out: &mut BinWriter,
    ) -> Result<Vec<u64>, DataError> {
        self.get_tracking_sweep_checked(
            MutationCheck::default(),
            consumer_id,
            max_items,
            0,
            wait_ms,
            visibility_timeout_ms,
            auto_ack,
            clock,
            spiller,
            shutdown,
            cancel,
            out,
            &mut false,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_into_writer_checked(
        &self,
        check: MutationCheck<'_>,
        consumer_id: &str,
        max_items: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
        clock: &dyn Clock,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        out: &mut BinWriter,
    ) -> Result<Vec<u64>, DataError> {
        self.get_tracking_sweep_checked(
            check,
            consumer_id,
            max_items,
            0,
            wait_ms,
            visibility_timeout_ms,
            auto_ack,
            clock,
            spiller,
            shutdown,
            cancel,
            out,
            &mut false,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_tracking_sweep(
        &self,
        consumer_id: &str,
        max_items: u32,
        max_bytes: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
        clock: &dyn Clock,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        out: &mut BinWriter,
        swept: &mut bool,
    ) -> Result<Vec<u64>, DataError> {
        self.get_tracking_sweep_checked(
            MutationCheck::default(),
            consumer_id,
            max_items,
            max_bytes,
            wait_ms,
            visibility_timeout_ms,
            auto_ack,
            clock,
            spiller,
            shutdown,
            cancel,
            out,
            swept,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_tracking_sweep_checked(
        &self,
        check: MutationCheck<'_>,
        consumer_id: &str,
        max_items: u32,
        max_bytes: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
        clock: &dyn Clock,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        out: &mut BinWriter,
        swept: &mut bool,
    ) -> Result<Vec<u64>, DataError> {
        let limit = (max_items as usize).max(1);
        let frame_budget = effective_frame_budget(max_bytes);
        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
        };

        loop {
            let mut delivery_ids = Vec::new();
            let peeked_spilled: Option<(bool, Vec<(u64, StoredValue)>)>;

            {
                let mut g = check.locked(|| {
                    let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    self.wait_until_available_locked(g, deadline, clock, shutdown, cancel, swept)
                })??;
                let fast_path = g.single_reader || auto_ack;
                if g.available_ready_len() == 0 {
                    out.write_u32(0);
                    return Ok(delivery_ids);
                }

                let (selection, wire_bytes, any_spilled) =
                    g.select_ready_prefix(limit, frame_budget)?;
                if !any_spilled {
                    let expires_at_ms = if fast_path {
                        0
                    } else {
                        let now_ms = clock.now_unix_ms();
                        g.maybe_drop_idle_peek_index(now_ms);
                        g.visibility_deadline_ms(now_ms, visibility_timeout_ms)
                    };
                    let count = match &selection {
                        SelectedReady::Prefix(c) => *c,
                        SelectedReady::Indices(v) => v.len(),
                    };
                    out.reserve(wire_bytes);
                    out.write_u32(count as u32);
                    let mut emit = |g: &mut QueueInner, item: QueueEntry| {
                        g.emit_claimed_inline(
                            item,
                            fast_path,
                            consumer_id,
                            expires_at_ms,
                            &mut delivery_ids,
                            out,
                        );
                    };
                    match selection {
                        SelectedReady::Prefix(count) => {
                            for _ in 0..count {
                                let item = g.pop_ready_front().unwrap();
                                emit(&mut g, item);
                            }
                        }
                        SelectedReady::Indices(indices) => {
                            if g.pinned_ready_seqs.is_empty() {
                                let mut popped = 0usize;
                                while popped < count {
                                    let item = g.pop_ready_front().unwrap();
                                    if g.tombstones.remove(&item.seq) {
                                        continue;
                                    }
                                    emit(&mut g, item);
                                    popped += 1;
                                }
                            } else {
                                let mut selected = Vec::with_capacity(count);
                                for &idx in indices.iter().rev() {
                                    selected.push(g.remove_ready_at(idx));
                                }
                                for item in selected.into_iter().rev() {
                                    emit(&mut g, item);
                                }
                            }
                            g.drain_front_tombstones();
                        }
                    }
                    return Ok(delivery_ids);
                }

                // Spilled path: peek without popping or claiming so a blob read error never
                // loses messages!
                peeked_spilled = Some((fast_path, g.clone_selected_spilled(selection)));
            }

            if let Some((fast_path, peeked)) = peeked_spilled {
                let (resolved_order, mut resolved_map, _actual_wire) =
                    resolve_spilled_batch(peeked, spiller, frame_budget)?;

                // Re-acquire lock, re-reap any entries that expired while reading blobs, and
                // pop/claim only the entries we resolved that are still live and unpinned in `ready`.
                let mut claimed: Vec<(u64, u64, u32, Vec<u8>)> =
                    Vec::with_capacity(resolved_order.len());
                {
                    let mut g =
                        check.locked(|| self.inner.lock().unwrap_or_else(|e| e.into_inner()))?;
                    let now_ms = clock.now_unix_ms();
                    g.maybe_drop_idle_peek_index(now_ms);
                    *swept |= g.reap_if_needed_at(now_ms);
                    let expires_at_ms = g.visibility_deadline_ms(now_ms, visibility_timeout_ms);

                    for seq in resolved_order {
                        if g.is_skipped(seq) {
                            continue;
                        }
                        let Some(pos) = g.ready.iter().position(|e| e.seq == seq) else {
                            continue;
                        };
                        let item = g.remove_ready_at(pos);
                        g.remove_wait_expiry(item.expire_at_ms, item.seq);
                        let bytes = resolved_map.remove(&seq).unwrap();
                        if fast_path {
                            g.total_acked += 1;
                            claimed.push((0, seq, item.attempts + 1, bytes));
                        } else {
                            let (did, attempts) =
                                g.claim_in_flight(item, consumer_id, expires_at_ms);
                            delivery_ids.push(did);
                            claimed.push((did, seq, attempts, bytes));
                        }
                    }
                    g.drain_front_tombstones();
                    if claimed.is_empty() && g.available_ready_len() > 0 {
                        // Concurrent consumer claimed or expired all peeked items while we
                        // resolved blobs; retry on the next ready items!
                        continue;
                    }
                }

                out.write_u32(claimed.len() as u32);
                for (did, seq, attempts, bytes) in claimed {
                    out.write_u64(did);
                    out.write_u64(seq);
                    out.write_u32(attempts);
                    out.write_bytes(&bytes);
                }
                return Ok(delivery_ids);
            }
        }
    }
}
