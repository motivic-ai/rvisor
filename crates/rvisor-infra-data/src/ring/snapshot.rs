//! Raft snapshot capture, encoding, size estimation, and restore for [`RingObject`].

use std::collections::{HashMap, VecDeque};

use super::{RingEntry, RingObject};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{BinReader, BinWriter};
use crate::util::FastBuildHasher;

impl RingObject {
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

    /// Encode this frozen ring into the canonical `RVDS` v4 ring body format.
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
