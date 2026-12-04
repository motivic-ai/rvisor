use std::collections::HashSet;

use super::{
    COMPACT_MIN_TOMBSTONES, InFlightEntry, PEEK_INDEX_IDLE_MS, QueueEntry, QueueInner,
    SelectedReady, waited_ms,
};
use crate::catalog::StoredValue;
use crate::error::DataError;
use crate::proto::BinWriter;
use crate::util::{Clock, FastBuildHasher};

impl QueueInner {
    pub(super) fn replay_expired(&mut self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        self.wal_tracked = true;
        let mut newly_expired = 0u64;
        let mut remaining_for_in_flight: Option<HashSet<u64, FastBuildHasher>> = None;
        for &seq in seqs {
            self.drain_front_tombstones();
            if let Some(idx) = self.find_ready_index(seq) {
                if idx == 0 {
                    let item = self.pop_ready_front().unwrap();
                    self.remove_wait_expiry(item.expire_at_ms, item.seq);
                    self.pinned_ready_seqs.remove(&seq);
                    self.pending_expired_seqs.remove(&seq);
                    if !self.tombstones.remove(&seq) {
                        newly_expired += 1;
                    }
                } else {
                    let exp = self.ready[idx].expire_at_ms;
                    self.remove_wait_expiry(exp, seq);
                    self.pinned_ready_seqs.remove(&seq);
                    self.pending_expired_seqs.remove(&seq);
                    if self.tombstones.insert(seq) {
                        newly_expired += 1;
                    }
                }
            } else if !self.in_flight.is_empty() {
                remaining_for_in_flight
                    .get_or_insert_with(|| HashSet::with_hasher(FastBuildHasher::new()))
                    .insert(seq);
            } else {
                self.pending_expired_seqs.remove(&seq);
            }
        }
        if let Some(mut rem) = remaining_for_in_flight {
            newly_expired += self.remove_in_flight_seqs(&mut rem);
            for seq in rem {
                self.pending_expired_seqs.remove(&seq);
            }
        }
        self.total_expired += newly_expired;
        self.drain_front_tombstones();
        self.maybe_compact_ready();
    }

    #[inline]
    pub(super) fn live_ready_len(&self) -> usize {
        self.ready.len() - self.tombstones.len()
    }

    #[inline]
    pub(super) fn available_ready_len(&self) -> usize {
        self.ready.len() - self.tombstones.len() - self.pinned_ready_seqs.len()
    }

    #[inline]
    pub(super) fn effective_now_ms(&mut self, now_ms: u64) -> u64 {
        if now_ms > self.max_reaped_ms {
            self.max_reaped_ms = now_ms;
        }
        self.max_reaped_ms
    }

    #[inline]
    fn record_local_expired(&mut self, seq: u64) {
        self.total_expired += 1;
        if self.wal_tracked {
            self.pending_expired_seqs.insert(seq);
        }
    }

    #[inline]
    pub(super) fn maybe_drop_idle_peek_index(&mut self, now_ms: u64) {
        if self.in_flight_by_seq.is_none() {
            return;
        }
        if self.last_peek_ms > now_ms.saturating_add(PEEK_INDEX_IDLE_MS) {
            // The clock stepped back by more than the idle period: count from now. A caller
            // that read its time just before a peek is behind by far less and must not rewind it.
            self.last_peek_ms = now_ms;
        } else if now_ms.saturating_sub(self.last_peek_ms) >= PEEK_INDEX_IDLE_MS {
            self.in_flight_by_seq = None;
            self.last_peek_ms = 0;
        }
    }

    #[inline]
    pub(super) fn push_ready_front(&mut self, entry: QueueEntry) {
        if self.front_unsorted > 0 || self.ready.front().is_some_and(|f| entry.seq >= f.seq) {
            self.front_unsorted += 1;
        }
        self.ready.push_front(entry);
    }

    #[inline]
    pub(super) fn pop_ready_front(&mut self) -> Option<QueueEntry> {
        let entry = self.ready.pop_front()?;
        self.front_unsorted = self.front_unsorted.saturating_sub(1);
        Some(entry)
    }

