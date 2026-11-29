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

struct QueueEntry {
    seq: u64,
    attempts: u32,
    payload: StoredValue,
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
    /// Ordered by `(expires_at_ms, delivery_id)` so expiry reaping is O(1) when nothing is due.
    expirations: BTreeMap<(u64, u64), ()>,
    total_enqueued: u64,
    total_acked: u64,
    total_redelivered: u64,
    waiters: usize,
    closed: bool,
}

impl QueueInner {
    /// Re-queue any expired in-flight entries at the front of `ready` and return count requeued.
    fn reap_expired_locked(&mut self, now_ms: u64) -> usize {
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
        let mut requeued = 0usize;
        // Push in reverse order so the earliest-expired entry sits at the very front.
        for did in expired_ids.into_iter().rev() {
            if let Some(mut inf) = self.in_flight.remove(&did) {
                inf.entry.payload.detach_owned();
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
            .field("queued", &g.ready.len())
            .field("in_flight", &g.in_flight.len())
            .field("total_enqueued", &g.total_enqueued)
            .field("total_acked", &g.total_acked)
            .finish()
    }
}

impl QueueObject {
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
                total_enqueued: 0,
                total_acked: 0,
                total_redelivered: 0,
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

    /// Reserve a contiguous range of `count` sequence numbers without exposing entries in `ready`
    /// yet (used by durable `QueuePut` so `WAL_CMD_QUEUE_PUT` records the exact `first_seq`).
    pub fn reserve_seq_range(&self, count: u64) -> u64 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let first_seq = g.next_seq;
        g.next_seq += count;
        first_seq
    }

    /// Commit a batch of items at an explicit `first_seq` (used after durable WAL commit and
    /// during deterministic WAL replay so sequence numbers stay identical across restarts).
    pub fn commit_put_batch(&self, first_seq: u64, items: Vec<StoredValue>) -> QueuePutResp {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if items.is_empty() {
            return QueuePutResp {
                first_seq,
                last_seq: first_seq,
                backlog: g.ready.len() as u64,
            };
        }
        let end_seq = first_seq + items.len() as u64;
        if end_seq > g.next_seq {
            g.next_seq = end_seq;
        }
        for (i, payload) in items.into_iter().enumerate() {
            let seq = first_seq + i as u64;
            g.total_enqueued += 1;
            g.ready.push_back(QueueEntry {
                seq,
                attempts: 0,
                payload,
            });
        }
        let last_seq = end_seq - 1;
        let backlog = g.ready.len() as u64;
        if g.waiters > 0 {
            self.cv.notify_all();
        }
        QueuePutResp {
            first_seq,
            last_seq,
            backlog,
        }
    }

    /// Enqueue a batch of payloads under one mutex acquisition (non-durable hot path).
    pub fn put_batch(&self, items: Vec<StoredValue>) -> QueuePutResp {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if items.is_empty() {
            return QueuePutResp {
                first_seq: g.next_seq,
                last_seq: g.next_seq,
                backlog: g.ready.len() as u64,
            };
        }
        let first_seq = g.next_seq;
        for payload in items {
            let seq = g.next_seq;
            g.next_seq += 1;
            g.total_enqueued += 1;
            g.ready.push_back(QueueEntry {
                seq,
                attempts: 0,
                payload,
            });
        }
        let last_seq = g.next_seq - 1;
        let backlog = g.ready.len() as u64;
        if g.waiters > 0 {
            self.cv.notify_all();
        }
        QueuePutResp {
            first_seq,
            last_seq,
            backlog,
        }
    }

    /// Block until at least one item is ready (or closed / shutdown / deadline / cancelled).
    pub fn wait_for_ready(
        &self,
        deadline: Instant,
        clock: &dyn Clock,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
    ) -> Result<bool, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !g.expirations.is_empty() {
                g.reap_expired_locked(clock.now_ms());
            }
            if !g.ready.is_empty() {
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
            if !g.expirations.is_empty() {
                g.reap_expired_locked(clock.now_ms());
            }
            if g.ready.is_empty() {
                return Ok(peeked_seqs);
            }
            let mut wire_bytes = 4usize;
            let mut count = 0usize;
            let mut any_spilled = false;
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
            if g.ready.front().is_some_and(|e| e.seq == seq) {
                g.ready.pop_front();
                g.total_acked += 1;
            } else {
                remaining_fallback
                    .get_or_insert_with(|| HashSet::with_hasher(FastBuildHasher::new()))
                    .insert(seq);
            }
        }
        if let Some(set) = remaining_fallback {
            let before = g.ready.len();
            g.ready.retain(|e| !set.contains(&e.seq));
            let removed = before.saturating_sub(g.ready.len()) as u64;
            g.total_acked += removed;
        }
    }

