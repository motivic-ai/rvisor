use std::collections::{BTreeMap, VecDeque};

use super::{QueueEntry, QueueObject, put_stamp};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{BinReader, BinWriter};

impl QueueObject {
    /// Estimate the serialized byte size produced by [`Self::encode_snapshot`].
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut total = 44usize;
        for entry in &g.ready {
            if !g.tombstones.is_empty() && g.tombstones.contains(&entry.seq) {
                continue;
            }
            total = total
                .saturating_add(25)
                .saturating_add(entry.payload.byte_len());
        }
        for inf in g.in_flight.values() {
            total = total
                .saturating_add(25)
                .saturating_add(inf.entry.payload.byte_len());
        }
        total
    }

    /// Capture a point-in-time frozen snapshot with O(1) `Arc::clone` per payload so
    /// serialization can run off the Raft actor thread.
    pub fn capture_snapshot(&self) -> FrozenQueue {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut estimated_bytes = 44usize;
        let mut entries = Vec::with_capacity(g.live_ready_len() + g.in_flight.len());
        for entry in &g.ready {
            if !g.tombstones.is_empty() && g.tombstones.contains(&entry.seq) {
                continue;
            }
            estimated_bytes = estimated_bytes
                .saturating_add(25)
                .saturating_add(entry.payload.byte_len());
            entries.push((
                entry.seq,
                entry.attempts,
                entry.expire_at_ms,
                entry.payload.clone(),
            ));
        }
        for inf in g.in_flight.values() {
            estimated_bytes = estimated_bytes
                .saturating_add(25)
                .saturating_add(inf.entry.payload.byte_len());
            entries.push((
                inf.entry.seq,
                inf.entry.attempts,
                inf.entry.expire_at_ms,
                inf.entry.payload.clone(),
            ));
        }
        FrozenQueue {
            next_seq: g.next_seq,
            total_enqueued: g.total_enqueued,
            total_acked: g.total_acked,
            total_redelivered: g.total_redelivered,
            total_expired: g.total_expired,
            entries,
            estimated_bytes,
        }
    }

    /// Encode canonical self-contained binary state for Raft snapshotting.
    ///
    /// Unacknowledged `in_flight` entries are folded back into `ready` ordered by `seq`,
    /// matching WAL crash-recovery semantics.
    pub fn encode_snapshot(
        &self,
        spiller: &BlobSpiller,
        w: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.capture_snapshot().encode(spiller, w)
    }

    /// Restore queue state from a snapshot produced by [`Self::encode_snapshot`].
    pub fn restore_snapshot(
        &self,
        spiller: &BlobSpiller,
        r: &mut BinReader<'_>,
        now_ms: u64,
    ) -> Result<(), DataError> {
        let next_seq = r.read_u64()?;
        let total_enqueued = r.read_u64()?;
        let total_acked = r.read_u64()?;
        let total_redelivered = r.read_u64()?;
        let total_expired = r.read_u64()?;
        let count = r.read_checked_count(25)?;
        let mut ready = VecDeque::with_capacity(count);
        let mut wait_expirations = BTreeMap::new();
        for _ in 0..count {
            let seq = r.read_u64()?;
            let attempts = r.read_u32()?;
            let expire_at_ms = r.read_u64()?;
            let payload = spiller.decode_wal_value(r)?;
            if expire_at_ms != 0 {
                wait_expirations.insert((expire_at_ms, seq), ());
            }
            ready.push_back(QueueEntry {
                seq,
                attempts,
                put_stamp: put_stamp(now_ms),
                expire_at_ms,
                payload,
            });
        }

        let mut front_unsorted = 0usize;
        let mut prev_seq: Option<u64> = None;
        for (i, entry) in ready.iter().enumerate() {
            if let Some(prev) = prev_seq
                && entry.seq <= prev
            {
                front_unsorted = i;
            }
            prev_seq = Some(entry.seq);
        }

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.next_seq = next_seq;
        g.next_delivery_id = 1;
        g.total_enqueued = total_enqueued;
        g.total_acked = total_acked;
        g.total_redelivered = total_redelivered;
        g.total_expired = total_expired;
        g.pending_expired_seqs.clear();
        g.expire_flush_in_flight = false;
        g.pinned_ready_seqs.clear();
        g.pinned_in_flight_dids.clear();
        g.tombstones.clear();
        g.max_reaped_ms = 0;
        g.wal_tracked = true;
        g.ready = ready;
        g.front_unsorted = front_unsorted;
        g.wait_expirations = wait_expirations;
        g.in_flight.clear();
        g.in_flight_by_seq = None;
        g.last_peek_ms = 0;
        g.expirations.clear();
        if g.waiters > 0 {
            self.cv.notify_all();
        }
        Ok(())
    }
}

/// Point-in-time frozen snapshot of a [`QueueObject`] captured with O(1) `Arc::clone` payload
/// handles so serialization can execute off the Raft actor thread.
pub struct FrozenQueue {
    next_seq: u64,
    total_enqueued: u64,
    total_acked: u64,
    total_redelivered: u64,
    total_expired: u64,
    entries: Vec<(u64, u32, u64, StoredValue)>,
    estimated_bytes: usize,
}

impl FrozenQueue {
    /// Estimated serialized byte length of this frozen queue snapshot.
    #[inline]
    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes
    }

    /// Encode this frozen queue into the canonical `RVDS` v3 queue body format.
    pub fn encode(mut self, spiller: &BlobSpiller, w: &mut BinWriter) -> Result<(), DataError> {
        w.write_u64(self.next_seq);
        w.write_u64(self.total_enqueued);
        w.write_u64(self.total_acked);
        w.write_u64(self.total_redelivered);
        w.write_u64(self.total_expired);

        self.entries.sort_unstable_by_key(|e| e.0);
        w.write_u32(self.entries.len() as u32);
        for (seq, attempts, expire_at_ms, payload) in &self.entries {
            w.write_u64(*seq);
            w.write_u32(*attempts);
            w.write_u64(*expire_at_ms);
            spiller.encode_wal_value(payload, true, w)?;
        }
        Ok(())
    }
}