    #[inline]
    pub(super) fn remove_ready_at(&mut self, idx: usize) -> QueueEntry {
        let entry = self.ready.remove(idx).expect("valid ready index");
        if idx < self.front_unsorted {
            self.front_unsorted -= 1;
        }
        entry
    }

    #[inline]
    pub(super) fn remove_in_flight(&mut self, did: u64) -> Option<InFlightEntry> {
        let inf = self.in_flight.remove(&did)?;
        if let Some(idx) = &mut self.in_flight_by_seq {
            idx.remove(&inf.entry.seq);
            if self.in_flight.is_empty() {
                self.in_flight_by_seq = None;
                self.last_peek_ms = 0;
            }
        }
        Some(inf)
    }

    /// Remove any in-flight deliveries whose `seq` is in `seq_set`, releasing their visibility
    /// expirations, durable-ack pins, pending expiries, and peek index entries. Callers check
    /// `!self.in_flight.is_empty()` first so pure followers and start-up replay pay nothing.
    pub(super) fn remove_in_flight_seqs(
        &mut self,
        seq_set: &mut HashSet<u64, FastBuildHasher>,
    ) -> u64 {
        let dids: Vec<u64> = if let Some(ref idx) = self.in_flight_by_seq {
            seq_set
                .iter()
                .filter_map(|seq| idx.get(seq).copied())
                .collect()
        } else {
            self.in_flight
                .iter()
                .filter_map(|(&did, inf)| seq_set.contains(&inf.entry.seq).then_some(did))
                .collect()
        };
        let mut removed = 0u64;
        for did in dids {
            self.pinned_in_flight_dids.remove(&did);
            if let Some(inf) = self.remove_in_flight(did) {
                self.expirations
                    .remove(&(inf.expires_at_ms, inf.delivery_id));
                self.pending_expired_seqs.remove(&inf.entry.seq);
                if seq_set.remove(&inf.entry.seq) {
                    removed += 1;
                }
            }
        }
        removed
    }

    #[inline]
    pub(super) fn push_ready_batch(
        &mut self,
        first_seq: u64,
        expire_at_ms: u64,
        stamp: u32,
        items: Vec<StoredValue>,
    ) -> u64 {
        let end_seq = first_seq + items.len() as u64;
        if end_seq > self.next_seq {
            self.next_seq = end_seq;
        }
        if !items.is_empty()
            && let Some(last) = self.ready.back()
            && first_seq <= last.seq
        {
            self.front_unsorted = self.ready.len();
        }
        for (i, payload) in items.into_iter().enumerate() {
            let seq = first_seq + i as u64;
            self.total_enqueued += 1;
            if expire_at_ms != 0 {
                self.wait_expirations.insert((expire_at_ms, seq), ());
            }
            self.ready.push_back(QueueEntry {
                seq,
                attempts: 0,
                put_stamp: stamp,
                expire_at_ms,
                payload,
            });
        }
        end_seq
    }

    #[inline]
    pub(super) fn is_skipped(&self, seq: u64) -> bool {
        (!self.tombstones.is_empty() && self.tombstones.contains(&seq))
            || (!self.pinned_ready_seqs.is_empty() && self.pinned_ready_seqs.contains(&seq))
    }

    /// Locate `seq` in `self.ready` in O(1) at front / O(front_unsorted + log N) elsewhere.
    pub(super) fn find_ready_index(&self, seq: u64) -> Option<usize> {
        if self.ready.front().is_some_and(|e| e.seq == seq) {
            return Some(0);
        }
        let unsorted = self.front_unsorted.min(self.ready.len());
        for (i, item) in self.ready.iter().enumerate().take(unsorted) {
            if item.seq == seq {
                return Some(i);
            }
        }
        let (a, b) = self.ready.as_slices();
        if unsorted < a.len() {
            if let Ok(pos) = a[unsorted..].binary_search_by_key(&seq, |e| e.seq) {
                return Some(unsorted + pos);
            }
            if !b.is_empty()
                && let Ok(pos) = b.binary_search_by_key(&seq, |e| e.seq)
            {
                return Some(a.len() + pos);
            }
        } else {
            let b_start = unsorted - a.len();
            if b_start < b.len()
                && let Ok(pos) = b[b_start..].binary_search_by_key(&seq, |e| e.seq)
            {
                return Some(unsorted + pos);
            }
        }
        None
    }

