//! Bounded append log (`Ring`) primitive with monotonic sequence numbers, per-reader cursors,
//! lag detection, long-poll wakeup, and zero-copy batch ingestion.
//!
//! ## Server-Side Ring Cursors (`#1440`)
//!
//! Server-side per-reader cursors (`RingFetch` with `from_seq = u64::MAX` and `RingSeek`) are
//! **best-effort and leader-local** — they are held in leader memory and are not replicated
//! through Raft. Callers requiring failover-safe resumption across leader changes or restarts
//! must track their last processed sequence number and pass an explicit `from_seq`.

mod fetch;
mod snapshot;
mod waiters;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};

use rvisor_blob::BlobId;

pub use snapshot::FrozenRing;
pub use waiters::{AsyncRingWaiter, RingWaiterHandle};

use crate::catalog::StoredValue;
use crate::error::DataError;
use crate::proto::{BinWriter, RingAppendResp, RingStatsResp};
use crate::service::MutationCheck;
use crate::util::FastBuildHasher;
use waiters::{ReadyWaiterPayload, encode_ready_entries_locked};

/// Default ring capacity in entries when client specifies `0`.
pub const DEFAULT_RING_CAPACITY: usize = 65_536;
/// Default ring memory budget in bytes when client specifies `0` (64 MiB).
pub const DEFAULT_RING_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Default fetch response byte budget when client specifies `0` (4 MiB).
pub const DEFAULT_RING_FETCH_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound on server-side long-poll wait duration (60 seconds).
pub const MAX_LONG_POLL_WAIT_MS: u32 = 60_000;

struct RingEntry {
    seq: u64,
    payload: StoredValue,
}

struct RingInner {
    capacity: usize,
    max_bytes: u64,
    earliest_seq: u64,
    tail_seq: u64,
    total_bytes: u64,
    entries: VecDeque<RingEntry>,
    cursors: HashMap<String, u64, FastBuildHasher>,
    waiters: usize,
    async_waiters: Vec<AsyncRingWaiter>,
    closed: bool,
}

/// Thread-safe bounded append log with per-reader cursors and long-poll notifications.
pub struct RingObject {
    inner: Mutex<RingInner>,
    cv: Condvar,
    has_async_waiters: AtomicBool,
}

impl std::fmt::Debug for RingObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("RingObject")
            .field("earliest_seq", &g.earliest_seq)
            .field("tail_seq", &g.tail_seq)
            .field("len", &g.entries.len())
            .field("total_bytes", &g.total_bytes)
            .field("capacity", &g.capacity)
            .finish()
    }
}

impl RingObject {
    pub fn new(capacity: u64, max_bytes: u64) -> Self {
        let cap = if capacity == 0 {
            DEFAULT_RING_CAPACITY
        } else {
            usize::try_from(capacity).unwrap_or(usize::MAX).max(1)
        };
        let mb = if max_bytes == 0 {
            DEFAULT_RING_MAX_BYTES
        } else {
            max_bytes
        };
        Self {
            inner: Mutex::new(RingInner {
                capacity: cap,
                max_bytes: mb,
                earliest_seq: 0,
                tail_seq: 0,
                total_bytes: 0,
                entries: VecDeque::with_capacity(cap.min(4096)),
                cursors: HashMap::with_hasher(FastBuildHasher::new()),
                waiters: 0,
                async_waiters: Vec::new(),
                closed: false,
            }),
            cv: Condvar::new(),
            has_async_waiters: AtomicBool::new(false),
        }
    }

