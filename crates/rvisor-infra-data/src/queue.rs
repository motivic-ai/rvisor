//! High-throughput `Queue` primitive built on the Ring model with a shared consumer cursor,
//! zero-overhead single-reader fast path, and competing multi-reader visibility leases + ack/nack.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_blob::BlobId;

use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{BinReader, BinWriter, MAX_DATA_FRAME_LEN, QueuePutResp, QueueStatsResp};
use crate::ring::MAX_LONG_POLL_WAIT_MS;
use crate::util::{Clock, FastBuildHasher};

/// Default queue visibility timeout when client specifies `0` (30 seconds).
pub const DEFAULT_QUEUE_VISIBILITY_TTL_MS: u64 = 30_000;

/// Minimum dead (tombstoned) entries in the middle of `ready` before triggering a compaction pass
/// once dead entries reach at least half of `ready.len()`.
const COMPACT_MIN_TOMBSTONES: usize = 64;

struct QueueEntry {
    seq: u64,
    attempts: u32,
    put_stamp: u32,
    /// Absolute expiry timestamp on the node's millisecond clock (`0` = no limit).
    expire_at_ms: u64,
    payload: StoredValue,
}

/// The low 32 bits of `Clock::now_ms` when a put reached this node: they fit in padding
/// `QueueEntry` already had and measure a wait of up to 2^31 ms.
fn put_stamp(now_ms: u64) -> u32 {
    now_ms as u32
}

/// Never more than the true wait: 0 if the clock stepped back or the wait passed 2^31 ms.
fn waited_ms(now_ms: u64, put_stamp: u32) -> u64 {
    let waited = (now_ms as u32).wrapping_sub(put_stamp);
    if waited > i32::MAX as u32 {
        0
    } else {
        u64::from(waited)
    }
}

struct InFlightEntry {
    delivery_id: u64,
    #[allow(dead_code)]
    consumer_id: String,
    expires_at_ms: u64,
    entry: QueueEntry,
}

struct QueueInner {
    single_reader: bool,
    default_visibility_ms: u64,
    next_seq: u64,
    next_delivery_id: u64,
    ready: VecDeque<QueueEntry>,
    in_flight: HashMap<u64, InFlightEntry, FastBuildHasher>,
    /// Ordered by `(expires_at_ms, delivery_id)` so visibility expiry reaping is O(1) when
    /// nothing is due.
    expirations: BTreeMap<(u64, u64), ()>,
    /// Ordered by `(expire_at_ms, seq)` for waiting (non-tombstoned) entries in `ready` that
    /// carry an expiry time (`expire_at_ms != 0`), so wait-expiry reaping is O(1) when nothing
    /// is due.
    wait_expirations: BTreeMap<(u64, u64), ()>,
    /// Expired waiting entries still sitting inside `ready` awaiting lazy removal or compaction.
    /// Invariant: every `seq` in `tombstones` is currently present in `ready` and absent from
    /// `wait_expirations`.
    tombstones: HashSet<u64, FastBuildHasher>,
    /// Highest clock timestamp (ms) observed when evaluating wait expiries. Monotonic so a
    /// backwards clock step cannot resurrect or double-count expired messages.
    max_reaped_ms: u64,
    total_enqueued: u64,
    total_acked: u64,
    total_redelivered: u64,
    /// Messages removed by committed `WAL_CMD_QUEUE_EXPIRE_SEQS` records or restored from a
    /// snapshot.
    replicated_expired: u64,
    /// Messages expired locally on a non-WAL-tracked queue (no WAL records needed).
    unreplicated_expired: u64,
    /// Messages expired locally on a WAL-tracked queue whose `WAL_CMD_QUEUE_EXPIRE_SEQS` record
    /// has not yet committed. Its length is the exact count of locally-expired, not-yet-
    /// replicated messages.
    pending_expired_seqs: HashSet<u64, FastBuildHasher>,
    /// `true` once a durable/replicated put, replay, or snapshot restore has touched this queue.
    wal_tracked: bool,
    waiters: usize,
    closed: bool,
}

impl QueueInner {
    #[inline]
    fn live_ready_len(&self) -> usize {
        self.ready.len() - self.tombstones.len()
    }

    #[inline]
    fn total_expired(&self) -> u64 {
        self.replicated_expired
            + self.unreplicated_expired
            + (self.pending_expired_seqs.len() as u64)
    }

    #[inline]
    fn effective_now_ms(&mut self, now_ms: u64) -> u64 {
        if now_ms > self.max_reaped_ms {
            self.max_reaped_ms = now_ms;
        }
        self.max_reaped_ms
    }

    #[inline]
    fn record_local_expired(&mut self, seq: u64) {
        if self.wal_tracked {
            self.pending_expired_seqs.insert(seq);
        } else {
            self.unreplicated_expired += 1;
        }
    }

    #[inline]
    fn undo_local_expired(&mut self, seq: u64) -> bool {
        if self.pending_expired_seqs.remove(&seq) {
            true
        } else if !self.wal_tracked && self.unreplicated_expired > 0 {
            self.unreplicated_expired -= 1;
            true
        } else {
            false
        }
    }

    fn drain_front_tombstones(&mut self) {
        if self.tombstones.is_empty() {
            return;
        }
        while let Some(front) = self.ready.front() {
            if self.tombstones.remove(&front.seq) {
                self.ready.pop_front();
                if self.tombstones.is_empty() {
                    break;
                }
            } else {
                break;
            }
        }
    }

    fn maybe_compact_ready(&mut self) {
        if self.tombstones.is_empty() {
            return;
        }
        if self.tombstones.len() >= self.ready.len() {
            self.ready.clear();
            self.tombstones.clear();
            return;
        }
        if self.tombstones.len() >= COMPACT_MIN_TOMBSTONES
            && self.tombstones.len().saturating_mul(2) >= self.ready.len()
        {
            let dead = &self.tombstones;
            self.ready.retain(|e| !dead.contains(&e.seq));
            self.tombstones.clear();
        }
    }

    /// Expire all waiting messages in `ready` whose `expire_at_ms <= effective_now_ms(now_ms)`.
    /// O(1) when nothing is due.
    fn reap_wait_expired_locked(&mut self, now_ms: u64) -> usize {
        if self.wait_expirations.is_empty() {
            return 0;
        }
        let eff_now_ms = self.effective_now_ms(now_ms);
        let mut expired_count = 0usize;
        while let Some((&(exp_ms, seq), ())) = self.wait_expirations.first_key_value() {
            if exp_ms > eff_now_ms {
                break;
            }
            self.wait_expirations.pop_first();
            self.tombstones.insert(seq);
            self.record_local_expired(seq);
            expired_count += 1;
        }
        if expired_count > 0 {
            self.drain_front_tombstones();
            self.maybe_compact_ready();
        }
        expired_count
    }

    /// Reap waiting wait-expired messages AND expired in-flight visibility leases at `now_ms`.
    /// Expired in-flight entries whose message wait has also run out are dropped and counted in
    /// `total_expired` rather than redelivered. Returns the count of entries requeued into `ready`.
    fn reap_expired_locked(&mut self, now_ms: u64) -> usize {
        if !self.wait_expirations.is_empty() {
            self.reap_wait_expired_locked(now_ms);
        }
        if self.expirations.is_empty() {
            return 0;
        }
        let mut expired_ids = Vec::new();
        while let Some((&(exp_ms, did), ())) = self.expirations.first_key_value() {
            if exp_ms > now_ms {
                break;
            }
            self.expirations.pop_first();
            expired_ids.push(did);
        }
        if expired_ids.is_empty() {
            return 0;
        }
        let eff_now_ms = self.effective_now_ms(now_ms);
        let mut requeued = 0usize;
        // Push in reverse order so the earliest-expired entry sits at the very front.
        for did in expired_ids.into_iter().rev() {
            if let Some(mut inf) = self.in_flight.remove(&did) {
                if inf.entry.expire_at_ms != 0 && inf.entry.expire_at_ms <= eff_now_ms {
                    self.record_local_expired(inf.entry.seq);
                    continue;
                }
                inf.entry.payload.detach_owned();
                if inf.entry.expire_at_ms != 0 {
                    self.wait_expirations
                        .insert((inf.entry.expire_at_ms, inf.entry.seq), ());
                }
                self.ready.push_front(inf.entry);
                self.total_redelivered += 1;
                requeued += 1;
            }
        }
        requeued
    }

