//! High-throughput `Queue` primitive built on the Ring model with a shared consumer cursor,
//! zero-overhead single-reader fast path, and competing multi-reader visibility leases + ack/nack.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{BinWriter, MAX_DATA_FRAME_LEN, QueuePutResp, QueueStatsResp};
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

    pub fn wake_waiters(&self) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.waiters > 0 {
            self.cv.notify_all();
        }
    }

    /// Enqueue a batch of payloads under one mutex acquisition.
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

    /// Dequeue up to `max_items` messages, using the zero-claim single-reader fast path whenever
    /// `single_reader == true || auto_ack == true`, and encode directly into `out`.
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
        let frame_budget = (MAX_DATA_FRAME_LEN as usize).saturating_sub(64);
        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
        };

        let mut delivered_seqs = Vec::new();
        let deferred_spilled: Option<Vec<(u64, u64, u32, StoredValue)>>;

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

            if g.ready.is_empty() {
                out.write_u32(0);
                return Ok(delivered_seqs);
            }

            if fast_path {
                // Single-reader / auto-ack fast path: drain directly from `ready` with ZERO
                // in-flight map or timer allocations!
                let mut wire_bytes = 4usize;
                let mut count = 0usize;
                let mut any_spilled = false;
                while count < limit && count < g.ready.len() {
                    let item = &g.ready[count];
                    let item_wire = 24 + item.payload.byte_len(); // delivery_id(8)+seq(8)+attempts(4)+len(4)+bytes
                    if count > 0 && wire_bytes + item_wire > frame_budget {
                        break;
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

                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    let item = g.ready.pop_front().unwrap();
                    g.total_acked += 1;
                    delivered_seqs.push(item.seq);
                    items.push((0u64, item.seq, item.attempts + 1, item.payload));
                }
                deferred_spilled = Some(items);
            } else {
                // Competing multi-reader path with visibility timeout & explicit ack/nack.
                let now_ms = clock.now_ms();
                let vis_ms = if visibility_timeout_ms == 0 {
                    g.default_visibility_ms
                } else {
                    visibility_timeout_ms
                };
                let expires_at_ms = now_ms.saturating_add(vis_ms);

                let mut wire_bytes = 4usize;
                let mut count = 0usize;
                let mut any_spilled = false;
                while count < limit && count < g.ready.len() {
                    let item = &g.ready[count];
                    let item_wire = 24 + item.payload.byte_len();
                    if count > 0 && wire_bytes + item_wire > frame_budget {
                        break;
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

                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    let mut item = g.ready.pop_front().unwrap();
                    item.attempts += 1;
                    let did = g.next_delivery_id;
                    g.next_delivery_id += 1;
                    let seq = item.seq;
                    let attempts = item.attempts;
                    let payload_clone = item.payload.clone();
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
                    items.push((did, seq, attempts, payload_clone));
                }
                deferred_spilled = Some(items);
            }
        }

        if let Some(items) = deferred_spilled {
            out.write_u32(items.len() as u32);
            for (did, seq, attempts, val) in items {
                out.write_u64(did);
                out.write_u64(seq);
                out.write_u32(attempts);
                spiller.write_resolved_bytes(&val, out)?;
            }
        }
        Ok(delivered_seqs)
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
}