    /// Collect all live spilled [`BlobId`]s retained by this ring (GC root enumeration).
    pub fn collect_live_blobs(&self, out: &mut HashSet<BlobId>) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for entry in &g.entries {
            if let Some(id) = entry.payload.blob_id() {
                out.insert(id);
            }
        }
    }

    /// Append a batch of payloads under a single mutex acquisition, evicting oldest entries when
    /// over `capacity` or `max_bytes`.
    pub fn append_batch(&self, items: Vec<StoredValue>) -> RingAppendResp {
        self.append_batch_checked(MutationCheck::default(), items)
            .expect("unrestricted mutation")
    }

    pub(crate) fn append_batch_checked(
        &self,
        check: MutationCheck<'_>,
        items: Vec<StoredValue>,
    ) -> Result<RingAppendResp, DataError> {
        crate::longpoll_probe::mark_append_enter();
        let (resp, ready_async) = {
            let mut g = check.locked(|| self.inner.lock().unwrap_or_else(|e| e.into_inner()))?;
            if items.is_empty() {
                return Ok(RingAppendResp {
                    first_seq: g.tail_seq,
                    last_seq: g.tail_seq,
                    tail_seq: g.tail_seq,
                });
            }
            let first_seq = g.tail_seq;
            for payload in items {
                let seq = g.tail_seq;
                g.tail_seq += 1;
                let len = payload.byte_len() as u64;
                g.total_bytes = g.total_bytes.saturating_add(len);
                g.entries.push_back(RingEntry { seq, payload });
            }
            let last_seq = g.tail_seq - 1;

            while g.entries.len() > g.capacity
                || (g.entries.len() > 1 && g.total_bytes > g.max_bytes)
            {
                if let Some(evicted) = g.entries.pop_front() {
                    g.total_bytes = g
                        .total_bytes
                        .saturating_sub(evicted.payload.byte_len() as u64);
                } else {
                    break;
                }
            }
            g.earliest_seq = g.entries.front().map_or(g.tail_seq, |e| e.seq);

            crate::longpoll_probe::mark_append_notify();
            if g.waiters > 0 {
                self.cv.notify_all();
            }

            let mut ready_async: Vec<(Box<dyn RingWaiterHandle>, ReadyWaiterPayload)> = Vec::new();
            if !g.async_waiters.is_empty() {
                let mut i = 0;
                while i < g.async_waiters.len() {
                    let w = &g.async_waiters[i];
                    let ready = w.start_seq < g.tail_seq
                        || w.start_seq < g.earliest_seq
                        || w.handle.is_cancelled();
                    if !ready {
                        i += 1;
                        continue;
                    }
                    let w = g.async_waiters.swap_remove(i);
                    crate::longpoll_probe::mark_fetch_woke();
                    if w.handle.is_cancelled() {
                        ready_async.push((
                            w.handle,
                            ReadyWaiterPayload::Encoded(Err(DataError::Cancelled(
                                "ring fetch cancelled".into(),
                            ))),
                        ));
                        continue;
                    }
                    if w.start_seq < g.earliest_seq {
                        ready_async.push((
                            w.handle,
                            ReadyWaiterPayload::Encoded(Err(DataError::RingLagged {
                                requested_seq: w.start_seq,
                                earliest_seq: g.earliest_seq,
                                tail_seq: g.tail_seq,
                                msg: format!(
                                    "reader '{}' requested seq {} < earliest {}",
                                    w.reader_id, w.start_seq, g.earliest_seq
                                ),
                            })),
                        ));
                        continue;
                    }
                    let mut bw = BinWriter::with_capacity(256);
                    match encode_ready_entries_locked(
                        &mut g,
                        &w.reader_id,
                        w.start_seq,
                        w.item_limit,
                        w.byte_budget,
                        &mut bw,
                    ) {
                        Ok(None) => {
                            crate::longpoll_probe::mark_fetch_encoded();
                            ready_async
                                .push((w.handle, ReadyWaiterPayload::Encoded(Ok(bw.into_vec()))));
                        }
                        Ok(Some(deferred)) => {
                            ready_async.push((
                                w.handle,
                                ReadyWaiterPayload::Spilled {
                                    reader_id: w.reader_id,
                                    from_seq: w.from_seq,
                                    spiller: w.spiller,
                                    deferred,
                                },
                            ));
                        }
                        Err(e) => {
                            ready_async.push((w.handle, ReadyWaiterPayload::Encoded(Err(e))));
                        }
                    }
                }
                if g.async_waiters.is_empty() {
                    self.has_async_waiters.store(false, Ordering::Release);
                }
            }

            (
                RingAppendResp {
                    first_seq,
                    last_seq,
                    tail_seq: g.tail_seq,
                },
                ready_async,
            )
        };

        for (h, payload) in ready_async {
            match payload {
                ReadyWaiterPayload::Encoded(res) => h.complete(res),
                ReadyWaiterPayload::Spilled {
                    reader_id,
                    from_seq,
                    spiller,
                    deferred,
                } => {
                    let mut bw = BinWriter::with_capacity(256);
                    let res = self
                        .finish_deferred_spilled(&reader_id, from_seq, &spiller, deferred, &mut bw)
                        .map(|()| bw.into_vec());
                    crate::longpoll_probe::mark_fetch_encoded();
                    h.complete(res);
                }
            }
        }
        Ok(resp)
    }

    /// Return current retention bounds and size statistics.
    pub fn stats(&self) -> RingStatsResp {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        RingStatsResp {
            earliest_seq: g.earliest_seq,
            tail_seq: g.tail_seq,
            len: g.entries.len() as u64,
            total_bytes: g.total_bytes,
            capacity: g.capacity as u64,
        }
    }
}
