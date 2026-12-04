use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::error::WorkerDataError;
use crate::proto::{MAX_BATCH_ITEMS, QueueDelivery};

use super::{MAX_VISIBILITY_TIMEOUT, MAX_VISIBILITY_TIMEOUT_MS};

// ===========================================================================
// Competing Multi-Reader Broker Mode (`LocalMultiReaderQueue`)
// ===========================================================================

#[derive(Clone, Debug)]
struct QueuedItem {
    seq: u64,
    attempts: u32,
    payload: Vec<u8>,
}

/// Portable snapshot of a ready (unclaimed) message in [`LocalMultiReaderQueue`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuedItemSnapshot {
    pub seq: u64,
    pub attempts: u32,
    pub payload: Vec<u8>,
}

/// Portable snapshot of an in-flight (claimed) message in [`LocalMultiReaderQueue`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InFlightItemSnapshot {
    pub delivery_id: u64,
    pub consumer_id: u64,
    pub seq: u64,
    pub attempts: u32,
    pub payload: Vec<u8>,
    pub remaining_visibility: Duration,
}

/// Complete portable snapshot of a [`LocalMultiReaderQueue`] (ready + in-flight items and metadata)
/// for side-by-side worker daemon state handover.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalQueueSnapshot {
    pub capacity: usize,
    pub default_visibility: Duration,
    pub next_seq: u64,
    pub ready: Vec<QueuedItemSnapshot>,
    pub in_flight: Vec<InFlightItemSnapshot>,
}

#[derive(Clone, Debug)]
struct InFlightItem {
    item: QueuedItem,
    #[allow(dead_code)]
    consumer_id: u64,
    deadline: Instant,
}

struct MultiReaderInner {
    capacity: usize,
    default_visibility: Duration,
    next_seq: u64,
    ready: VecDeque<QueuedItem>,
    in_flight: HashMap<u64, InFlightItem>,
    /// Ordered set of `(deadline, delivery_id)` kept strictly 1:1 with `in_flight` (removed
    /// immediately on `ack`/`nack` so stale entries can never leak memory).
    expiries: BTreeSet<(Instant, u64)>,
}

impl MultiReaderInner {
    fn reclaim_expired_at(&mut self, now: Instant) -> usize {
        let mut expired_items = Vec::new();
        while let Some(&(dl, delivery_id)) = self.expiries.first() {
            if dl > now {
                break;
            }
            self.expiries.pop_first();
            if let Some(entry) = self.in_flight.remove(&delivery_id) {
                expired_items.push(entry.item);
            }
        }
        let reclaimed = expired_items.len();
        // Push in reverse order so reclaimed items stay in FIFO `(deadline, delivery_id)` order
        // at the front of `ready`.
        for item in expired_items.into_iter().rev() {
            self.ready.push_front(item);
        }
        reclaimed
    }

    fn total_len(&self) -> usize {
        self.ready.len() + self.in_flight.len()
    }
}

/// Same-worker competing multi-reader queue with delivery IDs, visibility timeouts, `ack`, and
/// `nack`.
///
/// Serves both `WorkerDataDaemon`'s multi-reader `Queue*` RPCs and direct single-vs-multi-reader
/// same-machine benchmarks.
pub struct LocalMultiReaderQueue {
    inner: Mutex<MultiReaderInner>,
    ready_cv: Condvar,
    delivery_id_gen: Arc<AtomicU64>,
}

impl std::fmt::Debug for LocalMultiReaderQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("LocalMultiReaderQueue")
            .field("capacity", &guard.capacity)
            .field("ready", &guard.ready.len())
            .field("in_flight", &guard.in_flight.len())
            .field("expiries", &guard.expiries.len())
            .finish()
    }
}

impl LocalMultiReaderQueue {
    /// Create a bounded competing multi-reader queue with a queue-local delivery ID generator.
    pub fn new(capacity: usize, default_visibility: Duration) -> Result<Self, WorkerDataError> {
        Self::with_delivery_id_generator(capacity, default_visibility, Arc::new(AtomicU64::new(1)))
    }

