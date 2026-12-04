//! High-throughput `Queue` primitive built on the Ring model with a shared consumer cursor,
//! zero-overhead single-reader fast path, and competing multi-reader visibility leases + ack/nack.

mod ack_expiry;
mod inner;
mod ops;
mod peek;
mod snapshot;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Condvar, Mutex};

pub use snapshot::FrozenQueue;

use crate::catalog::StoredValue;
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