    fn next_expiry_ms(&self) -> Option<u64> {
        self.expirations.first_key_value().map(|(&(exp, _), _)| exp)
    }

    /// Redelivered entries sit at the head in the order they came back, so the longest wait is
    /// among them and the first never-delivered entry; everything behind that was put later.
    fn oldest_queued_age_ms(&self, now_ms: u64) -> Option<u64> {
        let mut oldest = None;
        for entry in &self.ready {
            if !self.tombstones.is_empty() && self.tombstones.contains(&entry.seq) {
                continue;
            }
            oldest = oldest.max(Some(waited_ms(now_ms, entry.put_stamp)));
            if entry.attempts == 0 {
                break;
            }
        }
        oldest
    }
}

/// Thread-safe work queue with single-reader fast path and multi-reader visibility leases.
pub struct QueueObject {
    inner: Mutex<QueueInner>,
    cv: Condvar,
}

impl std::fmt::Debug for QueueObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("QueueObject")
            .field("single_reader", &g.single_reader)
            .field("queued", &g.live_ready_len())
            .field("in_flight", &g.in_flight.len())
            .field("total_enqueued", &g.total_enqueued)
            .field("total_acked", &g.total_acked)
            .field("total_expired", &g.total_expired())
            .finish()
    }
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
                in_flight: HashMap::with_hasher(FastBuildHasher::new()),
                expirations: BTreeMap::new(),
                wait_expirations: BTreeMap::new(),
                tombstones: HashSet::with_hasher(FastBuildHasher::new()),
                max_reaped_ms: 0,
                total_enqueued: 0,
                total_acked: 0,
                total_redelivered: 0,
                replicated_expired: 0,
                unreplicated_expired: 0,
                pending_expired_seqs: HashSet::with_hasher(FastBuildHasher::new()),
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
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let first_seq = g.next_seq;
        g.next_seq += count;
        let expire_at_ms = if max_wait_ms == 0 {
            0
        } else {
            g.effective_now_ms(now_ms).saturating_add(max_wait_ms)
        };
        (first_seq, expire_at_ms)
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
        let now_ms = clock.now_ms();
        if items.is_empty() {
            if !g.wait_expirations.is_empty() {
                g.reap_wait_expired_locked(now_ms);
            }
            return QueuePutResp {
                first_seq,
                last_seq: first_seq,
                backlog: g.live_ready_len() as u64,
            };
        }
        let stamp = put_stamp(now_ms);
        let end_seq = first_seq + items.len() as u64;
        if end_seq > g.next_seq {
            g.next_seq = end_seq;
        }
        for (i, payload) in items.into_iter().enumerate() {
            let seq = first_seq + i as u64;
            g.total_enqueued += 1;
            if expire_at_ms != 0 {
                g.wait_expirations.insert((expire_at_ms, seq), ());
            }
            g.ready.push_back(QueueEntry {
                seq,
                attempts: 0,
                put_stamp: stamp,
                expire_at_ms,
                payload,
            });
        }
        if !g.wait_expirations.is_empty() {
            g.reap_wait_expired_locked(now_ms);
        }
        let last_seq = end_seq - 1;
        let backlog = g.live_ready_len() as u64;
        if backlog > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        QueuePutResp {
            first_seq,
            last_seq,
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
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.wal_tracked = true;
        if items.is_empty() {
            return;
        }
        let stamp = put_stamp(now_ms);
        let end_seq = first_seq + items.len() as u64;
        if end_seq > g.next_seq {
            g.next_seq = end_seq;
        }
        for (i, payload) in items.into_iter().enumerate() {
            let seq = first_seq + i as u64;
            g.total_enqueued += 1;
            if expire_at_ms != 0 {
                g.wait_expirations.insert((expire_at_ms, seq), ());
            }
            g.ready.push_back(QueueEntry {
                seq,
                attempts: 0,
                put_stamp: stamp,
                expire_at_ms,
                payload,
            });
        }
    }

    /// Enqueue a batch of payloads under one mutex acquisition (non-durable hot path).
    pub fn put_batch(
        &self,
        items: Vec<StoredValue>,
        max_wait_ms: u64,
        clock: &dyn Clock,
    ) -> QueuePutResp {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now_ms = clock.now_ms();
        if items.is_empty() {
            if !g.wait_expirations.is_empty() {
                g.reap_wait_expired_locked(now_ms);
            }
            return QueuePutResp {
                first_seq: g.next_seq,
                last_seq: g.next_seq,
                backlog: g.live_ready_len() as u64,
            };
        }
        let expire_at_ms = if max_wait_ms == 0 {
            0
        } else {
            g.effective_now_ms(now_ms).saturating_add(max_wait_ms)
        };
        let stamp = put_stamp(now_ms);
        let first_seq = g.next_seq;
        for payload in items {
            let seq = g.next_seq;
            g.next_seq += 1;
            g.total_enqueued += 1;
            if expire_at_ms != 0 {
                g.wait_expirations.insert((expire_at_ms, seq), ());
            }
            g.ready.push_back(QueueEntry {
                seq,
                attempts: 0,
                put_stamp: stamp,
                expire_at_ms,
                payload,
            });
        }
        if !g.wait_expirations.is_empty() {
            g.reap_wait_expired_locked(now_ms);
        }
        let last_seq = g.next_seq - 1;
        let backlog = g.live_ready_len() as u64;
        if backlog > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        QueuePutResp {
            first_seq,
            last_seq,
            backlog,
        }
    }

    /// Block until at least one live item is ready (or closed / shutdown / deadline / cancelled).
    pub fn wait_for_ready(
        &self,
        deadline: Instant,
        clock: &dyn Clock,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
    ) -> Result<bool, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !g.expirations.is_empty() || !g.wait_expirations.is_empty() {
                g.reap_expired_locked(clock.now_ms());
            }
            if g.live_ready_len() > 0 {
                return Ok(true);
            }
            if g.closed || shutdown.load(Ordering::Relaxed) {
                return Ok(false);
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(DataError::Cancelled("queue get cancelled".into()));
            }
            let now_inst = Instant::now();
            if now_inst >= deadline {
                return Ok(false);
            }
            let mut wait_dur = deadline.saturating_duration_since(now_inst);
            if let Some(next_exp) = g.next_expiry_ms() {
                let now_ms = clock.now_ms();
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

    /// Peek fast-path (`single_reader` / `auto_ack`) items and encode them into `out` WITHOUT
    /// popping them from `ready` (caller commits `WAL_CMD_QUEUE_ACK_SEQS` first, then calls
    /// [`Self::commit_fast_path_pop`]).
    pub fn peek_fast_path_into_writer(
        &self,
        max_items: u32,
        clock: &dyn Clock,
        spiller: &BlobSpiller,
        out: &mut BinWriter,
    ) -> Result<Vec<u64>, DataError> {
        let limit = if max_items == 0 {
            1
        } else {
            max_items as usize
        };
        let frame_budget = MAX_DATA_FRAME_LEN as usize;

        let deferred_spilled: Option<Vec<(u64, u32, StoredValue)>>;
        let mut peeked_seqs = Vec::new();
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.expirations.is_empty() || !g.wait_expirations.is_empty() {
                g.reap_expired_locked(clock.now_ms());
            }
            if g.live_ready_len() == 0 {
                return Ok(peeked_seqs);
            }
            let mut wire_bytes = 4usize;
            let mut count = 0usize;
            let mut any_spilled = false;
            if g.tombstones.is_empty() {
                while count < limit && count < g.ready.len() {
                    let item = &g.ready[count];
                    let item_wire = 24usize.saturating_add(item.payload.byte_len());
                    if count > 0 && wire_bytes.saturating_add(item_wire) > frame_budget {
                        break;
                    }
                    if wire_bytes.saturating_add(item_wire) > frame_budget {
                        return Err(DataError::InvalidFrame(format!(
                            "queue entry {} ({} bytes) exceeds max frame size",
                            item.seq,
                            item.payload.byte_len()
                        )));
                    }
                    if item.payload.is_spilled() {
                        any_spilled = true;
                    }
                    wire_bytes += item_wire;
                    count += 1;
                }
                if !any_spilled {
                    out.reserve(wire_bytes);
                    out.write_u32(count as u32);
                    for item in g.ready.iter().take(count) {
                        peeked_seqs.push(item.seq);
                        out.write_u64(0);
                        out.write_u64(item.seq);
                        out.write_u32(item.attempts + 1);
                        if let Some(slice) = item.payload.as_inline_slice() {
                            out.write_bytes(slice);
                        }
                    }
                    return Ok(peeked_seqs);
                }
                let mut items = Vec::with_capacity(count);
                for item in g.ready.iter().take(count) {
                    peeked_seqs.push(item.seq);
                    items.push((item.seq, item.attempts + 1, item.payload.clone()));
                }
                deferred_spilled = Some(items);
            } else {
                let mut live_indices = Vec::with_capacity(limit.min(g.live_ready_len()));
                for (idx, item) in g.ready.iter().enumerate() {
                    if g.tombstones.contains(&item.seq) {
                        continue;
                    }
                    let item_wire = 24usize.saturating_add(item.payload.byte_len());
                    if count > 0 && wire_bytes.saturating_add(item_wire) > frame_budget {
                        break;
                    }
                    if wire_bytes.saturating_add(item_wire) > frame_budget {
                        return Err(DataError::InvalidFrame(format!(
                            "queue entry {} ({} bytes) exceeds max frame size",
                            item.seq,
                            item.payload.byte_len()
                        )));
                    }
                    if item.payload.is_spilled() {
                        any_spilled = true;
                    }
                    wire_bytes += item_wire;
                    live_indices.push(idx);
                    count += 1;
                    if count >= limit {
                        break;
                    }
                }
                if !any_spilled {
                    out.reserve(wire_bytes);
                    out.write_u32(count as u32);
                    for idx in live_indices {
                        let item = &g.ready[idx];
                        peeked_seqs.push(item.seq);
                        out.write_u64(0);
                        out.write_u64(item.seq);
                        out.write_u32(item.attempts + 1);
                        if let Some(slice) = item.payload.as_inline_slice() {
                            out.write_bytes(slice);
                        }
                    }
                    return Ok(peeked_seqs);
                }
                let mut items = Vec::with_capacity(count);
                for idx in live_indices {
                    let item = &g.ready[idx];
                    peeked_seqs.push(item.seq);
                    items.push((item.seq, item.attempts + 1, item.payload.clone()));
                }
                deferred_spilled = Some(items);
            }
        }

        if let Some(items) = deferred_spilled {
            let mut resolved = Vec::with_capacity(items.len());
            let mut actual_wire = 4usize;
            for (seq, attempts, val) in items {
                let bytes = spiller.resolve_to_vec(&val)?;
                actual_wire = actual_wire.saturating_add(24).saturating_add(bytes.len());
                if actual_wire > frame_budget {
                    return Err(DataError::InvalidFrame(format!(
                        "queue entry {seq} resolved payload exceeds max frame size"
                    )));
                }
                resolved.push((seq, attempts, bytes));
            }
            out.reserve(actual_wire);
            out.write_u32(resolved.len() as u32);
            for (seq, attempts, bytes) in resolved {
                out.write_u64(0);
                out.write_u64(seq);
                out.write_u32(attempts);
                out.write_bytes(&bytes);
            }
        }
        Ok(peeked_seqs)
    }

    /// Pop previously peeked and WAL-committed fast-path sequences from `ready`.
    pub fn commit_fast_path_pop(&self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut remaining_fallback: Option<HashSet<u64, FastBuildHasher>> = None;
        for &seq in seqs {
            g.drain_front_tombstones();
            if g.ready.front().is_some_and(|e| e.seq == seq) {
                let item = g.ready.pop_front().unwrap();
                if item.expire_at_ms != 0 {
                    g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                }
                g.total_acked += 1;
            } else {
                remaining_fallback
                    .get_or_insert_with(|| HashSet::with_hasher(FastBuildHasher::new()))
                    .insert(seq);
            }
        }
        if let Some(set) = remaining_fallback {
            let mut accounted: HashSet<u64, FastBuildHasher> =
                HashSet::with_hasher(FastBuildHasher::new());
            let mut i = 0;
            while i < g.ready.len() {
                let seq = g.ready[i].seq;
                if set.contains(&seq) {
                    let item = g.ready.remove(i).unwrap();
                    if item.expire_at_ms != 0 {
                        g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                    }
                    if g.tombstones.remove(&seq) {
                        g.undo_local_expired(seq);
                    }
                    g.total_acked += 1;
                    accounted.insert(seq);
                } else {
                    i += 1;
                }
            }
            // A seq may have been locally expired and drained/compacted from `ready` while the
            // WAL ack was committing; reconcile so memory matches the committed WAL ack.
            for seq in set {
                if !accounted.contains(&seq) && g.undo_local_expired(seq) {
                    g.total_acked += 1;
                }
            }
        }
        g.drain_front_tombstones();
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
        let limit = if max_items == 0 {
            1
        } else {
            max_items as usize
        };
        let frame_budget = MAX_DATA_FRAME_LEN as usize;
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
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let fast_path = g.single_reader || auto_ack;

                loop {
                    if !g.expirations.is_empty() || !g.wait_expirations.is_empty() {
                        g.reap_expired_locked(clock.now_ms());
                    }
                    if g.live_ready_len() > 0 {
                        break;
                    }
                    if g.closed || shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(DataError::Cancelled("queue get cancelled".into()));
                    }
                    let Some(dl) = deadline else {
                        break;
                    };
                    let now_inst = Instant::now();
                    if now_inst >= dl {
                        break;
                    }
                    let mut wait_dur = dl.saturating_duration_since(now_inst);
                    if let Some(next_exp) = g.next_expiry_ms() {
                        let now_ms = clock.now_ms();
                        let until_exp =
                            Duration::from_millis(next_exp.saturating_sub(now_ms).max(1));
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

                if g.live_ready_len() == 0 {
                    out.write_u32(0);
                    return Ok(delivery_ids);
                }

                let mut wire_bytes = 4usize;
                let mut count = 0usize;
                let mut any_spilled = false;
                if g.tombstones.is_empty() {
                    while count < limit && count < g.ready.len() {
                        let item = &g.ready[count];
                        let item_wire = 24usize.saturating_add(item.payload.byte_len());
                        if count > 0 && wire_bytes.saturating_add(item_wire) > frame_budget {
                            break;
                        }
                        if wire_bytes.saturating_add(item_wire) > frame_budget {
                            return Err(DataError::InvalidFrame(format!(
                                "queue entry {} ({} bytes) exceeds max frame size",
                                item.seq,
                                item.payload.byte_len()
                            )));
                        }
                        if item.payload.is_spilled() {
                            any_spilled = true;
                        }
                        wire_bytes += item_wire;
                        count += 1;
                    }

                    if !any_spilled {
                        if fast_path {
                            out.reserve(wire_bytes);
                            out.write_u32(count as u32);
                            for _ in 0..count {
                                let item = g.ready.pop_front().unwrap();
                                if item.expire_at_ms != 0 {
                                    g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                                }
                                g.total_acked += 1;
                                out.write_u64(0);
                                out.write_u64(item.seq);
                                out.write_u32(item.attempts + 1);
                                if let Some(slice) = item.payload.as_inline_slice() {
                                    out.write_bytes(slice);
                                }
                            }
                            return Ok(delivery_ids);
                        }

                        let now_ms = clock.now_ms();
                        let vis_ms = if visibility_timeout_ms == 0 {
                            g.default_visibility_ms
                        } else {
                            visibility_timeout_ms
                        };
                        let expires_at_ms = now_ms.saturating_add(vis_ms);
                        out.reserve(wire_bytes);
                        out.write_u32(count as u32);
                        for _ in 0..count {
                            let mut item = g.ready.pop_front().unwrap();
                            if item.expire_at_ms != 0 {
                                g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                            }
                            item.attempts += 1;
                            let did = g.next_delivery_id;
                            g.next_delivery_id += 1;
                            let seq = item.seq;
                            let attempts = item.attempts;
                            delivery_ids.push(did);
                            out.write_u64(did);
                            out.write_u64(seq);
                            out.write_u32(attempts);
                            if let Some(slice) = item.payload.as_inline_slice() {
                                out.write_bytes(slice);
                            }
                            g.expirations.insert((expires_at_ms, did), ());
                            g.in_flight.insert(
                                did,
                                InFlightEntry {
                                    delivery_id: did,
                                    consumer_id: consumer_id.to_owned(),
                                    expires_at_ms,
                                    entry: item,
                                },
                            );
                        }
                        return Ok(delivery_ids);
                    }

                    // Spilled path: peek without popping or claiming so a blob read error never
                    // loses messages!
                    let mut peeked = Vec::with_capacity(count);
                    for item in g.ready.iter().take(count) {
                        peeked.push((item.seq, item.payload.clone()));
                    }
                    peeked_spilled = Some((fast_path, peeked));
                } else {
                    let mut live_indices = Vec::with_capacity(limit.min(g.live_ready_len()));
                    for (idx, item) in g.ready.iter().enumerate() {
                        if g.tombstones.contains(&item.seq) {
                            continue;
                        }
                        let item_wire = 24usize.saturating_add(item.payload.byte_len());
                        if count > 0 && wire_bytes.saturating_add(item_wire) > frame_budget {
                            break;
                        }
                        if wire_bytes.saturating_add(item_wire) > frame_budget {
                            return Err(DataError::InvalidFrame(format!(
                                "queue entry {} ({} bytes) exceeds max frame size",
                                item.seq,
                                item.payload.byte_len()
                            )));
                        }
                        if item.payload.is_spilled() {
                            any_spilled = true;
                        }
                        wire_bytes += item_wire;
                        live_indices.push(idx);
                        count += 1;
                        if count >= limit {
                            break;
                        }
                    }

                    if !any_spilled {
                        if fast_path {
                            out.reserve(wire_bytes);
                            out.write_u32(count as u32);
                            let mut popped = 0usize;
                            while popped < count {
                                let item = g.ready.pop_front().unwrap();
                                if g.tombstones.remove(&item.seq) {
                                    continue;
                                }
                                if item.expire_at_ms != 0 {
                                    g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                                }
                                g.total_acked += 1;
                                out.write_u64(0);
                                out.write_u64(item.seq);
                                out.write_u32(item.attempts + 1);
                                if let Some(slice) = item.payload.as_inline_slice() {
                                    out.write_bytes(slice);
                                }
                                popped += 1;
                            }
                            g.drain_front_tombstones();
                            return Ok(delivery_ids);
                        }

                        let now_ms = clock.now_ms();
                        let vis_ms = if visibility_timeout_ms == 0 {
                            g.default_visibility_ms
                        } else {
                            visibility_timeout_ms
                        };
                        let expires_at_ms = now_ms.saturating_add(vis_ms);
                        out.reserve(wire_bytes);
                        out.write_u32(count as u32);
                        let mut popped = 0usize;
                        while popped < count {
                            let mut item = g.ready.pop_front().unwrap();
                            if g.tombstones.remove(&item.seq) {
                                continue;
                            }
                            if item.expire_at_ms != 0 {
                                g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                            }
                            item.attempts += 1;
                            let did = g.next_delivery_id;
                            g.next_delivery_id += 1;
                            let seq = item.seq;
                            let attempts = item.attempts;
                            delivery_ids.push(did);
                            out.write_u64(did);
                            out.write_u64(seq);
                            out.write_u32(attempts);
                            if let Some(slice) = item.payload.as_inline_slice() {
                                out.write_bytes(slice);
                            }
                            g.expirations.insert((expires_at_ms, did), ());
                            g.in_flight.insert(
                                did,
                                InFlightEntry {
                                    delivery_id: did,
                                    consumer_id: consumer_id.to_owned(),
                                    expires_at_ms,
                                    entry: item,
                                },
                            );
                            popped += 1;
                        }
                        g.drain_front_tombstones();
                        return Ok(delivery_ids);
                    }

                    let mut peeked = Vec::with_capacity(count);
                    for idx in live_indices {
                        let item = &g.ready[idx];
                        peeked.push((item.seq, item.payload.clone()));
                    }
                    peeked_spilled = Some((fast_path, peeked));
                }
            }

            if let Some((fast_path, peeked)) = peeked_spilled {
                let mut resolved_map: HashMap<u64, Vec<u8>, FastBuildHasher> =
                    HashMap::with_capacity_and_hasher(peeked.len(), FastBuildHasher::new());
                let mut resolved_order = Vec::with_capacity(peeked.len());
                let mut actual_wire = 4usize;
                for (seq, val) in peeked {
                    let bytes = spiller.resolve_to_vec(&val)?;
                    actual_wire = actual_wire.saturating_add(24).saturating_add(bytes.len());
                    if actual_wire > frame_budget {
                        return Err(DataError::InvalidFrame(format!(
                            "queue entry {seq} resolved payload exceeds max frame size"
                        )));
                    }
                    resolved_order.push(seq);
                    resolved_map.insert(seq, bytes);
                }

                // Re-acquire lock, re-reap any entries that expired while reading blobs, and
                // pop/claim only the entries we resolved that are still live in `ready`.
                let mut claimed: Vec<(u64, u64, u32, Vec<u8>)> =
                    Vec::with_capacity(resolved_order.len());
                {
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let now_ms = clock.now_ms();
                    if !g.expirations.is_empty() || !g.wait_expirations.is_empty() {
                        g.reap_expired_locked(now_ms);
                    }
                    let vis_ms = if visibility_timeout_ms == 0 {
                        g.default_visibility_ms
                    } else {
                        visibility_timeout_ms
                    };
                    let expires_at_ms = now_ms.saturating_add(vis_ms);

                    for seq in resolved_order {
                        if !g.tombstones.is_empty() && g.tombstones.contains(&seq) {
                            continue;
                        }
                        let Some(pos) = g.ready.iter().position(|e| e.seq == seq) else {
                            continue;
                        };
                        let mut item = g.ready.remove(pos).unwrap();
                        if item.expire_at_ms != 0 {
                            g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                        }
                        let bytes = resolved_map.remove(&seq).unwrap();
                        if fast_path {
                            g.total_acked += 1;
                            claimed.push((0, seq, item.attempts + 1, bytes));
                        } else {
                            item.attempts += 1;
                            let did = g.next_delivery_id;
                            g.next_delivery_id += 1;
                            let attempts = item.attempts;
                            delivery_ids.push(did);
                            g.expirations.insert((expires_at_ms, did), ());
                            g.in_flight.insert(
                                did,
                                InFlightEntry {
                                    delivery_id: did,
                                    consumer_id: consumer_id.to_owned(),
                                    expires_at_ms,
                                    entry: item,
                                },
                            );
                            claimed.push((did, seq, attempts, bytes));
                        }
                    }
                    g.drain_front_tombstones();
                    if claimed.is_empty() && g.live_ready_len() > 0 {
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

    /// Inspect sequence numbers of currently in-flight `delivery_ids` WITHOUT removing them
    /// (used by durable `QueueAck` so WAL commit precedes in-memory mutation).
    pub fn peek_ack_seqs(&self, delivery_ids: &[u64]) -> Vec<u64> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::with_hasher(FastBuildHasher::new());
        let mut seqs = Vec::with_capacity(delivery_ids.len());
        for &did in delivery_ids {
            if let Some(inf) = g.in_flight.get(&did)
                && seen.insert(inf.entry.seq)
            {
                seqs.push(inf.entry.seq);
            }
        }
        seqs
    }

    /// Commit a WAL-persisted `QueueAck` for `delivery_ids` / `seqs`, also removing any seq that
    /// expired back to `ready` or was locally wait-expired during the WAL fsync so memory
    /// strictly matches WAL replay.
    pub fn commit_ack_dids_and_seqs(&self, delivery_ids: &[u64], seqs: &[u64]) -> u32 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut acked = 0u32;
        let mut acked_set = HashSet::with_hasher(FastBuildHasher::new());
        for &did in delivery_ids {
            if let Some(inf) = g.in_flight.remove(&did) {
                g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                g.total_acked += 1;
                acked += 1;
                acked_set.insert(inf.entry.seq);
            }
        }
        let mut missing_seqs = HashSet::with_hasher(FastBuildHasher::new());
        for &s in seqs {
            if !acked_set.contains(&s) {
                missing_seqs.insert(s);
            }
        }
        if !missing_seqs.is_empty() {
            let mut accounted = HashSet::with_hasher(FastBuildHasher::new());
            let mut i = 0;
            while i < g.ready.len() {
                let seq = g.ready[i].seq;
                if missing_seqs.contains(&seq) {
                    let item = g.ready.remove(i).unwrap();
                    if item.expire_at_ms != 0 {
                        g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                    }
                    if g.tombstones.remove(&seq) {
                        g.undo_local_expired(seq);
                    }
                    g.total_acked += 1;
                    acked += 1;
                    accounted.insert(seq);
                } else {
                    i += 1;
                }
            }
            for seq in missing_seqs {
                if !accounted.contains(&seq) && g.undo_local_expired(seq) {
                    g.total_acked += 1;
                    acked += 1;
                }
            }
            g.drain_front_tombstones();
        }
        acked
    }

    /// Acknowledge in-flight deliveries, permanently removing them.
    pub fn ack(&self, delivery_ids: &[u64]) -> (u32, Vec<u64>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut acked = 0u32;
        let mut acked_seqs = Vec::with_capacity(delivery_ids.len());
        for &did in delivery_ids {
            if let Some(inf) = g.in_flight.remove(&did) {
                g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                g.total_acked += 1;
                acked += 1;
                acked_seqs.push(inf.entry.seq);
            }
        }
        (acked, acked_seqs)
    }

    /// Negatively acknowledge in-flight deliveries, returning unexpired ones to the front of the
    /// queue for immediate redelivery and dropping any whose wait has already expired.
    pub fn nack(&self, delivery_ids: &[u64], now_ms: u64) -> u32 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let eff_now_ms = g.effective_now_ms(now_ms);
        let mut requeued = 0u32;
        for &did in delivery_ids.iter().rev() {
            if let Some(mut inf) = g.in_flight.remove(&did) {
                g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                if inf.entry.expire_at_ms != 0 && inf.entry.expire_at_ms <= eff_now_ms {
                    g.record_local_expired(inf.entry.seq);
                    continue;
                }
                inf.entry.payload.detach_owned();
                if inf.entry.expire_at_ms != 0 {
                    g.wait_expirations
                        .insert((inf.entry.expire_at_ms, inf.entry.seq), ());
                }
                g.ready.push_front(inf.entry);
                g.total_redelivered += 1;
                requeued += 1;
            }
        }
        if requeued > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        requeued
    }

    /// Reap waiting wait-expired messages and expired in-flight deliveries at `now_ms`,
    /// re-queueing unexpired in-flight entries and waking waiters.
    pub fn tick(&self, now_ms: u64) -> usize {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = g.reap_expired_locked(now_ms);
        if n > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        n
    }

    /// Returns `true` if there are locally-expired sequences awaiting WAL replication.
    pub fn has_pending_expired_seqs(&self) -> bool {
        !self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_expired_seqs
            .is_empty()
    }

    /// Peek up to `max_count` locally-expired sequences awaiting `WAL_CMD_QUEUE_EXPIRE_SEQS`
    /// replication, excluding any sequence in `exclude` (e.g. sequences being acknowledged in
    /// the same WAL batch). Returns sequences sorted ascending for deterministic WAL records.
    pub fn peek_pending_expired_seqs(&self, max_count: usize, exclude: &[u64]) -> Vec<u64> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.pending_expired_seqs.is_empty() || max_count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(g.pending_expired_seqs.len().min(max_count));
        for &seq in &g.pending_expired_seqs {
            if !exclude.is_empty() && exclude.contains(&seq) {
                continue;
            }
            out.push(seq);
            if out.len() >= max_count {
                break;
            }
        }
        out.sort_unstable();
        out
    }

    /// Commit a `WAL_CMD_QUEUE_EXPIRE_SEQS` batch on the live leader after WAL commit succeeds,
    /// moving the sequences from `pending_expired_seqs` into `replicated_expired`.
    pub fn commit_expire_seqs(&self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut fallback: Option<HashSet<u64, FastBuildHasher>> = None;
        for &seq in seqs {
            if g.pending_expired_seqs.remove(&seq) {
                g.replicated_expired += 1;
            } else {
                fallback
                    .get_or_insert_with(|| HashSet::with_hasher(FastBuildHasher::new()))
                    .insert(seq);
            }
        }
        if let Some(set) = fallback {
            let mut i = 0;
            while i < g.ready.len() {
                let seq = g.ready[i].seq;
                if set.contains(&seq) && !g.tombstones.contains(&seq) {
                    let item = g.ready.remove(i).unwrap();
                    if item.expire_at_ms != 0 {
                        g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                    }
                    g.replicated_expired += 1;
                } else {
                    i += 1;
                }
            }
            g.drain_front_tombstones();
        }
    }

    /// Remove specific expired sequence numbers during WAL replay or Raft state machine apply.
    pub fn replay_expire_seqs(&self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.wal_tracked = true;
        let seq_set: HashSet<u64, FastBuildHasher> = seqs.iter().copied().collect();
        let mut accounted: HashSet<u64, FastBuildHasher> =
            HashSet::with_hasher(FastBuildHasher::new());
        let mut removed = 0u64;
        let mut i = 0;
        while i < g.ready.len() {
            let seq = g.ready[i].seq;
            if seq_set.contains(&seq) {
                let item = g.ready.remove(i).unwrap();
                if item.expire_at_ms != 0 {
                    g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                }
                if g.tombstones.remove(&seq) {
                    g.pending_expired_seqs.remove(&seq);
                }
                accounted.insert(seq);
                removed += 1;
            } else {
                i += 1;
            }
        }
        for seq in seq_set {
            if !accounted.contains(&seq) && g.pending_expired_seqs.remove(&seq) {
                removed += 1;
            }
        }
        g.replicated_expired += removed;
        g.drain_front_tombstones();
    }

    /// Remove specific acknowledged sequence numbers during WAL replay (reconstructing durable
    /// queue state after a crash/restart).
    pub fn replay_ack_seqs(&self, seqs: &[u64]) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.wal_tracked = true;
        if seqs.is_empty() {
            return;
        }
        let seq_set: HashSet<u64, FastBuildHasher> = seqs.iter().copied().collect();
        let mut accounted: HashSet<u64, FastBuildHasher> =
            HashSet::with_hasher(FastBuildHasher::new());
        let mut removed = 0u64;
        let mut i = 0;
        while i < g.ready.len() {
            let seq = g.ready[i].seq;
            if seq_set.contains(&seq) {
                let item = g.ready.remove(i).unwrap();
                if item.expire_at_ms != 0 {
                    g.wait_expirations.remove(&(item.expire_at_ms, item.seq));
                }
                if g.tombstones.remove(&seq) {
                    g.undo_local_expired(seq);
                }
                accounted.insert(seq);
                removed += 1;
            } else {
                i += 1;
            }
        }
        for seq in seq_set {
            if !accounted.contains(&seq) && g.pending_expired_seqs.remove(&seq) {
                removed += 1;
            }
        }
        g.total_acked += removed;
        g.drain_front_tombstones();
    }

    pub fn stats(&self, now_ms: u64) -> QueueStatsResp {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.expirations.is_empty() || !g.wait_expirations.is_empty() {
            g.reap_expired_locked(now_ms);
        }
        QueueStatsResp {
            queued: g.live_ready_len() as u64,
            in_flight: g.in_flight.len() as u64,
            total_enqueued: g.total_enqueued,
            total_acked: g.total_acked,
            total_redelivered: g.total_redelivered,
            single_reader: g.single_reader,
            oldest_queued_age: g.oldest_queued_age_ms(now_ms).map(Duration::from_millis),
            total_expired: g.total_expired(),
        }
    }

    /// Estimate the serialized byte size produced by [`Self::encode_snapshot`].
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut total = 44usize;
        for entry in &g.ready {
            if !g.tombstones.is_empty() && g.tombstones.contains(&entry.seq) {
                continue;
            }
            total = total
                .saturating_add(25)
                .saturating_add(entry.payload.byte_len());
        }
        for inf in g.in_flight.values() {
            total = total
                .saturating_add(25)
                .saturating_add(inf.entry.payload.byte_len());
        }
        total
    }

    /// Capture a point-in-time frozen snapshot with O(1) `Arc::clone` per payload so
    /// serialization can run off the Raft actor thread.
    pub fn capture_snapshot(&self) -> FrozenQueue {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut estimated_bytes = 44usize;
        let mut entries = Vec::with_capacity(g.live_ready_len() + g.in_flight.len());
        for entry in &g.ready {
            if !g.tombstones.is_empty() && g.tombstones.contains(&entry.seq) {
                continue;
            }
            estimated_bytes = estimated_bytes
                .saturating_add(25)
                .saturating_add(entry.payload.byte_len());
            entries.push((
                entry.seq,
                entry.attempts,
                entry.expire_at_ms,
                entry.payload.clone(),
            ));
        }
        for inf in g.in_flight.values() {
            estimated_bytes = estimated_bytes
                .saturating_add(25)
                .saturating_add(inf.entry.payload.byte_len());
            entries.push((
                inf.entry.seq,
                inf.entry.attempts,
                inf.entry.expire_at_ms,
                inf.entry.payload.clone(),
            ));
        }
        FrozenQueue {
            next_seq: g.next_seq,
            total_enqueued: g.total_enqueued,
            total_acked: g.total_acked,
            total_redelivered: g.total_redelivered,
            total_expired: g.total_expired(),
            entries,
            estimated_bytes,
        }
    }

    /// Encode canonical self-contained binary state for Raft snapshotting.
    ///
    /// Unacknowledged `in_flight` entries are folded back into `ready` ordered by `seq`,
    /// matching WAL crash-recovery semantics.
    pub fn encode_snapshot(
        &self,
        spiller: &BlobSpiller,
        w: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.capture_snapshot().encode(spiller, w)
    }

    /// Restore queue state from a snapshot produced by [`Self::encode_snapshot`].
    pub fn restore_snapshot(
        &self,
        spiller: &BlobSpiller,
        r: &mut BinReader<'_>,
        now_ms: u64,
    ) -> Result<(), DataError> {
        let next_seq = r.read_u64()?;
        let total_enqueued = r.read_u64()?;
        let total_acked = r.read_u64()?;
        let total_redelivered = r.read_u64()?;
        let total_expired = r.read_u64()?;
        let count = r.read_checked_count(25)?;
        let mut ready = VecDeque::with_capacity(count);
        let mut wait_expirations = BTreeMap::new();
        for _ in 0..count {
            let seq = r.read_u64()?;
            let attempts = r.read_u32()?;
            let expire_at_ms = r.read_u64()?;
            let payload = spiller.decode_wal_value(r)?;
            if expire_at_ms != 0 {
                wait_expirations.insert((expire_at_ms, seq), ());
            }
            ready.push_back(QueueEntry {
                seq,
                attempts,
                put_stamp: put_stamp(now_ms),
                expire_at_ms,
                payload,
            });
        }

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.next_seq = next_seq;
        g.next_delivery_id = 1;
        g.total_enqueued = total_enqueued;
        g.total_acked = total_acked;
        g.total_redelivered = total_redelivered;
        g.replicated_expired = total_expired;
        g.unreplicated_expired = 0;
        g.pending_expired_seqs.clear();
        g.tombstones.clear();
        g.max_reaped_ms = 0;
        g.wal_tracked = true;
        g.ready = ready;
        g.wait_expirations = wait_expirations;
        g.in_flight.clear();
        g.expirations.clear();
        if g.waiters > 0 {
            self.cv.notify_all();
        }
        Ok(())
    }
}