    #[inline]
    pub(super) fn remove_wait_expiry(&mut self, expire_at_ms: u64, seq: u64) {
        if expire_at_ms != 0 {
            self.wait_expirations.remove(&(expire_at_ms, seq));
        }
    }

    #[inline]
    pub(super) fn reap_if_needed_at(&mut self, now_ms: u64) -> bool {
        if !self.expirations.is_empty() || !self.wait_expirations.is_empty() {
            let expired = self.total_expired;
            return self.reap_expired_locked(now_ms) != 0 || self.total_expired != expired;
        }
        false
    }

    /// Reads the clock only when something can expire.
    #[inline]
    pub(super) fn reap_if_needed(&mut self, clock: &dyn Clock) -> bool {
        (!self.expirations.is_empty() || !self.wait_expirations.is_empty())
            && self.reap_if_needed_at(clock.now_unix_ms())
    }

    /// Select up to `limit` available (non-tombstoned, non-pinned) entries from `ready` fitting
    /// within `frame_budget`. Zero allocation and zero hash lookup on the common path where
    /// `tombstones` and `pinned_ready_seqs` are both empty.
    pub(super) fn select_ready_prefix(
        &self,
        limit: usize,
        frame_budget: usize,
    ) -> Result<(SelectedReady, usize, bool), DataError> {
        let mut wire_bytes = 4usize;
        let mut count = 0usize;
        let mut any_spilled = false;
        let mut try_add = |item: &QueueEntry, count: usize| -> Result<bool, DataError> {
            let item_wire = 24usize.saturating_add(item.payload.byte_len());
            if count > 0 && wire_bytes.saturating_add(item_wire) > frame_budget {
                return Ok(false);
            }
            if wire_bytes.saturating_add(item_wire) > frame_budget {
                return Err(DataError::InvalidFrame(format!(
                    "queue entry {} ({} bytes) exceeds max frame size",
                    item.seq,
                    item.payload.byte_len()
                )));
            }
            any_spilled |= item.payload.is_spilled();
            wire_bytes += item_wire;
            Ok(true)
        };
        if self.tombstones.is_empty() && self.pinned_ready_seqs.is_empty() {
            while count < limit && count < self.ready.len() {
                if !try_add(&self.ready[count], count)? {
                    break;
                }
                count += 1;
            }
            Ok((SelectedReady::Prefix(count), wire_bytes, any_spilled))
        } else {
            let mut indices = Vec::with_capacity(limit.min(self.available_ready_len()));
            for (idx, item) in self.ready.iter().enumerate() {
                if self.is_skipped(item.seq) {
                    continue;
                }
                if !try_add(item, count)? {
                    break;
                }
                indices.push(idx);
                count += 1;
                if count >= limit {
                    break;
                }
            }
            Ok((SelectedReady::Indices(indices), wire_bytes, any_spilled))
        }
    }

    pub(super) fn clone_selected_spilled(
        &self,
        selection: SelectedReady,
    ) -> Vec<(u64, StoredValue)> {
        match selection {
            SelectedReady::Prefix(c) => self
                .ready
                .iter()
                .take(c)
                .map(|item| (item.seq, item.payload.clone()))
                .collect(),
            SelectedReady::Indices(indices) => indices
                .into_iter()
                .map(|idx| {
                    let item = &self.ready[idx];
                    (item.seq, item.payload.clone())
                })
                .collect(),
        }
    }

    #[inline]
    pub(super) fn claim_in_flight(
        &mut self,
        mut item: QueueEntry,
        consumer_id: &str,
        expires_at_ms: u64,
    ) -> (u64, u32) {
        item.attempts += 1;
        let seq = item.seq;
        let did = self.next_delivery_id;
        self.next_delivery_id += 1;
        let attempts = item.attempts;
        self.expirations.insert((expires_at_ms, did), ());
        self.in_flight.insert(
            did,
            InFlightEntry {
                delivery_id: did,
                consumer_id: consumer_id.to_owned(),
                expires_at_ms,
                entry: item,
            },
        );
        if let Some(idx) = &mut self.in_flight_by_seq {
            idx.insert(seq, did);
        }
        (did, attempts)
    }

