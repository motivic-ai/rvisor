//! Direct-parked async long-poll waiters, wake/cancel/reap logic, and locked entry encoding.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{DEFAULT_RING_FETCH_MAX_BYTES, MAX_LONG_POLL_WAIT_MS, RingInner, RingObject};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{BinWriter, MAX_DATA_FRAME_LEN};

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

pub(super) struct DeferredSpilled {
    start_seq: u64,
    next_seq: u64,
    tail_seq: u64,
    items: Vec<(u64, StoredValue)>,
}

pub(super) enum ReadyWaiterPayload {
    Encoded(Result<Vec<u8>, DataError>),
    Spilled {
        reader_id: String,
        from_seq: u64,
        spiller: BlobSpiller,
        deferred: DeferredSpilled,
    },
}

pub(super) fn encode_ready_entries_locked(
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

    pub(super) fn finish_deferred_spilled(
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
}
