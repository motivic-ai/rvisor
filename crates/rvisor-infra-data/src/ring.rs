//! Bounded append log (`Ring`) primitive with monotonic sequence numbers, per-reader cursors,
//! lag detection, long-poll wakeup, and zero-copy batch ingestion.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_blob::BlobId;

use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{
    BinReader, BinWriter, MAX_DATA_FRAME_LEN, RingAppendResp, RingFetchItem, RingFetchResp,
    RingSeekResp, RingStatsResp,
};
use crate::service::MutationCheck;
use crate::util::FastBuildHasher;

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

/// Handle for a direct-parked async `RingFetch` waiter (implemented by `rpc.rs`).
pub trait RingWaiterHandle: Send {
    fn is_cancelled(&self) -> bool;
    fn complete(self: Box<Self>, res: Result<Vec<u8>, DataError>);
}

type ReadyAsyncWaiter = (Box<dyn RingWaiterHandle>, Result<Vec<u8>, DataError>);

/// Non-blocking long-poll waiter registered directly on a [`RingObject`] by `RvrpServer`.
///
/// Eliminates the per-connection `ConnWorker` thread and the `RingObject::cv` -> worker hop:
/// `append_batch` encodes ready entries and completes the waiter directly.
pub struct AsyncRingWaiter {
    pub conn_id: u64,
    pub stream_id: u64,
    pub reader_id: String,
    pub from_seq: u64,
    pub start_seq: u64,
    pub item_limit: usize,
    pub byte_budget: usize,
    pub deadline: Instant,
    pub spiller: BlobSpiller,
    pub handle: Box<dyn RingWaiterHandle>,
}

struct DeferredSpilled {
    start_seq: u64,
    next_seq: u64,
    tail_seq: u64,
    items: Vec<(u64, StoredValue)>,
}

enum ReadyWaiterPayload {
    Encoded(Result<Vec<u8>, DataError>),
    Spilled {
        reader_id: String,
        from_seq: u64,
        spiller: BlobSpiller,
        deferred: DeferredSpilled,
    },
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

fn encode_ready_entries_locked(
    g: &mut RingInner,
    reader_id: &str,
    start_seq: u64,
    item_limit: usize,
    byte_budget: usize,
    out: &mut BinWriter,
) -> Result<Option<DeferredSpilled>, DataError> {
    let frame_budget = MAX_DATA_FRAME_LEN as usize;
    if start_seq >= g.tail_seq || g.entries.is_empty() {
        if !reader_id.is_empty() && !g.cursors.contains_key(reader_id) {
            g.cursors.insert(reader_id.to_owned(), start_seq);
        }
        out.write_u64(start_seq);
        out.write_u64(g.tail_seq);
        out.write_u32(0);
        return Ok(None);
    }

    let start_idx = (start_seq - g.earliest_seq) as usize;
    let mut take_count = 0usize;
    let mut wire_bytes = 20usize;
    let mut payload_bytes = 0usize;
    let mut any_spilled = false;

    while take_count < item_limit && start_idx + take_count < g.entries.len() {
        let entry = &g.entries[start_idx + take_count];
        let plen = entry.payload.byte_len();
        let item_wire = 12 + plen;
        if take_count > 0
            && (payload_bytes + plen > byte_budget || wire_bytes + item_wire > frame_budget)
        {
            break;
        }
        if wire_bytes + item_wire > frame_budget {
            return Err(DataError::InvalidFrame(format!(
                "ring entry {} ({plen} bytes) exceeds max frame size",
                entry.seq
            )));
        }
        if entry.payload.is_spilled() {
            any_spilled = true;
        }
        payload_bytes += plen;
        wire_bytes += item_wire;
        take_count += 1;
    }

    let next_seq = if take_count > 0 {
        g.entries[start_idx + take_count - 1].seq + 1
    } else {
        start_seq
    };
    let tail_seq = g.tail_seq;

    if !any_spilled {
        if !reader_id.is_empty() {
            g.cursors.insert(reader_id.to_owned(), next_seq);
        }
        out.reserve(wire_bytes);
        out.write_u64(next_seq);
        out.write_u64(tail_seq);
        out.write_u32(take_count as u32);
        for i in 0..take_count {
            let entry = &g.entries[start_idx + i];
            out.write_u64(entry.seq);
            if let Some(slice) = entry.payload.as_inline_slice() {
                out.write_bytes(slice);
            }
        }
        return Ok(None);
    }

    let mut items = Vec::with_capacity(take_count);
    for i in 0..take_count {
        let entry = &g.entries[start_idx + i];
        items.push((entry.seq, entry.payload.clone()));
    }
    Ok(Some(DeferredSpilled {
        start_seq,
        next_seq,
        tail_seq,
        items,
    }))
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

    /// Wake all blocked fetchers (e.g., on object deletion or server shutdown).
    pub fn close_and_wake(&self) {
        let drained: Vec<(Box<dyn RingWaiterHandle>, Vec<u8>)> = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
            self.cv.notify_all();
            self.has_async_waiters.store(false, Ordering::Release);
            let tail_seq = g.tail_seq;
            g.async_waiters
                .drain(..)
                .map(|w| {
                    let mut out = BinWriter::with_capacity(20);
                    out.write_u64(w.start_seq);
                    out.write_u64(tail_seq);
                    out.write_u32(0);
                    (w.handle, out.into_vec())
                })
                .collect()
        };
        for (h, body) in drained {
            h.complete(Ok(body));
        }
    }

