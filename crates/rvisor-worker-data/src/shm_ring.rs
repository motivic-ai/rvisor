//! Same-worker bounded append log (`LocalRing`) with sequence numbers, retention by entry count,
//! per-reader cursors (optionally scoped by `(job_id, reader_id)`), batch fetch from cursor to
//! tail, and `RingLagged` detection.
//!
//! Slots are allocated lazily up to `capacity` in a circular `Vec<Vec<u8>>` that reuses existing
//! payload buffer capacity on overwrite (`slot.clear(); slot.extend_from_slice(...)`), avoiding
//! upfront allocation of huge idle rings while eliminating steady-state allocator churn once
//! warmed. Direct `RVDR` response encoding ([`LocalRing::fetch_into_rvdr_frame_scoped`]) streams
//! entries straight from the circular slots into the session's reusable `tx_buf` with zero
//! intermediate `Vec<Vec<u8>>` allocation.

use std::collections::HashMap;
use std::sync::Mutex;

use rvisor_protocol::JobId;

use crate::error::WorkerDataError;
use crate::proto::{
    MAX_BATCH_ITEMS, MSG_KIND_RESPONSE, OP_RING_FETCHED, RVDR_HEADER_LEN, RingEntry, SeekTarget,
    begin_frame, encode_ring_lagged_into, finish_frame,
};

// RVDR header + start, next, tail and count. The guest body has only next, tail and count.
const FETCH_FIXED_LEN: usize = RVDR_HEADER_LEN + 28;
fn check_fetch_size(
    rvdr_len: usize,
    count: usize,
    frame_limit: usize,
) -> Result<(), WorkerDataError> {
    let guest_len = 20 + (rvdr_len - FETCH_FIXED_LEN) + 8 * count;
    let guest_limit = frame_limit.min(crate::upstream::MAX_RVDT_FRAME_LEN);
    if rvdr_len > frame_limit {
        Err(WorkerDataError::MessageTooLarge {
            len: rvdr_len,
            max: frame_limit,
        })
    } else if guest_len > guest_limit {
        Err(WorkerDataError::MessageTooLarge {
            len: guest_len,
            max: guest_limit,
        })
    } else {
        Ok(())
    }
}

pub(crate) fn check_append_size(
    item_len: usize,
    frame_limit: usize,
) -> Result<(), WorkerDataError> {
    check_fetch_size(FETCH_FIXED_LEN + 4 + item_len, 1, frame_limit)
}

/// Result of a [`LocalRing::fetch`] call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalRingFetch {
    /// First sequence number returned (equals `next_seq` when empty).
    pub start_seq: u64,
    /// Reader's updated cursor after this fetch.
    pub next_seq: u64,
    /// Current ring tail (next sequence number to be assigned).
    pub tail_seq: u64,
    /// Contiguous entries `[start_seq .. next_seq)`.
    pub items: Vec<RingEntry>,
}

/// Snapshot metadata of a [`LocalRing`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LocalRingInfo {
    pub earliest_seq: u64,
    pub tail_seq: u64,
    pub capacity: u32,
}

/// Captured per-reader cursor for [`LocalRingSnapshot`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LocalRingCursorSnapshot {
    pub job_id: JobId,
    pub reader_id: u64,
    pub next_seq: u64,
}

/// Complete portable snapshot of a [`LocalRing`] (metadata, retained entries, and reader cursors)
/// for side-by-side worker daemon state handover.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalRingSnapshot {
    pub capacity: u32,
    pub max_readers: usize,
    pub earliest_seq: u64,
    pub tail_seq: u64,
    pub entries: Vec<RingEntry>,
    pub cursors: Vec<LocalRingCursorSnapshot>,
}

