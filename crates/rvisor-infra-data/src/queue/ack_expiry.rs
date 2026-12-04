use std::collections::HashSet;
use std::time::Duration;

use super::{AckPin, QueueInner, QueueObject};
use crate::error::DataError;
use crate::proto::QueueStatsResp;
use crate::service::MutationCheck;
use crate::util::{Clock, FastBuildHasher};

impl QueueObject {
    /// Inspect and pin currently in-flight `delivery_ids` WITHOUT removing them (used by durable
    /// `QueueAck` so WAL commit precedes in-memory mutation). The returned [`AckPin`] owns their leases.
    pub fn peek_ack_seqs<'a>(&'a self, delivery_ids: &[u64], clock: &'a dyn Clock) -> AckPin<'a> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::with_hasher(FastBuildHasher::new());
        let mut pinned_dids = Vec::with_capacity(delivery_ids.len());
        let mut seqs = Vec::with_capacity(delivery_ids.len());
        let mut skipped_pinned = false;
        for &did in delivery_ids {
            if !g.pinned_in_flight_dids.is_empty() && g.pinned_in_flight_dids.contains_key(&did) {
                skipped_pinned = true;
                continue;
            }
            if let Some(inf) = g.in_flight.get(&did) {
                let seq = inf.entry.seq;
                let exp = inf.expires_at_ms;
                if seen.insert(seq) {
                    g.expirations.remove(&(exp, did));
                    g.pinned_in_flight_dids.insert(did, false);
                    pinned_dids.push(did);
                    seqs.push(seq);
                }
            }
        }
        let active = !seqs.is_empty();
        AckPin {
            queue: self,
            clock,
            dids: pinned_dids,
            seqs,
            active,
            skipped_pinned,
        }
    }

    pub(super) fn commit_ack_dids_and_seqs_locked(
        g: &mut QueueInner,
        delivery_ids: &[u64],
        seqs: &[u64],
    ) -> u32 {
        let mut acked = 0u32;
        let mut acked_set = HashSet::with_hasher(FastBuildHasher::new());
        for &did in delivery_ids {
            g.pinned_in_flight_dids.remove(&did);
            if let Some(inf) = g.remove_in_flight(did) {
                g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                g.total_acked += 1;
                acked += 1;
                acked_set.insert(inf.entry.seq);
            }
        }
        let mut missing_seqs: HashSet<u64, FastBuildHasher> = seqs
            .iter()
            .copied()
            .filter(|s| !acked_set.contains(s))
            .collect();
        if !missing_seqs.is_empty() {
            // Remove any acknowledged seq still present in `in_flight` under another delivery id.
            let other_dids: Vec<u64> = g
                .in_flight
                .iter()
                .filter_map(|(&did, inf)| missing_seqs.contains(&inf.entry.seq).then_some(did))
                .collect();
            for did in other_dids {
                g.pinned_in_flight_dids.remove(&did);
                if let Some(inf) = g.remove_in_flight(did) {
                    g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                    missing_seqs.remove(&inf.entry.seq);
                    g.total_acked += 1;
                    acked += 1;
                }
            }
        }
        if !missing_seqs.is_empty() {
            let mut i = 0;
            while i < g.ready.len() {
                let seq = g.ready[i].seq;
                if missing_seqs.contains(&seq) && !g.tombstones.contains(&seq) {
                    let item = g.remove_ready_at(i);
                    g.remove_wait_expiry(item.expire_at_ms, item.seq);
                    g.pinned_ready_seqs.remove(&seq);
                    g.total_acked += 1;
                    acked += 1;
                } else {
                    i += 1;
                }
            }
            g.drain_front_tombstones();
        }
        acked
    }

    /// Commit a WAL-persisted `QueueAck` for a pinned [`AckPin`], unpinning and removing the
    /// acknowledged deliveries (and any matching sequence still in `in_flight` or `ready`).
    pub fn commit_ack_dids_and_seqs(&self, mut pin: AckPin<'_>) -> u32 {
        pin.active = false;
        self.commit_ack_dids_and_seqs_raw(&pin.dids, &pin.seqs)
    }

    pub(crate) fn commit_ack_dids_and_seqs_raw(&self, dids: &[u64], seqs: &[u64]) -> u32 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::commit_ack_dids_and_seqs_locked(&mut g, dids, seqs)
    }

    pub(crate) fn unpin_ack_dids(&self, dids: &[u64], clock: &dyn Clock) {
        if dids.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut restored = false;
        for &did in dids.iter().rev() {
            match g.pinned_in_flight_dids.remove(&did) {
                Some(true) => {
                    if let Some(inf) = g.remove_in_flight(did) {
                        let now = g.effective_now_ms(clock.now_unix_ms());
                        restored |= g.requeue_or_expire_in_flight(inf, now);
                    }
                }
                Some(false) => {
                    if let Some(inf) = g.in_flight.get(&did) {
                        let exp = inf.expires_at_ms;
                        g.expirations.insert((exp, did), ());
                        restored = true;
                    }
                }
                None => {}
            }
        }
        if restored && g.waiters > 0 {
            self.cv.notify_all();
        }
    }

    pub(crate) fn has_any_pinned_ack(&self, delivery_ids: &[u64]) -> bool {
        if delivery_ids.is_empty() {
            return false;
        }
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !g.pinned_in_flight_dids.is_empty()
            && delivery_ids
                .iter()
                .any(|did| g.pinned_in_flight_dids.contains_key(did))
    }

    /// Acknowledge in-flight deliveries, permanently removing them. Skips deliveries currently
    /// pinned by an in-flight durable `QueueAck` WAL commit so the committing ACK owns them.
    pub fn ack(&self, delivery_ids: &[u64]) -> (u32, Vec<u64>) {
        self.ack_checked(MutationCheck::default(), delivery_ids)
            .expect("unrestricted mutation")
    }

    pub(crate) fn ack_checked(
        &self,
        check: MutationCheck<'_>,
        delivery_ids: &[u64],
    ) -> Result<(u32, Vec<u64>), DataError> {
        let mut g = check.locked(|| self.inner.lock().unwrap_or_else(|e| e.into_inner()))?;
        let mut acked = 0u32;
        let mut acked_seqs = Vec::with_capacity(delivery_ids.len());
        for &did in delivery_ids {
            if !g.pinned_in_flight_dids.is_empty() && g.pinned_in_flight_dids.contains_key(&did) {
                continue;
            }
            if let Some(inf) = g.remove_in_flight(did) {
                g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                g.total_acked += 1;
                acked += 1;
                acked_seqs.push(inf.entry.seq);
            }
        }
        Ok((acked, acked_seqs))
    }

    /// Negatively acknowledge in-flight deliveries, returning unexpired ones to the front of the
    /// queue for immediate redelivery and dropping any whose wait has already expired. Skips
    /// deliveries currently pinned by an in-flight durable `QueueAck` WAL commit.
    pub fn nack(&self, delivery_ids: &[u64], now_ms: u64) -> u32 {
        self.nack_deliveries_checked(MutationCheck::default(), delivery_ids, now_ms, false)
            .expect("unrestricted mutation")
    }

    pub(crate) fn nack_checked(
        &self,
        check: MutationCheck<'_>,
        delivery_ids: &[u64],
        now_ms: u64,
    ) -> Result<u32, DataError> {
        self.nack_deliveries_checked(check, delivery_ids, now_ms, false)
    }

    pub(crate) fn give_back_refused(&self, delivery_ids: &[u64], now_ms: u64) {
        let _ = self.nack_deliveries_checked(MutationCheck::default(), delivery_ids, now_ms, true);
    }

    fn nack_deliveries_checked(
        &self,
        check: MutationCheck<'_>,
        delivery_ids: &[u64],
        now_ms: u64,
        refused: bool,
    ) -> Result<u32, DataError> {
        let mut g = check.locked(|| self.inner.lock().unwrap_or_else(|e| e.into_inner()))?;
        g.maybe_drop_idle_peek_index(now_ms);
        let eff_now_ms = g.effective_now_ms(now_ms);
        let mut requeued = 0u32;
        for &did in delivery_ids.iter().rev() {
            if let Some(give_back) = g.pinned_in_flight_dids.get_mut(&did) {
                *give_back |= refused;
                continue;
            }
            if let Some(inf) = g.remove_in_flight(did) {
                g.expirations.remove(&(inf.expires_at_ms, inf.delivery_id));
                if g.requeue_or_expire_in_flight(inf, eff_now_ms) {
                    requeued += 1;
                }
            }
        }
        if requeued > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        Ok(requeued)
    }

    /// Reap waiting wait-expired messages and expired in-flight deliveries at `now_ms`,
    /// re-queueing unexpired in-flight entries and waking waiters.
    pub fn tick(&self, now_ms: u64) -> usize {
        self.tick_and_check(now_ms).0
    }

    /// Reap waiting wait-expired messages, expired in-flight deliveries, and any idle derived
    /// peek index at `now_ms`. Returns `(reaped, still_needs_tick, has_pending_expired_seqs)`
    /// under a single mutex acquisition.
    pub fn tick_and_check(&self, now_ms: u64) -> (usize, bool, bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.maybe_drop_idle_peek_index(now_ms);
        let n = g.reap_expired_locked(now_ms);
        if n > 0 && g.waiters > 0 {
            self.cv.notify_all();
        }
        let has_pending_expired = !g.pending_expired_seqs.is_empty();
        let still_needs = has_pending_expired
            || !g.expirations.is_empty()
            || !g.wait_expirations.is_empty()
            || g.in_flight_by_seq.is_some()
            || !g.pinned_ready_seqs.is_empty()
            || !g.pinned_in_flight_dids.is_empty();
        (n, still_needs, has_pending_expired)
    }

    /// Returns `true` if this queue holds any state that `DataService::tick_reaper` must visit:
    /// active visibility leases, max-wait expirations, a live in-flight peek index, pending
    /// expired sequences to flush to the WAL, or in-flight durable WAL pins.
    pub fn needs_tick(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !g.expirations.is_empty()
            || !g.wait_expirations.is_empty()
            || g.in_flight_by_seq.is_some()
            || !g.pending_expired_seqs.is_empty()
            || !g.pinned_ready_seqs.is_empty()
            || !g.pinned_in_flight_dids.is_empty()
    }

    /// Returns `true` if the derived `in_flight_by_seq` peek index is currently installed.
    pub fn has_peek_index(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight_by_seq
            .is_some()
    }

    /// Returns `true` if there are locally-expired sequences awaiting WAL replication.
    pub fn has_pending_expired_seqs(&self) -> bool {
        !self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_expired_seqs
            .is_empty()
    }

    /// Peek up to `max_count` locally-expired sequences awaiting `WAL_CMD_QUEUE_EXPIRE_SEQS`
    /// replication, excluding any sequence in `exclude` (e.g. sequences being acknowledged in
    /// the same WAL batch). Returns sequences sorted ascending for deterministic WAL records.
    pub fn peek_pending_expired_seqs(&self, max_count: usize, exclude: &[u64]) -> Vec<u64> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.pending_expired_seqs.is_empty() || max_count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(g.pending_expired_seqs.len().min(max_count));
        for &seq in &g.pending_expired_seqs {
            if !exclude.is_empty() && exclude.contains(&seq) {
                continue;
            }
            out.push(seq);
            if out.len() >= max_count {
                break;
            }
        }
        out.sort_unstable();
        out
    }

    /// Claim up to `max_count` locally-expired sequences for a single in-flight
    /// `WAL_CMD_QUEUE_EXPIRE_SEQS` commit so concurrent pipelined queue operations do not
    /// redundantly piggyback the same expiry batch.
    pub(crate) fn try_claim_pending_expired_seqs(
        &self,
        max_count: usize,
        exclude: &[u64],
    ) -> Vec<u64> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.expire_flush_in_flight || g.pending_expired_seqs.is_empty() || max_count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(g.pending_expired_seqs.len().min(max_count));
        for &seq in &g.pending_expired_seqs {
            if !exclude.is_empty() && exclude.contains(&seq) {
                continue;
            }
            out.push(seq);
            if out.len() >= max_count {
                break;
            }
        }
        if !out.is_empty() {
            out.sort_unstable();
            g.expire_flush_in_flight = true;
        }
        out
    }

    pub(crate) fn commit_expire_seqs_and_unclaim(&self, seqs: &[u64]) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &seq in seqs {
            g.pending_expired_seqs.remove(&seq);
        }
        g.expire_flush_in_flight = false;
    }

    pub(crate) fn unclaim_expire_flush(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.expire_flush_in_flight = false;
    }

    /// Commit a `WAL_CMD_QUEUE_EXPIRE_SEQS` batch on the live leader after WAL commit succeeds,
    /// removing the sequences from `pending_expired_seqs` (`total_expired` was already
    /// incremented once when each message expired locally).
    pub fn commit_expire_seqs(&self, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &seq in seqs {
            g.pending_expired_seqs.remove(&seq);
        }
    }

    /// Remove specific expired sequence numbers during WAL replay or Raft state machine apply.
    /// Counts each live message removed (from `ready` or a deposed leader's `in_flight`); a seq
    /// already expired locally (in `tombstones` / `pending_expired_seqs`) is cleared without
    /// double-counting; unknown seqs are ignored.
    pub fn replay_expire_seqs(&self, seqs: &[u64]) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replay_expired(seqs);
    }

    /// Remove specific acknowledged sequence numbers during WAL replay or Raft state machine
    /// apply (from `ready` or a deposed leader's `in_flight`).
    pub fn replay_ack_seqs(&self, seqs: &[u64]) {
        self.replay_ack_with_expiry(seqs, &[]);
    }

    pub(crate) fn replay_ack_with_expiry(&self, seqs: &[u64], expired: &[u64]) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.replay_expired(expired);
        g.wal_tracked = true;
        if seqs.is_empty() {
            return;
        }
        let mut removed = 0u64;
        let mut remaining_for_in_flight: Option<HashSet<u64, FastBuildHasher>> = None;
        for &seq in seqs {
            g.drain_front_tombstones();
            if let Some(idx) = g.find_ready_index(seq) {
                if idx == 0 {
                    let item = g.pop_ready_front().unwrap();
                    g.remove_wait_expiry(item.expire_at_ms, item.seq);
                    g.tombstones.remove(&seq);
                    g.pinned_ready_seqs.remove(&seq);
                    g.pending_expired_seqs.remove(&seq);
                    removed += 1;
                } else {
                    let exp = g.ready[idx].expire_at_ms;
                    g.remove_wait_expiry(exp, seq);
                    g.pinned_ready_seqs.remove(&seq);
                    let newly_tombstoned = g.tombstones.insert(seq);
                    let was_pending_expired = g.pending_expired_seqs.remove(&seq);
                    if newly_tombstoned || was_pending_expired {
                        removed += 1;
                    }
                }
            } else if !g.in_flight.is_empty() {
                remaining_for_in_flight
                    .get_or_insert_with(|| HashSet::with_hasher(FastBuildHasher::new()))
                    .insert(seq);
            } else if g.pending_expired_seqs.remove(&seq) {
                removed += 1;
            }
        }
        if let Some(mut rem) = remaining_for_in_flight {
            removed += g.remove_in_flight_seqs(&mut rem);
            for seq in rem {
                if g.pending_expired_seqs.remove(&seq) {
                    removed += 1;
                }
            }
        }
        g.total_acked += removed;
        g.drain_front_tombstones();
        g.maybe_compact_ready();
    }

    pub fn stats(&self, now_ms: u64) -> QueueStatsResp {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.reap_if_needed_at(now_ms);
        QueueStatsResp {
            queued: g.live_ready_len() as u64,
            in_flight: g.in_flight.len() as u64,
            total_enqueued: g.total_enqueued,
            total_acked: g.total_acked,
            total_redelivered: g.total_redelivered,
            single_reader: g.single_reader,
            oldest_queued_age: g.oldest_queued_age_ms(now_ms).map(Duration::from_millis),
            total_expired: g.total_expired,
        }
    }

    /// Read-only statistics for a Raft follower answering under `FLAG_STALE_OK`: never mutates
    /// queue state or expires messages from the local clock, so counters stay consistent and
    /// monotonic with the applied Raft log.
    pub fn stats_readonly(&self, now_ms: u64) -> QueueStatsResp {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (queued, in_flight) = g.readonly_counts(None);
        QueueStatsResp {
            queued,
            in_flight,
            total_enqueued: g.total_enqueued,
            total_acked: g.total_acked,
            total_redelivered: g.total_redelivered,
            single_reader: g.single_reader,
            oldest_queued_age: g.oldest_queued_age_ms(now_ms).map(Duration::from_millis),
            total_expired: g.total_expired,
        }
    }

    /// Count of waiting plus in-flight messages without mutating any queue state.
    ///
    /// Pass `Some(now_ms)` on a leader or standalone node (excludes unswept wait-expired entries
    /// and elapsed visibility leases whose wait also elapsed) or `None` on a Raft follower
    /// (applied state only, matching `stats_readonly` and follower `QueuePeek`).
    pub fn live_count_readonly(&self, eval_clock: Option<u64>) -> u64 {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (queued, in_flight) = g.readonly_counts(eval_clock);
        queued + in_flight
    }
}