    /// Dequeue up to `max_items` messages, using the zero-claim single-reader fast path whenever
    /// `single_reader == true || auto_ack == true`, and encode directly into `out`.
    ///
    /// Resolves any spilled blobs BEFORE popping or claiming entries so a blob read error never
    /// loses messages.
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
            let mut delivered_seqs = Vec::new();
            let peeked_spilled: Option<(bool, Vec<(u64, StoredValue)>)>;

            {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let fast_path = g.single_reader || auto_ack;

                loop {
                    if !g.expirations.is_empty() {
                        g.reap_expired_locked(clock.now_ms());
                    }
                    if !g.ready.is_empty() {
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

                if g.ready.is_empty() {
                    out.write_u32(0);
                    return Ok(delivered_seqs);
                }

                let mut wire_bytes = 4usize;
                let mut count = 0usize;
                let mut any_spilled = false;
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
                            g.total_acked += 1;
                            delivered_seqs.push(item.seq);
                            out.write_u64(0);
                            out.write_u64(item.seq);
                            out.write_u32(item.attempts + 1);
                            if let Some(slice) = item.payload.as_inline_slice() {
                                out.write_bytes(slice);
                            }
                        }
                        return Ok(delivered_seqs);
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
                        item.attempts += 1;
                        let did = g.next_delivery_id;
                        g.next_delivery_id += 1;
                        let seq = item.seq;
                        let attempts = item.attempts;
                        delivered_seqs.push(seq);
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
                    return Ok(delivered_seqs);
                }

                // Spilled path: peek without popping or claiming so a blob read error never loses
                // messages!
                let mut peeked = Vec::with_capacity(count);
                for item in g.ready.iter().take(count) {
                    peeked.push((item.seq, item.payload.clone()));
                }
                peeked_spilled = Some((fast_path, peeked));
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

                // Re-acquire lock and pop/claim only the entries we resolved that are still at the
                // front of `ready`.
                let mut claimed: Vec<(u64, u64, u32, Vec<u8>)> =
                    Vec::with_capacity(resolved_order.len());
                {
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let now_ms = clock.now_ms();
                    let vis_ms = if visibility_timeout_ms == 0 {
                        g.default_visibility_ms
                    } else {
                        visibility_timeout_ms
                    };
                    let expires_at_ms = now_ms.saturating_add(vis_ms);

                    for seq in resolved_order {
                        let Some(pos) = g.ready.iter().position(|e| e.seq == seq) else {
                            continue;
                        };
                        let mut item = g.ready.remove(pos).unwrap();
                        let bytes = resolved_map.remove(&seq).unwrap();
                        if fast_path {
                            g.total_acked += 1;
                            delivered_seqs.push(seq);
                            claimed.push((0, seq, item.attempts + 1, bytes));
                        } else {
                            item.attempts += 1;
                            let did = g.next_delivery_id;
                            g.next_delivery_id += 1;
                            let attempts = item.attempts;
                            delivered_seqs.push(seq);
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
                    if claimed.is_empty() && !g.ready.is_empty() {
                        // Concurrent consumer claimed all peeked items while we resolved blobs;
                        // retry on the next ready items!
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
                return Ok(delivered_seqs);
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
    /// expired back to `ready` during the WAL fsync so memory strictly matches WAL replay.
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
            let before = g.ready.len();
            g.ready.retain(|e| !missing_seqs.contains(&e.seq));
            let removed = before.saturating_sub(g.ready.len()) as u32;
            g.total_acked += u64::from(removed);
            acked += removed;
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

    /// Negatively acknowledge in-flight deliveries, returning them to the front of the queue for
    /// immediate redelivery.
    pub fn nack(&self, delivery_ids: &[u64]) -> u32 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut requeued = 0u32;
        for &did in delivery_ids.iter().rev() {
            if let Some(mut inf) = g.in_flight.remove(&did) {
                g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                inf.entry.payload.detach_owned();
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

    /// Reap expired in-flight deliveries at `now_ms`, re-queueing them and waking waiters.
    pub fn tick(&self, now_ms: u64) -> usize {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = g.reap_expired_locked(now_ms);
        if n > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        n
    }

    /// Remove specific acknowledged sequence numbers during WAL replay (reconstructing durable
    /// queue state after a crash/restart).
    pub fn replay_ack_seqs(&self, seqs: &[u64]) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if seqs.is_empty() {
            return;
        }
        let seq_set: std::collections::HashSet<u64, FastBuildHasher> =
            seqs.iter().copied().collect();
        let before = g.ready.len();
        g.ready.retain(|e| !seq_set.contains(&e.seq));
        let removed = before.saturating_sub(g.ready.len()) as u64;
        g.total_acked += removed;
    }

    pub fn stats(&self, now_ms: u64) -> QueueStatsResp {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.expirations.is_empty() {
            g.reap_expired_locked(now_ms);
        }
        QueueStatsResp {
            queued: g.ready.len() as u64,
            in_flight: g.in_flight.len() as u64,
            total_enqueued: g.total_enqueued,
            total_acked: g.total_acked,
            total_redelivered: g.total_redelivered,
            single_reader: g.single_reader,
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
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        w.write_u64(g.next_seq);
        w.write_u64(g.total_enqueued);
        w.write_u64(g.total_acked);
        w.write_u64(g.total_redelivered);

        let mut all: Vec<&QueueEntry> = Vec::with_capacity(g.ready.len() + g.in_flight.len());
        all.extend(g.ready.iter());
        all.extend(g.in_flight.values().map(|inf| &inf.entry));
        all.sort_unstable_by_key(|e| e.seq);

        w.write_u32(all.len() as u32);
        for entry in all {
            w.write_u64(entry.seq);
            w.write_u32(entry.attempts);
            spiller.encode_wal_value(&entry.payload, true, w)?;
        }
        Ok(())
    }

    /// Restore queue state from a snapshot produced by [`Self::encode_snapshot`].
    pub fn restore_snapshot(
        &self,
        spiller: &BlobSpiller,
        r: &mut BinReader<'_>,
    ) -> Result<(), DataError> {
        let next_seq = r.read_u64()?;
        let total_enqueued = r.read_u64()?;
        let total_acked = r.read_u64()?;
        let total_redelivered = r.read_u64()?;
        let count = r.read_checked_count(17)?;
        let mut ready = VecDeque::with_capacity(count);
        for _ in 0..count {
            let seq = r.read_u64()?;
            let attempts = r.read_u32()?;
            let payload = spiller.decode_wal_value(r)?;
            ready.push_back(QueueEntry {
                seq,
                attempts,
                payload,
            });
        }

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.next_seq = next_seq;
        g.next_delivery_id = 1;
        g.total_enqueued = total_enqueued;
        g.total_acked = total_acked;
        g.total_redelivered = total_redelivered;
        g.ready = ready;
        g.in_flight.clear();
        g.expirations.clear();
        if g.waiters > 0 {
            self.cv.notify_all();
        }
        Ok(())
    }
}