struct RingState {
    capacity: usize,
    max_readers: usize,
    /// Lazily grown circular buffer of length `<= capacity`, indexed by `(seq % capacity) as usize`.
    slots: Vec<Vec<u8>>,
    /// Oldest retained sequence number.
    earliest_seq: u64,
    /// Next sequence number to be assigned (`tail_seq - earliest_seq <= capacity`).
    tail_seq: u64,
    /// Per-reader cursors (`(job_id, reader_id) -> next_seq`), where `job_id` isolates
    /// distinct jobs (e.g. parent vs clone) sharing the same `reader_id`.
    readers: HashMap<(JobId, u64), u64>,
}

impl RingState {
    fn new(capacity: usize, max_readers: usize) -> Self {
        Self {
            capacity,
            max_readers,
            slots: Vec::with_capacity(capacity.min(4096)),
            earliest_seq: 0,
            tail_seq: 0,
            readers: HashMap::new(),
        }
    }

    #[inline]
    fn push_one(&mut self, payload: &[u8]) -> u64 {
        let seq = self.tail_seq;
        let idx = (seq % (self.capacity as u64)) as usize;
        if idx < self.slots.len() {
            let slot = &mut self.slots[idx];
            slot.clear();
            slot.extend_from_slice(payload);
        } else {
            debug_assert_eq!(idx, self.slots.len());
            self.slots.push(payload.to_vec());
        }
        self.tail_seq = self.tail_seq.saturating_add(1);
        if self.tail_seq.saturating_sub(self.earliest_seq) > self.capacity as u64 {
            self.earliest_seq = self.tail_seq - self.capacity as u64;
        }
        seq
    }

    #[inline]
    fn reader_cursor_or_earliest(
        &mut self,
        job_id: JobId,
        reader_id: u64,
    ) -> Result<u64, WorkerDataError> {
        let key = (job_id, reader_id);
        if let Some(&cursor) = self.readers.get(&key) {
            return Ok(cursor);
        }
        if self.readers.len() >= self.max_readers {
            return Err(WorkerDataError::InvalidRequest(format!(
                "ring reader limit {} reached",
                self.max_readers
            )));
        }
        let cursor = self.earliest_seq;
        self.readers.insert(key, cursor);
        Ok(cursor)
    }
}

/// Thread-safe bounded append log with per-reader cursors and retention by entry count.
pub struct LocalRing {
    state: Mutex<RingState>,
}

impl std::fmt::Debug for LocalRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("LocalRing")
            .field("capacity", &guard.capacity)
            .field("allocated_slots", &guard.slots.len())
            .field("earliest_seq", &guard.earliest_seq)
            .field("tail_seq", &guard.tail_seq)
            .field("readers", &guard.readers.len())
            .field("max_readers", &guard.max_readers)
            .finish()
    }
}

impl LocalRing {
    /// Create a new bounded append log retaining at most `capacity` entries (`>= 1`).
    pub fn new(capacity: u32) -> Result<Self, WorkerDataError> {
        Self::with_max_readers(capacity, usize::MAX)
    }

