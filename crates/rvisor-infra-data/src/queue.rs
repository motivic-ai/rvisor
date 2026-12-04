//! High-throughput `Queue` primitive built on the Ring model with a shared consumer cursor,
//! zero-overhead single-reader fast path, and competing multi-reader visibility leases + ack/nack.

use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rvisor_blob::BlobId;

use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{
    BinReader, BinWriter, MAX_DATA_FRAME_LEN, MAX_QUEUE_PEEK_LIMIT, MAX_QUEUE_PEEK_PREVIEW_BYTES,
    QueuePeekState, QueuePutResp, QueueStatsResp,
};
use crate::ring::MAX_LONG_POLL_WAIT_MS;
use crate::service::MutationCheck;
use crate::util::{Clock, FastBuildHasher};

/// Default queue visibility timeout when client specifies `0` (30 seconds).
pub const DEFAULT_QUEUE_VISIBILITY_TTL_MS: u64 = 30_000;

/// Minimum dead (tombstoned) entries in the middle of `ready` before triggering a compaction pass
/// once dead entries reach at least half of `ready.len()`.
const COMPACT_MIN_TOMBSTONES: usize = 64;

/// Threshold on `in_flight.len()` above which `QueuePeek` builds an on-demand
/// `BTreeMap` ordered index (at or below this size a bounded scan avoids allocation).
const PEEK_INDEX_BUILD_THRESHOLD: usize = 256;

/// Idle duration (ms) after the last `QueuePeek` before the on-demand in-flight peek index is dropped.
const PEEK_INDEX_IDLE_MS: u64 = 30_000;

/// Maximum candidate entries examined under the queue mutex in one `QueuePeek` lock hold.
const PEEK_MAX_SCAN_STEPS: usize = 4_096;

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
    /// Length of the prefix `ready[..front_unsorted]` whose `seq` order is not guaranteed
    /// ascending (entries pushed to the front on redelivery, or a mixed durable/non-durable put
    /// race). Invariant: `front_unsorted <= ready.len()` and `ready[front_unsorted..]` is strictly
    /// ascending in `seq`.
    front_unsorted: usize,
    in_flight: HashMap<u64, InFlightEntry, FastBuildHasher>,
    /// On-demand ordered index (`seq -> delivery_id`) for `in_flight`.
    in_flight_by_seq: Option<BTreeMap<u64, u64>>,
    /// Clock timestamp (`now_ms`) of the most recent `QueuePeek`, for dropping the idle peek index.
    last_peek_ms: u64,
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
    /// Monotonic count of expired messages (incremented once when a message expires locally or
    /// when a WAL expiry record removes a message not already expired locally).
    total_expired: u64,
    /// Messages expired locally on a WAL-tracked queue whose `WAL_CMD_QUEUE_EXPIRE_SEQS` record
    /// has not yet committed.
    pending_expired_seqs: HashSet<u64, FastBuildHasher>,
    expire_flush_in_flight: bool,
    /// Ready sequences currently pinned by an in-flight durable fast-path `QueueGet` WAL commit.
    /// While pinned, they are absent from `wait_expirations` and skipped by concurrent readers.
    pinned_ready_seqs: HashSet<u64, FastBuildHasher>,
    /// In-flight delivery IDs currently pinned by an in-flight durable `QueueAck` WAL commit.
    /// While pinned, they are absent from `expirations` and skipped by `nack` and non-durable `ack`.
    /// The value is true if a refused delivery must be returned when the ACK fails.
    pinned_in_flight_dids: HashMap<u64, bool, FastBuildHasher>,
    /// `true` once a durable/replicated put, replay, or snapshot restore has touched this queue
    /// (avoids allocating `pending_expired_seqs` on purely non-durable queues).
    wal_tracked: bool,
    waiters: usize,
    closed: bool,
}

enum SelectedReady {
    Prefix(usize),
    Indices(Vec<usize>),
}

impl QueueInner {
    fn replay_expired(&mut self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        self.wal_tracked = true;
        let mut newly_expired = 0u64;
        let mut remaining_for_in_flight: Option<HashSet<u64, FastBuildHasher>> = None;
        for &seq in seqs {
            self.drain_front_tombstones();
            if let Some(idx) = self.find_ready_index(seq) {
                if idx == 0 {
                    let item = self.pop_ready_front().unwrap();
                    self.remove_wait_expiry(item.expire_at_ms, item.seq);
                    self.pinned_ready_seqs.remove(&seq);
                    self.pending_expired_seqs.remove(&seq);
                    if !self.tombstones.remove(&seq) {
                        newly_expired += 1;
                    }
                } else {
                    let exp = self.ready[idx].expire_at_ms;
                    self.remove_wait_expiry(exp, seq);
                    self.pinned_ready_seqs.remove(&seq);
                    self.pending_expired_seqs.remove(&seq);
                    if self.tombstones.insert(seq) {
                        newly_expired += 1;
                    }
                }
            } else if !self.in_flight.is_empty() {
                remaining_for_in_flight
                    .get_or_insert_with(|| HashSet::with_hasher(FastBuildHasher::new()))
                    .insert(seq);
            } else {
                self.pending_expired_seqs.remove(&seq);
            }
        }
        if let Some(mut rem) = remaining_for_in_flight {
            newly_expired += self.remove_in_flight_seqs(&mut rem);
            for seq in rem {
                self.pending_expired_seqs.remove(&seq);
            }
        }
        self.total_expired += newly_expired;
        self.drain_front_tombstones();
        self.maybe_compact_ready();
    }

    #[inline]
    fn live_ready_len(&self) -> usize {
        self.ready.len() - self.tombstones.len()
    }

    #[inline]
    fn available_ready_len(&self) -> usize {
        self.ready.len() - self.tombstones.len() - self.pinned_ready_seqs.len()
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
        self.total_expired += 1;
        if self.wal_tracked {
            self.pending_expired_seqs.insert(seq);
        }
    }

    #[inline]
    fn maybe_drop_idle_peek_index(&mut self, now_ms: u64) {
        if self.in_flight_by_seq.is_none() {
            return;
        }
        if self.last_peek_ms > now_ms.saturating_add(PEEK_INDEX_IDLE_MS) {
            // The clock stepped back by more than the idle period: count from now. A caller
            // that read its time just before a peek is behind by far less and must not rewind it.
            self.last_peek_ms = now_ms;
        } else if now_ms.saturating_sub(self.last_peek_ms) >= PEEK_INDEX_IDLE_MS {
            self.in_flight_by_seq = None;
            self.last_peek_ms = 0;
        }
    }

    #[inline]
    fn push_ready_front(&mut self, entry: QueueEntry) {
        if self.front_unsorted > 0 || self.ready.front().is_some_and(|f| entry.seq >= f.seq) {
            self.front_unsorted += 1;
        }
        self.ready.push_front(entry);
    }

    #[inline]
    fn pop_ready_front(&mut self) -> Option<QueueEntry> {
        let entry = self.ready.pop_front()?;
        self.front_unsorted = self.front_unsorted.saturating_sub(1);
        Some(entry)
    }

    #[inline]
    fn remove_ready_at(&mut self, idx: usize) -> QueueEntry {
        let entry = self.ready.remove(idx).expect("valid ready index");
        if idx < self.front_unsorted {
            self.front_unsorted -= 1;
        }
        entry
    }

    #[inline]
    fn remove_in_flight(&mut self, did: u64) -> Option<InFlightEntry> {
        let inf = self.in_flight.remove(&did)?;
        if let Some(idx) = &mut self.in_flight_by_seq {
            idx.remove(&inf.entry.seq);
            if self.in_flight.is_empty() {
                self.in_flight_by_seq = None;
                self.last_peek_ms = 0;
            }
        }
        Some(inf)
    }

    /// Remove any in-flight deliveries whose `seq` is in `seq_set`, releasing their visibility
    /// expirations, durable-ack pins, pending expiries, and peek index entries. Callers check
    /// `!self.in_flight.is_empty()` first so pure followers and start-up replay pay nothing.
    fn remove_in_flight_seqs(&mut self, seq_set: &mut HashSet<u64, FastBuildHasher>) -> u64 {
        let dids: Vec<u64> = if let Some(ref idx) = self.in_flight_by_seq {
            seq_set
                .iter()
                .filter_map(|seq| idx.get(seq).copied())
                .collect()
        } else {
            self.in_flight
                .iter()
                .filter_map(|(&did, inf)| seq_set.contains(&inf.entry.seq).then_some(did))
                .collect()
        };
        let mut removed = 0u64;
        for did in dids {
            self.pinned_in_flight_dids.remove(&did);
            if let Some(inf) = self.remove_in_flight(did) {
                self.expirations
                    .remove(&(inf.expires_at_ms, inf.delivery_id));
                self.pending_expired_seqs.remove(&inf.entry.seq);
                if seq_set.remove(&inf.entry.seq) {
                    removed += 1;
                }
            }
        }
        removed
    }

    #[inline]
    fn push_ready_batch(
        &mut self,
        first_seq: u64,
        expire_at_ms: u64,
        stamp: u32,
        items: Vec<StoredValue>,
    ) -> u64 {
        let end_seq = first_seq + items.len() as u64;
        if end_seq > self.next_seq {
            self.next_seq = end_seq;
        }
        if !items.is_empty()
            && let Some(last) = self.ready.back()
            && first_seq <= last.seq
        {
            self.front_unsorted = self.ready.len();
        }
        for (i, payload) in items.into_iter().enumerate() {
            let seq = first_seq + i as u64;
            self.total_enqueued += 1;
            if expire_at_ms != 0 {
                self.wait_expirations.insert((expire_at_ms, seq), ());
            }
            self.ready.push_back(QueueEntry {
                seq,
                attempts: 0,
                put_stamp: stamp,
                expire_at_ms,
                payload,
            });
        }
        end_seq
    }

    #[inline]
    fn is_skipped(&self, seq: u64) -> bool {
        (!self.tombstones.is_empty() && self.tombstones.contains(&seq))
            || (!self.pinned_ready_seqs.is_empty() && self.pinned_ready_seqs.contains(&seq))
    }

    /// Locate `seq` in `self.ready` in O(1) at front / O(front_unsorted + log N) elsewhere.
    fn find_ready_index(&self, seq: u64) -> Option<usize> {
        if self.ready.front().is_some_and(|e| e.seq == seq) {
            return Some(0);
        }
        let unsorted = self.front_unsorted.min(self.ready.len());
        for (i, item) in self.ready.iter().enumerate().take(unsorted) {
            if item.seq == seq {
                return Some(i);
            }
        }
        let (a, b) = self.ready.as_slices();
        if unsorted < a.len() {
            if let Ok(pos) = a[unsorted..].binary_search_by_key(&seq, |e| e.seq) {
                return Some(unsorted + pos);
            }
            if !b.is_empty()
                && let Ok(pos) = b.binary_search_by_key(&seq, |e| e.seq)
            {
                return Some(a.len() + pos);
            }
        } else {
            let b_start = unsorted - a.len();
            if b_start < b.len()
                && let Ok(pos) = b[b_start..].binary_search_by_key(&seq, |e| e.seq)
            {
                return Some(unsorted + pos);
            }
        }
        None
    }

    #[inline]
    fn remove_wait_expiry(&mut self, expire_at_ms: u64, seq: u64) {
        if expire_at_ms != 0 {
            self.wait_expirations.remove(&(expire_at_ms, seq));
        }
    }

    #[inline]
    fn reap_if_needed_at(&mut self, now_ms: u64) -> bool {
        if !self.expirations.is_empty() || !self.wait_expirations.is_empty() {
            let expired = self.total_expired;
            return self.reap_expired_locked(now_ms) != 0 || self.total_expired != expired;
        }
        false
    }

    /// Reads the clock only when something can expire.
    #[inline]
    fn reap_if_needed(&mut self, clock: &dyn Clock) -> bool {
        (!self.expirations.is_empty() || !self.wait_expirations.is_empty())
            && self.reap_if_needed_at(clock.now_ms())
    }

    /// Select up to `limit` available (non-tombstoned, non-pinned) entries from `ready` fitting
    /// within `frame_budget`. Zero allocation and zero hash lookup on the common path where
    /// `tombstones` and `pinned_ready_seqs` are both empty.
    fn select_ready_prefix(
        &self,
        limit: usize,
        frame_budget: usize,
    ) -> Result<(SelectedReady, usize, bool), DataError> {
        let mut wire_bytes = 4usize;
        let mut count = 0usize;
        let mut any_spilled = false;
        let mut try_add = |item: &QueueEntry, count: usize| -> Result<bool, DataError> {
            let item_wire = 24usize.saturating_add(item.payload.byte_len());
            if count > 0 && wire_bytes.saturating_add(item_wire) > frame_budget {
                return Ok(false);
            }
            if wire_bytes.saturating_add(item_wire) > frame_budget {
                return Err(DataError::InvalidFrame(format!(
                    "queue entry {} ({} bytes) exceeds max frame size",
                    item.seq,
                    item.payload.byte_len()
                )));
            }
            any_spilled |= item.payload.is_spilled();
            wire_bytes += item_wire;
            Ok(true)
        };
        if self.tombstones.is_empty() && self.pinned_ready_seqs.is_empty() {
            while count < limit && count < self.ready.len() {
                if !try_add(&self.ready[count], count)? {
                    break;
                }
                count += 1;
            }
            Ok((SelectedReady::Prefix(count), wire_bytes, any_spilled))
        } else {
            let mut indices = Vec::with_capacity(limit.min(self.available_ready_len()));
            for (idx, item) in self.ready.iter().enumerate() {
                if self.is_skipped(item.seq) {
                    continue;
                }
                if !try_add(item, count)? {
                    break;
                }
                indices.push(idx);
                count += 1;
                if count >= limit {
                    break;
                }
            }
            Ok((SelectedReady::Indices(indices), wire_bytes, any_spilled))
        }
    }

    fn clone_selected_spilled(&self, selection: SelectedReady) -> Vec<(u64, StoredValue)> {
        match selection {
            SelectedReady::Prefix(c) => self
                .ready
                .iter()
                .take(c)
                .map(|item| (item.seq, item.payload.clone()))
                .collect(),
            SelectedReady::Indices(indices) => indices
                .into_iter()
                .map(|idx| {
                    let item = &self.ready[idx];
                    (item.seq, item.payload.clone())
                })
                .collect(),
        }
    }

    #[inline]
    fn claim_in_flight(
        &mut self,
        mut item: QueueEntry,
        consumer_id: &str,
        expires_at_ms: u64,
    ) -> (u64, u32) {
        item.attempts += 1;
        let seq = item.seq;
        let did = self.next_delivery_id;
        self.next_delivery_id += 1;
        let attempts = item.attempts;
        self.expirations.insert((expires_at_ms, did), ());
        self.in_flight.insert(
            did,
            InFlightEntry {
                delivery_id: did,
                consumer_id: consumer_id.to_owned(),
                expires_at_ms,
                entry: item,
            },
        );
        if let Some(idx) = &mut self.in_flight_by_seq {
            idx.insert(seq, did);
        }
        (did, attempts)
    }

    #[inline]
    fn emit_claimed_inline(
        &mut self,
        item: QueueEntry,
        fast_path: bool,
        consumer_id: &str,
        expires_at_ms: u64,
        delivery_ids: &mut Vec<u64>,
        out: &mut BinWriter,
    ) {
        self.remove_wait_expiry(item.expire_at_ms, item.seq);
        if fast_path {
            self.total_acked += 1;
            out.write_u64(0);
            out.write_u64(item.seq);
            out.write_u32(item.attempts + 1);
            if let Some(slice) = item.payload.as_inline_slice() {
                out.write_bytes(slice);
            }
        } else {
            let seq = item.seq;
            let attempts = item.attempts + 1;
            let did = self.next_delivery_id;
            delivery_ids.push(did);
            out.write_u64(did);
            out.write_u64(seq);
            out.write_u32(attempts);
            if let Some(slice) = item.payload.as_inline_slice() {
                out.write_bytes(slice);
            }
            let (claimed_did, _) = self.claim_in_flight(item, consumer_id, expires_at_ms);
            debug_assert_eq!(claimed_did, did);
        }
    }