    /// Reap expired or cancelled direct-parked async waiters.
    pub fn reap_async_waiters(&self, now: Instant) {
        let _ = self.reap_async_waiters_check(now);
    }

    /// Reap expired or cancelled direct-parked async waiters, returning `true` if any waiter
    /// remains parked afterwards.
    pub fn reap_async_waiters_check(&self, now: Instant) -> bool {
        if !self.has_async_waiters.load(Ordering::Acquire) {
            return false;
        }
        let (drained, remaining): (Vec<ReadyAsyncWaiter>, bool) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            let mut i = 0;
            while i < g.async_waiters.len() {
                let cancelled = g.async_waiters[i].handle.is_cancelled();
                let expired = now >= g.async_waiters[i].deadline;
                let lagged = g.async_waiters[i].start_seq < g.earliest_seq;
                if cancelled || expired || g.closed || lagged {
                    let w = g.async_waiters.swap_remove(i);
                    let res = if cancelled {
                        Err(DataError::Cancelled("ring fetch cancelled".into()))
                    } else if lagged {
                        Err(DataError::RingLagged {
                            requested_seq: w.start_seq,
                            earliest_seq: g.earliest_seq,
                            tail_seq: g.tail_seq,
                            msg: format!(
                                "reader '{}' requested seq {} < earliest {}",
                                w.reader_id, w.start_seq, g.earliest_seq
                            ),
                        })
                    } else {
                        if !w.reader_id.is_empty() && !g.cursors.contains_key(&w.reader_id) {
                            g.cursors.insert(w.reader_id, w.start_seq);
                        }
                        let mut bw = BinWriter::with_capacity(20);
                        bw.write_u64(w.start_seq);
                        bw.write_u64(g.tail_seq);
                        bw.write_u32(0);
                        Ok(bw.into_vec())
                    };
                    out.push((w.handle, res));
                } else {
                    i += 1;
                }
            }
            let still_has = !g.async_waiters.is_empty();
            if !still_has {
                self.has_async_waiters.store(false, Ordering::Release);
            }
            (out, still_has)
        };
        for (h, res) in drained {
            h.complete(res);
        }
        remaining
    }

    /// Locked check for whether any direct-parked async waiter is present.
    /// Synchronizes with `try_fetch_or_register_waiter` through `self.inner`.
    pub fn has_async_waiters_locked(&self) -> bool {
        !self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .async_waiters
            .is_empty()
    }

    /// Cancel direct-parked async waiters for `conn_id` (optionally filtered to `stream_id`).
    pub fn cancel_async_waiters_for_conn(&self, conn_id: u64, stream_id: Option<u64>) -> usize {
        if !self.has_async_waiters.load(Ordering::Acquire) {
            return 0;
        }
        let drained: Vec<Box<dyn RingWaiterHandle>> = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            let mut i = 0;
            while i < g.async_waiters.len() {
                let matches = g.async_waiters[i].conn_id == conn_id
                    && stream_id.is_none_or(|sid| g.async_waiters[i].stream_id == sid);
                if matches {
                    out.push(g.async_waiters.swap_remove(i).handle);
                } else {
                    i += 1;
                }
            }
            if g.async_waiters.is_empty() {
                self.has_async_waiters.store(false, Ordering::Release);
            }
            out
        };
        let n = drained.len();
        for h in drained {
            h.complete(Err(DataError::Cancelled("ring fetch cancelled".into())));
        }
        n
    }

    /// Wake blocked fetchers without closing the ring (e.g., on stream cancel).
    pub fn wake_waiters(&self) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.waiters > 0 {
            self.cv.notify_all();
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

    fn finish_deferred_spilled(
        &self,
        reader_id: &str,
        from_seq: u64,
        spiller: &BlobSpiller,
        d: DeferredSpilled,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let frame_budget = MAX_DATA_FRAME_LEN as usize;
        let mut resolved = Vec::with_capacity(d.items.len());
        let mut actual_wire = 20usize;
        for (seq, val) in d.items {
            let bytes = spiller.resolve_to_vec(&val)?;
            actual_wire = actual_wire.saturating_add(12).saturating_add(bytes.len());
            if actual_wire > frame_budget {
                return Err(DataError::InvalidFrame(format!(
                    "ring fetch resolved response exceeds max frame size {MAX_DATA_FRAME_LEN}"
                )));
            }
            resolved.push((seq, bytes));
        }
        if !reader_id.is_empty() {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let cur = g.cursors.get(reader_id).copied();
            if from_seq != u64::MAX || cur.is_none() || cur == Some(d.start_seq) {
                g.cursors.insert(reader_id.to_owned(), d.next_seq);
            }
        }
        out.reserve(actual_wire);
        out.write_u64(d.next_seq);
        out.write_u64(d.tail_seq);
        out.write_u32(resolved.len() as u32);
        for (seq, bytes) in resolved {
            out.write_u64(seq);
            out.write_bytes(&bytes);
        }
        Ok(())
    }

    /// Try to fetch immediately into `out` (returning `Ok(true)`). If no entries are
    /// available and `wait_ms > 0`, register an [`AsyncRingWaiter`] returned by `make_waiter`
    /// and return `Ok(false)` without blocking the calling thread.
    #[allow(clippy::too_many_arguments)]
    pub fn try_fetch_or_register_waiter<F, E>(
        &self,
        reader_id: &str,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
        wait_ms: u32,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        out: &mut BinWriter,
        make_waiter: F,
    ) -> Result<Result<bool, DataError>, E>
    where
        F: FnOnce(u64, usize, usize, Instant) -> Result<AsyncRingWaiter, E>,
    {
        let item_limit = if max_items == 0 {
            usize::MAX
        } else {
            max_items as usize
        };
        let frame_budget = MAX_DATA_FRAME_LEN as usize;
        let byte_budget = if max_bytes == 0 {
            DEFAULT_RING_FETCH_MAX_BYTES.min(frame_budget)
        } else {
            (max_bytes as usize).min(frame_budget)
        };
        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);

        let deferred_spilled: Option<DeferredSpilled>;
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let start_seq = if from_seq == u64::MAX {
                g.cursors.get(reader_id).copied().unwrap_or(g.earliest_seq)
            } else {
                from_seq
            };

            if start_seq < g.earliest_seq {
                return Ok(Err(DataError::RingLagged {
                    requested_seq: start_seq,
                    earliest_seq: g.earliest_seq,
                    tail_seq: g.tail_seq,
                    msg: format!(
                        "reader '{reader_id}' requested seq {start_seq} < earliest {}",
                        g.earliest_seq
                    ),
                }));
            }

            if start_seq >= g.tail_seq {
                if !g.closed
                    && !shutdown.load(Ordering::Relaxed)
                    && clamped_wait > 0
                    && let Some(deadline) =
                        Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
                {
                    let waiter = make_waiter(start_seq, item_limit, byte_budget, deadline)?;
                    g.async_waiters.push(waiter);
                    self.has_async_waiters.store(true, Ordering::Release);
                    crate::longpoll_probe::mark_fetch_parked();
                    return Ok(Ok(false));
                }
                if !reader_id.is_empty() && !g.cursors.contains_key(reader_id) {
                    g.cursors.insert(reader_id.to_owned(), start_seq);
                }
                out.write_u64(start_seq);
                out.write_u64(g.tail_seq);
                out.write_u32(0);
                return Ok(Ok(true));
            }

            match encode_ready_entries_locked(
                &mut g,
                reader_id,
                start_seq,
                item_limit,
                byte_budget,
                out,
            ) {
                Ok(None) => return Ok(Ok(true)),
                Ok(Some(d)) => deferred_spilled = Some(d),
                Err(e) => return Ok(Err(e)),
            }
        }

        if let Some(d) = deferred_spilled {
            return Ok(self
                .finish_deferred_spilled(reader_id, from_seq, spiller, d, out)
                .map(|()| true));
        }
        Ok(Ok(true))
    }

    /// Fetch entries starting at `from_seq` (or stored `reader_id` cursor when `u64::MAX`),
    /// optionally long-polling up to `wait_ms`, and encode the wire response directly into `out`.
    #[allow(clippy::too_many_arguments)]
    pub fn fetch_into_writer(
        &self,
        reader_id: &str,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
        wait_ms: u32,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.fetch_into_writer_with_cursor_checked(
            MutationCheck::default(),
            reader_id,
            from_seq,
            max_items,
            max_bytes,
            wait_ms,
            spiller,
            shutdown,
            cancel,
            out,
        )
        .map(drop)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fetch_into_writer_checked(
        &self,
        check: MutationCheck<'_>,
        reader_id: &str,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
        wait_ms: u32,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.fetch_into_writer_with_cursor_checked(
            check, reader_id, from_seq, max_items, max_bytes, wait_ms, spiller, shutdown, cancel,
            out,
        )
        .map(drop)
    }

    /// Returns whether this fetch stored a local reader cursor.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fetch_into_writer_with_cursor_checked(
        &self,
        check: MutationCheck<'_>,
        reader_id: &str,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
        wait_ms: u32,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        out: &mut BinWriter,
    ) -> Result<bool, DataError> {
        let item_limit = if max_items == 0 {
            usize::MAX
        } else {
            max_items as usize
        };
        let frame_budget = MAX_DATA_FRAME_LEN as usize;
        let byte_budget = if max_bytes == 0 {
            DEFAULT_RING_FETCH_MAX_BYTES.min(frame_budget)
        } else {
            (max_bytes as usize).min(frame_budget)
        };
        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
        };

        // Fast path writes inline/shared slices straight into `out` under the lock with zero
        // intermediate allocations; spilled blobs are resolved outside the lock BEFORE advancing
        // the reader cursor so a blob read error never loses messages.
        struct DeferredSpilled {
            start_seq: u64,
            next_seq: u64,
            tail_seq: u64,
            items: Vec<(u64, StoredValue)>,
        }
        let deferred_spilled: Option<DeferredSpilled>;

        {
            let (mut g, start_seq) = check.locked(|| {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let start_seq = if from_seq == u64::MAX {
                    if let Some(&cur) = g.cursors.get(reader_id) {
                        cur
                    } else {
                        g.earliest_seq
                    }
                } else {
                    from_seq
                };

                loop {
                    if start_seq < g.earliest_seq {
                        return Err(DataError::RingLagged {
                            requested_seq: start_seq,
                            earliest_seq: g.earliest_seq,
                            tail_seq: g.tail_seq,
                            msg: format!(
                                "reader '{reader_id}' requested seq {start_seq} < earliest {}",
                                g.earliest_seq
                            ),
                        });
                    }

                    if start_seq < g.tail_seq {
                        break;
                    }

                    if g.closed || shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(DataError::Cancelled("ring fetch cancelled".into()));
                    }

                    let Some(dl) = deadline else {
                        break;
                    };
                    let now = Instant::now();
                    if now >= dl {
                        break;
                    }

                    g.waiters += 1;
                    crate::longpoll_probe::mark_fetch_parked();
                    let (next_g, wait_res) = self
                        .cv
                        .wait_timeout(g, dl.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    crate::longpoll_probe::mark_fetch_woke();
                    g = next_g;
                    g.waiters -= 1;

                    if wait_res.timed_out() {
                        // Check one more time for lag or arrived data after timeout.
                        if start_seq < g.earliest_seq {
                            return Err(DataError::RingLagged {
                                requested_seq: start_seq,
                                earliest_seq: g.earliest_seq,
                                tail_seq: g.tail_seq,
                                msg: format!(
                                    "reader '{reader_id}' requested seq {start_seq} < earliest {}",
                                    g.earliest_seq
                                ),
                            });
                        }
                        break;
                    }
                }
                Ok::<_, DataError>((g, start_seq))
            })??;

            if start_seq >= g.tail_seq || g.entries.is_empty() {
                let store_cursor = !reader_id.is_empty() && !g.cursors.contains_key(reader_id);
                if store_cursor {
                    g.cursors.insert(reader_id.to_owned(), start_seq);
                }
                out.write_u64(start_seq);
                out.write_u64(g.tail_seq);
                out.write_u32(0);
                return Ok(store_cursor);
            }

            let start_idx = (start_seq - g.earliest_seq) as usize;
            let mut take_count = 0usize;
            let mut wire_bytes = 20usize; // next_seq (8) + tail_seq (8) + count (4)
            let mut payload_bytes = 0usize;
            let mut any_spilled = false;

            while take_count < item_limit && start_idx + take_count < g.entries.len() {
                let entry = &g.entries[start_idx + take_count];
                let plen = entry.payload.byte_len();
                let item_wire = 12 + plen; // seq (8) + len (4) + payload
                if take_count > 0
                    && (payload_bytes + plen > byte_budget || wire_bytes + item_wire > frame_budget)
                {
                    break;
                }
                if wire_bytes + item_wire > frame_budget {
                    return Err(DataError::InvalidFrame(format!(
                        "ring entry {} ({plen} bytes) exceeds max frame size",
                        entry.seq
                    )));
                }
                if entry.payload.is_spilled() {
                    any_spilled = true;
                }
                payload_bytes += plen;
                wire_bytes += item_wire;
                take_count += 1;
            }

            let next_seq = if take_count > 0 {
                g.entries[start_idx + take_count - 1].seq + 1
            } else {
                start_seq
            };
            let tail_seq = g.tail_seq;

            if !any_spilled {
                if !reader_id.is_empty() {
                    g.cursors.insert(reader_id.to_owned(), next_seq);
                }
                out.reserve(wire_bytes);
                out.write_u64(next_seq);
                out.write_u64(tail_seq);
                out.write_u32(take_count as u32);
                for i in 0..take_count {
                    let entry = &g.entries[start_idx + i];
                    out.write_u64(entry.seq);
                    if let Some(slice) = entry.payload.as_inline_slice() {
                        out.write_bytes(slice);
                    }
                }
                return Ok(!reader_id.is_empty());
            }

            // Do NOT advance `g.cursors` yet! Resolve all spilled blobs first so a blob read
            // failure leaves the reader cursor untouched.
            let mut items = Vec::with_capacity(take_count);
            for i in 0..take_count {
                let entry = &g.entries[start_idx + i];
                items.push((entry.seq, entry.payload.clone()));
            }
            deferred_spilled = Some(DeferredSpilled {
                start_seq,
                next_seq,
                tail_seq,
                items,
            });
        }

        let mut stored_cursor = false;
        if let Some(d) = deferred_spilled {
            let mut resolved = Vec::with_capacity(d.items.len());
            let mut actual_wire = 20usize;
            for (seq, val) in d.items {
                let bytes = spiller.resolve_to_vec(&val)?;
                actual_wire = actual_wire.saturating_add(12).saturating_add(bytes.len());
                if actual_wire > frame_budget {
                    return Err(DataError::InvalidFrame(format!(
                        "ring fetch resolved response exceeds max frame size {MAX_DATA_FRAME_LEN}"
                    )));
                }
                resolved.push((seq, bytes));
            }
            if let Some(mut g) = check.locked(|| {
                (!reader_id.is_empty())
                    .then(|| self.inner.lock().unwrap_or_else(|e| e.into_inner()))
            })? {
                let cur = g.cursors.get(reader_id).copied();
                if from_seq != u64::MAX || cur.is_none() || cur == Some(d.start_seq) {
                    g.cursors.insert(reader_id.to_owned(), d.next_seq);
                    stored_cursor = true;
                }
            }
            out.reserve(actual_wire);
            out.write_u64(d.next_seq);
            out.write_u64(d.tail_seq);
            out.write_u32(resolved.len() as u32);
            for (seq, bytes) in resolved {
                out.write_u64(seq);
                out.write_bytes(&bytes);
            }
        }
        Ok(stored_cursor)
    }

    /// Fetch entries into a structured [`RingFetchResp`] (convenient for direct Rust API / tests).
    #[allow(clippy::too_many_arguments)]
    pub fn fetch(
        &self,
        reader_id: &str,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
        wait_ms: u32,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
    ) -> Result<RingFetchResp, DataError> {
        let mut w = BinWriter::new();
        self.fetch_into_writer(
            reader_id, from_seq, max_items, max_bytes, wait_ms, spiller, shutdown, None, &mut w,
        )?;
        let mut r = crate::proto::BinReader::new(w.as_slice());
        let next_seq = r.read_u64()?;
        let tail_seq = r.read_u64()?;
        let count = r.read_checked_count(12)?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let seq = r.read_u64()?;
            let payload = r.read_bytes_vec()?;
            items.push(RingFetchItem { seq, payload });
        }
        r.finish()?;
        Ok(RingFetchResp {
            next_seq,
            tail_seq,
            items,
        })
    }

    /// Move `reader_id`'s cursor to `target_seq` (`u64::MAX` = tail, `u64::MAX - 1` = earliest).
    pub fn seek(&self, reader_id: &str, target_seq: u64) -> Result<RingSeekResp, DataError> {
        self.seek_checked(MutationCheck::default(), reader_id, target_seq)
    }

    pub(crate) fn seek_checked(
        &self,
        check: MutationCheck<'_>,
        reader_id: &str,
        target_seq: u64,
    ) -> Result<RingSeekResp, DataError> {
        let mut g = check.locked(|| self.inner.lock().unwrap_or_else(|e| e.into_inner()))?;
        let resolved = match target_seq {
            u64::MAX => g.tail_seq,
            x if x == u64::MAX - 1 => g.earliest_seq,
            explicit => {
                if explicit < g.earliest_seq {
                    return Err(DataError::RingLagged {
                        requested_seq: explicit,
                        earliest_seq: g.earliest_seq,
                        tail_seq: g.tail_seq,
                        msg: format!(
                            "cannot seek reader '{reader_id}' to evicted seq {explicit} < earliest {}",
                            g.earliest_seq
                        ),
                    });
                }
                explicit
            }
        };
        if !reader_id.is_empty() {
            g.cursors.insert(reader_id.to_owned(), resolved);
        }
        Ok(RingSeekResp {
            new_cursor: resolved,
            earliest_seq: g.earliest_seq,
            tail_seq: g.tail_seq,
        })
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

    /// Fast O(1)-entries estimate of the serialized byte size produced by [`Self::encode_snapshot`].
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entries_bytes = (g.entries.len().saturating_mul(13))
            .saturating_add(usize::try_from(g.total_bytes).unwrap_or(usize::MAX));
        let cursors_bytes: usize = g.cursors.keys().fold(0usize, |acc, k| {
            acc.saturating_add(12usize.saturating_add(k.len()))
        });
        24usize
            .saturating_add(entries_bytes)
            .saturating_add(cursors_bytes)
    }

    /// Capture a point-in-time frozen snapshot with O(1) `Arc::clone` per payload so
    /// serialization can run off the Raft actor thread.
    pub fn capture_snapshot(&self) -> FrozenRing {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entries_bytes = (g.entries.len().saturating_mul(13))
            .saturating_add(usize::try_from(g.total_bytes).unwrap_or(usize::MAX));
        let cursors_bytes: usize = g.cursors.keys().fold(0usize, |acc, k| {
            acc.saturating_add(12usize.saturating_add(k.len()))
        });
        let estimated_bytes = 24usize
            .saturating_add(entries_bytes)
            .saturating_add(cursors_bytes);
        let entries = g
            .entries
            .iter()
            .map(|e| (e.seq, e.payload.clone()))
            .collect();
        let cursors = g.cursors.iter().map(|(k, &v)| (k.clone(), v)).collect();
        FrozenRing {
            earliest_seq: g.earliest_seq,
            tail_seq: g.tail_seq,
            entries,
            cursors,
            estimated_bytes,
        }
    }

    /// Encode canonical self-contained binary state for Raft snapshotting.
    pub fn encode_snapshot(
        &self,
        spiller: &BlobSpiller,
        w: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.capture_snapshot().encode(spiller, w)
    }

    /// Restore ring state from a snapshot produced by [`Self::encode_snapshot`].
    pub fn restore_snapshot(
        &self,
        spiller: &BlobSpiller,
        r: &mut BinReader<'_>,
    ) -> Result<(), DataError> {
        let earliest_seq = r.read_u64()?;
        let tail_seq = r.read_u64()?;
        let entry_count = r.read_checked_count(13)?;
        let mut entries = VecDeque::with_capacity(entry_count);
        let mut total_bytes = 0u64;
        for _ in 0..entry_count {
            let seq = r.read_u64()?;
            let payload = spiller.decode_wal_value(r)?;
            total_bytes = total_bytes.saturating_add(payload.byte_len() as u64);
            entries.push_back(RingEntry { seq, payload });
        }
        let cursor_count = r.read_checked_count(12)?;
        let mut cursors = HashMap::with_capacity_and_hasher(cursor_count, FastBuildHasher::new());
        for _ in 0..cursor_count {
            let reader_id = r.read_string()?;
            let seq = r.read_u64()?;
            cursors.insert(reader_id, seq);
        }

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.earliest_seq = earliest_seq;
        g.tail_seq = tail_seq;
        g.total_bytes = total_bytes;
        g.entries = entries;
        g.cursors = cursors;
        if g.waiters > 0 {
            self.cv.notify_all();
        }
        Ok(())
    }
}

/// Point-in-time frozen snapshot of a [`RingObject`] captured with O(1) `Arc::clone` payload
/// handles so serialization can execute off the Raft actor thread.
pub struct FrozenRing {
    earliest_seq: u64,
    tail_seq: u64,
    entries: Vec<(u64, StoredValue)>,
    cursors: Vec<(String, u64)>,
    estimated_bytes: usize,
}

impl FrozenRing {
    /// Estimated serialized byte length of this frozen ring snapshot.
    #[inline]
    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes
    }

    /// Encode this frozen ring into the canonical `RVDS` v3 ring body format.
    pub fn encode(mut self, spiller: &BlobSpiller, w: &mut BinWriter) -> Result<(), DataError> {
        w.write_u64(self.earliest_seq);
        w.write_u64(self.tail_seq);
        w.write_u32(self.entries.len() as u32);
        for (seq, payload) in &self.entries {
            w.write_u64(*seq);
            spiller.encode_wal_value(payload, true, w)?;
        }
        self.cursors.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        w.write_u32(self.cursors.len() as u32);
        for (reader_id, seq) in &self.cursors {
            w.write_str(reader_id);
            w.write_u64(*seq);
        }
        Ok(())
    }
}