/// Point-in-time frozen snapshot of a [`QueueObject`] captured with O(1) `Arc::clone` payload
/// handles so serialization can execute off the Raft actor thread.
pub struct FrozenQueue {
    next_seq: u64,
    total_enqueued: u64,
    total_acked: u64,
    total_redelivered: u64,
    total_expired: u64,
    entries: Vec<(u64, u32, u64, StoredValue)>,
    estimated_bytes: usize,
}

impl FrozenQueue {
    /// Estimated serialized byte length of this frozen queue snapshot.
    #[inline]
    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes
    }

    /// Encode this frozen queue into the canonical `RVDS` v3 queue body format.
    pub fn encode(mut self, spiller: &BlobSpiller, w: &mut BinWriter) -> Result<(), DataError> {
        w.write_u64(self.next_seq);
        w.write_u64(self.total_enqueued);
        w.write_u64(self.total_acked);
        w.write_u64(self.total_redelivered);
        w.write_u64(self.total_expired);

        self.entries.sort_unstable_by_key(|e| e.0);
        w.write_u32(self.entries.len() as u32);
        for (seq, attempts, expire_at_ms, payload) in &self.entries {
            w.write_u64(*seq);
            w.write_u32(*attempts);
            w.write_u64(*expire_at_ms);
            spiller.encode_wal_value(payload, true, w)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rvisor_blob::MemoryStore;

    use super::*;
    use crate::util::ManualClock;

    struct Fixture {
        queue: QueueObject,
        clock: ManualClock,
        spiller: BlobSpiller,
    }

    impl Fixture {
        fn new(single_reader: bool, start_ms: u64) -> Self {
            Self {
                queue: QueueObject::new(single_reader, 500, 0),
                clock: ManualClock::new(start_ms),
                spiller: BlobSpiller::new(Arc::new(MemoryStore::new()), 1 << 20),
            }
        }

        fn put(&self, payload: &[u8]) -> QueuePutResp {
            self.put_with_wait(payload, 0)
        }

        fn put_with_wait(&self, payload: &[u8], max_wait_ms: u64) -> QueuePutResp {
            self.queue.put_batch(
                vec![StoredValue::from_slice(payload)],
                max_wait_ms,
                &self.clock,
            )
        }

        fn get(&self, max_items: u32) -> Vec<u64> {
            let mut out = BinWriter::new();
            self.queue
                .get_into_writer(
                    "c",
                    max_items,
                    0,
                    0,
                    false,
                    &self.clock,
                    &self.spiller,
                    &AtomicBool::new(false),
                    None,
                    &mut out,
                )
                .unwrap()
        }

        fn get_decoded(&self, max_items: u32, auto_ack: bool) -> Vec<(u64, u64, u32, Vec<u8>)> {
            let mut out = BinWriter::new();
            self.queue
                .get_into_writer(
                    "c",
                    max_items,
                    0,
                    0,
                    auto_ack,
                    &self.clock,
                    &self.spiller,
                    &AtomicBool::new(false),
                    None,
                    &mut out,
                )
                .unwrap();
            let mut r = BinReader::new(out.as_slice());
            let count = r.read_u32().unwrap();
            let mut items = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let did = r.read_u64().unwrap();
                let seq = r.read_u64().unwrap();
                let attempts = r.read_u32().unwrap();
                let payload = r.read_bytes_vec().unwrap();
                items.push((did, seq, attempts, payload));
            }
            items
        }

        fn age_ms(&self) -> Option<u64> {
            self.queue
                .stats(self.clock.now_ms())
                .oldest_queued_age
                .map(|age| age.as_millis() as u64)
        }
    }

    #[test]
    fn put_stamp_fits_in_the_padding_queue_entry_already_had() {
        assert_eq!(
            size_of::<QueueEntry>(),
            size_of::<u64>() + size_of::<u64>() + size_of::<u64>() + size_of::<StoredValue>()
        );
    }

    #[test]
    fn age_is_absent_unless_a_message_is_queued() {
        let f = Fixture::new(false, 10_000);
        assert_eq!(f.age_ms(), None);

        f.put(b"a");
        assert_eq!(f.age_ms(), Some(0));
        f.clock.advance_ms(250);
        assert_eq!(f.age_ms(), Some(250));

        let dids = f.get(1);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!((st.queued, st.in_flight), (0, 1));
        assert_eq!(st.oldest_queued_age, None);

        f.queue.ack(&dids);
        assert_eq!(f.age_ms(), None);
    }

    #[test]
    fn age_follows_the_head_as_never_delivered_messages_leave() {
        let f = Fixture::new(true, 10_000);
        f.put(b"a");
        f.clock.advance_ms(400);
        f.put(b"b");
        f.clock.advance_ms(600);
        assert_eq!(f.age_ms(), Some(1_000));

        assert!(
            f.get(1).is_empty(),
            "single-reader fast path leaves nothing in flight"
        );
        assert_eq!(f.age_ms(), Some(600));

        f.get(1);
        assert_eq!(f.age_ms(), None);
    }

    #[test]
    fn redelivered_message_has_waited_since_it_was_first_put() {
        let f = Fixture::new(false, 10_000);
        f.put(b"a");
        f.clock.advance_ms(400);
        f.put(b"b");
        f.clock.advance_ms(100);

        let a = f.get(1);
        f.clock.advance_ms(100);
        assert_eq!(
            f.age_ms(),
            Some(200),
            "a is in flight, b is the oldest queued"
        );

        assert_eq!(f.queue.nack(&a, f.clock.now_ms()), 1);
        assert_eq!(f.age_ms(), Some(600), "a is back with its first put time");

        f.get(1);
        f.clock.advance_ms(499);
        assert_eq!(f.age_ms(), Some(699), "a is in flight again");
        f.clock.advance_ms(1);
        assert_eq!(
            f.age_ms(),
            Some(1_100),
            "a's visibility timeout returned it"
        );
    }

    #[test]
    fn oldest_is_found_among_redelivered_messages_that_came_back_out_of_put_order() {
        let f = Fixture::new(false, 10_000);
        f.put(b"a");
        f.clock.advance_ms(100);
        f.put(b"b");
        f.clock.advance_ms(100);
        let a = f.get(1);
        let b = f.get(1);
        f.queue.nack(&a, f.clock.now_ms());
        f.queue.nack(&b, f.clock.now_ms());
        f.put(b"c");
        f.clock.advance_ms(800);

        // ready = [b, a, c]: the head is b, the oldest is a.
        assert_eq!(f.age_ms(), Some(1_000));
        f.get(1);
        assert_eq!(f.age_ms(), Some(1_000));
        f.get(1);
        assert_eq!(f.age_ms(), Some(800));
    }

    #[test]
    fn age_never_exceeds_the_true_wait_when_the_clock_misbehaves() {
        let f = Fixture::new(false, u64::from(u32::MAX) - 99);
        f.put(b"a");
        f.clock.advance_ms(500);
        assert_eq!(
            f.age_ms(),
            Some(500),
            "stamp and now on either side of 2^32 ms"
        );

        f.clock.set_ms(u64::from(u32::MAX) - 5_000);
        assert_eq!(f.age_ms(), Some(0), "clock stepped back");

        let put_ms = u64::from(u32::MAX) - 99;
        f.clock.set_ms(put_ms + (1 << 31) - 1);
        assert_eq!(f.age_ms(), Some((1 << 31) - 1));
        f.clock.set_ms(put_ms + (1 << 31));
        assert_eq!(f.age_ms(), Some(0), "past the 2^31 ms horizon");
    }

    #[test]
    fn replayed_and_restored_messages_are_measured_from_replay_and_restore() {
        let f = Fixture::new(false, 10_000);
        f.put(b"a");
        f.clock.advance_ms(100);
        f.put(b"b");
        f.get(1);
        f.clock.advance_ms(5_000);
        let mut snap = BinWriter::new();
        f.queue.encode_snapshot(&f.spiller, &mut snap).unwrap();

        let restored = Fixture::new(false, 90_000);
        restored
            .queue
            .restore_snapshot(
                &restored.spiller,
                &mut BinReader::new(snap.as_slice()),
                restored.clock.now_ms(),
            )
            .unwrap();
        let st = restored.queue.stats(restored.clock.now_ms());
        assert_eq!((st.queued, st.in_flight), (2, 0));
        assert_eq!(restored.age_ms(), Some(0));
        restored.clock.advance_ms(300);
        assert_eq!(restored.age_ms(), Some(300));

        let replayed = Fixture::new(false, 70_000);
        replayed
            .queue
            .commit_put_batch(0, 0, vec![StoredValue::from_slice(b"a")], &replayed.clock);
        assert_eq!(replayed.age_ms(), Some(0));
        replayed.clock.advance_ms(40);
        assert_eq!(replayed.age_ms(), Some(40));
    }

    #[test]
    fn expired_message_never_delivered_on_any_get_path() {
        // Test single-reader fast path, auto-ack on multi-reader, and visibility leases.
        for &(single_reader, auto_ack) in &[(true, false), (false, true), (false, false)] {
            let f = Fixture::new(single_reader, 10_000);
            f.put_with_wait(b"short", 100);
            f.clock.advance_ms(50);
            f.put_with_wait(b"long", 500);
            // At t=10_100, "short" expires (expire_at_ms == 10_100 <= 10_100), "long" is alive.
            f.clock.advance_ms(50);
            let items = f.get_decoded(10, auto_ack);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].3, b"long");
            let st = f.queue.stats(f.clock.now_ms());
            assert_eq!(st.queued, 0);
            assert_eq!(st.total_expired, 1);
            if single_reader || auto_ack {
                assert_eq!(items[0].0, 0);
                assert_eq!(st.in_flight, 0);
                assert_eq!(st.total_acked, 1);
            } else {
                assert_ne!(items[0].0, 0);
                assert_eq!(st.in_flight, 1);
            }
        }
    }

    #[test]
    fn out_of_order_waits_expire_independently_and_keep_stats_and_backlog_accurate() {
        let f = Fixture::new(false, 1_000);
        // Put order: a (wait 500 -> 1500), b (wait 100 -> 1100), c (no limit), d (wait 200 -> 1200)
        assert_eq!(f.put_with_wait(b"a", 500).backlog, 1);
        f.clock.advance_ms(10); // t=1010
        assert_eq!(f.put_with_wait(b"b", 90).backlog, 2); // expire 1100
        f.clock.advance_ms(10); // t=1020
        assert_eq!(f.put_with_wait(b"c", 0).backlog, 3); // no limit
        f.clock.advance_ms(10); // t=1030
        assert_eq!(f.put_with_wait(b"d", 170).backlog, 4); // expire 1200

        // Advance to t=1100: only b (middle of ready!) expires.
        f.clock.set_ms(1_100);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!(st.queued, 3);
        assert_eq!(st.total_expired, 1);
        assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(100)));

        // Advance to t=1200 and put e (no limit): d expires on put; backlog excludes b and d.
        f.clock.set_ms(1_200);
        let put_e = f.put_with_wait(b"e", 0);
        assert_eq!(put_e.backlog, 3); // live: a(1500), c(inf), e(inf)
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!(st.queued, 3);
        assert_eq!(st.total_expired, 2);
        assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(200)));

        // Advance to t=1500: a expires too; oldest queued is now c (put at t=1020 -> age 480ms).
        f.clock.set_ms(1_500);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!(st.queued, 2);
        assert_eq!(st.total_expired, 3);
        assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(480)));

        // Get delivers only c and e (never a, b, d).
        let items = f.get_decoded(10, true);
        let payloads: Vec<&[u8]> = items.iter().map(|i| i.3.as_slice()).collect();
        assert_eq!(payloads, vec![b"c".as_slice(), b"e".as_slice()]);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!(st.queued, 0);
        assert_eq!(st.total_acked, 2);
        assert_eq!(st.total_expired, 3);
        assert_eq!(st.oldest_queued_age, None);
    }

    #[test]
    fn out_of_order_backlog_and_compaction_are_exact() {
        let f = Fixture::new(true, 1_000);
        // Put 1 long-lived head, then 100 short-lived middle entries, then 1 no-limit tail.
        assert_eq!(f.put_with_wait(b"head", 10_000).backlog, 1);
        f.clock.advance_ms(10); // t=1010
        for i in 0..100u32 {
            let r = f.put_with_wait(&i.to_le_bytes(), 100);
            assert_eq!(r.backlog, u64::from(i) + 2);
        }
        f.clock.advance_ms(10); // t=1020
        assert_eq!(f.put_with_wait(b"tail", 0).backlog, 102);

        // Expire all 100 middle entries (t=1110) — triggers compaction (>= 64 tombstones & >= half).
        f.clock.set_ms(1_110);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!(st.queued, 2);
        assert_eq!(st.total_expired, 100);
        assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(110)));
        {
            let g = f.queue.inner.lock().unwrap();
            assert!(
                g.tombstones.is_empty(),
                "compaction should clear tombstones"
            );
            assert_eq!(g.ready.len(), 2);
        }

        // Now expire head too (t=11_000): oldest_queued_age should switch to tail (put at 1020).
        f.clock.set_ms(11_000);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!(st.queued, 1);
        assert_eq!(st.total_expired, 101);
        assert_eq!(st.oldest_queued_age, Some(Duration::from_millis(9_980)));

        let items = f.get_decoded(10, false);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].3, b"tail");
    }

    #[test]
    fn in_flight_message_acked_after_expiry_succeeds_but_nack_or_timeout_drops_it() {
        let f = Fixture::new(false, 5_000);
        f.put_with_wait(b"ack-me", 100);
        f.put_with_wait(b"nack-me", 100);
        f.put_with_wait(b"timeout-me", 100);
        f.put_with_wait(b"still-valid", 5_000);

        let items = f.get_decoded(4, false);
        assert_eq!(items.len(), 4);
        let (did_ack, did_nack, did_timeout, did_valid) =
            (items[0].0, items[1].0, items[2].0, items[3].0);

        // Advance past the 100ms wait, before the 500ms visibility timeout.
        f.clock.advance_ms(200);

        // In-flight ack still succeeds after wait expiry.
        let (acked, seqs) = f.queue.ack(&[did_ack]);
        assert_eq!(acked, 1);
        assert_eq!(seqs, vec![0]);

        // Nack after wait expiry drops the message and counts total_expired, NOT total_redelivered.
        let requeued = f.queue.nack(&[did_nack], f.clock.now_ms());
        assert_eq!(requeued, 0);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!(st.queued, 0);
        assert_eq!(st.in_flight, 2);
        assert_eq!(st.total_acked, 1);
        assert_eq!(st.total_redelivered, 0);
        assert_eq!(st.total_expired, 1);

        // Advance past the 500ms visibility timeout: did_timeout drops, did_valid is redelivered.
        f.clock.advance_ms(400);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!(st.queued, 1);
        assert_eq!(st.in_flight, 0);
        assert_eq!(st.total_redelivered, 1);
        assert_eq!(st.total_expired, 2);

        let redelivered = f.get_decoded(10, false);
        assert_eq!(redelivered.len(), 1);
        assert_eq!(redelivered[0].3, b"still-valid");
        assert_eq!(redelivered[0].2, 2);
        let _ = did_timeout;
        let _ = did_valid;
    }

    #[test]
    fn backwards_clock_step_never_double_counts_or_resurrects_expired_messages() {
        let f = Fixture::new(false, 10_000);
        f.put_with_wait(b"a", 100);
        f.put_with_wait(b"b", 300);

        f.clock.set_ms(10_150);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!((st.queued, st.total_expired), (1, 1));

        // Step clock backwards before "a"'s expiry; "a" stays gone and count stays 1.
        f.clock.set_ms(9_000);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!((st.queued, st.total_expired), (1, 1));

        // Putting a new message with wait 50 after backwards step uses monotonic effective time
        // (10_150 + 50 = 10_200), so it does not expire immediately.
        let r = f.put_with_wait(b"c", 50);
        assert_eq!(r.backlog, 2);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!((st.queued, st.total_expired), (2, 1));

        // Advance to 10_200: "c" expires, "b" (10_300) remains.
        f.clock.set_ms(10_200);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!((st.queued, st.total_expired), (1, 2));
        let items = f.get_decoded(10, false);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].3, b"b");
    }

    #[test]
    fn durable_two_counter_expiry_replication_and_snapshot_roundtrip() {
        let f = Fixture::new(false, 1_000);
        let (seq0, exp0) = f.queue.reserve_put(2, 100, f.clock.now_ms());
        assert_eq!((seq0, exp0), (0, 1_100));
        f.queue.commit_put_batch(
            seq0,
            exp0,
            vec![
                StoredValue::from_slice(b"m0"),
                StoredValue::from_slice(b"m1"),
            ],
            &f.clock,
        );
        let (seq2, exp2) = f.queue.reserve_put(1, 500, f.clock.now_ms());
        assert_eq!((seq2, exp2), (2, 1_500));
        f.queue
            .commit_put_batch(seq2, exp2, vec![StoredValue::from_slice(b"m2")], &f.clock);

        // Advance past m0/m1 expiry: locally expired, pending replication.
        f.clock.set_ms(1_200);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!((st.queued, st.total_expired), (1, 2));
        let pending = f.queue.peek_pending_expired_seqs(10, &[]);
        assert_eq!(pending, vec![0, 1]);

        // Commit replication record: total_expired stays 2 (never double-counted).
        f.queue.commit_expire_seqs(&pending);
        assert!(!f.queue.has_pending_expired_seqs());
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!((st.queued, st.total_expired), (1, 2));

        // Verify snapshot preserves expire_at_ms of m2 and total_expired == 2, and size estimate.
        let est = f.queue.estimated_snapshot_bytes();
        let mut snap = BinWriter::new();
        f.queue.encode_snapshot(&f.spiller, &mut snap).unwrap();
        assert_eq!(snap.as_slice().len(), est);

        // Restore on another node at t=1_400: m2 is still alive until 1_500, total_expired == 2.
        let r = Fixture::new(false, 1_400);
        r.queue
            .restore_snapshot(&r.spiller, &mut BinReader::new(snap.as_slice()), 1_400)
            .unwrap();
        let st = r.queue.stats(r.clock.now_ms());
        assert_eq!((st.queued, st.total_expired), (1, 2));

        // At t=1_500, m2 expires at its original absolute time (not restarted on restore).
        r.clock.set_ms(1_500);
        let st = r.queue.stats(r.clock.now_ms());
        assert_eq!((st.queued, st.total_expired), (0, 3));
    }

    #[test]
    fn replay_put_does_not_reap_before_subsequent_ack_record() {
        let f = Fixture::new(false, 100_000);
        f.queue
            .replay_put_batch(0, 1_100, vec![StoredValue::from_slice(b"acked")], 100_000);
        f.queue.replay_ack_seqs(&[0]);
        let st = f.queue.stats(100_000);
        assert_eq!((st.queued, st.total_acked, st.total_expired), (0, 1, 0));
    }
}