    fn drain_front_tombstones(&mut self) {
        if self.tombstones.is_empty() {
            return;
        }
        while let Some(front) = self.ready.front() {
            if self.tombstones.remove(&front.seq) {
                self.pop_ready_front();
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
            self.front_unsorted = 0;
            return;
        }
        if self.tombstones.len() >= COMPACT_MIN_TOMBSTONES
            && self.tombstones.len().saturating_mul(2) >= self.ready.len()
        {
            let dead = &self.tombstones;
            let orig_front = self.front_unsorted;
            let mut idx = 0usize;
            let mut removed_in_front = 0usize;
            self.ready.retain(|e| {
                let keep = !dead.contains(&e.seq);
                if !keep && idx < orig_front {
                    removed_in_front += 1;
                }
                idx += 1;
                keep
            });
            self.front_unsorted -= removed_in_front;
            self.tombstones.clear();
        }
    }

    /// Expire all waiting messages in `ready` whose `expire_at_ms <= effective_now_ms(now_ms)`.
    /// O(1) when nothing is due.
    #[inline]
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

    #[inline]
    fn requeue_or_expire_in_flight(&mut self, mut inf: InFlightEntry, eff_now_ms: u64) -> bool {
        if inf.entry.expire_at_ms != 0 && inf.entry.expire_at_ms <= eff_now_ms {
            self.record_local_expired(inf.entry.seq);
            return false;
        }
        inf.entry.payload.detach_owned();
        if inf.entry.expire_at_ms != 0 {
            self.wait_expirations
                .insert((inf.entry.expire_at_ms, inf.entry.seq), ());
        }
        self.push_ready_front(inf.entry);
        self.total_redelivered += 1;
        true
    }

    /// Reap waiting wait-expired messages AND expired in-flight visibility leases at `now_ms`.
    /// Expired in-flight entries whose message wait has also run out are dropped and counted in
    /// `total_expired` rather than redelivered. Returns the count of entries requeued into `ready`.
    fn reap_expired_locked(&mut self, now_ms: u64) -> usize {
        self.reap_wait_expired_locked(now_ms);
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
            if let Some(inf) = self.remove_in_flight(did)
                && self.requeue_or_expire_in_flight(inf, eff_now_ms)
            {
                requeued += 1;
            }
        }
        requeued
    }

    #[inline]
    fn visibility_deadline_ms(&self, now_ms: u64, visibility_timeout_ms: u64) -> u64 {
        let vis_ms = if visibility_timeout_ms == 0 {
            self.default_visibility_ms
        } else {
            visibility_timeout_ms
        };
        now_ms.saturating_add(vis_ms)
    }

    fn next_expiry_ms(&self) -> Option<u64> {
        self.expirations.first_key_value().map(|(&(exp, _), _)| exp)
    }

    /// Read-only `(queued, in_flight)` counts for this queue.
    ///
    /// With `eval_clock = Some(now_ms)` (leader or standalone), accounts for unswept wait
    /// expiries and elapsed visibility leases without mutating any state. With
    /// `eval_clock = None` (Raft follower under `FLAG_STALE_OK`), reports applied state as-is
    /// without consulting the local clock so `QueueStats`, `QueuePeek`, and `ObjectScan` agree.
    fn readonly_counts(&self, eval_clock: Option<u64>) -> (u64, u64) {
        let Some(now_ms) = eval_clock else {
            return (self.live_ready_len() as u64, self.in_flight.len() as u64);
        };
        let eff_now_ms = now_ms.max(self.max_reaped_ms);
        let unswept_wait_expired = if self
            .wait_expirations
            .first_key_value()
            .is_some_and(|(&(exp_ms, _), _)| exp_ms <= eff_now_ms)
        {
            self.wait_expirations
                .range(..=(eff_now_ms, u64::MAX))
                .count()
        } else {
            0
        };
        let mut unswept_lease_requeued = 0usize;
        let mut unswept_lease_expired = 0usize;
        if self
            .expirations
            .first_key_value()
            .is_some_and(|(&(vis_exp_ms, _), _)| vis_exp_ms <= now_ms)
        {
            for (&(_vis_exp_ms, did), ()) in self.expirations.range(..=(now_ms, u64::MAX)) {
                if let Some(inf) = self.in_flight.get(&did) {
                    if inf.entry.expire_at_ms != 0 && inf.entry.expire_at_ms <= eff_now_ms {
                        unswept_lease_expired += 1;
                    } else {
                        unswept_lease_requeued += 1;
                    }
                }
            }
        }
        let queued = (self.live_ready_len() - unswept_wait_expired + unswept_lease_requeued) as u64;
        let in_flight =
            (self.in_flight.len() - unswept_lease_requeued - unswept_lease_expired) as u64;
        (queued, in_flight)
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
            .field("total_expired", &g.total_expired)
            .finish()
    }
}

/// RAII guard pinning ready sequences for an in-flight durable fast-path `QueueGet` WAL commit.
/// Dropping without calling [`QueueObject::commit_fast_path_pop`] unpins the sequences and
/// restores their `wait_expirations` entries automatically.
pub struct FastPathPin<'a> {
    queue: &'a QueueObject,
    seqs: Vec<u64>,
    active: bool,
}

impl<'a> FastPathPin<'a> {
    fn new(queue: &'a QueueObject, seqs: Vec<u64>) -> Self {
        let active = !seqs.is_empty();
        Self {
            queue,
            seqs,
            active,
        }
    }

    pub fn seqs(&self) -> &[u64] {
        &self.seqs
    }

    pub fn is_empty(&self) -> bool {
        self.seqs.is_empty()
    }

    pub(crate) fn into_seqs(mut self) -> Vec<u64> {
        self.active = false;
        std::mem::take(&mut self.seqs)
    }
}

impl Drop for FastPathPin<'_> {
    fn drop(&mut self) {
        if !self.active || self.seqs.is_empty() {
            return;
        }
        self.queue.unpin_fast_path_seqs(&self.seqs);
    }
}

/// RAII guard pinning in-flight deliveries for an in-flight durable `QueueAck` WAL commit.
/// Dropping without committing gives back refused deliveries and restores the other visibility leases.
pub struct AckPin<'a> {
    queue: &'a QueueObject,
    clock: &'a dyn Clock,
    dids: Vec<u64>,
    seqs: Vec<u64>,
    active: bool,
    pub(crate) skipped_pinned: bool,
}

impl AckPin<'_> {
    pub fn seqs(&self) -> &[u64] {
        &self.seqs
    }

    pub fn is_empty(&self) -> bool {
        self.seqs.is_empty()
    }

    pub(crate) fn into_dids_and_seqs(mut self) -> (Vec<u64>, Vec<u64>) {
        self.active = false;
        (
            std::mem::take(&mut self.dids),
            std::mem::take(&mut self.seqs),
        )
    }
}