    /// Create a bounded competing multi-reader queue sharing an external atomic delivery ID
    /// generator (used by `WorkerDataDaemon` to issue daemon-wide unique delivery IDs across all
    /// queues).
    pub fn with_delivery_id_generator(
        capacity: usize,
        default_visibility: Duration,
        delivery_id_gen: Arc<AtomicU64>,
    ) -> Result<Self, WorkerDataError> {
        if capacity == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "queue capacity must be >= 1".into(),
            ));
        }
        if default_visibility > MAX_VISIBILITY_TIMEOUT {
            return Err(WorkerDataError::InvalidConfig(format!(
                "default visibility timeout {}ms exceeds maximum {}ms",
                default_visibility.as_millis(),
                MAX_VISIBILITY_TIMEOUT_MS
            )));
        }
        Ok(Self {
            inner: Mutex::new(MultiReaderInner {
                capacity,
                default_visibility,
                next_seq: 0,
                ready: VecDeque::with_capacity(capacity.min(4096)),
                in_flight: HashMap::new(),
                expiries: BTreeSet::new(),
            }),
            ready_cv: Condvar::new(),
            delivery_id_gen,
        })
    }

    /// Enqueue a single payload, returning its assigned sequence number.
    pub fn put(&self, payload: Vec<u8>) -> Result<u64, WorkerDataError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(Instant::now());
        if guard.total_len() >= guard.capacity {
            return Err(WorkerDataError::QueueFull);
        }
        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.saturating_add(1);
        guard.ready.push_back(QueuedItem {
            seq,
            attempts: 0,
            payload,
        });
        drop(guard);
        self.ready_cv.notify_one();
        Ok(seq)
    }

    /// Enqueue a batch of borrowed slices atomically, returning `(first_seq, count, new_depth)`.
    pub fn put_batch_slices<'a, I>(&self, items: I) -> Result<(u64, u32, u32), WorkerDataError>
    where
        I: ExactSizeIterator<Item = &'a [u8]>,
    {
        let count = items.len();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if count == 0 {
            return Ok((guard.next_seq, 0, guard.total_len() as u32));
        }
        guard.reclaim_expired_at(Instant::now());
        if guard.total_len().saturating_add(count) > guard.capacity {
            return Err(WorkerDataError::QueueFull);
        }
        let first_seq = guard.next_seq;
        for slice in items {
            let seq = guard.next_seq;
            guard.next_seq = guard.next_seq.saturating_add(1);
            guard.ready.push_back(QueuedItem {
                seq,
                attempts: 0,
                payload: slice.to_vec(),
            });
        }
        let depth = guard.total_len() as u32;
        drop(guard);
        self.ready_cv.notify_all();
        Ok((first_seq, count as u32, depth))
    }

    /// Claim up to `max_items` ready messages at an explicit monotonic timestamp `now` (enabling
    /// deterministic visibility-timeout tests). Clamps oversized `visibility_timeout` values to
    /// [`MAX_VISIBILITY_TIMEOUT`] so monotonic `Instant` arithmetic can never overflow.
    pub fn get_at(
        &self,
        consumer_id: u64,
        max_items: usize,
        visibility_timeout: Option<Duration>,
        now: Instant,
    ) -> Vec<QueueDelivery> {
        let clamped_vis = visibility_timeout.map(|v| v.min(MAX_VISIBILITY_TIMEOUT));
        self.get_capped_at(consumer_id, max_items, usize::MAX, clamped_vis, now)
            .unwrap_or_default()
    }

    /// Claim up to `max_items` (capped at [`MAX_BATCH_ITEMS`]) ready messages whose serialized
    /// `RVDR` delivery payload stays within `max_frame_bytes` (each delivery uses
    /// `24 + payload.len()` bytes after the 24-byte header).
    ///
    /// Rejects `visibility_timeout > MAX_VISIBILITY_TIMEOUT` with
    /// [`WorkerDataError::InvalidRequest`] instead of silently overflowing `Instant`. Never moves
    /// an item to `in_flight` if even the first ready item cannot fit in `max_frame_bytes`,
    /// returning `Err(WorkerDataError::MessageTooLarge)` instead of leaking an undeliverable lease.
    pub fn get_capped_at(
        &self,
        consumer_id: u64,
        max_items: usize,
        max_frame_bytes: usize,
        visibility_timeout: Option<Duration>,
        now: Instant,
    ) -> Result<Vec<QueueDelivery>, WorkerDataError> {
        if let Some(vis) = visibility_timeout
            && vis > MAX_VISIBILITY_TIMEOUT
        {
            return Err(WorkerDataError::InvalidRequest(format!(
                "visibility timeout {}ms exceeds maximum {}ms",
                vis.as_millis(),
                MAX_VISIBILITY_TIMEOUT_MS
            )));
        }
        if max_items == 0 {
            return Ok(Vec::new());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(now);
        let vis = visibility_timeout.unwrap_or(guard.default_visibility);
        let deadline = now.checked_add(vis).ok_or_else(|| {
            WorkerDataError::InvalidRequest("visibility timeout overflows monotonic clock".into())
        })?;

        const FRAME_OVERHEAD: usize = 24; // 20-byte RVDR header + 4-byte count
        const PER_ITEM_OVERHEAD: usize = 24; // delivery_id(8) + seq(8) + attempts(4) + len(4)
        let mut used_bytes = FRAME_OVERHEAD;

        let take = max_items.min(guard.ready.len()).min(MAX_BATCH_ITEMS);
        let mut out = Vec::with_capacity(take.min(256));
        for _ in 0..take {
            let Some(front) = guard.ready.front() else {
                break;
            };
            let item_bytes = PER_ITEM_OVERHEAD.saturating_add(front.payload.len());
            if used_bytes.saturating_add(item_bytes) > max_frame_bytes {
                if out.is_empty() {
                    return Err(WorkerDataError::MessageTooLarge {
                        len: used_bytes.saturating_add(item_bytes),
                        max: max_frame_bytes,
                    });
                }
                break;
            }
            if let Some(mut item) = guard.ready.pop_front() {
                used_bytes = used_bytes.saturating_add(item_bytes);
                item.attempts = item.attempts.saturating_add(1);
                let delivery_id = self.delivery_id_gen.fetch_add(1, Ordering::Relaxed);
                let delivery = QueueDelivery {
                    delivery_id,
                    seq: item.seq,
                    attempts: item.attempts,
                    payload: item.payload.clone(),
                };
                guard.in_flight.insert(
                    delivery_id,
                    InFlightItem {
                        item,
                        consumer_id,
                        deadline,
                    },
                );
                guard.expiries.insert((deadline, delivery_id));
                out.push(delivery);
            }
        }
        Ok(out)
    }

    /// Claim up to `max_items` ready messages using `Instant::now()`.
    pub fn get(
        &self,
        consumer_id: u64,
        max_items: usize,
        visibility_timeout: Option<Duration>,
    ) -> Vec<QueueDelivery> {
        self.get_at(consumer_id, max_items, visibility_timeout, Instant::now())
    }

    /// Claim at least one item (up to `max_items`), waiting on a condition variable up to `timeout`
    /// if the queue is currently empty.
    pub fn get_blocking(
        &self,
        consumer_id: u64,
        max_items: usize,
        visibility_timeout: Option<Duration>,
        timeout: Option<Duration>,
    ) -> Vec<QueueDelivery> {
        if max_items == 0 {
            return Vec::new();
        }
        let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let now = Instant::now();
            guard.reclaim_expired_at(now);
            if !guard.ready.is_empty() {
                let vis = visibility_timeout
                    .unwrap_or(guard.default_visibility)
                    .min(MAX_VISIBILITY_TIMEOUT);
                let vis_dl = now.checked_add(vis).unwrap_or(now);
                let take = max_items.min(guard.ready.len()).min(MAX_BATCH_ITEMS);
                let mut out = Vec::with_capacity(take.min(256));
                for _ in 0..take {
                    if let Some(mut item) = guard.ready.pop_front() {
                        item.attempts = item.attempts.saturating_add(1);
                        let delivery_id = self.delivery_id_gen.fetch_add(1, Ordering::Relaxed);
                        let delivery = QueueDelivery {
                            delivery_id,
                            seq: item.seq,
                            attempts: item.attempts,
                            payload: item.payload.clone(),
                        };
                        guard.in_flight.insert(
                            delivery_id,
                            InFlightItem {
                                item,
                                consumer_id,
                                deadline: vis_dl,
                            },
                        );
                        guard.expiries.insert((vis_dl, delivery_id));
                        out.push(delivery);
                    }
                }
                return out;
            }

            let next_expiry = guard.expiries.first().map(|&(dl, _)| dl);
            let wake_at = match (deadline, next_expiry) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };

            match wake_at {
                Some(target) => {
                    if now >= target {
                        if let Some(dl) = deadline
                            && now >= dl
                        {
                            return Vec::new();
                        }
                        continue;
                    }
                    let wait = target.duration_since(now);
                    let (g, _) = self
                        .ready_cv
                        .wait_timeout(guard, wait)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = g;
                }
                None => {
                    guard = self.ready_cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }

    /// Acknowledge a single delivery, permanently removing it from `in_flight`.
    ///
    /// Returns `Ok(())` on success or `Err(WorkerDataError::DeliveryNotFound(id))` if already
    /// acked, nacked, or expired.
    pub fn ack(&self, delivery_id: u64) -> Result<(), WorkerDataError> {
        self.ack_at(delivery_id, Instant::now())
    }

    /// Deterministic manual-time `ack`.
    pub fn ack_at(&self, delivery_id: u64, now: Instant) -> Result<(), WorkerDataError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(now);
        if let Some(entry) = guard.in_flight.remove(&delivery_id) {
            guard.expiries.remove(&(entry.deadline, delivery_id));
            Ok(())
        } else {
            Err(WorkerDataError::DeliveryNotFound(delivery_id))
        }
    }

    /// Acknowledge a batch of delivery IDs, returning the count of valid active deliveries removed.
    pub fn ack_batch(&self, delivery_ids: &[u64]) -> u32 {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(Instant::now());
        let mut acked = 0u32;
        for &id in delivery_ids {
            if let Some(entry) = guard.in_flight.remove(&id) {
                guard.expiries.remove(&(entry.deadline, id));
                acked += 1;
            }
        }
        acked
    }

    /// Negative-acknowledge a delivery, immediately returning it to the front of the ready queue.
    pub fn nack(&self, delivery_id: u64) -> Result<(), WorkerDataError> {
        self.nack_at(delivery_id, Instant::now())
    }

    /// Deterministic manual-time `nack`.
    pub fn nack_at(&self, delivery_id: u64, now: Instant) -> Result<(), WorkerDataError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(now);
        let Some(entry) = guard.in_flight.remove(&delivery_id) else {
            return Err(WorkerDataError::DeliveryNotFound(delivery_id));
        };
        guard.expiries.remove(&(entry.deadline, delivery_id));
        guard.ready.push_front(entry.item);
        drop(guard);
        self.ready_cv.notify_one();
        Ok(())
    }

    /// Negative-acknowledge a batch of delivery IDs, returning the count released back to ready
    /// in FIFO order matching `delivery_ids`.
    pub fn nack_batch(&self, delivery_ids: &[u64]) -> u32 {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(Instant::now());
        let mut to_requeue = Vec::new();
        for &id in delivery_ids {
            if let Some(entry) = guard.in_flight.remove(&id) {
                guard.expiries.remove(&(entry.deadline, id));
                to_requeue.push(entry.item);
            }
        }
        let nacked = to_requeue.len() as u32;
        for item in to_requeue.into_iter().rev() {
            guard.ready.push_front(item);
        }
        drop(guard);
        if nacked > 0 {
            self.ready_cv.notify_all();
        }
        nacked
    }

    /// Explicitly reclaim any deliveries whose visibility timeout elapsed by `now`.
    pub fn reclaim_expired_at(&self, now: Instant) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = guard.reclaim_expired_at(now);
        drop(guard);
        if n > 0 {
            self.ready_cv.notify_all();
        }
        n
    }

    /// Current total queue depth (`ready + in_flight`).
    pub fn depth(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.total_len()
    }

    /// Current number of ready (unclaimed) items.
    pub fn ready_len(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.ready.len()
    }

    /// Current number of in-flight (claimed) items.
    pub fn in_flight_len(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight.len()
    }

    /// Current number of entries in the visibility expiry index (strictly equal to
    /// [`Self::in_flight_len`]).
    pub fn tracked_expiry_count(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.expiries.len()
    }

    /// Capture a deterministic portable snapshot of this queue's ready and in-flight messages and
    /// metadata for side-by-side daemon upgrade handover.
    pub fn export_snapshot(&self) -> LocalQueueSnapshot {
        self.export_snapshot_at(Instant::now())
    }

    /// Capture a deterministic portable snapshot evaluated at monotonic timestamp `now`.
    pub fn export_snapshot_at(&self, now: Instant) -> LocalQueueSnapshot {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(now);
        let ready: Vec<QueuedItemSnapshot> = guard
            .ready
            .iter()
            .map(|item| QueuedItemSnapshot {
                seq: item.seq,
                attempts: item.attempts,
                payload: item.payload.clone(),
            })
            .collect();
        let mut in_flight: Vec<InFlightItemSnapshot> = guard
            .expiries
            .iter()
            .filter_map(|&(deadline, delivery_id)| {
                let entry = guard.in_flight.get(&delivery_id)?;
                Some(InFlightItemSnapshot {
                    delivery_id,
                    consumer_id: entry.consumer_id,
                    seq: entry.item.seq,
                    attempts: entry.item.attempts,
                    payload: entry.item.payload.clone(),
                    remaining_visibility: deadline.saturating_duration_since(now),
                })
            })
            .collect();
        in_flight.sort_by_key(|i| (i.remaining_visibility, i.delivery_id));
        LocalQueueSnapshot {
            capacity: guard.capacity,
            default_visibility: guard.default_visibility,
            next_seq: guard.next_seq,
            ready,
            in_flight,
        }
    }

    /// Reconstruct a [`LocalMultiReaderQueue`] from a previously exported [`LocalQueueSnapshot`],
    /// preserving ready items, in-flight deliveries, remaining visibility windows, and sequence
    /// numbers.
    pub fn from_snapshot(
        snap: LocalQueueSnapshot,
        delivery_id_gen: Arc<AtomicU64>,
    ) -> Result<Self, WorkerDataError> {
        Self::from_snapshot_at(snap, delivery_id_gen, Instant::now())
    }

    /// Reconstruct a [`LocalMultiReaderQueue`] from `snap` anchored at monotonic timestamp `now`.
    pub fn from_snapshot_at(
        snap: LocalQueueSnapshot,
        delivery_id_gen: Arc<AtomicU64>,
        now: Instant,
    ) -> Result<Self, WorkerDataError> {
        if snap.capacity == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "queue snapshot capacity must be >= 1".into(),
            ));
        }
        if snap.default_visibility > MAX_VISIBILITY_TIMEOUT {
            return Err(WorkerDataError::InvalidConfig(format!(
                "queue snapshot default_visibility {}ms exceeds maximum {MAX_VISIBILITY_TIMEOUT_MS}ms",
                snap.default_visibility.as_millis()
            )));
        }
        let total = snap.ready.len().saturating_add(snap.in_flight.len());
        if total > snap.capacity {
            return Err(WorkerDataError::InvalidConfig(format!(
                "queue snapshot item count {total} exceeds capacity {}",
                snap.capacity
            )));
        }

        let mut ready = VecDeque::with_capacity(snap.ready.len().min(4096));
        for item in snap.ready {
            ready.push_back(QueuedItem {
                seq: item.seq,
                attempts: item.attempts,
                payload: item.payload,
            });
        }

        let mut in_flight = HashMap::with_capacity(snap.in_flight.len());
        let mut expiries = BTreeSet::new();
        let mut max_delivery_id = 0u64;
        for item in snap.in_flight {
            if in_flight.contains_key(&item.delivery_id) {
                return Err(WorkerDataError::InvalidConfig(format!(
                    "duplicate in-flight delivery_id {} in queue snapshot",
                    item.delivery_id
                )));
            }
            let vis = item.remaining_visibility.min(MAX_VISIBILITY_TIMEOUT);
            let deadline = now.checked_add(vis).unwrap_or(now);
            max_delivery_id = max_delivery_id.max(item.delivery_id);
            expiries.insert((deadline, item.delivery_id));
            in_flight.insert(
                item.delivery_id,
                InFlightItem {
                    item: QueuedItem {
                        seq: item.seq,
                        attempts: item.attempts,
                        payload: item.payload,
                    },
                    consumer_id: item.consumer_id,
                    deadline,
                },
            );
        }

        if max_delivery_id > 0 {
            delivery_id_gen.fetch_max(max_delivery_id.saturating_add(1), Ordering::AcqRel);
        }

        Ok(Self {
            inner: Mutex::new(MultiReaderInner {
                capacity: snap.capacity,
                default_visibility: snap.default_visibility,
                next_seq: snap.next_seq,
                ready,
                in_flight,
                expiries,
            }),
            ready_cv: Condvar::new(),
            delivery_id_gen,
        })
    }
}
