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

struct RingInner {
    capacity: usize,
    max_bytes: u64,
    earliest_seq: u64,
    tail_seq: u64,
    total_bytes: u64,
    entries: VecDeque<RingEntry>,
    cursors: HashMap<String, u64, FastBuildHasher>,
    waiters: usize,
    closed: bool,
}

/// Thread-safe bounded append log with per-reader cursors and long-poll notifications.
pub struct RingObject {
    inner: Mutex<RingInner>,
    cv: Condvar,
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
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// Wake all blocked fetchers (e.g., on object deletion or server shutdown).
    pub fn close_and_wake(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.closed = true;
        self.cv.notify_all();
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
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if items.is_empty() {
            return RingAppendResp {
                first_seq: g.tail_seq,
                last_seq: g.tail_seq,
                tail_seq: g.tail_seq,
            };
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

        while g.entries.len() > g.capacity || (g.entries.len() > 1 && g.total_bytes > g.max_bytes) {
            if let Some(evicted) = g.entries.pop_front() {
                g.total_bytes = g
                    .total_bytes
                    .saturating_sub(evicted.payload.byte_len() as u64);
            } else {
                break;
            }
        }
        g.earliest_seq = g.entries.front().map_or(g.tail_seq, |e| e.seq);

        if g.waiters > 0 {
            self.cv.notify_all();
        }
        RingAppendResp {
            first_seq,
            last_seq,
            tail_seq: g.tail_seq,
        }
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
                let (next_g, wait_res) = self
                    .cv
                    .wait_timeout(g, dl.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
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

            if start_seq >= g.tail_seq || g.entries.is_empty() {
                if !reader_id.is_empty() && !g.cursors.contains_key(reader_id) {
                    g.cursors.insert(reader_id.to_owned(), start_seq);
                }
                out.write_u64(start_seq);
                out.write_u64(g.tail_seq);
                out.write_u32(0);
                return Ok(());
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
                return Ok(());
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
        }
        Ok(())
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
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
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

    /// Encode canonical self-contained binary state for Raft snapshotting.
    pub fn encode_snapshot(
        &self,
        spiller: &BlobSpiller,
        w: &mut BinWriter,
    ) -> Result<(), DataError> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        w.write_u64(g.earliest_seq);
        w.write_u64(g.tail_seq);
        w.write_u32(g.entries.len() as u32);
        for entry in &g.entries {
            w.write_u64(entry.seq);
            spiller.encode_wal_value(&entry.payload, true, w)?;
        }
        let mut cursors: Vec<(&str, u64)> =
            g.cursors.iter().map(|(k, &v)| (k.as_str(), v)).collect();
        cursors.sort_unstable_by(|a, b| a.0.cmp(b.0));
        w.write_u32(cursors.len() as u32);
        for (reader_id, seq) in cursors {
            w.write_str(reader_id);
            w.write_u64(seq);
        }
        Ok(())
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