    #[inline]
    pub(super) fn emit_claimed_inline(
        &mut self,
        item: QueueEntry,
        fast_path: bool,
        consumer_id: &str,
        expires_at_ms: u64,
        delivery_ids: &mut Vec<u64>,
        out: &mut BinWriter,
    ) {
        self.remove_wait_expiry(item.expire_at_ms, item.seq);
        if fast_path {
            self.total_acked += 1;
            out.write_u64(0);
            out.write_u64(item.seq);
            out.write_u32(item.attempts + 1);
            if let Some(slice) = item.payload.as_inline_slice() {
                out.write_bytes(slice);
            }
        } else {
            let seq = item.seq;
            let attempts = item.attempts + 1;
            let did = self.next_delivery_id;
            delivery_ids.push(did);
            out.write_u64(did);
            out.write_u64(seq);
            out.write_u32(attempts);
            if let Some(slice) = item.payload.as_inline_slice() {
                out.write_bytes(slice);
            }
            let (claimed_did, _) = self.claim_in_flight(item, consumer_id, expires_at_ms);
            debug_assert_eq!(claimed_did, did);
        }
    }

    pub(super) fn drain_front_tombstones(&mut self) {
        if self.tombstones.is_empty() {
            return;
        }
        while let Some(front) = self.ready.front() {
            if self.tombstones.remove(&front.seq) {
                self.pop_ready_front();
                if self.tombstones.is_empty() {
                    break;
                }
            } else {
                break;
            }
        }
    }

    pub(super) fn maybe_compact_ready(&mut self) {
        if self.tombstones.is_empty() {
            return;
        }
        if self.tombstones.len() >= self.ready.len() {
            self.ready.clear();
            self.tombstones.clear();
            self.front_unsorted = 0;
            return;
        }
        if self.tombstones.len() >= COMPACT_MIN_TOMBSTONES
            && self.tombstones.len().saturating_mul(2) >= self.ready.len()
        {
            let dead = &self.tombstones;
            let orig_front = self.front_unsorted;
            let mut idx = 0usize;
            let mut removed_in_front = 0usize;
            self.ready.retain(|e| {
                let keep = !dead.contains(&e.seq);
                if !keep && idx < orig_front {
                    removed_in_front += 1;
                }
                idx += 1;
                keep
            });
            self.front_unsorted -= removed_in_front;
            self.tombstones.clear();
        }
    }

    /// Expire all waiting messages in `ready` whose `expire_at_ms <= effective_now_ms(now_ms)`.
    /// O(1) when nothing is due.
    #[inline]
    pub(super) fn reap_wait_expired_locked(&mut self, now_ms: u64) -> usize {
        if self.wait_expirations.is_empty() {
            return 0;
        }
        let eff_now_ms = self.effective_now_ms(now_ms);
        let mut expired_count = 0usize;
        while let Some((&(exp_ms, seq), ())) = self.wait_expirations.first_key_value() {
            if exp_ms > eff_now_ms {
                break;
            }
            self.wait_expirations.pop_first();
            self.tombstones.insert(seq);
            self.record_local_expired(seq);
            expired_count += 1;
        }
        if expired_count > 0 {
            self.drain_front_tombstones();
            self.maybe_compact_ready();
        }
        expired_count
    }

    #[inline]
    pub(super) fn requeue_or_expire_in_flight(
        &mut self,
        mut inf: InFlightEntry,
        eff_now_ms: u64,
    ) -> bool {
        if inf.entry.expire_at_ms != 0 && inf.entry.expire_at_ms <= eff_now_ms {
            self.record_local_expired(inf.entry.seq);
            return false;
        }
        inf.entry.payload.detach_owned();
        if inf.entry.expire_at_ms != 0 {
            self.wait_expirations
                .insert((inf.entry.expire_at_ms, inf.entry.seq), ());
        }
        self.push_ready_front(inf.entry);
        self.total_redelivered += 1;
        true
    }

