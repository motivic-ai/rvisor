//! Same-worker bounded append log (`LocalRing`) with sequence numbers, retention by entry count,
//! per-reader cursors, batch fetch from cursor to tail, and `RingLagged` detection.
//!
//! Slots are stored in a fixed-size circular `Vec<Vec<u8>>` that reuses existing payload buffer
//! capacity on overwrite (`slot.clear(); slot.extend_from_slice(...)`), eliminating steady-state
//! allocator churn once the ring has filled. Direct `RVDR` response encoding
//! ([`LocalRing::fetch_into_rvdr_frame`]) streams entries straight from the circular slots into the
//! session's reusable `tx_buf` with zero intermediate `Vec<Vec<u8>>` allocation.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::error::WorkerDataError;
use crate::proto::{
    MSG_KIND_RESPONSE, OP_RING_FETCHED, RVDR_HEADER_LEN, RingEntry, SeekTarget, begin_frame,
    encode_ring_lagged_into, finish_frame,
};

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

struct RingState {
    capacity: usize,
    /// Pre-allocated circular buffer of length `capacity`, indexed by `(seq as usize) % capacity`.
    slots: Vec<Vec<u8>>,
    /// Oldest retained sequence number.
    earliest_seq: u64,
    /// Next sequence number to be assigned (`tail_seq - earliest_seq <= capacity`).
    tail_seq: u64,
    /// Per-reader cursors (`reader_id -> next_seq`).
    readers: HashMap<u64, u64>,
}

impl RingState {
    fn new(capacity: usize) -> Self {
        let mut slots = Vec::with_capacity(capacity);
        slots.resize_with(capacity, Vec::new);
        Self {
            capacity,
            slots,
            earliest_seq: 0,
            tail_seq: 0,
            readers: HashMap::new(),
        }
    }

    #[inline]
    fn push_one(&mut self, payload: &[u8]) -> u64 {
        let seq = self.tail_seq;
        let idx = (seq as usize) % self.capacity;
        let slot = &mut self.slots[idx];
        slot.clear();
        slot.extend_from_slice(payload);
        self.tail_seq += 1;
        if self.tail_seq - self.earliest_seq > self.capacity as u64 {
            self.earliest_seq = self.tail_seq - self.capacity as u64;
        }
        seq
    }

    #[inline]
    fn reader_cursor_or_earliest(&mut self, reader_id: u64) -> u64 {
        *self.readers.entry(reader_id).or_insert(self.earliest_seq)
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
            .field("earliest_seq", &guard.earliest_seq)
            .field("tail_seq", &guard.tail_seq)
            .field("readers", &guard.readers.len())
            .finish()
    }
}

impl LocalRing {
    /// Create a new bounded append log retaining at most `capacity` entries (`>= 1`).
    pub fn new(capacity: u32) -> Result<Self, WorkerDataError> {
        if capacity == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "ring capacity must be >= 1".into(),
            ));
        }
        Ok(Self {
            state: Mutex::new(RingState::new(capacity as usize)),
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

    /// Fetch entries from `reader_id`'s cursor up to `tail_seq`, bounded by `max_items` (`0` =
    /// unlimited) and `max_bytes` (`0` = unlimited), and advance the reader's cursor.
    ///
    /// Returns [`WorkerDataError::RingLagged`] without moving the cursor if `reader_id` has fallen
    /// behind `earliest_seq`.
    pub fn fetch(
        &self,
        reader_id: u64,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<LocalRingFetch, WorkerDataError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let cursor = guard.reader_cursor_or_earliest(reader_id);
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

        let avail = (tail_seq - cursor) as usize;
        let limit = if max_items == 0 {
            avail
        } else {
            avail.min(max_items)
        };
        let mut items = Vec::with_capacity(limit.min(4096));
        let mut seq = cursor;
        let mut total_bytes = 0usize;

        while (seq - cursor) < limit as u64 {
            let slot = &guard.slots[(seq as usize) % guard.capacity];
            let entry_wire = 4 + slot.len();
            if max_bytes > 0 && !items.is_empty() && total_bytes + entry_wire > max_bytes {
                break;
            }
            items.push(RingEntry {
                seq,
                payload: slot.clone(),
            });
            total_bytes += entry_wire;
            seq += 1;
        }

        guard.readers.insert(reader_id, seq);
        Ok(LocalRingFetch {
            start_seq: cursor,
            next_seq: seq,
            tail_seq,
            items,
        })
    }

    /// Zero-intermediate-allocation fast path for `WorkerDataDaemon`: reads `reader_id`'s pending
    /// batch directly out of the circular slots and encodes either `RingFetched` or `RingLagged`
    /// straight into `tx_buf`, guaranteeing the resulting frame never exceeds `max_frame_bytes`.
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
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let cursor = guard.reader_cursor_or_earliest(reader_id);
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

        // Fixed header (20) + start_seq (8) + next_seq (8) + tail_seq (8) + count (4) = 48 bytes.
        const FETCH_FIXED_LEN: usize = RVDR_HEADER_LEN + 28;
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
            let limit = if max_items == 0 {
                avail
            } else {
                avail.min(u64::from(max_items))
            };
            let cap = guard.capacity;

            while (seq - cursor) < limit {
                let slot = &guard.slots[(seq as usize) % cap];
                let needed = 4usize.saturating_add(slot.len());
                if tx_buf.len().saturating_add(needed) > effective_max_frame {
                    if count == 0 {
                        // Single entry itself exceeds frame cap; report MessageTooLarge cleanly.
                        let too_big_len = tx_buf.len().saturating_add(needed);
                        return Err(WorkerDataError::MessageTooLarge {
                            len: too_big_len,
                            max: max_frame_bytes,
                        });
                    }
                    break;
                }
                tx_buf.extend_from_slice(&(slot.len() as u32).to_le_bytes());
                tx_buf.extend_from_slice(slot);
                seq += 1;
                count += 1;
            }
            guard.readers.insert(reader_id, seq);
        }

        tx_buf[28..36].copy_from_slice(&seq.to_le_bytes());
        tx_buf[44..48].copy_from_slice(&count.to_le_bytes());
        finish_frame(tx_buf)
    }

    /// Move `reader_id`'s cursor to `target`, returning `(new_cursor, earliest_seq, tail_seq)`.
    pub fn seek(
        &self,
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
        guard.readers.insert(reader_id, new_cursor);
        Ok((new_cursor, guard.earliest_seq, guard.tail_seq))
    }

    /// Inspect `reader_id`'s current stored cursor (if any).
    pub fn reader_cursor(&self, reader_id: u64) -> Option<u64> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.readers.get(&reader_id).copied()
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
}