    /// Create a new bounded append log retaining at most `capacity` entries (`>= 1`) and tracking
    /// at most `max_readers` distinct `(job_id, reader_id)` cursors (`>= 1`).
    pub fn with_max_readers(capacity: u32, max_readers: usize) -> Result<Self, WorkerDataError> {
        if capacity == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "ring capacity must be >= 1".into(),
            ));
        }
        if max_readers == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "ring max_readers must be >= 1".into(),
            ));
        }
        Ok(Self {
            state: Mutex::new(RingState::new(capacity as usize, max_readers)),
        })
    }

    /// Return current `(earliest_seq, tail_seq, capacity)` metadata.
    pub fn info(&self) -> LocalRingInfo {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        LocalRingInfo {
            earliest_seq: guard.earliest_seq,
            tail_seq: guard.tail_seq,
            capacity: guard.capacity as u32,
        }
    }

    /// Number of circular buffer slots currently materialized (grows lazily up to `capacity`).
    pub fn allocated_slots(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .len()
    }

    /// Append a single payload, returning its assigned sequence number.
    pub fn append(&self, payload: &[u8]) -> u64 {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.push_one(payload)
    }

    /// Append a batch of borrowed slices atomically, returning `(first_seq, last_seq, tail_seq)`.
    ///
    /// For an empty batch, returns `(tail_seq, tail_seq, tail_seq)`.
    pub fn append_batch_slices<'a, I>(&self, items: I) -> (u64, u64, u64)
    where
        I: Iterator<Item = &'a [u8]>,
    {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let first_seq = guard.tail_seq;
        let mut last_seq = first_seq;
        let mut any = false;
        for payload in items {
            last_seq = guard.push_one(payload);
            any = true;
        }
        let tail_seq = guard.tail_seq;
        if !any {
            (tail_seq, tail_seq, tail_seq)
        } else {
            (first_seq, last_seq, tail_seq)
        }
    }

    /// Fetch entries from `reader_id`'s cursor (in unscoped `JobId::ZERO` scope) up to `tail_seq`,
    /// bounded by `max_items` (`0` = unlimited) and `max_bytes` (`0` = unlimited), and advance the
    /// cursor.
    ///
    /// Returns [`WorkerDataError::RingLagged`] without moving the cursor if `reader_id` has fallen
    /// behind `earliest_seq`.
    pub fn fetch(
        &self,
        reader_id: u64,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<LocalRingFetch, WorkerDataError> {
        self.fetch_scoped(JobId::ZERO, reader_id, max_items, max_bytes)
    }

    /// Fetch entries from `(job_id, reader_id)`'s cursor up to `tail_seq`, bounded by
    /// `max_items` (`0` = unlimited) and `max_bytes` (`0` = unlimited), and advance the cursor.
    pub fn fetch_scoped(
        &self,
        job_id: JobId,
        reader_id: u64,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<LocalRingFetch, WorkerDataError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let cursor = guard.reader_cursor_or_earliest(job_id, reader_id)?;
        if cursor < guard.earliest_seq {
            return Err(WorkerDataError::RingLagged {
                requested_seq: cursor,
                earliest_seq: guard.earliest_seq,
                tail_seq: guard.tail_seq,
            });
        }
        let tail_seq = guard.tail_seq;
        if cursor >= tail_seq {
            return Ok(LocalRingFetch {
                start_seq: cursor,
                next_seq: cursor,
                tail_seq,
                items: Vec::new(),
            });
        }

        let avail = usize::try_from(tail_seq - cursor).unwrap_or(usize::MAX);
        let limit = if max_items == 0 {
            avail
        } else {
            avail.min(max_items)
        };
        let mut items = Vec::with_capacity(limit.min(4096));
        let mut seq = cursor;
        let mut total_bytes = 0usize;
        let cap_u64 = guard.capacity as u64;

        while (seq - cursor) < limit as u64 {
            let slot = &guard.slots[(seq % cap_u64) as usize];
            let entry_wire = 4usize.saturating_add(slot.len());
            if max_bytes > 0
                && !items.is_empty()
                && total_bytes.saturating_add(entry_wire) > max_bytes
            {
                break;
            }
            items.push(RingEntry {
                seq,
                payload: slot.clone(),
            });
            total_bytes = total_bytes.saturating_add(entry_wire);
            seq = seq.saturating_add(1);
        }

        guard.readers.insert((job_id, reader_id), seq);
        Ok(LocalRingFetch {
            start_seq: cursor,
            next_seq: seq,
            tail_seq,
            items,
        })
    }

    /// Zero-intermediate-allocation fast path in unscoped `JobId::ZERO` scope.
    #[allow(clippy::too_many_arguments)]
    pub fn fetch_into_rvdr_frame(
        &self,
        tx_buf: &mut Vec<u8>,
        version: u16,
        req_id: u64,
        reader_id: u64,
        max_items: u32,
        max_bytes: u32,
        max_frame_bytes: usize,
    ) -> Result<(), WorkerDataError> {
        self.fetch_into_rvdr_frame_scoped(
            tx_buf,
            version,
            req_id,
            JobId::ZERO,
            reader_id,
            max_items,
            max_bytes,
            max_frame_bytes,
        )
    }

    /// Zero-intermediate-allocation fast path for `WorkerDataDaemon`: reads `(job_id, reader_id)`'s
    /// pending batch directly out of the circular slots and encodes either `RingFetched` or
    /// `RingLagged` straight into `tx_buf`, guaranteeing the resulting frame never exceeds
    /// `max_frame_bytes` or `MAX_BATCH_ITEMS`.
    ///
    /// Matches [`Self::fetch`]: always returns at least 1 entry whenever that entry fits inside
    /// `max_frame_bytes`, even if the caller passed a smaller `max_bytes` hint, and returns
    /// [`WorkerDataError::MessageTooLarge`] only if a single entry truly exceeds `max_frame_bytes`.
    #[allow(clippy::too_many_arguments)]
    pub fn fetch_into_rvdr_frame_scoped(
        &self,
        tx_buf: &mut Vec<u8>,
        version: u16,
        req_id: u64,
        job_id: JobId,
        reader_id: u64,
        max_items: u32,
        max_bytes: u32,
        max_frame_bytes: usize,
    ) -> Result<(), WorkerDataError> {
        self.fetch_from_into_rvdr_frame(
            tx_buf,
            version,
            req_id,
            job_id,
            reader_id,
            u64::MAX,
            max_items,
            max_bytes,
            max_frame_bytes,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fetch_from_into_rvdr_frame(
        &self,
        tx_buf: &mut Vec<u8>,
        version: u16,
        req_id: u64,
        job_id: JobId,
        reader_id: u64,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
        max_frame_bytes: usize,
    ) -> Result<(), WorkerDataError> {
        // Fixed header (20) + start_seq (8) + next_seq (8) + tail_seq (8) + count (4) = 48 bytes.
        if max_frame_bytes < FETCH_FIXED_LEN {
            return Err(WorkerDataError::MessageTooLarge {
                len: FETCH_FIXED_LEN,
                max: max_frame_bytes,
            });
        }

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (job_id, reader_id);
        let stored = guard.readers.get(&key).copied();
        if stored.is_none() && guard.readers.len() >= guard.max_readers {
            return Err(WorkerDataError::InvalidRequest(format!(
                "ring reader limit {} reached",
                guard.max_readers
            )));
        }
        let cursor = if from_seq == u64::MAX {
            stored.unwrap_or(guard.earliest_seq)
        } else {
            from_seq
        };
        if cursor > guard.tail_seq {
            return Err(WorkerDataError::InvalidRequest(format!(
                "cannot seek cursor {cursor} past tail_seq {}",
                guard.tail_seq
            )));
        }
        if cursor < guard.earliest_seq {
            return encode_ring_lagged_into(
                tx_buf,
                version,
                req_id,
                cursor,
                guard.earliest_seq,
                guard.tail_seq,
            );
        }

        let effective_max_frame = if max_bytes == 0 {
            max_frame_bytes
        } else {
            max_frame_bytes.min(FETCH_FIXED_LEN.saturating_add(max_bytes as usize))
        };

        begin_frame(tx_buf, version, MSG_KIND_RESPONSE, OP_RING_FETCHED, req_id);
        tx_buf.extend_from_slice(&cursor.to_le_bytes()); // [20..28] start_seq
        tx_buf.extend_from_slice(&cursor.to_le_bytes()); // [28..36] next_seq (patched)
        tx_buf.extend_from_slice(&guard.tail_seq.to_le_bytes()); // [36..44] tail_seq
        tx_buf.extend_from_slice(&0u32.to_le_bytes()); // [44..48] count (patched)

        let tail_seq = guard.tail_seq;
        let mut seq = cursor;
        let mut count = 0u32;

        if cursor < tail_seq {
            let avail = tail_seq - cursor;
            let cap_items = MAX_BATCH_ITEMS as u64;
            let limit = if max_items == 0 {
                avail.min(cap_items)
            } else {
                avail.min(u64::from(max_items)).min(cap_items)
            };
            let cap_u64 = guard.capacity as u64;

            while (seq - cursor) < limit {
                let slot = &guard.slots[(seq % cap_u64) as usize];
                let needed = 4usize.saturating_add(slot.len());
                let next_len = tx_buf.len().saturating_add(needed);
                if let Err(err) = check_fetch_size(next_len, count as usize + 1, max_frame_bytes) {
                    if count == 0 {
                        return Err(err);
                    }
                    break;
                }
                if count > 0 && next_len > effective_max_frame {
                    break;
                }
                let item_len =
                    u32::try_from(slot.len()).map_err(|_| WorkerDataError::MessageTooLarge {
                        len: next_len,
                        max: max_frame_bytes,
                    })?;
                tx_buf.extend_from_slice(&item_len.to_le_bytes());
                tx_buf.extend_from_slice(slot);
                seq = seq.saturating_add(1);
                count += 1;
            }
        }
        guard.readers.insert(key, seq);

        tx_buf[28..36].copy_from_slice(&seq.to_le_bytes());
        tx_buf[44..48].copy_from_slice(&count.to_le_bytes());
        finish_frame(tx_buf)
    }

    /// Move `reader_id`'s cursor (in unscoped `JobId::ZERO` scope) to `target`, returning
    /// `(new_cursor, earliest_seq, tail_seq)`.
    pub fn seek(
        &self,
        reader_id: u64,
        target: SeekTarget,
    ) -> Result<(u64, u64, u64), WorkerDataError> {
        self.seek_scoped(JobId::ZERO, reader_id, target)
    }

    /// Move `(job_id, reader_id)`'s cursor to `target`, returning
    /// `(new_cursor, earliest_seq, tail_seq)`.
    pub fn seek_scoped(
        &self,
        job_id: JobId,
        reader_id: u64,
        target: SeekTarget,
    ) -> Result<(u64, u64, u64), WorkerDataError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let new_cursor = match target {
            SeekTarget::Exact(seq) => {
                if seq < guard.earliest_seq {
                    return Err(WorkerDataError::RingLagged {
                        requested_seq: seq,
                        earliest_seq: guard.earliest_seq,
                        tail_seq: guard.tail_seq,
                    });
                }
                if seq > guard.tail_seq {
                    return Err(WorkerDataError::InvalidRequest(format!(
                        "cannot seek cursor {seq} past tail_seq {}",
                        guard.tail_seq
                    )));
                }
                seq
            }
            SeekTarget::Earliest => guard.earliest_seq,
            SeekTarget::Tail => guard.tail_seq,
        };
        let key = (job_id, reader_id);
        if !guard.readers.contains_key(&key) && guard.readers.len() >= guard.max_readers {
            return Err(WorkerDataError::InvalidRequest(format!(
                "ring reader limit {} reached",
                guard.max_readers
            )));
        }
        guard.readers.insert(key, new_cursor);
        Ok((new_cursor, guard.earliest_seq, guard.tail_seq))
    }

    /// Inspect `reader_id`'s current stored cursor in unscoped `JobId::ZERO` scope (if any).
    pub fn reader_cursor(&self, reader_id: u64) -> Option<u64> {
        self.reader_cursor_scoped(JobId::ZERO, reader_id)
    }

    /// Inspect `(job_id, reader_id)`'s current stored cursor (if any).
    pub fn reader_cursor_scoped(&self, job_id: JobId, reader_id: u64) -> Option<u64> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.readers.get(&(job_id, reader_id)).copied()
    }

    /// Oldest retained sequence number.
    pub fn earliest_seq(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .earliest_seq
    }

    /// Current tail sequence number (next to be assigned).
    pub fn tail_seq(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tail_seq
    }

    /// Number of retained entries currently stored (`tail_seq - earliest_seq`).
    pub fn len(&self) -> usize {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.tail_seq - guard.earliest_seq) as usize
    }

    /// Returns `true` when zero entries are retained.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Maximum retained entry count.
    pub fn capacity(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capacity
    }

    /// Capture a deterministic snapshot of this ring's metadata, retained entries, and reader
    /// cursors for side-by-side daemon upgrade handover.
    pub fn export_snapshot(&self) -> LocalRingSnapshot {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let cap_u64 = guard.capacity as u64;
        let len = (guard.tail_seq - guard.earliest_seq) as usize;
        let mut entries = Vec::with_capacity(len);
        for seq in guard.earliest_seq..guard.tail_seq {
            let payload = guard.slots[(seq % cap_u64) as usize].clone();
            entries.push(RingEntry { seq, payload });
        }
        let mut cursors: Vec<LocalRingCursorSnapshot> = guard
            .readers
            .iter()
            .map(
                |(&(job_id, reader_id), &next_seq)| LocalRingCursorSnapshot {
                    job_id,
                    reader_id,
                    next_seq,
                },
            )
            .collect();
        cursors.sort_by_key(|c| (c.job_id, c.reader_id));
        LocalRingSnapshot {
            capacity: guard.capacity as u32,
            max_readers: guard.max_readers,
            earliest_seq: guard.earliest_seq,
            tail_seq: guard.tail_seq,
            entries,
            cursors,
        }
    }

    /// Reconstruct a [`LocalRing`] from a previously exported [`LocalRingSnapshot`], preserving
    /// sequence numbers, retained entries, and per-reader cursors verbatim.
    pub fn from_snapshot(snap: LocalRingSnapshot) -> Result<Self, WorkerDataError> {
        if snap.capacity == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "ring snapshot capacity must be >= 1".into(),
            ));
        }
        if snap.max_readers == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "ring snapshot max_readers must be >= 1".into(),
            ));
        }
        if snap.earliest_seq > snap.tail_seq {
            return Err(WorkerDataError::InvalidConfig(format!(
                "ring snapshot earliest_seq {} > tail_seq {}",
                snap.earliest_seq, snap.tail_seq
            )));
        }
        let cap_usize = snap.capacity as usize;
        let cap_u64 = u64::from(snap.capacity);
        let retained = snap.tail_seq - snap.earliest_seq;
        if retained > cap_u64 {
            return Err(WorkerDataError::InvalidConfig(format!(
                "ring snapshot retained count {retained} exceeds capacity {}",
                snap.capacity
            )));
        }
        if snap.entries.len() as u64 != retained {
            return Err(WorkerDataError::InvalidConfig(format!(
                "ring snapshot entries len {} does not match tail_seq - earliest_seq ({retained})",
                snap.entries.len()
            )));
        }
        if snap.cursors.len() > snap.max_readers {
            return Err(WorkerDataError::InvalidConfig(format!(
                "ring snapshot cursor count {} exceeds max_readers {}",
                snap.cursors.len(),
                snap.max_readers
            )));
        }

        // Materialize circular slots up to `min(tail_seq, capacity)` so `push_one`'s lazy-growth
        // invariant (`idx == slots.len()` when not yet wrapped) holds identically.
        let slot_count = snap.tail_seq.min(cap_u64) as usize;
        let mut slots = vec![Vec::new(); slot_count];
        for (idx, entry) in snap.entries.into_iter().enumerate() {
            let expected_seq = snap.earliest_seq + idx as u64;
            if entry.seq != expected_seq {
                return Err(WorkerDataError::InvalidConfig(format!(
                    "ring snapshot entry {idx} has seq {}, expected {expected_seq}",
                    entry.seq
                )));
            }
            let slot_idx = (entry.seq % cap_u64) as usize;
            slots[slot_idx] = entry.payload;
        }

        let mut readers = HashMap::with_capacity(snap.cursors.len());
        for c in snap.cursors {
            readers.insert((c.job_id, c.reader_id), c.next_seq);
        }

        Ok(Self {
            state: Mutex::new(RingState {
                capacity: cap_usize,
                max_readers: snap.max_readers,
                slots,
                earliest_seq: snap.earliest_seq,
                tail_seq: snap.tail_seq,
                readers,
            }),
        })
    }
}