    /// Reap waiting wait-expired messages AND expired in-flight visibility leases at `now_ms`.
    /// Expired in-flight entries whose message wait has also run out are dropped and counted in
    /// `total_expired` rather than redelivered. Returns the count of entries requeued into `ready`.
    pub(super) fn reap_expired_locked(&mut self, now_ms: u64) -> usize {
        self.reap_wait_expired_locked(now_ms);
        if self.expirations.is_empty() {
            return 0;
        }
        let mut expired_ids = Vec::new();
        while let Some((&(exp_ms, did), ())) = self.expirations.first_key_value() {
            if exp_ms > now_ms {
                break;
            }
            self.expirations.pop_first();
            expired_ids.push(did);
        }
        if expired_ids.is_empty() {
            return 0;
        }
        let eff_now_ms = self.effective_now_ms(now_ms);
        let mut requeued = 0usize;
        // Push in reverse order so the earliest-expired entry sits at the very front.
        for did in expired_ids.into_iter().rev() {
            if let Some(inf) = self.remove_in_flight(did)
                && self.requeue_or_expire_in_flight(inf, eff_now_ms)
            {
                requeued += 1;
            }
        }
        requeued
    }

    #[inline]
    pub(super) fn visibility_deadline_ms(&self, now_ms: u64, visibility_timeout_ms: u64) -> u64 {
        let vis_ms = if visibility_timeout_ms == 0 {
            self.default_visibility_ms
        } else {
            visibility_timeout_ms
        };
        now_ms.saturating_add(vis_ms)
    }

    pub(super) fn next_expiry_ms(&self) -> Option<u64> {
        self.expirations.first_key_value().map(|(&(exp, _), _)| exp)
    }

    /// Read-only `(queued, in_flight)` counts for this queue.
    ///
    /// With `eval_clock = Some(now_ms)` (leader or standalone), accounts for unswept wait
    /// expiries and elapsed visibility leases without mutating any state. With
    /// `eval_clock = None` (Raft follower under `FLAG_STALE_OK`), reports applied state as-is
    /// without consulting the local clock so `QueueStats`, `QueuePeek`, and `ObjectScan` agree.
    pub(super) fn readonly_counts(&self, eval_clock: Option<u64>) -> (u64, u64) {
        let Some(now_ms) = eval_clock else {
            return (self.live_ready_len() as u64, self.in_flight.len() as u64);
        };
        let eff_now_ms = now_ms.max(self.max_reaped_ms);
        let unswept_wait_expired = if self
            .wait_expirations
            .first_key_value()
            .is_some_and(|(&(exp_ms, _), _)| exp_ms <= eff_now_ms)
        {
            self.wait_expirations
                .range(..=(eff_now_ms, u64::MAX))
                .count()
        } else {
            0
        };
        let mut unswept_lease_requeued = 0usize;
        let mut unswept_lease_expired = 0usize;
        if self
            .expirations
            .first_key_value()
            .is_some_and(|(&(vis_exp_ms, _), _)| vis_exp_ms <= now_ms)
        {
            for (&(_vis_exp_ms, did), ()) in self.expirations.range(..=(now_ms, u64::MAX)) {
                if let Some(inf) = self.in_flight.get(&did) {
                    if inf.entry.expire_at_ms != 0 && inf.entry.expire_at_ms <= eff_now_ms {
                        unswept_lease_expired += 1;
                    } else {
                        unswept_lease_requeued += 1;
                    }
                }
            }
        }
        let queued = (self.live_ready_len() - unswept_wait_expired + unswept_lease_requeued) as u64;
        let in_flight =
            (self.in_flight.len() - unswept_lease_requeued - unswept_lease_expired) as u64;
        (queued, in_flight)
    }

    /// Redelivered entries sit at the head in the order they came back, so the longest wait is
    /// among them and the first never-delivered entry; everything behind that was put later.
    pub(super) fn oldest_queued_age_ms(&self, now_ms: u64) -> Option<u64> {
        let mut oldest = None;
        for entry in &self.ready {
            if !self.tombstones.is_empty() && self.tombstones.contains(&entry.seq) {
                continue;
            }
            oldest = oldest.max(Some(waited_ms(now_ms, entry.put_stamp)));
            if entry.attempts == 0 {
                break;
            }
        }
        oldest
    }
}