impl Drop for AckPin<'_> {
    fn drop(&mut self) {
        if !self.active || self.dids.is_empty() {
            return;
        }
        self.queue.unpin_ack_dids(&self.dids, self.clock);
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
        let now_ms = clock.now_ms();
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

    #[allow(dead_code)]
    pub(crate) fn try_put_batch(
        &self,
        items: Vec<StoredValue>,
        max_wait_ms: u64,
        clock: &dyn Clock,
    ) -> Result<QueuePutResp, DataError> {
        self.put_batch_checked(MutationCheck::default(), items, max_wait_ms, clock)
    }

    pub(crate) fn put_batch_checked(
        &self,
        check: MutationCheck<'_>,
        items: Vec<StoredValue>,
        max_wait_ms: u64,
        clock: &dyn Clock,
    ) -> Result<QueuePutResp, DataError> {
        let mut g = check.locked(|| self.inner.lock().unwrap_or_else(|e| e.into_inner()))?;
        let now_ms = clock.now_ms();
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
                        let now_ms = clock.now_ms();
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
                    let now_ms = clock.now_ms();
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

    /// Inspect and pin currently in-flight `delivery_ids` WITHOUT removing them (used by durable
    /// `QueueAck` so WAL commit precedes in-memory mutation). The returned [`AckPin`] owns their leases.
    pub fn peek_ack_seqs<'a>(&'a self, delivery_ids: &[u64], clock: &'a dyn Clock) -> AckPin<'a> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::with_hasher(FastBuildHasher::new());
        let mut pinned_dids = Vec::with_capacity(delivery_ids.len());
        let mut seqs = Vec::with_capacity(delivery_ids.len());
        let mut skipped_pinned = false;
        for &did in delivery_ids {
            if !g.pinned_in_flight_dids.is_empty() && g.pinned_in_flight_dids.contains_key(&did) {
                skipped_pinned = true;
                continue;
            }
            if let Some(inf) = g.in_flight.get(&did) {
                let seq = inf.entry.seq;
                let exp = inf.expires_at_ms;
                if seen.insert(seq) {
                    g.expirations.remove(&(exp, did));
                    g.pinned_in_flight_dids.insert(did, false);
                    pinned_dids.push(did);
                    seqs.push(seq);
                }
            }
        }
        let active = !seqs.is_empty();
        AckPin {
            queue: self,
            clock,
            dids: pinned_dids,
            seqs,
            active,
            skipped_pinned,
        }
    }

    fn commit_ack_dids_and_seqs_locked(
        g: &mut QueueInner,
        delivery_ids: &[u64],
        seqs: &[u64],
    ) -> u32 {
        let mut acked = 0u32;
        let mut acked_set = HashSet::with_hasher(FastBuildHasher::new());
        for &did in delivery_ids {
            g.pinned_in_flight_dids.remove(&did);
            if let Some(inf) = g.remove_in_flight(did) {
                g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                g.total_acked += 1;
                acked += 1;
                acked_set.insert(inf.entry.seq);
            }
        }
        let mut missing_seqs: HashSet<u64, FastBuildHasher> = seqs
            .iter()
            .copied()
            .filter(|s| !acked_set.contains(s))
            .collect();
        if !missing_seqs.is_empty() {
            // Remove any acknowledged seq still present in `in_flight` under another delivery id.
            let other_dids: Vec<u64> = g
                .in_flight
                .iter()
                .filter_map(|(&did, inf)| missing_seqs.contains(&inf.entry.seq).then_some(did))
                .collect();
            for did in other_dids {
                g.pinned_in_flight_dids.remove(&did);
                if let Some(inf) = g.remove_in_flight(did) {
                    g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                    missing_seqs.remove(&inf.entry.seq);
                    g.total_acked += 1;
                    acked += 1;
                }
            }
        }
        if !missing_seqs.is_empty() {
            let mut i = 0;
            while i < g.ready.len() {
                let seq = g.ready[i].seq;
                if missing_seqs.contains(&seq) && !g.tombstones.contains(&seq) {
                    let item = g.remove_ready_at(i);
                    g.remove_wait_expiry(item.expire_at_ms, item.seq);
                    g.pinned_ready_seqs.remove(&seq);
                    g.total_acked += 1;
                    acked += 1;
                } else {
                    i += 1;
                }
            }
            g.drain_front_tombstones();
        }
        acked
    }

    /// Commit a WAL-persisted `QueueAck` for a pinned [`AckPin`], unpinning and removing the
    /// acknowledged deliveries (and any matching sequence still in `in_flight` or `ready`).
    pub fn commit_ack_dids_and_seqs(&self, mut pin: AckPin<'_>) -> u32 {
        pin.active = false;
        self.commit_ack_dids_and_seqs_raw(&pin.dids, &pin.seqs)
    }

    pub(crate) fn commit_ack_dids_and_seqs_raw(&self, dids: &[u64], seqs: &[u64]) -> u32 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::commit_ack_dids_and_seqs_locked(&mut g, dids, seqs)
    }

    pub(crate) fn unpin_ack_dids(&self, dids: &[u64], clock: &dyn Clock) {
        if dids.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut restored = false;
        for &did in dids.iter().rev() {
            match g.pinned_in_flight_dids.remove(&did) {
                Some(true) => {
                    if let Some(inf) = g.remove_in_flight(did) {
                        let now = g.effective_now_ms(clock.now_ms());
                        restored |= g.requeue_or_expire_in_flight(inf, now);
                    }
                }
                Some(false) => {
                    if let Some(inf) = g.in_flight.get(&did) {
                        let exp = inf.expires_at_ms;
                        g.expirations.insert((exp, did), ());
                        restored = true;
                    }
                }
                None => {}
            }
        }
        if restored && g.waiters > 0 {
            self.cv.notify_all();
        }
    }

    pub(crate) fn has_any_pinned_ack(&self, delivery_ids: &[u64]) -> bool {
        if delivery_ids.is_empty() {
            return false;
        }
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !g.pinned_in_flight_dids.is_empty()
            && delivery_ids
                .iter()
                .any(|did| g.pinned_in_flight_dids.contains_key(did))
    }

    /// Acknowledge in-flight deliveries, permanently removing them. Skips deliveries currently
    /// pinned by an in-flight durable `QueueAck` WAL commit so the committing ACK owns them.
    pub fn ack(&self, delivery_ids: &[u64]) -> (u32, Vec<u64>) {
        self.ack_checked(MutationCheck::default(), delivery_ids)
            .expect("unrestricted mutation")
    }

    pub(crate) fn ack_checked(
        &self,
        check: MutationCheck<'_>,
        delivery_ids: &[u64],
    ) -> Result<(u32, Vec<u64>), DataError> {
        let mut g = check.locked(|| self.inner.lock().unwrap_or_else(|e| e.into_inner()))?;
        let mut acked = 0u32;
        let mut acked_seqs = Vec::with_capacity(delivery_ids.len());
        for &did in delivery_ids {
            if !g.pinned_in_flight_dids.is_empty() && g.pinned_in_flight_dids.contains_key(&did) {
                continue;
            }
            if let Some(inf) = g.remove_in_flight(did) {
                g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                g.total_acked += 1;
                acked += 1;
                acked_seqs.push(inf.entry.seq);
            }
        }
        Ok((acked, acked_seqs))
    }

    /// Negatively acknowledge in-flight deliveries, returning unexpired ones to the front of the
    /// queue for immediate redelivery and dropping any whose wait has already expired. Skips
    /// deliveries currently pinned by an in-flight durable `QueueAck` WAL commit.
    pub fn nack(&self, delivery_ids: &[u64], now_ms: u64) -> u32 {
        self.nack_deliveries_checked(MutationCheck::default(), delivery_ids, now_ms, false)
            .expect("unrestricted mutation")
    }

    pub(crate) fn nack_checked(
        &self,
        check: MutationCheck<'_>,
        delivery_ids: &[u64],
        now_ms: u64,
    ) -> Result<u32, DataError> {
        self.nack_deliveries_checked(check, delivery_ids, now_ms, false)
    }

    pub(crate) fn give_back_refused(&self, delivery_ids: &[u64], now_ms: u64) {
        let _ = self.nack_deliveries_checked(MutationCheck::default(), delivery_ids, now_ms, true);
    }

    fn nack_deliveries_checked(
        &self,
        check: MutationCheck<'_>,
        delivery_ids: &[u64],
        now_ms: u64,
        refused: bool,
    ) -> Result<u32, DataError> {
        let mut g = check.locked(|| self.inner.lock().unwrap_or_else(|e| e.into_inner()))?;
        g.maybe_drop_idle_peek_index(now_ms);
        let eff_now_ms = g.effective_now_ms(now_ms);
        let mut requeued = 0u32;
        for &did in delivery_ids.iter().rev() {
            if let Some(give_back) = g.pinned_in_flight_dids.get_mut(&did) {
                *give_back |= refused;
                continue;
            }
            if let Some(inf) = g.remove_in_flight(did) {
                g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                if g.requeue_or_expire_in_flight(inf, eff_now_ms) {
                    requeued += 1;
                }
            }
        }
        if requeued > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        Ok(requeued)
    }

    /// Reap waiting wait-expired messages and expired in-flight deliveries at `now_ms`,
    /// re-queueing unexpired in-flight entries and waking waiters.
    pub fn tick(&self, now_ms: u64) -> usize {
        self.tick_and_check(now_ms).0
    }

    /// Reap waiting wait-expired messages, expired in-flight deliveries, and any idle derived
    /// peek index at `now_ms`. Returns `(reaped, still_needs_tick, has_pending_expired_seqs)`
    /// under a single mutex acquisition.
    pub fn tick_and_check(&self, now_ms: u64) -> (usize, bool, bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.maybe_drop_idle_peek_index(now_ms);
        let n = g.reap_expired_locked(now_ms);
        if n > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        let has_pending_expired = !g.pending_expired_seqs.is_empty();
        let still_needs = has_pending_expired
            || !g.expirations.is_empty()
            || !g.wait_expirations.is_empty()
            || g.in_flight_by_seq.is_some()
            || !g.pinned_ready_seqs.is_empty()
            || !g.pinned_in_flight_dids.is_empty();
        (n, still_needs, has_pending_expired)
    }

    /// Returns `true` if this queue holds any state that `DataService::tick_reaper` must visit:
    /// active visibility leases, max-wait expirations, a live in-flight peek index, pending
    /// expired sequences to flush to the WAL, or in-flight durable WAL pins.
    pub fn needs_tick(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !g.expirations.is_empty()
            || !g.wait_expirations.is_empty()
            || g.in_flight_by_seq.is_some()
            || !g.pending_expired_seqs.is_empty()
            || !g.pinned_ready_seqs.is_empty()
            || !g.pinned_in_flight_dids.is_empty()
    }

    /// Returns `true` if the derived `in_flight_by_seq` peek index is currently installed.
    pub fn has_peek_index(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight_by_seq
            .is_some()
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

    /// Claim up to `max_count` locally-expired sequences for a single in-flight
    /// `WAL_CMD_QUEUE_EXPIRE_SEQS` commit so concurrent pipelined queue operations do not
    /// redundantly piggyback the same expiry batch.
    pub(crate) fn try_claim_pending_expired_seqs(
        &self,
        max_count: usize,
        exclude: &[u64],
    ) -> Vec<u64> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.expire_flush_in_flight || g.pending_expired_seqs.is_empty() || max_count == 0 {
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
        if !out.is_empty() {
            out.sort_unstable();
            g.expire_flush_in_flight = true;
        }
        out
    }

    pub(crate) fn commit_expire_seqs_and_unclaim(&self, seqs: &[u64]) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &seq in seqs {
            g.pending_expired_seqs.remove(&seq);
        }
        g.expire_flush_in_flight = false;
    }

    pub(crate) fn unclaim_expire_flush(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.expire_flush_in_flight = false;
    }

    /// Commit a `WAL_CMD_QUEUE_EXPIRE_SEQS` batch on the live leader after WAL commit succeeds,
    /// removing the sequences from `pending_expired_seqs` (`total_expired` was already
    /// incremented once when each message expired locally).
    pub fn commit_expire_seqs(&self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &seq in seqs {
            g.pending_expired_seqs.remove(&seq);
        }
    }

    /// Remove specific expired sequence numbers during WAL replay or Raft state machine apply.
    /// Counts each live message removed (from `ready` or a deposed leader's `in_flight`); a seq
    /// already expired locally (in `tombstones` / `pending_expired_seqs`) is cleared without
    /// double-counting; unknown seqs are ignored.
    pub fn replay_expire_seqs(&self, seqs: &[u64]) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replay_expired(seqs);
    }

    /// Remove specific acknowledged sequence numbers during WAL replay or Raft state machine
    /// apply (from `ready` or a deposed leader's `in_flight`).
    pub fn replay_ack_seqs(&self, seqs: &[u64]) {
        self.replay_ack_with_expiry(seqs, &[]);
    }

    pub(crate) fn replay_ack_with_expiry(&self, seqs: &[u64], expired: &[u64]) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.replay_expired(expired);
        g.wal_tracked = true;
        if seqs.is_empty() {
            return;
        }
        let mut removed = 0u64;
        let mut remaining_for_in_flight: Option<HashSet<u64, FastBuildHasher>> = None;
        for &seq in seqs {
            g.drain_front_tombstones();
            if let Some(idx) = g.find_ready_index(seq) {
                if idx == 0 {
                    let item = g.pop_ready_front().unwrap();
                    g.remove_wait_expiry(item.expire_at_ms, item.seq);
                    g.tombstones.remove(&seq);
                    g.pinned_ready_seqs.remove(&seq);
                    g.pending_expired_seqs.remove(&seq);
                    removed += 1;
                } else {
                    let exp = g.ready[idx].expire_at_ms;
                    g.remove_wait_expiry(exp, seq);
                    g.pinned_ready_seqs.remove(&seq);
                    let newly_tombstoned = g.tombstones.insert(seq);
                    let was_pending_expired = g.pending_expired_seqs.remove(&seq);
                    if newly_tombstoned || was_pending_expired {
                        removed += 1;
                    }
                }
            } else if !g.in_flight.is_empty() {
                remaining_for_in_flight
                    .get_or_insert_with(|| HashSet::with_hasher(FastBuildHasher::new()))
                    .insert(seq);
            } else if g.pending_expired_seqs.remove(&seq) {
                removed += 1;
            }
        }
        if let Some(mut rem) = remaining_for_in_flight {
            removed += g.remove_in_flight_seqs(&mut rem);
            for seq in rem {
                if g.pending_expired_seqs.remove(&seq) {
                    removed += 1;
                }
            }
        }
        g.total_acked += removed;
        g.drain_front_tombstones();
        g.maybe_compact_ready();
    }

    pub fn stats(&self, now_ms: u64) -> QueueStatsResp {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.reap_if_needed_at(now_ms);
        QueueStatsResp {
            queued: g.live_ready_len() as u64,
            in_flight: g.in_flight.len() as u64,
            total_enqueued: g.total_enqueued,
            total_acked: g.total_acked,
            total_redelivered: g.total_redelivered,
            single_reader: g.single_reader,
            oldest_queued_age: g.oldest_queued_age_ms(now_ms).map(Duration::from_millis),
            total_expired: g.total_expired,
        }
    }

    /// Read-only statistics for a Raft follower answering under `FLAG_STALE_OK`: never mutates
    /// queue state or expires messages from the local clock, so counters stay consistent and
    /// monotonic with the applied Raft log.
    pub fn stats_readonly(&self, now_ms: u64) -> QueueStatsResp {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (queued, in_flight) = g.readonly_counts(None);
        QueueStatsResp {
            queued,
            in_flight,
            total_enqueued: g.total_enqueued,
            total_acked: g.total_acked,
            total_redelivered: g.total_redelivered,
            single_reader: g.single_reader,
            oldest_queued_age: g.oldest_queued_age_ms(now_ms).map(Duration::from_millis),
            total_expired: g.total_expired,
        }
    }

    /// Count of waiting plus in-flight messages without mutating any queue state.
    ///
    /// Pass `Some(now_ms)` on a leader or standalone node (excludes unswept wait-expired entries
    /// and elapsed visibility leases whose wait also elapsed) or `None` on a Raft follower
    /// (applied state only, matching `stats_readonly` and follower `QueuePeek`).
    pub fn live_count_readonly(&self, eval_clock: Option<u64>) -> u64 {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (queued, in_flight) = g.readonly_counts(eval_clock);
        queued + in_flight
    }

    /// Non-consuming paginated read of waiting and in-flight messages in ascending `seq` order
    /// strictly above `after_seq`.
    ///
    /// Never consumes, acknowledges, counts a delivery attempt, touches visibility timers, or
    /// sweeps/expires messages. Copies metadata and O(1) `StoredValue` handles under the queue
    /// lock, releases the lock, and reads any spilled body previews by range afterwards.
    #[allow(clippy::too_many_arguments)]
    pub fn peek_into_writer(
        &self,
        after_seq: Option<u64>,
        limit: u32,
        preview_bytes: u32,
        now_ms: u64,
        eval_clock_expiry: bool,
        spiller: &BlobSpiller,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.peek_with_limits(
            after_seq,
            limit,
            preview_bytes,
            now_ms,
            eval_clock_expiry,
            spiller,
            MAX_DATA_FRAME_LEN as usize,
            PEEK_MAX_SCAN_STEPS,
            out,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn peek_with_limits(
        &self,
        after_seq: Option<u64>,
        limit: u32,
        preview_bytes: u32,
        now_ms: u64,
        eval_clock_expiry: bool,
        spiller: &BlobSpiller,
        frame_budget: usize,
        max_scan_steps: usize,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let lim = if limit == 0 {
            MAX_QUEUE_PEEK_LIMIT
        } else {
            limit.min(MAX_QUEUE_PEEK_LIMIT)
        } as usize;
        let preview_cap = preview_bytes.min(MAX_QUEUE_PEEK_PREVIEW_BYTES) as usize;
        let step_cap = max_scan_steps.max(1);

        struct PeekItem {
            seq: u64,
            state: QueuePeekState,
            attempts: u32,
            age_ms: Option<u64>,
            expire_at_ms: u64,
            visible_at_ms: u64,
            consumer_id: String,
            payload: StoredValue,
        }

        #[derive(Copy, Clone)]
        enum PeekSource {
            Suffix,
            Front,
            InFlight,
        }

        #[inline]
        fn push_smallest<T: Ord>(heap: &mut BinaryHeap<(u64, T)>, keep: usize, seq: u64, val: T) {
            if heap.len() < keep {
                heap.push((seq, val));
            } else if let Some(mut top) = heap.peek_mut()
                && seq < top.0
            {
                *top = (seq, val);
            }
        }

        enum InFlightStream<'a> {
            Empty,
            Small(std::iter::Peekable<std::vec::IntoIter<(u64, u64)>>),
            Indexed(std::iter::Peekable<std::collections::btree_map::Range<'a, u64, u64>>),
        }

        impl InFlightStream<'_> {
            #[inline]
            fn peek_seq(&mut self) -> Option<u64> {
                match self {
                    Self::Empty => None,
                    Self::Small(it) => it.peek().map(|&(seq, _)| seq),
                    Self::Indexed(it) => it.peek().map(|&(&seq, _)| seq),
                }
            }

            #[inline]
            fn next_did(&mut self) -> Option<(u64, u64)> {
                match self {
                    Self::Empty => None,
                    Self::Small(it) => it.next(),
                    Self::Indexed(it) => it.next().map(|(&seq, &did)| (seq, did)),
                }
            }
        }

        enum InFlightView {
            InFlight,
            Waiting,
            Expired,
        }

        #[inline]
        fn is_ready_entry_live(g: &QueueInner, entry: &QueueEntry, eff_now: Option<u64>) -> bool {
            if !g.tombstones.is_empty() && g.tombstones.contains(&entry.seq) {
                return false;
            }
            if let Some(eff_now) = eff_now
                && entry.expire_at_ms != 0
                && entry.expire_at_ms <= eff_now
                && (g.pinned_ready_seqs.is_empty() || !g.pinned_ready_seqs.contains(&entry.seq))
            {
                return false;
            }
            true
        }

        #[inline]
        fn classify_in_flight(
            g: &QueueInner,
            did: u64,
            inf: &InFlightEntry,
            now_ms: u64,
            eff_now: Option<u64>,
        ) -> InFlightView {
            let Some(eff_now) = eff_now else {
                return InFlightView::InFlight;
            };
            let pinned =
                !g.pinned_in_flight_dids.is_empty() && g.pinned_in_flight_dids.contains_key(&did);
            if pinned || inf.expires_at_ms > now_ms {
                InFlightView::InFlight
            } else if inf.entry.expire_at_ms != 0 && inf.entry.expire_at_ms <= eff_now {
                InFlightView::Expired
            } else {
                InFlightView::Waiting
            }
        }

        let keep = lim + 1;
        let mut scan_after = after_seq;

        let (done, queued, in_flight, wire_bytes, selected) = loop {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.in_flight.len() > PEEK_INDEX_BUILD_THRESHOLD && g.in_flight_by_seq.is_none() {
                let mut pairs: Vec<(u64, u64)> = g
                    .in_flight
                    .iter()
                    .map(|(&did, inf)| (inf.entry.seq, did))
                    .collect();
                pairs.sort_unstable_by_key(|&(seq, _)| seq);
                g.in_flight_by_seq = Some(pairs.into_iter().collect());
            }
            if g.in_flight_by_seq.is_some() {
                g.last_peek_ms = g.last_peek_ms.max(now_ms);
            }

            let eff_now = eval_clock_expiry.then(|| g.max_reaped_ms.max(now_ms));

            let min_bound = match scan_after {
                None => Bound::Unbounded,
                Some(s) => Bound::Excluded(s),
            };

            // Stream 1: strictly ascending suffix `ready[front_unsorted..]`.
            let mut suffix_idx = match scan_after {
                None => g.front_unsorted,
                Some(after) => {
                    let mut lo = g.front_unsorted;
                    let mut hi = g.ready.len();
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        if g.ready[mid].seq <= after {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    lo
                }
            };

            // Stream 2: out-of-order front `ready[..front_unsorted]`, keeping the `limit + 1`
            // smallest live entries above `scan_after` so `done` stays exact.
            let mut front_stream = if g.front_unsorted == 0 {
                Vec::new().into_iter().peekable()
            } else {
                let mut heap = BinaryHeap::with_capacity(keep.min(g.front_unsorted));
                for (i, entry) in g.ready.iter().take(g.front_unsorted).enumerate() {
                    if scan_after.is_some_and(|a| entry.seq <= a) {
                        continue;
                    }
                    if is_ready_entry_live(&g, entry, eff_now) {
                        push_smallest(&mut heap, keep, entry.seq, i);
                    }
                }
                heap.into_sorted_vec().into_iter().peekable()
            };

            // Stream 3: `in_flight` entries (active leases and unswept expired leases).
            let mut inflight_stream = if g.in_flight.is_empty() {
                InFlightStream::Empty
            } else if let Some(ref map) = g.in_flight_by_seq {
                InFlightStream::Indexed(map.range((min_bound, Bound::Unbounded)).peekable())
            } else {
                let mut heap = BinaryHeap::with_capacity(keep.min(g.in_flight.len()));
                for (&did, inf) in &g.in_flight {
                    if scan_after.is_some_and(|a| inf.entry.seq <= a) {
                        continue;
                    }
                    if !matches!(
                        classify_in_flight(&g, did, inf, now_ms, eff_now),
                        InFlightView::Expired
                    ) {
                        push_smallest(&mut heap, keep, inf.entry.seq, did);
                    }
                }
                InFlightStream::Small(heap.into_sorted_vec().into_iter().peekable())
            };

            // Header: done(1) + queued(8) + in_flight(8) + count(4) = 21 bytes.
            let mut wire_bytes = 21usize;
            let mut selected: Vec<PeekItem> = Vec::with_capacity(lim.min(64));
            let mut steps = 0usize;
            let mut last_examined_seq: Option<u64> = None;
            let mut retry_after: Option<u64> = None;
            let done;

            loop {
                let s_suffix = (suffix_idx < g.ready.len()).then(|| g.ready[suffix_idx].seq);
                let s_front = front_stream.peek().map(|&(seq, _)| seq);
                let s_inflight = inflight_stream.peek_seq();

                let mut best: Option<(u64, PeekSource)> = None;
                if let Some(s) = s_suffix {
                    best = Some((s, PeekSource::Suffix));
                }
                if let Some(s) = s_front
                    && best.is_none_or(|(b, _)| s < b)
                {
                    best = Some((s, PeekSource::Front));
                }
                if let Some(s) = s_inflight
                    && best.is_none_or(|(b, _)| s < b)
                {
                    best = Some((s, PeekSource::InFlight));
                }

                let Some((seq, source)) = best else {
                    done = true;
                    break;
                };

                if steps >= step_cap {
                    if selected.is_empty() {
                        // Every candidate in `(scan_after, last_examined_seq]` was dead; release
                        // the lock and continue so the caller never receives an empty `done = 0`
                        // page with no cursor to advance to.
                        retry_after = last_examined_seq;
                    }
                    done = false;
                    break;
                }

                steps += 1;
                last_examined_seq = Some(seq);

                let (entry, state, visible_at_ms, consumer_id): (
                    &QueueEntry,
                    QueuePeekState,
                    u64,
                    &str,
                ) = match source {
                    PeekSource::Suffix => {
                        let e = &g.ready[suffix_idx];
                        suffix_idx += 1;
                        if !is_ready_entry_live(&g, e, eff_now) {
                            continue;
                        }
                        (e, QueuePeekState::Waiting, 0, "")
                    }
                    PeekSource::Front => {
                        let (_, idx) = front_stream.next().unwrap();
                        let e = &g.ready[idx];
                        debug_assert_eq!(e.seq, seq);
                        (e, QueuePeekState::Waiting, 0, "")
                    }
                    PeekSource::InFlight => {
                        let (_, did) = inflight_stream.next_did().unwrap();
                        let inf = g.in_flight.get(&did).expect("in_flight_by_seq consistent");
                        debug_assert_eq!(inf.entry.seq, seq);
                        match classify_in_flight(&g, did, inf, now_ms, eff_now) {
                            InFlightView::Expired => continue,
                            InFlightView::Waiting => (&inf.entry, QueuePeekState::Waiting, 0, ""),
                            InFlightView::InFlight => (
                                &inf.entry,
                                QueuePeekState::InFlight,
                                inf.expires_at_ms,
                                inf.consumer_id.as_str(),
                            ),
                        }
                    }
                };

                if selected.len() >= lim {
                    done = false;
                    break;
                }

                let age_ms = Some(waited_ms(now_ms, entry.put_stamp));
                let body_len = entry.payload.byte_len();
                let preview_len = preview_cap.min(body_len);
                let item_wire = 46usize
                    .saturating_add(if age_ms.is_some() { 8 } else { 0 })
                    .saturating_add(consumer_id.len())
                    .saturating_add(preview_len);
                if wire_bytes.saturating_add(item_wire) > frame_budget {
                    if selected.is_empty() {
                        return Err(DataError::InvalidFrame(format!(
                            "QueuePeek entry {} exceeds max frame size {frame_budget}",
                            entry.seq
                        )));
                    }
                    done = false;
                    break;
                }
                wire_bytes += item_wire;
                selected.push(PeekItem {
                    seq: entry.seq,
                    state,
                    attempts: entry.attempts,
                    age_ms,
                    expire_at_ms: entry.expire_at_ms,
                    visible_at_ms,
                    consumer_id: if consumer_id.is_empty() {
                        String::new()
                    } else {
                        consumer_id.to_owned()
                    },
                    payload: entry.payload.clone(),
                });
            }

            if let Some(next_after) = retry_after {
                drop(g);
                scan_after = Some(next_after);
                continue;
            }

            let (queued, in_flight) = g.readonly_counts(eval_clock_expiry.then_some(now_ms));
            break (done, queued, in_flight, wire_bytes, selected);
        };

        out.reserve(wire_bytes);
        out.write_u8(u8::from(done));
        out.write_u64(queued);
        out.write_u64(in_flight);
        out.write_u32(selected.len() as u32);
        for item in selected {
            out.write_u64(item.seq);
            out.write_u8(item.state as u8);
            out.write_u32(item.attempts);
            out.write_opt_u64(item.age_ms);
            out.write_u64(item.expire_at_ms);
            out.write_u64(item.visible_at_ms);
            out.write_str(&item.consumer_id);
            out.write_u64(item.payload.byte_len() as u64);
            spiller.write_preview_bytes(&item.payload, preview_cap, out)?;
        }
        Ok(())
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
            total_expired: g.total_expired,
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

        let mut front_unsorted = 0usize;
        let mut prev_seq: Option<u64> = None;
        for (i, entry) in ready.iter().enumerate() {
            if let Some(prev) = prev_seq
                && entry.seq <= prev
            {
                front_unsorted = i;
            }
            prev_seq = Some(entry.seq);
        }

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.next_seq = next_seq;
        g.next_delivery_id = 1;
        g.total_enqueued = total_enqueued;
        g.total_acked = total_acked;
        g.total_redelivered = total_redelivered;
        g.total_expired = total_expired;
        g.pending_expired_seqs.clear();
        g.expire_flush_in_flight = false;
        g.pinned_ready_seqs.clear();
        g.pinned_in_flight_dids.clear();
        g.tombstones.clear();
        g.max_reaped_ms = 0;
        g.wal_tracked = true;
        g.ready = ready;
        g.front_unsorted = front_unsorted;
        g.wait_expirations = wait_expirations;
        g.in_flight.clear();
        g.in_flight_by_seq = None;
        g.last_peek_ms = 0;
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
            self.get_decoded_vis(max_items, 0, auto_ack)
        }

        fn get_decoded_vis(
            &self,
            max_items: u32,
            visibility_timeout_ms: u64,
            auto_ack: bool,
        ) -> Vec<(u64, u64, u32, Vec<u8>)> {
            let mut out = BinWriter::new();
            self.queue
                .get_into_writer(
                    "c",
                    max_items,
                    0,
                    visibility_timeout_ms,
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

    struct MonotonicExpired {
        max_seen: u64,
    }

    impl MonotonicExpired {
        fn new() -> Self {
            Self { max_seen: 0 }
        }

        fn sample(&mut self, f: &Fixture) -> QueueStatsResp {
            let st = f.queue.stats(f.clock.now_ms());
            assert!(
                st.total_expired >= self.max_seen,
                "total_expired decreased from {} to {}",
                self.max_seen,
                st.total_expired
            );
            self.max_seen = st.total_expired;
            st
        }
    }

    #[test]
    fn non_wal_tracked_double_ack_does_not_erase_unrelated_expiry_or_double_count() {
        let f = Fixture::new(false, 1_000);
        let mut mono = MonotonicExpired::new();

        // seq=0 expires locally on a non-WAL-tracked queue.
        f.put_with_wait(b"exp-0", 50);
        f.clock.advance_ms(60);
        let st = mono.sample(&f);
        assert_eq!((st.queued, st.total_expired), (0, 1));

        // seq=1 is non-durable with no wait limit; claimed by a consumer.
        f.put_with_wait(b"live-1", 0);
        let items = f.get_decoded(1, false);
        assert_eq!(items.len(), 1);
        let did = items[0].0;
        let _ = mono.sample(&f);

        // Client A starts durable QueueAck([did]) -> peeks & pins seq=[1], releases lock for WAL commit.
        let ack_pin = f.queue.peek_ack_seqs(&[did], &f.clock);
        assert_eq!(ack_pin.seqs(), &[1]);

        // Concurrently, Client B sends a non-durable QueueAck([did]).
        let (b_acked, _) = f.queue.ack(&[did]);
        let _ = mono.sample(&f);

        // Client A's WAL commit completes and commits.
        let a_acked = f.queue.commit_ack_dids_and_seqs(ack_pin);
        let st = mono.sample(&f);

        assert_eq!(b_acked, 0, "a non-durable ack must skip a pinned delivery");
        assert_eq!(a_acked, 1, "the committing durable ack claims the delivery");
        assert_eq!(st.queued, 0);
        assert_eq!(st.in_flight, 0);
        assert_eq!(st.total_acked, 1);
        assert_eq!(st.total_expired, 1);
    }

    #[test]
    fn a_refused_pinned_delivery_expires_at_release() {
        for rewind in [false, true] {
            let f = Fixture::new(false, 1000);
            f.put_with_wait(b"only", 15);
            let dids = f.get(1);
            let pin = f.queue.peek_ack_seqs(&dids, &f.clock);
            assert_eq!(pin.seqs(), &[0]);
            f.queue.give_back_refused(&dids, f.clock.now_ms());
            f.clock.advance_ms(50);
            if rewind {
                // A nack has already observed the later time.
                f.queue.nack(&[], f.clock.now_ms());
                f.clock.set_ms(1000);
            }
            drop(pin);
            let stats = f.queue.stats(f.clock.now_ms());
            assert_eq!(
                (
                    stats.queued,
                    stats.in_flight,
                    stats.total_expired,
                    stats.total_redelivered
                ),
                (0, 0, 1, 0),
                "rewind={rewind}"
            );
        }
    }

    #[test]
    fn a_refused_pinned_delivery_follows_the_ack_outcome() {
        for commit in [false, true] {
            let f = Fixture::new(false, 1000);
            f.put(b"first");
            f.put(b"second");
            f.put(b"accepted");
            let dids = f.get(3);
            let pin = f.queue.peek_ack_seqs(&dids, &f.clock);
            assert_eq!(pin.seqs(), &[0, 1, 2]);
            f.queue.give_back_refused(&dids[..2], f.clock.now_ms());
            assert_eq!(f.queue.nack(&dids, f.clock.now_ms()), 0);
            let held = f.queue.stats(f.clock.now_ms());
            assert_eq!((held.queued, held.in_flight), (0, 3));
            if commit {
                assert_eq!(f.queue.commit_ack_dids_and_seqs(pin), 3);
            } else {
                drop(pin);
            }
            let stats = f.queue.stats(f.clock.now_ms());
            if commit {
                assert_eq!(
                    (stats.in_flight, stats.total_acked, stats.total_redelivered),
                    (0, 3, 0)
                );
            } else {
                assert_eq!(
                    (stats.in_flight, stats.total_acked, stats.total_redelivered),
                    (1, 0, 2)
                );
                let retry = f.get_decoded(3, false);
                assert_eq!(retry.iter().map(|item| item.1).collect::<Vec<_>>(), [0, 1]);
            }
            assert!(f.get(1).is_empty());
        }
    }

    #[test]
    fn replay_of_a_pinned_seq_unpins_it() {
        // A deposed leader applies the new leader's record while its own fast-path get still
        // holds the pin on the same message.
        for expire in [false, true] {
            let f = Fixture::new(true, 1_000);
            f.put(b"m0");
            f.put(b"m1");
            let mut out = BinWriter::new();
            let pin = f
                .queue
                .peek_fast_path_into_writer(1, &f.clock, &f.spiller, &mut out)
                .unwrap();
            assert_eq!(pin.seqs(), &[0]);
            if expire {
                f.queue.replay_expire_seqs(&[0]);
            } else {
                f.queue.replay_ack_seqs(&[0]);
            }
            let st = f.queue.stats(f.clock.now_ms());
            assert_eq!(
                (st.queued, st.total_acked, st.total_expired),
                (1, u64::from(!expire), u64::from(expire))
            );
            let got = f.get_decoded(1, true);
            assert_eq!(got.len(), 1, "the live message behind it is delivered");
            assert_eq!(got[0].1, 1);
            drop(pin);
            let st = f.queue.stats(f.clock.now_ms());
            assert_eq!((st.queued, st.in_flight), (0, 0));
            assert!(f.get_decoded(1, true).is_empty());
        }
    }

    #[test]
    fn fast_path_peek_not_expired_by_stats_during_wal_commit() {
        let f = Fixture::new(true, 1_000);
        let sm = Fixture::new(true, 0);
        let mut mono = MonotonicExpired::new();

        let (seq0, exp0) = f.queue.reserve_put(1, 100, f.clock.now_ms());
        f.queue
            .commit_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], &f.clock);
        sm.queue
            .replay_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], 0);
        let st = mono.sample(&f);
        assert_eq!((st.queued, st.total_expired), (1, 0));

        // Durable fast-path QueueGet peeks & pins seq=0 at t=1_050 (before 1_100) and encodes into `out`.
        f.clock.set_ms(1_050);
        let mut out = BinWriter::new();
        let fast_pin = f
            .queue
            .peek_fast_path_into_writer(1, &f.clock, &f.spiller, &mut out)
            .unwrap();
        assert_eq!(fast_pin.seqs(), &[0]);

        // While WAL commit is in flight, clock passes 1_100 and stats() runs.
        f.clock.set_ms(1_200);
        let st_mid = mono.sample(&f);
        assert_eq!(
            st_mid.total_expired, 0,
            "peeked message must not expire while its WAL ack is committing"
        );

        // WAL_CMD_QUEUE_ACK_SEQS([0]) commits on both SM and leader.
        sm.queue.replay_ack_seqs(fast_pin.seqs());
        f.queue.commit_fast_path_pop(fast_pin);
        let st_leader = mono.sample(&f);
        let st_sm = sm.queue.stats(0);
        assert_eq!(
            (
                st_leader.queued,
                st_leader.in_flight,
                st_leader.total_acked,
                st_leader.total_expired
            ),
            (0, 0, 1, 0)
        );
        assert_eq!(
            (
                st_sm.queued,
                st_sm.in_flight,
                st_sm.total_acked,
                st_sm.total_expired
            ),
            (0, 0, 1, 0)
        );
    }

    #[test]
    fn durable_ack_delivery_not_expired_when_lease_and_wait_elapse_during_wal_commit() {
        let f = Fixture::new(false, 1_000);
        let sm = Fixture::new(false, 0);
        let mut mono = MonotonicExpired::new();

        let (seq0, exp0) = f.queue.reserve_put(1, 100, f.clock.now_ms());
        f.queue
            .commit_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], &f.clock);
        sm.queue
            .replay_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], 0);
        let _ = mono.sample(&f);

        // Claim seq=0 at t=1_000 with 500ms visibility (expires at 1_500); wait expires at 1_100.
        let items = f.get_decoded_vis(1, 500, false);
        assert_eq!(items.len(), 1);
        let did = items[0].0;
        let _ = mono.sample(&f);

        // At t=1_450, durable QueueAck peeks & pins did.
        f.clock.set_ms(1_450);
        let ack_pin = f.queue.peek_ack_seqs(&[did], &f.clock);
        assert_eq!(ack_pin.seqs(), &[0]);

        // While WAL commit runs, clock advances past both wait (1_100) and visibility (1_500).
        f.clock.set_ms(1_600);
        let st_mid = mono.sample(&f);
        assert_eq!(
            st_mid.total_expired, 0,
            "in-flight delivery must not expire while its durable WAL ack is committing"
        );
        assert_eq!(st_mid.in_flight, 1);

        // WAL_CMD_QUEUE_ACK_SEQS([0]) commits on both SM and leader.
        sm.queue.replay_ack_seqs(ack_pin.seqs());
        let acked = f.queue.commit_ack_dids_and_seqs(ack_pin);
        assert_eq!(acked, 1);
        let st_leader = mono.sample(&f);
        let st_sm = sm.queue.stats(0);
        assert_eq!(
            (
                st_leader.queued,
                st_leader.in_flight,
                st_leader.total_acked,
                st_leader.total_expired
            ),
            (0, 0, 1, 0)
        );
        assert_eq!(
            (
                st_sm.queued,
                st_sm.in_flight,
                st_sm.total_acked,
                st_sm.total_expired
            ),
            (0, 0, 1, 0)
        );
    }

    #[test]
    fn durable_ack_racing_visibility_timeout_and_redelivery_keeps_leader_and_sm_identical() {
        let f = Fixture::new(false, 1_000);
        let sm = Fixture::new(false, 0);
        let mut mono = MonotonicExpired::new();

        // 1. Put seq=0 with max_wait_ms=500 (expire_at_ms=1_500) on both leader and SM.
        let (seq0, exp0) = f.queue.reserve_put(1, 500, f.clock.now_ms());
        f.queue
            .commit_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], &f.clock);
        sm.queue
            .replay_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], 0);
        let _ = mono.sample(&f);

        // 2. Consumer A claims seq=0 at t=1_000 with visibility_timeout_ms=100 (expires at 1_100).
        let items_a = f.get_decoded_vis(1, 100, false);
        assert_eq!(items_a.len(), 1);
        let did_a = items_a[0].0;
        let _ = mono.sample(&f);

        // 3. At t=1_099, Consumer A begins durable QueueAck([did_a]).
        f.clock.set_ms(1_099);
        let ack_pin = f.queue.peek_ack_seqs(&[did_a], &f.clock);
        assert_eq!(ack_pin.seqs(), &[0]);

        // 4. At t=1_105 (while WAL ack is in flight), Consumer B tries to QueueGet.
        f.clock.set_ms(1_105);
        let items_b = f.get_decoded_vis(1, 500, false);
        let _ = mono.sample(&f);
        assert!(
            items_b.is_empty(),
            "delivery with durable ack in flight must not time out and redeliver"
        );

        // 5. At t=1_120, WAL_CMD_QUEUE_ACK_SEQS([0]) commits on both SM and leader.
        f.clock.set_ms(1_120);
        sm.queue.replay_ack_seqs(ack_pin.seqs());
        let acked = f.queue.commit_ack_dids_and_seqs(ack_pin);
        assert_eq!(acked, 1);
        let _ = mono.sample(&f);

        // 6. At t=1_600, tick/expire and flush any pending expired seqs to both SM and leader.
        f.clock.set_ms(1_600);
        f.queue.tick(f.clock.now_ms());
        let pending = f.queue.peek_pending_expired_seqs(10, &[]);
        if !pending.is_empty() {
            sm.queue.replay_expire_seqs(&pending);
            f.queue.commit_expire_seqs(&pending);
        }

        let st_leader = mono.sample(&f);
        let st_sm = sm.queue.stats(0);
        assert_eq!(
            (
                st_leader.queued,
                st_leader.in_flight,
                st_leader.total_acked,
                st_leader.total_expired
            ),
            (0, 0, 1, 0)
        );
        assert_eq!(
            (
                st_sm.queued,
                st_sm.in_flight,
                st_sm.total_acked,
                st_sm.total_expired
            ),
            (0, 0, 1, 0)
        );
    }

    #[test]
    fn explicit_nack_during_durable_ack_commit_is_skipped_and_keeps_leader_and_sm_consistent() {
        for &(nack_time_ms, label) in &[
            (1_050u64, "before wait expiry"),
            (1_600u64, "after wait expiry"),
        ] {
            let f = Fixture::new(false, 1_000);
            let sm = Fixture::new(false, 0);
            let mut mono = MonotonicExpired::new();

            let (seq0, exp0) = f.queue.reserve_put(1, 500, f.clock.now_ms());
            f.queue
                .commit_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], &f.clock);
            sm.queue
                .replay_put_batch(seq0, exp0, vec![StoredValue::from_slice(b"m0")], 0);
            let _ = mono.sample(&f);

            let items = f.get_decoded_vis(1, 500, false);
            let did = items[0].0;
            let ack_pin = f.queue.peek_ack_seqs(&[did], &f.clock);
            assert_eq!(ack_pin.seqs(), &[0]);

            // Concurrent explicit nack while durable ack is committing.
            f.clock.set_ms(nack_time_ms);
            let requeued = f.queue.nack(&[did], f.clock.now_ms());
            assert_eq!(requeued, 0, "pinned delivery must not be nacked ({label})");
            let st_mid = mono.sample(&f);
            assert_eq!(
                (
                    st_mid.queued,
                    st_mid.in_flight,
                    st_mid.total_redelivered,
                    st_mid.total_expired
                ),
                (0, 1, 0, 0),
                "{label}"
            );

            sm.queue.replay_ack_seqs(ack_pin.seqs());
            assert_eq!(f.queue.commit_ack_dids_and_seqs(ack_pin), 1);
            let st_leader = mono.sample(&f);
            let st_sm = sm.queue.stats(0);
            assert_eq!(
                (
                    st_leader.queued,
                    st_leader.in_flight,
                    st_leader.total_acked,
                    st_leader.total_expired
                ),
                (0, 0, 1, 0),
                "{label}"
            );
            assert_eq!(
                (
                    st_sm.queued,
                    st_sm.in_flight,
                    st_sm.total_acked,
                    st_sm.total_expired
                ),
                (0, 0, 1, 0),
                "{label}"
            );
        }
    }

    #[test]
    fn pin_drop_on_failed_wal_commit_restores_expiry_and_delivery_automatically() {
        // 1. FastPathPin drop restores wait_expirations and allows subsequent expiry or delivery.
        {
            let f = Fixture::new(true, 1_000);
            let mut mono = MonotonicExpired::new();
            f.put_with_wait(b"m0", 100);
            f.put_with_wait(b"m1", 500);
            let mut out = BinWriter::new();
            let pin = f
                .queue
                .peek_fast_path_into_writer(1, &f.clock, &f.spiller, &mut out)
                .unwrap();
            assert_eq!(pin.seqs(), &[0]);

            // While pinned, concurrent get skips seq=0 and delivers seq=1; stats does not expire seq=0.
            let got = f.get_decoded(1, true);
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].1, 1);
            f.clock.set_ms(1_200);
            assert_eq!(mono.sample(&f).total_expired, 0);

            // Simulate WAL failure by dropping `pin`: seq=0 is unpinned and re-indexed into wait_expirations.
            drop(pin);
            let st = mono.sample(&f);
            assert_eq!((st.queued, st.total_acked, st.total_expired), (0, 1, 1));
        }

        // 2. AckPin drop restores expirations and allows visibility timeout / nack / ack.
        {
            let f = Fixture::new(false, 1_000);
            let mut mono = MonotonicExpired::new();
            f.put_with_wait(b"m0", 100);
            let did = f.get_decoded_vis(1, 200, false)[0].0;
            let pin = f.queue.peek_ack_seqs(&[did], &f.clock);
            assert_eq!(pin.seqs(), &[0]);

            f.clock.set_ms(1_300);
            assert_eq!(mono.sample(&f).total_expired, 0);

            // Simulate WAL failure by dropping `pin`: visibility lease is re-indexed and expires on stats.
            drop(pin);
            let st = mono.sample(&f);
            assert_eq!(
                (st.queued, st.in_flight, st.total_acked, st.total_expired),
                (0, 0, 0, 1)
            );
        }
    }

    #[test]
    fn commit_ack_removes_acknowledged_seq_present_under_another_delivery_id() {
        let f = Fixture::new(false, 1_000);
        f.put_with_wait(b"m0", 500);
        let did1 = f.get_decoded_vis(1, 100, false)[0].0;
        // Simulate redelivery to another consumer under did2 before a committed ack for (did1, seq=0).
        f.clock.set_ms(1_200);
        let did2 = f.get_decoded_vis(1, 500, false)[0].0;
        assert_ne!(did1, did2);

        let acked = {
            let mut g = f.queue.inner.lock().unwrap();
            QueueObject::commit_ack_dids_and_seqs_locked(&mut g, &[did1], &[0])
        };
        assert_eq!(acked, 1);
        let st = f.queue.stats(f.clock.now_ms());
        assert_eq!(
            (st.queued, st.in_flight, st.total_acked, st.total_expired),
            (0, 0, 1, 0)
        );
    }

    #[test]
    fn replay_expire_seqs_deduplicates_pending_local_expiries_and_ignores_unknown_seqs() {
        let f = Fixture::new(false, 1_000);
        let mut mono = MonotonicExpired::new();
        // Put seq=0 (long wait), seq=1 (short wait, middle -> stays tombstoned), seq=2 (short wait, drained after seq=0?),
        // and seq=3 (long wait).
        let (s0, e0) = f.queue.reserve_put(1, 50, f.clock.now_ms());
        f.queue.commit_put_batch(
            s0,
            e0,
            vec![StoredValue::from_slice(b"front-exp")],
            &f.clock,
        );
        let (s1, e1) = f.queue.reserve_put(1, 10_000, f.clock.now_ms());
        f.queue.commit_put_batch(
            s1,
            e1,
            vec![StoredValue::from_slice(b"live-head")],
            &f.clock,
        );
        let (s2, e2) = f.queue.reserve_put(1, 50, f.clock.now_ms());
        f.queue
            .commit_put_batch(s2, e2, vec![StoredValue::from_slice(b"mid-exp")], &f.clock);
        let (s3, e3) = f.queue.reserve_put(1, 10_000, f.clock.now_ms());
        f.queue.commit_put_batch(
            s3,
            e3,
            vec![StoredValue::from_slice(b"live-tail")],
            &f.clock,
        );

        // Advance to t=1_100: seq=0 expires and is drained from front; seq=2 expires and stays tombstoned in ready.
        f.clock.set_ms(1_100);
        let st = mono.sample(&f);
        assert_eq!((st.queued, st.total_expired), (2, 2));
        assert_eq!(f.queue.peek_pending_expired_seqs(10, &[]), vec![0, 2]);

        // Replaying WAL_CMD_QUEUE_EXPIRE_SEQS for:
        // - seq=0 (already locally expired & drained, in pending set) -> cleared, NOT double-counted
        // - seq=2 (already locally expired & tombstoned in ready, in pending set) -> removed, NOT double-counted
        // - seq=3 (still live in ready) -> removed and counted (+1)
        // - seq=999 (unknown / non-durable put never in WAL) -> ignored
        f.queue.replay_expire_seqs(&[0, 2, 3, 999]);
        assert!(!f.queue.has_pending_expired_seqs());
        let st = mono.sample(&f);
        assert_eq!((st.queued, st.total_expired), (1, 3));
    }

    struct OnReadBlobStore {
        inner: MemoryStore,
        on_read: Box<dyn Fn() + Send + Sync>,
    }

    impl rvisor_blob::BlobStore for OnReadBlobStore {
        fn put(
            &self,
            id: &BlobId,
            data: &[u8],
        ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
            self.inner.put(id, data)
        }

        fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
            (self.on_read)();
            self.inner.get(id)
        }

        fn get_range(
            &self,
            id: &BlobId,
            offset: u64,
            len: usize,
        ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
            self.inner.get_range(id, offset, len)
        }

        fn head(
            &self,
            id: &BlobId,
        ) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
            self.inner.head(id)
        }

        fn delete(
            &self,
            id: &BlobId,
            expected_version: Option<&str>,
        ) -> Result<bool, rvisor_blob::BlobError> {
            self.inner.delete(id, expected_version)
        }

        fn list(
            &self,
            class: Option<rvisor_blob::BlobClass>,
        ) -> Result<Vec<(BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
            self.inner.list(class)
        }
    }
    #[test]
    fn closed_fast_path_peek_leaves_ready_items_unpinned() {
        let f = Fixture::new(true, 1000);
        f.put(b"ready");
        f.queue.close_and_wake();
        let mut out = BinWriter::new();
        let pin = f
            .queue
            .peek_fast_path_into_writer(1, &f.clock, &f.spiller, &mut out)
            .unwrap();
        assert!(pin.is_empty(), "selected {:?}", pin.seqs());
        assert!(out.as_slice().is_empty());
        assert_eq!(f.queue.stats(f.clock.now_ms()).queued, 1);
    }

    #[test]
    fn fast_path_peek_closed_during_spill_resolution_pins_nothing() {
        let clock = ManualClock::new(1000);
        let queue = Arc::new(QueueObject::new(true, 500, 0));
        let closing = queue.clone();
        let store = OnReadBlobStore {
            inner: MemoryStore::new(),
            on_read: Box::new(move || closing.close_and_wake()),
        };
        let spiller = BlobSpiller::new(Arc::new(store), 8);
        let item = spiller.store_slice(&[7; 32]).unwrap();
        assert!(item.is_spilled());
        queue.put_batch(vec![item], 0, &clock);
        let mut out = BinWriter::new();
        let pin = queue
            .peek_fast_path_into_writer(1, &clock, &spiller, &mut out)
            .unwrap();
        assert!(queue.is_closed());
        assert!(pin.is_empty(), "selected {:?}", pin.seqs());
        assert!(out.as_slice().is_empty());
        assert_eq!(queue.stats(clock.now_ms()).queued, 1);
    }

    #[test]
    fn fast_path_peek_rechecks_expiry_after_resolving_spilled_blobs() {
        let clock = Arc::new(ManualClock::new(1_000));
        let store = crate::test_support::advancing_blob_store(&clock, 200);
        let spiller = BlobSpiller::new(store, 8);
        let queue = QueueObject::new(true, 500, 0);

        let v0 = spiller.store_slice(&[b'A'; 32]).unwrap();
        let v1 = spiller.store_slice(&[b'B'; 32]).unwrap();
        assert!(v0.is_spilled() && v1.is_spilled());

        let (s0, e0) = queue.reserve_put(1, 100, clock.now_ms()); // expires at 1_100
        queue.commit_put_batch(s0, e0, vec![v0], clock.as_ref());
        let (s1, e1) = queue.reserve_put(1, 2_000, clock.now_ms()); // expires at 3_000
        queue.commit_put_batch(s1, e1, vec![v1], clock.as_ref());

        // At t=1_000 both are live, but resolving spilled blobs advances clock past 1_100.
        // Re-checking after blob resolution must expire seq=0 and return only seq=1.
        let mut out = BinWriter::new();
        let mut swept = false;
        let pin = queue
            .peek_fast_path_tracking_sweep(2, 0, clock.as_ref(), &spiller, &mut out, &mut swept)
            .unwrap();
        assert!(swept);
        assert_eq!(pin.seqs(), &[1]);

        let mut r = BinReader::new(out.as_slice());
        assert_eq!(r.read_u32().unwrap(), 1);
        assert_eq!(r.read_u64().unwrap(), 0);
        assert_eq!(r.read_u64().unwrap(), 1);
        assert_eq!(r.read_u32().unwrap(), 1);
        assert_eq!(r.read_bytes_vec().unwrap(), vec![b'B'; 32]);
        r.finish().unwrap();

        queue.commit_fast_path_pop(pin);
        let st = queue.stats(clock.now_ms());
        assert_eq!((st.queued, st.total_acked, st.total_expired), (0, 1, 1));

        let leased = QueueObject::new(false, 500, 0);
        let payload = spiller.store_slice(&[b'C'; 32]).unwrap();
        let (seq, expiry) = leased.reserve_put(1, 100, clock.now_ms());
        leased.commit_put_batch(seq, expiry, vec![payload], clock.as_ref());
        swept = false;
        out.clear();
        let ids = leased
            .get_tracking_sweep(
                "reader",
                1,
                0,
                0,
                500,
                false,
                clock.as_ref(),
                &spiller,
                &AtomicBool::new(false),
                None,
                &mut out,
                &mut swept,
            )
            .unwrap();
        assert!(swept && ids.is_empty());
        assert_eq!(out.as_slice(), 0u32.to_le_bytes());
    }

    fn decode_peek_resp(buf: &[u8]) -> crate::proto::QueuePeekResp {
        let mut r = BinReader::new(buf);
        let done = r.read_bool_u8("done").unwrap();
        let queued = r.read_u64().unwrap();
        let in_flight = r.read_u64().unwrap();
        let count = r.read_checked_count(46).unwrap();
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let seq = r.read_u64().unwrap();
            let state = QueuePeekState::from_u8(r.read_u8().unwrap()).unwrap();
            let attempts = r.read_u32().unwrap();
            let age_ms = r.read_opt_u64().unwrap();
            let expire_at_ms = r.read_u64().unwrap();
            let visible_at_ms = r.read_u64().unwrap();
            let consumer_id = r.read_string().unwrap();
            let body_len = r.read_u64().unwrap();
            let preview = r.read_bytes_vec().unwrap();
            entries.push(crate::proto::QueuePeekEntry {
                seq,
                state,
                attempts,
                age_ms,
                expire_at_ms,
                visible_at_ms,
                consumer_id,
                body_len,
                preview,
            });
        }
        r.finish().unwrap();
        crate::proto::QueuePeekResp {
            done,
            queued,
            in_flight,
            entries,
        }
    }

    fn assert_queue_invariants(queue: &QueueObject) {
        let g = queue.inner.lock().unwrap();
        assert!(
            g.front_unsorted <= g.ready.len(),
            "front_unsorted {} > ready.len() {}",
            g.front_unsorted,
            g.ready.len()
        );
        // Suffix ready[front_unsorted..] must be strictly ascending in seq.
        for i in g.front_unsorted..g.ready.len().saturating_sub(1) {
            assert!(
                g.ready[i].seq < g.ready[i + 1].seq,
                "ready suffix not strictly ascending at {i}: {} >= {} (front_unsorted={})",
                g.ready[i].seq,
                g.ready[i + 1].seq,
                g.front_unsorted
            );
        }
        // Recompute in_flight_by_seq from scratch and compare if present.
        if let Some(ref map) = g.in_flight_by_seq {
            assert!(
                !g.in_flight.is_empty(),
                "in_flight_by_seq present when in_flight empty"
            );
            let mut expected = BTreeMap::new();
            for (&did, inf) in &g.in_flight {
                let prev = expected.insert(inf.entry.seq, did);
                assert!(
                    prev.is_none(),
                    "duplicate seq {} in in_flight",
                    inf.entry.seq
                );
            }
            assert_eq!(
                map, &expected,
                "in_flight_by_seq diverged from recomputation"
            );
        }
    }

    fn brute_force_peek(
        queue: &QueueObject,
        now_ms: u64,
        preview_cap: usize,
        spiller: &BlobSpiller,
    ) -> (u64, u64, Vec<crate::proto::QueuePeekEntry>) {
        let g = queue.inner.lock().unwrap();
        let eff_now = g.max_reaped_ms.max(now_ms);
        let mut queued = 0u64;
        let mut in_flight = 0u64;
        let mut items = Vec::new();
        for e in &g.ready {
            if g.tombstones.contains(&e.seq) {
                continue;
            }
            if e.expire_at_ms != 0
                && e.expire_at_ms <= eff_now
                && !g.pinned_ready_seqs.contains(&e.seq)
            {
                continue;
            }
            queued += 1;
            let full = spiller.resolve_to_vec(&e.payload).unwrap();
            let take = preview_cap.min(full.len());
            items.push(crate::proto::QueuePeekEntry {
                seq: e.seq,
                state: QueuePeekState::Waiting,
                attempts: e.attempts,
                age_ms: Some(waited_ms(now_ms, e.put_stamp)),
                expire_at_ms: e.expire_at_ms,
                visible_at_ms: 0,
                consumer_id: String::new(),
                body_len: full.len() as u64,
                preview: full[..take].to_vec(),
            });
        }
        for (&did, inf) in &g.in_flight {
            let pinned = g.pinned_in_flight_dids.contains_key(&did);
            let (state, vis, cid) = if pinned || inf.expires_at_ms > now_ms {
                in_flight += 1;
                (
                    QueuePeekState::InFlight,
                    inf.expires_at_ms,
                    inf.consumer_id.clone(),
                )
            } else if inf.entry.expire_at_ms != 0 && inf.entry.expire_at_ms <= eff_now {
                continue;
            } else {
                queued += 1;
                (QueuePeekState::Waiting, 0, String::new())
            };
            let full = spiller.resolve_to_vec(&inf.entry.payload).unwrap();
            let take = preview_cap.min(full.len());
            items.push(crate::proto::QueuePeekEntry {
                seq: inf.entry.seq,
                state,
                attempts: inf.entry.attempts,
                age_ms: Some(waited_ms(now_ms, inf.entry.put_stamp)),
                expire_at_ms: inf.entry.expire_at_ms,
                visible_at_ms: vis,
                consumer_id: cid,
                body_len: full.len() as u64,
                preview: full[..take].to_vec(),
            });
        }
        items.sort_unstable_by_key(|e| e.seq);
        (queued, in_flight, items)
    }

    fn walk_peek_all(
        queue: &QueueObject,
        now_ms: u64,
        limit: u32,
        preview_bytes: u32,
        spiller: &BlobSpiller,
    ) -> (u64, u64, Vec<crate::proto::QueuePeekEntry>) {
        let mut after = None;
        let mut all = Vec::new();
        let mut first_counts = None;
        loop {
            let mut out = BinWriter::new();
            queue
                .peek_into_writer(after, limit, preview_bytes, now_ms, true, spiller, &mut out)
                .unwrap();
            let page = decode_peek_resp(out.as_slice());
            if let Some((q, inf)) = first_counts {
                assert_eq!((page.queued, page.in_flight), (q, inf));
            } else {
                first_counts = Some((page.queued, page.in_flight));
            }
            if let Some(last) = page.entries.last() {
                if let Some(prev) = after {
                    assert!(
                        page.entries[0].seq > prev,
                        "cursor did not advance strictly"
                    );
                }
                after = Some(last.seq);
            }
            all.extend(page.entries);
            if page.done {
                break;
            }
        }
        let (q, inf) = first_counts.unwrap();
        (q, inf, all)
    }

    #[test]
    fn queue_peek_invariants_across_every_mutation_path() {
        const SEED: u64 = 0x51A7_E9EE_D001_CAFE;
        let mut rng = SEED;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let store = Arc::new(MemoryStore::new());
        let spiller = BlobSpiller::new(store, 32);
        let clock = ManualClock::new(10_000);
        let queue = QueueObject::new(false, 400, 0);
        let mut live_dids: Vec<u64> = Vec::new();
        let mut race_hits = 0usize;
        let mut middle_removal_hits = 0usize;
        let mut compaction_hits = 0usize;
        let mut snapshot_hits = 0usize;
        let mut last_snapshot_step = 0u64;

        for step in 0..350u64 {
            let op = next_u64() % 14;
            match op {
                0..=2 => {
                    // Non-durable put (inline or spilled, with or without max_wait_ms).
                    let n = (next_u64() % 5 + 1) as usize;
                    let wait = match next_u64() % 4 {
                        0 => 0,
                        1 => 150,
                        2 => 500,
                        _ => 3_000,
                    };
                    let mut items = Vec::with_capacity(n);
                    for j in 0..n {
                        let len = if next_u64() % 5 == 0 { 48 } else { 12 };
                        let mut buf = vec![((step + j as u64) & 0xFF) as u8; len];
                        buf[..8].copy_from_slice(&step.to_le_bytes());
                        items.push(spiller.store_owned(buf).unwrap());
                    }
                    queue.put_batch(items, wait, &clock);
                }
                3 => {
                    // Mixed durable + non-durable put race (out-of-order back append).
                    let (s_dur, e_dur) = queue.reserve_put(2, 1_000, clock.now_ms());
                    if next_u64() % 2 == 0 {
                        queue.put_batch(
                            vec![spiller.store_slice(b"race-nondur").unwrap()],
                            0,
                            &clock,
                        );
                        race_hits += 1;
                    }
                    queue.commit_put_batch(
                        s_dur,
                        e_dur,
                        vec![
                            spiller.store_slice(b"dur-a").unwrap(),
                            spiller.store_slice(b"dur-b").unwrap(),
                        ],
                        &clock,
                    );
                }
                4..=5 => {
                    // Visibility-lease QueueGet.
                    let n = (next_u64() % 4 + 1) as u32;
                    let vis = if next_u64() % 3 == 0 { 200 } else { 800 };
                    let cid = format!("worker-{}", next_u64() % 5);
                    let mut out = BinWriter::new();
                    let dids = queue
                        .get_into_writer(
                            &cid,
                            n,
                            0,
                            vis,
                            false,
                            &clock,
                            &spiller,
                            &AtomicBool::new(false),
                            None,
                            &mut out,
                        )
                        .unwrap();
                    live_dids.extend(dids);
                }
                6 => {
                    // Ack (either direct or pinned durable ack commit / drop).
                    if !live_dids.is_empty() {
                        let idx = (next_u64() as usize) % live_dids.len();
                        let did = live_dids.swap_remove(idx);
                        match next_u64() % 3 {
                            0 => {
                                queue.ack(&[did]);
                            }
                            1 => {
                                let pin = queue.peek_ack_seqs(&[did], &clock);
                                assert_queue_invariants(&queue);
                                queue.commit_ack_dids_and_seqs(pin);
                            }
                            _ => {
                                let pin = queue.peek_ack_seqs(&[did], &clock);
                                assert_queue_invariants(&queue);
                                drop(pin);
                                live_dids.push(did);
                            }
                        }
                    }
                }
                7 => {
                    // Nack (returns to the front; counted in front_unsorted when out of order).
                    if !live_dids.is_empty() {
                        let idx = (next_u64() as usize) % live_dids.len();
                        let did = live_dids.swap_remove(idx);
                        queue.nack(&[did], clock.now_ms());
                    }
                }
                8 => {
                    // Durable fast-path pin + commit or drop.
                    let mut out = BinWriter::new();
                    let pin = queue
                        .peek_fast_path_into_writer(2, &clock, &spiller, &mut out)
                        .unwrap();
                    assert_queue_invariants(&queue);
                    if next_u64() % 2 == 0 {
                        queue.commit_fast_path_pop(pin);
                    } else {
                        drop(pin);
                    }
                }
                9 => {
                    // Advance clock (without tick first, so unswept expiries are tested).
                    clock.advance_ms(50 + (next_u64() % 250));
                }
                10 => {
                    // Periodic tick (reaps wait expiries, compaction, visibility timeouts).
                    queue.tick(clock.now_ms());
                }
                11 => {
                    // Replay ack / expire on a random existing seq (exercises middle removals).
                    let seq = {
                        let g = queue.inner.lock().unwrap();
                        if g.ready.is_empty() {
                            None
                        } else {
                            let i = (next_u64() as usize) % g.ready.len();
                            Some(g.ready[i].seq)
                        }
                    };
                    if let Some(seq) = seq {
                        middle_removal_hits += 1;
                        if next_u64() % 2 == 0 {
                            queue.replay_ack_seqs(&[seq]);
                        } else {
                            queue.replay_expire_seqs(&[seq]);
                        }
                    }
                }
                12 => {
                    // Trigger compaction with tombstones inside `ready[..front_unsorted]` and a
                    // live head so `drain_front_tombstones` does not drain them first.
                    if compaction_hits < 3 {
                        let cur_len = queue.inner.lock().unwrap().ready.len();
                        let burst_n = cur_len.max(COMPACT_MIN_TOMBSTONES) + 32;
                        let burst: Vec<StoredValue> = (0..burst_n)
                            .map(|j| {
                                StoredValue::from_owned(format!("cmp-{step}-{j}").into_bytes())
                            })
                            .collect();
                        queue.put_batch(burst, 40, &clock);
                        let mut out = BinWriter::new();
                        let claimed = queue
                            .get_into_writer(
                                "cmp",
                                (cur_len + 32) as u32,
                                0,
                                10_000,
                                false,
                                &clock,
                                &spiller,
                                &AtomicBool::new(false),
                                None,
                                &mut out,
                            )
                            .unwrap();
                        // Returned lowest seq first, so the front is out of order.
                        for did in &claimed {
                            queue.nack(std::slice::from_ref(did), clock.now_ms());
                        }
                        // Put a long-lived head in front so middle tombstones trigger compaction.
                        queue.put_batch(vec![StoredValue::from_slice(b"cmp-guard")], 0, &clock);
                        {
                            let mut g = queue.inner.lock().unwrap();
                            let guard = g.ready.pop_back().unwrap();
                            g.push_ready_front(guard);
                        }
                        clock.advance_ms(50);
                        let had_front = queue.inner.lock().unwrap().front_unsorted;
                        queue.tick(clock.now_ms());
                        let after_front = queue.inner.lock().unwrap().front_unsorted;
                        assert!(
                            after_front < had_front,
                            "compaction should have reduced front_unsorted ({had_front} -> {after_front})"
                        );
                        compaction_hits += 1;
                    }
                }
                _ => {
                    // Snapshot round-trip periodically.
                    if step.saturating_sub(last_snapshot_step) >= 25 {
                        let mut snap = BinWriter::new();
                        queue.encode_snapshot(&spiller, &mut snap).unwrap();
                        queue
                            .restore_snapshot(
                                &spiller,
                                &mut BinReader::new(snap.as_slice()),
                                clock.now_ms(),
                            )
                            .unwrap();
                        live_dids.clear();
                        snapshot_hits += 1;
                        last_snapshot_step = step;
                    }
                }
            }

            assert_queue_invariants(&queue);
            let now = clock.now_ms();
            let preview_cap = [0u32, 8, 24, 64][(step as usize) % 4];
            let page_lim = [1u32, 3, 7, 20][(step as usize) % 4];
            let (pq, pi, got) = walk_peek_all(&queue, now, page_lim, preview_cap, &spiller);
            let (eq, ei, want) = brute_force_peek(&queue, now, preview_cap as usize, &spiller);
            assert_eq!(
                (pq, pi),
                (eq, ei),
                "step {step} (seed {SEED}): counts mismatch"
            );
            assert_eq!(got, want, "step {step} (seed {SEED}): entries mismatch");
            assert_queue_invariants(&queue);
        }
        assert!(race_hits > 0, "randomized test never hit durability race");
        assert!(
            middle_removal_hits > 0,
            "randomized test never hit middle removals"
        );
        assert!(compaction_hits > 0, "randomized test never hit compaction");
        assert!(
            snapshot_hits > 0,
            "randomized test never hit snapshot restore"
        );
    }

    #[test]
    fn queue_peek_indexes_build_on_demand_and_drop_when_idle_or_empty() {
        let store = Arc::new(MemoryStore::new());
        let spiller = BlobSpiller::new(store, 1 << 20);
        let clock = ManualClock::new(50_000);
        let queue = QueueObject::new(false, 60_000, 0);

        let total = 700usize;
        let batch: Vec<StoredValue> = (0..total)
            .map(|i| StoredValue::from_owned(format!("msg-{i:04}").into_bytes()))
            .collect();
        queue.put_batch(batch, 0, &clock);

        // Claim 620 messages into in_flight (> PEEK_INDEX_BUILD_THRESHOLD = 256).
        let mut dids = Vec::new();
        for _ in 0..62 {
            let mut out = BinWriter::new();
            dids.extend(
                queue
                    .get_into_writer(
                        "c-idx",
                        10,
                        0,
                        60_000,
                        false,
                        &clock,
                        &spiller,
                        &AtomicBool::new(false),
                        None,
                        &mut out,
                    )
                    .unwrap(),
            );
        }
        // Nack 300 of them, highest seq first, so `ready` stays ascending; in_flight = 320 (> 256).
        let to_nack: Vec<u64> = dids.drain(..300).collect();
        for chunk in to_nack.chunks(15).rev() {
            queue.nack(chunk, clock.now_ms());
        }

        // Before any peek: on-demand in-flight index must still be None.
        {
            let g = queue.inner.lock().unwrap();
            assert!(g.in_flight_by_seq.is_none());
            assert_eq!(g.front_unsorted, 0);
            assert_eq!(g.in_flight.len(), 320);
        }

        // First peek builds `in_flight_by_seq` and matches brute-force exactly.
        let (pq, pi, got) = walk_peek_all(&queue, clock.now_ms(), 37, 64, &spiller);
        let (eq, ei, want) = brute_force_peek(&queue, clock.now_ms(), 64, &spiller);
        assert_eq!((pq, pi), (eq, ei));
        assert_eq!(got, want);
        assert_queue_invariants(&queue);
        assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());

        // Mutations while the index is live keep it in sync.
        queue.ack(&dids[..20]);
        queue.nack(&dids[20..30], clock.now_ms());
        let mut out = BinWriter::new();
        let new_dids = queue
            .get_into_writer(
                "c-2",
                15,
                0,
                60_000,
                false,
                &clock,
                &spiller,
                &AtomicBool::new(false),
                None,
                &mut out,
            )
            .unwrap();
        assert_queue_invariants(&queue);
        let (pq, pi, got) = walk_peek_all(&queue, clock.now_ms(), 53, 64, &spiller);
        let (eq, ei, want) = brute_force_peek(&queue, clock.now_ms(), 64, &spiller);
        assert_eq!((pq, pi), (eq, ei));
        assert_eq!(got, want);

        // Idle timeout drops the on-demand index on tick.
        clock.advance_ms(PEEK_INDEX_IDLE_MS);
        queue.tick(clock.now_ms());
        assert!(
            queue.inner.lock().unwrap().in_flight_by_seq.is_none(),
            "in_flight_by_seq should drop when idle"
        );

        // Rebuild via peek, then drain in_flight completely -> in_flight_by_seq drops immediately.
        let _ = walk_peek_all(&queue, clock.now_ms(), 200, 16, &spiller);
        assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());
        queue.ack(&dids[30..]);
        queue.ack(&new_dids);
        assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_none());
        assert_queue_invariants(&queue);
    }

    #[test]
    fn queue_peek_shuffled_front_larger_than_page_merges_with_suffix_and_inflight() {
        let store = Arc::new(MemoryStore::new());
        let spiller = BlobSpiller::new(store, 1 << 20);

        // Exercise both unindexed in_flight (<= 256) and indexed in_flight (> 256).
        for &(in_flight_target, label) in &[(120usize, "unindexed"), (320usize, "indexed")] {
            let clock = ManualClock::new(10_000);
            let queue = QueueObject::new(false, 60_000, 0);

            let total = 1_200usize;
            let batch: Vec<StoredValue> = (0..total)
                .map(|i| StoredValue::from_owned(format!("shuf-{i:04}").into_bytes()))
                .collect();
            queue.put_batch(batch, 0, &clock);

            // Claim the first 900 messages, keep `in_flight_target` evenly interleaved in flight,
            // and nack the rest (580 or 780 > MAX_QUEUE_PEEK_LIMIT = 200) in shuffled order.
            let mut claimed = Vec::with_capacity(900);
            for _ in 0..90 {
                let mut out = BinWriter::new();
                claimed.extend(
                    queue
                        .get_into_writer(
                            "c-shuf",
                            10,
                            0,
                            60_000,
                            false,
                            &clock,
                            &spiller,
                            &AtomicBool::new(false),
                            None,
                            &mut out,
                        )
                        .unwrap(),
                );
            }
            let mut to_nack = Vec::new();
            let mut kept_in_flight = 0usize;
            for (i, &did) in claimed.iter().enumerate() {
                // Keep roughly `in_flight_target` spread across seq 0..900.
                let want_keep = ((i + 1) * in_flight_target) / claimed.len();
                if want_keep > kept_in_flight {
                    kept_in_flight += 1;
                } else {
                    to_nack.push(did);
                }
            }
            assert_eq!(kept_in_flight, in_flight_target);
            assert!(
                to_nack.len() > MAX_QUEUE_PEEK_LIMIT as usize,
                "shuffled front must exceed one page ({label})"
            );

            // Deterministic Fisher-Yates shuffle.
            let mut rng: u64 = 0xD00D_F00D_1234_5678 ^ (in_flight_target as u64);
            for i in (1..to_nack.len()).rev() {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let j = (rng as usize) % (i + 1);
                to_nack.swap(i, j);
            }
            for &did in &to_nack {
                assert_eq!(queue.nack(&[did], clock.now_ms()), 1);
            }
            assert_queue_invariants(&queue);

            // Also append more messages to the suffix and check seq interleaving across all 3 streams.
            for page_lim in [73u32, MAX_QUEUE_PEEK_LIMIT] {
                let (pq, pi, got) = walk_peek_all(&queue, clock.now_ms(), page_lim, 32, &spiller);
                let (eq, ei, want) = brute_force_peek(&queue, clock.now_ms(), 32, &spiller);
                assert_eq!((pq, pi), (eq, ei), "{label} lim={page_lim}");
                assert_eq!(got.len(), total, "{label} lim={page_lim}");
                assert_eq!(got, want, "{label} lim={page_lim}");
            }
            assert_eq!(
                queue.inner.lock().unwrap().in_flight_by_seq.is_some(),
                in_flight_target > PEEK_INDEX_BUILD_THRESHOLD,
                "{label}"
            );
        }
    }

    #[test]
    fn queue_peek_idle_drop_clamps_backwards_clock_step() {
        let store = Arc::new(MemoryStore::new());
        let spiller = BlobSpiller::new(store, 1 << 20);
        let clock = ManualClock::new(100_000);
        let queue = QueueObject::new(false, 600_000, 0);

        let batch: Vec<StoredValue> = (0..300)
            .map(|i| StoredValue::from_owned(format!("m-{i}").into_bytes()))
            .collect();
        queue.put_batch(batch, 0, &clock);
        let mut out = BinWriter::new();
        queue
            .get_into_writer(
                "c",
                300,
                0,
                600_000,
                false,
                &clock,
                &spiller,
                &AtomicBool::new(false),
                None,
                &mut out,
            )
            .unwrap();

        // Build the in-flight index at t = 100_000.
        out.clear();
        queue
            .peek_into_writer(None, 10, 0, clock.now_ms(), true, &spiller, &mut out)
            .unwrap();
        assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());

        // Clock steps backwards to 50_000: tick must clamp last_peek_ms down to 50_000 without
        // dropping immediately, and then drop once PEEK_INDEX_IDLE_MS elapses from 50_000.
        clock.set_ms(50_000);
        queue.tick(clock.now_ms());
        assert!(
            queue.inner.lock().unwrap().in_flight_by_seq.is_some(),
            "index must survive the backwards step itself"
        );

        clock.set_ms(50_000 + PEEK_INDEX_IDLE_MS - 1);
        queue.tick(clock.now_ms());
        assert!(
            queue.inner.lock().unwrap().in_flight_by_seq.is_some(),
            "index must stay alive 1 ms before idle timeout from clamped time"
        );

        clock.set_ms(50_000 + PEEK_INDEX_IDLE_MS);
        queue.tick(clock.now_ms());
        assert!(
            queue.inner.lock().unwrap().in_flight_by_seq.is_none(),
            "index must drop after idle timeout counted from the stepped-back clock"
        );
    }

    #[test]
    fn queue_peek_idle_period_is_not_shortened_by_a_caller_behind_the_last_peek() {
        let store = Arc::new(MemoryStore::new());
        let spiller = BlobSpiller::new(store, 1 << 20);
        let clock = ManualClock::new(100_000);
        let queue = QueueObject::new(false, 600_000, 0);

        let batch: Vec<StoredValue> = (0..300)
            .map(|i| StoredValue::from_owned(format!("m-{i}").into_bytes()))
            .collect();
        queue.put_batch(batch, 0, &clock);
        let mut out = BinWriter::new();
        queue
            .get_into_writer(
                "c",
                300,
                0,
                600_000,
                false,
                &clock,
                &spiller,
                &AtomicBool::new(false),
                None,
                &mut out,
            )
            .unwrap();
        out.clear();
        queue
            .peek_into_writer(None, 10, 0, 100_000, true, &spiller, &mut out)
            .unwrap();
        let has_index = || queue.inner.lock().unwrap().in_flight_by_seq.is_some();
        assert!(has_index());

        // Exactly one idle period behind the last peek: not a clock step, so nothing is rewound.
        queue.tick(100_000 - PEEK_INDEX_IDLE_MS);
        queue.tick(100_000);
        assert!(has_index());
        queue.tick(100_000 + PEEK_INDEX_IDLE_MS - 1);
        assert!(has_index());
        queue.tick(100_000 + PEEK_INDEX_IDLE_MS);
        assert!(!has_index());
    }

    fn peek_fixture(puts: usize, gets: u32) -> (QueueObject, ManualClock, BlobSpiller, Vec<u64>) {
        let spiller = BlobSpiller::new(Arc::new(MemoryStore::new()), 1 << 20);
        let clock = ManualClock::new(100_000);
        let queue = QueueObject::new(false, 600_000, 0);
        let batch: Vec<StoredValue> = (0..puts)
            .map(|i| StoredValue::from_owned(format!("m-{i}").into_bytes()))
            .collect();
        queue.put_batch(batch, 0, &clock);
        let dids = peek_fixture_get(&queue, &clock, &spiller, gets);
        (queue, clock, spiller, dids)
    }

    fn peek_fixture_get(
        queue: &QueueObject,
        clock: &ManualClock,
        spiller: &BlobSpiller,
        max_items: u32,
    ) -> Vec<u64> {
        if max_items == 0 {
            return Vec::new();
        }
        queue
            .get_into_writer(
                "c",
                max_items,
                0,
                600_000,
                false,
                clock,
                spiller,
                &AtomicBool::new(false),
                None,
                &mut BinWriter::new(),
            )
            .unwrap()
    }

    #[test]
    fn queue_peek_unindexed_in_flight_pages_are_done_only_on_the_last() {
        let (queue, clock, spiller, _dids) = peek_fixture(10, 10);
        let mut after = None;
        let mut seqs = Vec::new();
        let mut dones = Vec::new();
        loop {
            let mut out = BinWriter::new();
            queue
                .peek_into_writer(after, 3, 0, clock.now_ms(), true, &spiller, &mut out)
                .unwrap();
            let page = decode_peek_resp(out.as_slice());
            assert_eq!((page.queued, page.in_flight), (0, 10));
            seqs.extend(page.entries.iter().map(|e| e.seq));
            dones.push(page.done);
            after = page.entries.last().map(|e| e.seq);
            if page.done {
                break;
            }
        }
        assert_eq!(seqs, (0..10).collect::<Vec<u64>>());
        assert_eq!(dones, [false, false, false, true]);
        assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_none());
    }

    #[test]
    fn queue_peek_restore_snapshot_drops_a_live_in_flight_index() {
        let (queue, clock, spiller, _dids) = peek_fixture(300, 300);
        walk_peek_all(&queue, clock.now_ms(), 50, 0, &spiller);
        assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());

        let mut snap = BinWriter::new();
        queue.encode_snapshot(&spiller, &mut snap).unwrap();
        queue
            .restore_snapshot(
                &spiller,
                &mut BinReader::new(snap.as_slice()),
                clock.now_ms(),
            )
            .unwrap();
        assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_none());

        // Fewer claims than the index threshold: a page must not read a stale index.
        peek_fixture_get(&queue, &clock, &spiller, 100);
        let (pq, pi, got) = walk_peek_all(&queue, clock.now_ms(), 37, 0, &spiller);
        let (eq, ei, want) = brute_force_peek(&queue, clock.now_ms(), 0, &spiller);
        assert_eq!((pq, pi), (eq, ei));
        assert_eq!(got, want);
        assert_eq!(got.len(), 300);
        assert_queue_invariants(&queue);
    }

    #[test]
    fn queue_peek_idle_index_is_dropped_by_a_get_without_ticks() {
        // Inline bodies and spilled ones are claimed on different paths of a get.
        for spilled in [false, true] {
            let spiller = BlobSpiller::new(Arc::new(MemoryStore::new()), 32);
            let clock = ManualClock::new(100_000);
            let queue = QueueObject::new(false, 600_000, 0);
            let body = vec![7u8; if spilled { 128 } else { 8 }];
            let batch: Vec<StoredValue> = (0..400)
                .map(|_| spiller.store_slice(&body).unwrap())
                .collect();
            assert_eq!(batch[0].is_spilled(), spilled);
            queue.put_batch(batch, 0, &clock);
            peek_fixture_get(&queue, &clock, &spiller, 300);
            walk_peek_all(&queue, clock.now_ms(), 50, 0, &spiller);
            let has_index = || queue.inner.lock().unwrap().in_flight_by_seq.is_some();
            assert!(has_index());

            clock.set_ms(100_000 + PEEK_INDEX_IDLE_MS - 1);
            peek_fixture_get(&queue, &clock, &spiller, 1);
            assert!(has_index(), "spilled={spilled}");
            assert_queue_invariants(&queue);

            clock.set_ms(100_000 + PEEK_INDEX_IDLE_MS);
            peek_fixture_get(&queue, &clock, &spiller, 1);
            assert!(!has_index(), "spilled={spilled}");
            assert_queue_invariants(&queue);
        }
    }

    #[test]
    fn queue_peek_redelivery_below_the_front_keeps_ready_ascending() {
        let (queue, clock, spiller, dids) = peek_fixture(10, 4);
        let front_unsorted = || queue.inner.lock().unwrap().front_unsorted;
        let now = clock.now_ms();

        // seq 1 returns below the front (seq 4): still ascending.
        queue.nack(&dids[1..2], now);
        assert_eq!(front_unsorted(), 0);
        // seq 3 returns above seq 1: one entry out of order.
        queue.nack(&dids[3..4], now);
        assert_eq!(front_unsorted(), 1);
        // With an unsorted front, every entry pushed to the front counts.
        queue.nack(&dids[0..1], now);
        assert_eq!(front_unsorted(), 2);
        assert_queue_invariants(&queue);

        let (pq, pi, got) = walk_peek_all(&queue, now, 2, 0, &spiller);
        let (eq, ei, want) = brute_force_peek(&queue, now, 0, &spiller);
        assert_eq!((pq, pi), (eq, ei));
        assert_eq!(got, want);
        assert_eq!(
            got.iter().map(|e| e.seq).collect::<Vec<_>>(),
            (0..10).collect::<Vec<u64>>()
        );

        // A whole batch returned at once goes back highest seq first and stays ascending.
        let (queue, clock, _spiller, dids) = peek_fixture(10, 10);
        queue.nack(&dids, clock.now_ms());
        assert_eq!(queue.inner.lock().unwrap().front_unsorted, 0);
        assert_queue_invariants(&queue);
    }

    #[test]
    fn queue_peek_last_peek_time_only_moves_forward() {
        let store = Arc::new(MemoryStore::new());
        let spiller = BlobSpiller::new(store, 1 << 20);
        let clock = ManualClock::new(100_000);
        let queue = QueueObject::new(false, 600_000, 0);

        let batch: Vec<StoredValue> = (0..300)
            .map(|i| StoredValue::from_owned(format!("m-{i}").into_bytes()))
            .collect();
        queue.put_batch(batch, 0, &clock);
        let mut out = BinWriter::new();
        queue
            .get_into_writer(
                "c",
                300,
                0,
                600_000,
                false,
                &clock,
                &spiller,
                &AtomicBool::new(false),
                None,
                &mut out,
            )
            .unwrap();

        // Build index at t = 100_000.
        out.clear();
        queue
            .peek_into_writer(None, 10, 0, 100_000, true, &spiller, &mut out)
            .unwrap();
        assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());

        // A concurrent peek carrying an earlier timestamp must not move last_peek_ms backwards.
        out.clear();
        queue
            .peek_into_writer(None, 10, 0, 50_000, true, &spiller, &mut out)
            .unwrap();

        // A tick at 100_000 (and up to 1 ms before timeout from 100_000) must NOT drop the index.
        queue.tick(100_000);
        assert!(
            queue.inner.lock().unwrap().in_flight_by_seq.is_some(),
            "earlier peek timestamp must not cause immediate idle drop at 100_000"
        );
        queue.tick(100_000 + PEEK_INDEX_IDLE_MS - 1);
        assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_some());

        queue.tick(100_000 + PEEK_INDEX_IDLE_MS);
        assert!(queue.inner.lock().unwrap().in_flight_by_seq.is_none());
    }

    #[test]
    fn queue_peek_mixed_durable_and_nondurable_put_race() {
        let f = Fixture::new(false, 10_000);
        // Seed initial ascending entries seq 0..10.
        for i in 0..10u32 {
            f.put(format!("init-{i}").as_bytes());
        }
        assert_eq!(f.queue.inner.lock().unwrap().front_unsorted, 0);

        // Durable producer reserves seq 10..13 while non-durable producer slips seq 13..15 in first.
        let (first_seq, expire_at_ms) = f.queue.reserve_put(3, 0, f.clock.now_ms());
        assert_eq!(first_seq, 10);
        let nd_resp = f.queue.put_batch(
            vec![
                StoredValue::from_slice(b"nondur-13"),
                StoredValue::from_slice(b"nondur-14"),
            ],
            0,
            &f.clock,
        );
        assert_eq!((nd_resp.first_seq, nd_resp.last_seq), (13, 14));

        // Durable batch commits after the non-durable batch -> ready = [0..9, 13, 14, 10, 11, 12].
        let dur_resp = f.queue.commit_put_batch(
            first_seq,
            expire_at_ms,
            vec![
                StoredValue::from_slice(b"dur-10"),
                StoredValue::from_slice(b"dur-11"),
                StoredValue::from_slice(b"dur-12"),
            ],
            &f.clock,
        );
        assert_eq!((dur_resp.first_seq, dur_resp.last_seq), (10, 12));
        assert_eq!(f.queue.inner.lock().unwrap().front_unsorted, 12);
        assert_queue_invariants(&f.queue);

        // Subsequent puts append to the ascending suffix without growing front_unsorted.
        for i in 15..20u32 {
            f.put(format!("after-{i}").as_bytes());
        }
        assert_eq!(f.queue.inner.lock().unwrap().front_unsorted, 12);
        assert_queue_invariants(&f.queue);

        // Peeks at multiple page sizes return exact ascending seq 0..20.
        for lim in [1u32, 3, 7, 200] {
            let (pq, pi, got) = walk_peek_all(&f.queue, f.clock.now_ms(), lim, 64, &f.spiller);
            let (eq, ei, want) = brute_force_peek(&f.queue, f.clock.now_ms(), 64, &f.spiller);
            assert_eq!((pq, pi), (eq, ei));
            assert_eq!(got, want);
            let seqs: Vec<u64> = got.iter().map(|e| e.seq).collect();
            assert_eq!(seqs, (0..20u64).collect::<Vec<_>>());
        }

        // Draining the 12 pre-commit entries brings front_unsorted back down to 0.
        let mut drained = Vec::new();
        for expected_front in (0..12).rev() {
            let got = f.get_decoded(1, true);
            assert_eq!(got.len(), 1);
            drained.push(got[0].1);
            assert_eq!(f.queue.inner.lock().unwrap().front_unsorted, expected_front);
            assert_queue_invariants(&f.queue);
            let (pq, pi, peeked) = walk_peek_all(&f.queue, f.clock.now_ms(), 5, 64, &f.spiller);
            let (eq, ei, want) = brute_force_peek(&f.queue, f.clock.now_ms(), 64, &f.spiller);
            assert_eq!((pq, pi), (eq, ei));
            assert_eq!(peeked, want);
        }
        assert_eq!(drained, vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 13, 14]);
        assert_eq!(f.queue.inner.lock().unwrap().front_unsorted, 0);
    }

    #[test]
    fn queue_peek_scan_cap_and_frame_budget_stop_early_with_done_false() {
        let f = Fixture::new(false, 10_000);
        // seq 0: live; seq 1..=50: expire at 10_100; seq 51..=52: live.
        f.put_with_wait(b"first-live", 10_000);
        for i in 1..=50u32 {
            f.put_with_wait(format!("exp-{i}").as_bytes(), 100);
        }
        f.put_with_wait(b"after-wall-1", 10_000);
        f.put_with_wait(b"after-wall-2", 10_000);

        // Advance past 10_100 WITHOUT sweeping.
        f.clock.set_ms(10_200);

        // First page with max_scan_steps = 12 picks seq=0, examines 11 dead entries, hits cap -> done=false.
        let mut out = BinWriter::new();
        f.queue
            .peek_with_limits(
                None,
                200,
                64,
                f.clock.now_ms(),
                true,
                &f.spiller,
                MAX_DATA_FRAME_LEN as usize,
                12,
                &mut out,
            )
            .unwrap();
        let p1 = decode_peek_resp(out.as_slice());
        assert!(!p1.done, "hitting scan cap must return done=false");
        assert_eq!((p1.queued, p1.in_flight), (3, 0));
        assert_eq!(p1.entries.len(), 1);
        assert_eq!(p1.entries[0].seq, 0);

        // Second page starts at after_seq=Some(0), crosses the remaining dead wall in bounded lock
        // holds, and returns [51, 52] with done=true.
        out.clear();
        f.queue
            .peek_with_limits(
                Some(0),
                200,
                64,
                f.clock.now_ms(),
                true,
                &f.spiller,
                MAX_DATA_FRAME_LEN as usize,
                12,
                &mut out,
            )
            .unwrap();
        let p2 = decode_peek_resp(out.as_slice());
        assert!(p2.done);
        assert_eq!((p2.queued, p2.in_flight), (3, 0));
        let seqs: Vec<u64> = p2.entries.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![51, 52]);

        // Peek must NOT have swept or changed total_expired.
        assert_eq!(f.queue.inner.lock().unwrap().total_expired, 0);

        // Tight frame budget stops after 1 item with done=false.
        // Header (21) + 1 entry (~54 + 12 = 66) = 87 bytes; budget 100 fits 1 item, not 2.
        out.clear();
        f.queue
            .peek_with_limits(
                Some(0),
                200,
                64,
                f.clock.now_ms(),
                true,
                &f.spiller,
                100,
                PEEK_MAX_SCAN_STEPS,
                &mut out,
            )
            .unwrap();
        let pf = decode_peek_resp(out.as_slice());
        assert!(!pf.done, "hitting frame budget must return done=false");
        assert_eq!(pf.entries.len(), 1);
        assert_eq!(pf.entries[0].seq, 51);

        // Frame budget too small for even 1 entry returns InvalidFrame.
        out.clear();
        let err = f
            .queue
            .peek_with_limits(
                Some(0),
                200,
                64,
                f.clock.now_ms(),
                true,
                &f.spiller,
                40,
                PEEK_MAX_SCAN_STEPS,
                &mut out,
            )
            .unwrap_err();
        assert!(matches!(err, DataError::InvalidFrame(_)));
    }

    struct CountingBlobStore {
        inner: MemoryStore,
        get_calls: std::sync::atomic::AtomicUsize,
        get_range_calls: std::sync::atomic::AtomicUsize,
        get_range_bytes: std::sync::atomic::AtomicUsize,
    }

    impl CountingBlobStore {
        fn new() -> Self {
            Self {
                inner: MemoryStore::new(),
                get_calls: std::sync::atomic::AtomicUsize::new(0),
                get_range_calls: std::sync::atomic::AtomicUsize::new(0),
                get_range_bytes: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl rvisor_blob::BlobStore for CountingBlobStore {
        fn put(
            &self,
            id: &BlobId,
            data: &[u8],
        ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
            self.inner.put(id, data)
        }

        fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
            self.get_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.get(id)
        }

        fn get_range(
            &self,
            id: &BlobId,
            offset: u64,
            len: usize,
        ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
            self.get_range_calls.fetch_add(1, Ordering::Relaxed);
            let out = self.inner.get_range(id, offset, len)?;
            self.get_range_bytes.fetch_add(out.len(), Ordering::Relaxed);
            Ok(out)
        }

        fn head(
            &self,
            id: &BlobId,
        ) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
            self.inner.head(id)
        }

        fn delete(
            &self,
            id: &BlobId,
            expected_version: Option<&str>,
        ) -> Result<bool, rvisor_blob::BlobError> {
            self.inner.delete(id, expected_version)
        }

        fn list(
            &self,
            class: Option<rvisor_blob::BlobClass>,
        ) -> Result<Vec<(BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
            self.inner.list(class)
        }
    }

    #[test]
    fn queue_peek_spilled_reads_range_only_and_zero_preview_reads_nothing() {
        let store = Arc::new(CountingBlobStore::new());
        let spiller = BlobSpiller::new(store.clone(), 64);
        let clock = ManualClock::new(1_000);
        let queue = QueueObject::new(false, 500, 0);

        let body: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        let sv = spiller.store_slice(&body).unwrap();
        assert!(sv.is_spilled());
        queue.put_batch(vec![sv], 0, &clock);

        // preview_bytes = 0 must not call get or get_range at all.
        let mut out = BinWriter::new();
        queue
            .peek_into_writer(None, 10, 0, clock.now_ms(), true, &spiller, &mut out)
            .unwrap();
        let p0 = decode_peek_resp(out.as_slice());
        assert_eq!(p0.entries.len(), 1);
        assert_eq!(p0.entries[0].body_len, 8192);
        assert!(p0.entries[0].preview.is_empty());
        assert_eq!(store.get_calls.load(Ordering::Relaxed), 0);
        assert_eq!(store.get_range_calls.load(Ordering::Relaxed), 0);

        // preview_bytes = 128 calls get_range once for 128 bytes, never full get.
        out.clear();
        queue
            .peek_into_writer(None, 10, 128, clock.now_ms(), true, &spiller, &mut out)
            .unwrap();
        let p128 = decode_peek_resp(out.as_slice());
        assert_eq!(p128.entries[0].body_len, 8192);
        assert_eq!(p128.entries[0].preview, &body[..128]);
        assert_eq!(store.get_calls.load(Ordering::Relaxed), 0);
        assert_eq!(store.get_range_calls.load(Ordering::Relaxed), 1);
        assert_eq!(store.get_range_bytes.load(Ordering::Relaxed), 128);
    }

    #[test]
    fn replay_ack_and_expire_remove_deposed_leader_in_flight_entries() {
        // Checked right after the replay: a later `stats` sweeps `expirations` by itself.
        let assert_no_delivery_state = |f: &Fixture, what: &str| {
            let g = f.queue.inner.lock().unwrap();
            assert!(g.in_flight.is_empty(), "{what}");
            assert!(g.expirations.is_empty(), "{what}");
            assert!(g.pinned_in_flight_dids.is_empty(), "{what}");
            assert!(g.in_flight_by_seq.is_none(), "{what}");
        };

        // Case A: new leader acks messages that were in flight on the deposed leader (one with
        // max_wait_ms, one unlimited). After the old visibility lease expires, neither is
        // requeued nor counted expired.
        {
            let f = Fixture::new(false, 10_000);
            let (s0, e0) = f.queue.reserve_put(1, 100, f.clock.now_ms());
            f.queue
                .commit_put_batch(s0, e0, vec![StoredValue::from_slice(b"exp-wait")], &f.clock);
            let (s1, e1) = f.queue.reserve_put(1, 0, f.clock.now_ms());
            f.queue
                .commit_put_batch(s1, e1, vec![StoredValue::from_slice(b"no-wait")], &f.clock);

            let items = f.get_decoded_vis(2, 500, false);
            assert_eq!(items.len(), 2);

            f.queue.replay_ack_seqs(&[0, 1]);
            assert_no_delivery_state(&f, "after the ack replay");

            f.clock.advance_ms(600);
            let st_ro = f.queue.stats_readonly(f.clock.now_ms());
            assert_eq!(
                (
                    st_ro.queued,
                    st_ro.in_flight,
                    st_ro.total_enqueued,
                    st_ro.total_acked,
                    st_ro.total_expired,
                    st_ro.total_redelivered,
                ),
                (0, 0, 2, 2, 0, 0),
                "follower stats must agree after ack replay"
            );
            assert_eq!(f.queue.live_count_readonly(None), 0);
            assert_eq!(f.queue.live_count_readonly(Some(f.clock.now_ms())), 0);
            let st = f.queue.stats(f.clock.now_ms());
            assert_eq!(
                (
                    st.queued,
                    st.in_flight,
                    st.total_enqueued,
                    st.total_acked,
                    st.total_expired,
                    st.total_redelivered,
                ),
                (0, 0, 2, 2, 0, 0),
                "acked in-flight entries must not be requeued or expired after old lease deadline"
            );

            for eval_clock in [false, true] {
                let mut out = BinWriter::new();
                f.queue
                    .peek_into_writer(
                        None,
                        10,
                        64,
                        f.clock.now_ms(),
                        eval_clock,
                        &f.spiller,
                        &mut out,
                    )
                    .unwrap();
                let peek = decode_peek_resp(out.as_slice());
                assert!(peek.done);
                assert_eq!((peek.queued, peek.in_flight), (0, 0));
                assert!(peek.entries.is_empty());
            }

            let g = f.queue.inner.lock().unwrap();
            assert!(g.in_flight.is_empty());
            assert!(g.expirations.is_empty());
            assert!(g.pinned_in_flight_dids.is_empty());
            assert!(g.in_flight_by_seq.is_none());
        }

        // Case B: new leader expires messages that were in flight on the deposed leader (one past
        // local wait, one still inside local wait due to clock skew). After the old lease runs
        // out, neither is requeued nor counted expired a second time.
        {
            let f = Fixture::new(false, 20_000);
            let (s0, e0) = f.queue.reserve_put(1, 100, f.clock.now_ms());
            f.queue
                .commit_put_batch(s0, e0, vec![StoredValue::from_slice(b"short")], &f.clock);
            let (s1, e1) = f.queue.reserve_put(1, 5_000, f.clock.now_ms());
            f.queue
                .commit_put_batch(s1, e1, vec![StoredValue::from_slice(b"skewed")], &f.clock);

            let items = f.get_decoded_vis(2, 500, false);
            assert_eq!(items.len(), 2);

            f.queue.replay_expire_seqs(&[0, 1]);
            assert_no_delivery_state(&f, "after the expire replay");

            f.clock.advance_ms(600);
            let st = f.queue.stats(f.clock.now_ms());
            assert_eq!(
                (
                    st.queued,
                    st.in_flight,
                    st.total_enqueued,
                    st.total_acked,
                    st.total_expired,
                    st.total_redelivered,
                ),
                (0, 0, 2, 0, 2, 0),
                "expired in-flight entries must be counted once and never requeued"
            );

            // Advancing further past the longer wait must not expire anything a second time.
            f.clock.advance_ms(10_000);
            let st2 = f.queue.stats(f.clock.now_ms());
            assert_eq!(
                (
                    st2.queued,
                    st2.in_flight,
                    st2.total_enqueued,
                    st2.total_acked,
                    st2.total_expired,
                    st2.total_redelivered,
                ),
                (0, 0, 2, 0, 2, 0)
            );
            assert!(!f.queue.has_pending_expired_seqs());

            let mut out = BinWriter::new();
            f.queue
                .peek_into_writer(None, 10, 64, f.clock.now_ms(), true, &f.spiller, &mut out)
                .unwrap();
            let peek = decode_peek_resp(out.as_slice());
            assert!(peek.done);
            assert_eq!((peek.queued, peek.in_flight), (0, 0));
            assert!(peek.entries.is_empty());
        }

        // Case C: in_flight_by_seq index (> PEEK_INDEX_BUILD_THRESHOLD) and a live AckPin held
        // across replay_ack_seqs / replay_expire_seqs are cleaned without leaking pins or index
        // entries.
        {
            let count = (PEEK_INDEX_BUILD_THRESHOLD + 10) as u64;
            let f = Fixture::new(false, 30_000);
            let (s0, e0) = f.queue.reserve_put(count, 100, f.clock.now_ms());
            let payloads: Vec<StoredValue> = (0..count)
                .map(|i| StoredValue::from_slice(&i.to_le_bytes()))
                .collect();
            f.queue.commit_put_batch(s0, e0, payloads, &f.clock);

            let items = f.get_decoded_vis(count as u32, 500, false);
            assert_eq!(items.len(), count as usize);

            // Build in_flight_by_seq via QueuePeek.
            let mut out = BinWriter::new();
            f.queue
                .peek_into_writer(None, 10, 0, f.clock.now_ms(), true, &f.spiller, &mut out)
                .unwrap();
            assert!(f.queue.inner.lock().unwrap().in_flight_by_seq.is_some());

            // Hold an AckPin on the first two deliveries (simulating an uncommitted durable ack).
            let ack_pin = f.queue.peek_ack_seqs(&[items[0].0, items[1].0], &f.clock);
            assert_eq!(ack_pin.seqs(), &[0, 1]);

            let half = count / 2;
            let ack_seqs: Vec<u64> = (0..half).collect();
            let exp_seqs: Vec<u64> = (half..count).collect();
            f.queue.replay_ack_seqs(&ack_seqs);
            f.queue.replay_expire_seqs(&exp_seqs);
            assert_no_delivery_state(&f, "after both replays, pin still held");

            // Dropping the aborted AckPin after replay must not restore expirations or leak pins.
            drop(ack_pin);
            assert_no_delivery_state(&f, "after the pin is dropped");

            f.clock.advance_ms(600);
            let st = f.queue.stats(f.clock.now_ms());
            assert_eq!(
                (
                    st.queued,
                    st.in_flight,
                    st.total_enqueued,
                    st.total_acked,
                    st.total_expired,
                    st.total_redelivered,
                ),
                (0, 0, count, half, count - half, 0)
            );
            let g = f.queue.inner.lock().unwrap();
            assert!(g.in_flight.is_empty());
            assert!(g.in_flight_by_seq.is_none());
            assert!(g.expirations.is_empty());
            assert!(g.pinned_in_flight_dids.is_empty());
        }
    }
}
