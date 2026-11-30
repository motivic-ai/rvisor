//! Per-shard watermark-reconciled reservation tracking (`M5 C3`).
//!
//! When this scheduler shard places a job onto a worker, it records an in-flight
//! [`ShardReservation`] tagged with a strictly monotonic `shard_seq`. Because
//! worker telemetry is batched and may be sampled *before* a placement arrives at
//! the worker, naive "clear reservations on telemetry arrival" undercounts in-flight
//! placements and spikes worker admission refusals.
//!
//! [`ReservationTracker`] drops a reservation ONLY when a telemetry batch from that
//! worker explicitly reports `last_applied_sequence >= shard_seq` for THIS shard
//! (or when the placement is explicitly refused, cancelled, failed, or exited).
//! Out-of-order / stale telemetry batches never drop newer reservations.

use std::collections::{HashMap, HashSet};

use rvisor_protocol::{JobId, LeaseTerm, ShardId, WorkerId};

use crate::table::{REGION_FLAG_HOST_ELIGIBLE, WorkerTable};

/// A single unreflected in-flight placement reservation held by this shard.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ShardReservation {
    pub worker_id: WorkerId,
    pub shard_seq: u64,
    pub job_id: JobId,
    pub cpu_millis: u32,
    pub memory_mib: u32,
}

/// Aggregated unreflected reservations for a single worker on this shard.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkerReservedTotals {
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub active_jobs: u32,
}

/// Per-shard placement sequence watermark reported inside a worker telemetry batch.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ShardWatermark {
    pub shard_id: ShardId,
    /// Highest placement sequence from `shard_id` already reflected in this telemetry sample.
    pub last_applied_sequence: u64,
}

/// Batched capacity and liveness telemetry emitted by a worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerTelemetryBatch {
    pub worker_id: WorkerId,
    pub lease_term: LeaseTerm,
    /// Strictly increasing per-worker telemetry batch sequence number (`0` disables seq gating).
    pub telemetry_seq: u64,
    /// Worker observation timestamp in milliseconds.
    pub observed_at_ms: u64,
    pub free_cpu_millis: u32,
    pub free_memory_mib: u32,
    pub active_jobs: u32,
    pub draining: bool,
    pub reclaim_notice_ms: u32,
    /// Per-shard watermarks stating which placements are already reflected in `free_*` / `active_jobs`.
    pub shard_watermarks: Vec<ShardWatermark>,
}

/// Result of reconciling a [`WorkerTelemetryBatch`] against [`ReservationTracker`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TelemetryReconcileOutcome {
    /// Telemetry accepted and reconciled against per-shard watermarks.
    Applied {
        dropped_reservations: usize,
        remaining_reservations: usize,
        effective_watermark: u64,
    },
    /// Batch carried a `LeaseTerm` that does not match the worker's active lease; ignored.
    IgnoredStaleLease,
    /// Batch carried an older or duplicate `telemetry_seq` than already processed; ignored so
    /// out-of-order or replayed telemetry never regresses capacity or drops newer reservations.
    IgnoredStaleTelemetrySeq,
}

#[derive(Clone, Debug)]
struct WorkerReservationState {
    entries: Vec<ShardReservation>,
    high_watermark_applied: u64,
    last_lease_term: LeaseTerm,
    last_telemetry_seq: u64,
    totals: WorkerReservedTotals,
    observed_shards: Vec<ShardId>,
}

impl Default for WorkerReservationState {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            high_watermark_applied: 0,
            last_lease_term: LeaseTerm(0),
            last_telemetry_seq: 0,
            totals: WorkerReservedTotals::default(),
            observed_shards: Vec::new(),
        }
    }
}

impl WorkerReservationState {
    fn recompute_totals(&mut self) {
        let mut cpu = 0u32;
        let mut mem = 0u32;
        for entry in &self.entries {
            cpu = cpu.saturating_add(entry.cpu_millis);
            mem = mem.saturating_add(entry.memory_mib);
        }
        self.totals = WorkerReservedTotals {
            cpu_millis: cpu,
            memory_mib: mem,
            active_jobs: u32::try_from(self.entries.len()).unwrap_or(u32::MAX),
        };
    }
}

/// Per-shard in-flight reservation table reconciled strictly by worker telemetry watermarks.
#[derive(Clone, Debug)]
pub struct ReservationTracker {
    shard_id: ShardId,
    next_seq: u64,
    per_worker: HashMap<WorkerId, WorkerReservationState>,
}

impl ReservationTracker {
    /// Create a fresh tracker for `shard_id`.
    pub fn new(shard_id: ShardId) -> Self {
        Self {
            shard_id,
            next_seq: 1,
            per_worker: HashMap::new(),
        }
    }

    /// Return the owning shard identifier.
    #[inline]
    pub const fn shard_id(&self) -> ShardId {
        self.shard_id
    }

    /// Allocate the next monotonic `shard_seq`, record a reservation for `worker_id`,
    /// and return the assigned `shard_seq`.
    pub fn record(
        &mut self,
        worker_id: WorkerId,
        job_id: JobId,
        cpu_millis: u32,
        memory_mib: u32,
    ) -> u64 {
        let seq = self.next_seq;
        assert!(
            seq != 0 && seq < u64::MAX,
            "ReservationTracker shard_seq u64 sequence space exhausted"
        );
        self.next_seq = seq + 1;
        let _ = self.record_with_seq(worker_id, seq, job_id, cpu_millis, memory_mib);
        seq
    }

    /// Record a reservation with an explicit `shard_seq`.
    ///
    /// Returns `true` if a new reservation was recorded, or `false` if:
    /// - `shard_seq` is `0` or `u64::MAX` (reserved sentinels; never saturates `next_seq`),
    /// - telemetry for `worker_id` has already reported `high_watermark_applied >= shard_seq`, or
    /// - `(worker_id, shard_seq)` is already present (idempotent; never double-counts totals).
    pub fn record_with_seq(
        &mut self,
        worker_id: WorkerId,
        shard_seq: u64,
        job_id: JobId,
        cpu_millis: u32,
        memory_mib: u32,
    ) -> bool {
        if shard_seq == 0 || shard_seq == u64::MAX {
            return false;
        }
        let state = self.per_worker.entry(worker_id).or_default();
        if shard_seq <= state.high_watermark_applied {
            return false;
        }
        if state.entries.iter().any(|e| e.shard_seq == shard_seq) {
            return false;
        }
        if shard_seq >= self.next_seq {
            self.next_seq = shard_seq.saturating_add(1);
        }
        state.entries.push(ShardReservation {
            worker_id,
            shard_seq,
            job_id,
            cpu_millis,
            memory_mib,
        });
        state.totals.cpu_millis = state.totals.cpu_millis.saturating_add(cpu_millis);
        state.totals.memory_mib = state.totals.memory_mib.saturating_add(memory_mib);
        state.totals.active_jobs = state.totals.active_jobs.saturating_add(1);
        true
    }

    /// Advance the active `LeaseTerm` tracked for `worker_id` on worker join/rejoin.
    ///
    /// Resets per-session `last_telemetry_seq` to `0` so telemetry emitted by a restarted or
    /// rejoined worker under a newer `LeaseTerm` is never blackholed, while preserving any
    /// in-flight unreflected reservations.
    pub fn advance_lease_term(&mut self, worker_id: WorkerId, lease_term: LeaseTerm) {
        if let Some(state) = self.per_worker.get_mut(&worker_id)
            && lease_term > state.last_lease_term
        {
            state.last_telemetry_seq = 0;
            state.last_lease_term = lease_term;
            state.observed_shards.clear();
        }
    }

    /// Explicitly release a reservation by `(worker_id, shard_seq)` (e.g. refusal, cancel,
    /// failed commit rollback, or terminal exit before telemetry reflects it).
    pub fn release_by_seq(&mut self, worker_id: WorkerId, shard_seq: u64) -> bool {
        let Some(state) = self.per_worker.get_mut(&worker_id) else {
            return false;
        };
        let Some(pos) = state.entries.iter().position(|e| e.shard_seq == shard_seq) else {
            return false;
        };
        state.entries.swap_remove(pos);
        state.recompute_totals();
        true
    }

    /// Explicitly release the newest unreflected reservation matching `(worker_id, job_id)`.
    pub fn release_by_job(&mut self, worker_id: WorkerId, job_id: JobId) -> bool {
        let Some(state) = self.per_worker.get_mut(&worker_id) else {
            return false;
        };
        let Some(pos) = state.entries.iter().rposition(|e| e.job_id == job_id) else {
            return false;
        };
        state.entries.swap_remove(pos);
        state.recompute_totals();
        true
    }

    /// Reconcile a [`WorkerTelemetryBatch`] against this shard's in-flight reservations.
    ///
    /// - Rejects any `batch.lease_term != current_lease_term`.
    /// - Resets `last_telemetry_seq` whenever `batch.lease_term` advances past the worker's
    ///   previously seen `LeaseTerm` (e.g. after a worker rejoin).
    /// - Rejects stale or duplicate non-zero `telemetry_seq` batches (`<= last_telemetry_seq`).
    /// - Takes the maximum `last_applied_sequence` across all matching `shard_watermarks`
    ///   entries for `self.shard_id` and drops ONLY reservations with `shard_seq <= watermark`.
    /// - If this shard is absent from `shard_watermarks`, drops ZERO reservations.
    pub fn reconcile_telemetry(
        &mut self,
        batch: &WorkerTelemetryBatch,
        current_lease_term: LeaseTerm,
    ) -> TelemetryReconcileOutcome {
        if batch.lease_term != current_lease_term {
            return TelemetryReconcileOutcome::IgnoredStaleLease;
        }
        let state = self.per_worker.entry(batch.worker_id).or_default();
        if batch.lease_term > state.last_lease_term {
            state.last_telemetry_seq = 0;
            state.last_lease_term = batch.lease_term;
            state.observed_shards.clear();
        }
        if batch.telemetry_seq != 0 && batch.telemetry_seq <= state.last_telemetry_seq {
            return TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq;
        }
        if batch.telemetry_seq > state.last_telemetry_seq {
            state.last_telemetry_seq = batch.telemetry_seq;
        }

        for wm in &batch.shard_watermarks {
            if !state.observed_shards.contains(&wm.shard_id) {
                state.observed_shards.push(wm.shard_id);
            }
        }

        if let Some(max_wm) = batch
            .shard_watermarks
            .iter()
            .filter(|wm| wm.shard_id == self.shard_id)
            .map(|wm| wm.last_applied_sequence)
            .max()
            && max_wm > state.high_watermark_applied
        {
            state.high_watermark_applied = max_wm;
        }

        let watermark = state.high_watermark_applied;
        let before = state.entries.len();
        state.entries.retain(|r| r.shard_seq > watermark);
        let dropped = before - state.entries.len();
        if dropped > 0 {
            state.recompute_totals();
        }

        TelemetryReconcileOutcome::Applied {
            dropped_reservations: dropped,
            remaining_reservations: state.entries.len(),
            effective_watermark: watermark,
        }
    }

    /// Return the aggregated unreflected reserved totals for `worker_id`.
    #[inline]
    pub fn totals_for(&self, worker_id: WorkerId) -> WorkerReservedTotals {
        self.per_worker
            .get(&worker_id)
            .map_or(WorkerReservedTotals::default(), |s| s.totals)
    }

    /// Return the highest applied sequence watermark seen from `worker_id` for this shard.
    #[inline]
    pub fn high_watermark_for(&self, worker_id: WorkerId) -> u64 {
        self.per_worker
            .get(&worker_id)
            .map_or(0, |s| s.high_watermark_applied)
    }

    /// Return all currently active unreflected reservations for `worker_id`.
    pub fn active_for(&self, worker_id: WorkerId) -> &[ShardReservation] {
        self.per_worker
            .get(&worker_id)
            .map_or(&[], |s| s.entries.as_slice())
    }

    /// Iterate over every worker that currently holds non-zero unreflected reservations.
    pub fn iter_nonzero_totals(
        &self,
    ) -> impl Iterator<Item = (WorkerId, WorkerReservedTotals)> + '_ {
        self.per_worker.iter().filter_map(|(&wid, st)| {
            (st.totals.active_jobs > 0 || st.totals.cpu_millis > 0 || st.totals.memory_mib > 0)
                .then_some((wid, st.totals))
        })
    }

    /// Snapshot all active unreflected reservations across all workers (deterministically sorted).
    pub fn snapshot_all(&self) -> Vec<ShardReservation> {
        let mut all: Vec<ShardReservation> = self
            .per_worker
            .values()
            .flat_map(|s| s.entries.iter().copied())
            .collect();
        all.sort_unstable_by_key(|r| (r.worker_id, r.shard_seq));
        all
    }

    /// Total number of unreflected reservations currently held across all workers.
    pub fn total_count(&self) -> usize {
        self.per_worker.values().map(|s| s.entries.len()).sum()
    }

    /// Clear worker telemetry sequence tracking on a worker disconnect/eviction while
    /// keeping any explicit live reservations consistent with caller policy.
    pub fn clear_worker(&mut self, worker_id: WorkerId) {
        self.per_worker.remove(&worker_id);
    }

    /// Count distinct [`ShardId`]s observed in `shard_watermarks` across currently eligible workers
    /// in `table`, union `{self.shard_id}`, clamped to `1..=u16::MAX`.
    ///
    /// Workers that have been removed from `table` or are currently ineligible (draining, expired
    /// lease, non-compliant) are excluded automatically.
    pub fn telemetry_shard_count(&self, table: &WorkerTable) -> u16 {
        let eligible = |idx: usize| table.region_flags[idx] & REGION_FLAG_HOST_ELIGIBLE != 0;
        let mut seen: Option<HashSet<ShardId>> = None;
        for (&wid, st) in &self.per_worker {
            if st.observed_shards.is_empty() {
                continue;
            }
            if !table.index_of(wid).is_some_and(eligible) {
                continue;
            }
            for &sid in &st.observed_shards {
                if sid != self.shard_id {
                    let set = seen.get_or_insert_with(|| {
                        let mut s = HashSet::new();
                        s.insert(self.shard_id);
                        s
                    });
                    set.insert(sid);
                }
            }
        }
        seen.map_or(1, |s| u16::try_from(s.len()).unwrap_or(u16::MAX).max(1))
    }

    /// Compute effective free capacity `(free_cpu, free_mem, active_jobs)` for `worker_id`
    /// given telemetry-reported base figures.
    #[inline]
    pub fn apply_to_capacity(
        &self,
        worker_id: WorkerId,
        telemetry_free_cpu: u32,
        telemetry_free_mem: u32,
        telemetry_active_jobs: u32,
    ) -> (u32, u32, u32) {
        let r = self.totals_for(worker_id);
        (
            telemetry_free_cpu.saturating_sub(r.cpu_millis),
            telemetry_free_mem.saturating_sub(r.memory_mib),
            telemetry_active_jobs.saturating_add(r.active_jobs),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watermark_reconciliation_never_drops_unreflected_or_out_of_order_reservations() {
        let mut tracker = ReservationTracker::new(3);
        let wid = 77;
        let lt = LeaseTerm(1);

        let seq1 = tracker.record(wid, JobId::new(3, 1), 1000, 1024);
        let seq2 = tracker.record(wid, JobId::new(3, 2), 1500, 2048);
        assert_eq!(seq1, 1);
        assert_eq!(seq2, 2);
        assert_eq!(
            tracker.totals_for(wid),
            WorkerReservedTotals {
                cpu_millis: 2500,
                memory_mib: 3072,
                active_jobs: 2,
            }
        );

        // Telemetry sampled BEFORE either placement (watermark missing for shard 3).
        let t0 = WorkerTelemetryBatch {
            worker_id: wid,
            lease_term: lt,
            telemetry_seq: 1,
            observed_at_ms: 100,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
            draining: false,
            reclaim_notice_ms: 0,
            shard_watermarks: vec![ShardWatermark {
                shard_id: 9,
                last_applied_sequence: 99,
            }],
        };
        assert_eq!(
            tracker.reconcile_telemetry(&t0, lt),
            TelemetryReconcileOutcome::Applied {
                dropped_reservations: 0,
                remaining_reservations: 2,
                effective_watermark: 0,
            }
        );
        assert_eq!(
            tracker.apply_to_capacity(wid, 4000, 8192, 0),
            (1500, 5120, 2)
        );

        // Telemetry reflecting ONLY seq1 (watermark = 1).
        let t1 = WorkerTelemetryBatch {
            worker_id: wid,
            lease_term: lt,
            telemetry_seq: 3,
            observed_at_ms: 200,
            free_cpu_millis: 3000,
            free_memory_mib: 7168,
            active_jobs: 1,
            draining: false,
            reclaim_notice_ms: 0,
            shard_watermarks: vec![ShardWatermark {
                shard_id: 3,
                last_applied_sequence: 1,
            }],
        };
        assert_eq!(
            tracker.reconcile_telemetry(&t1, lt),
            TelemetryReconcileOutcome::Applied {
                dropped_reservations: 1,
                remaining_reservations: 1,
                effective_watermark: 1,
            }
        );
        assert_eq!(
            tracker.apply_to_capacity(wid, 3000, 7168, 1),
            (1500, 5120, 2)
        );

        // Out-of-order older telemetry_seq=2 arrives late -> ignored completely!
        let stale = WorkerTelemetryBatch {
            telemetry_seq: 2,
            ..t0.clone()
        };
        assert_eq!(
            tracker.reconcile_telemetry(&stale, lt),
            TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq
        );
        assert_eq!(tracker.total_count(), 1);

        // Newer telemetry_seq=4 reflecting seq2 (watermark = 2) drops seq2.
        let t2 = WorkerTelemetryBatch {
            telemetry_seq: 4,
            observed_at_ms: 300,
            free_cpu_millis: 1500,
            free_memory_mib: 5120,
            active_jobs: 2,
            shard_watermarks: vec![ShardWatermark {
                shard_id: 3,
                last_applied_sequence: 2,
            }],
            ..t1
        };
        assert_eq!(
            tracker.reconcile_telemetry(&t2, lt),
            TelemetryReconcileOutcome::Applied {
                dropped_reservations: 1,
                remaining_reservations: 0,
                effective_watermark: 2,
            }
        );
        assert_eq!(
            tracker.apply_to_capacity(wid, 1500, 5120, 2),
            (1500, 5120, 2)
        );
    }

    #[test]
    fn rejoin_lease_term_reset_duplicate_seq_and_record_with_seq_guards() {
        let mut tracker = ReservationTracker::new(4);
        let wid = 99;
        let lt1 = LeaseTerm(1);
        let lt2 = LeaseTerm(2);

        // Guard invalid sentinel sequences (0 and u64::MAX) without saturating next_seq.
        assert!(!tracker.record_with_seq(wid, 0, JobId::new(4, 10), 500, 512));
        assert!(!tracker.record_with_seq(wid, u64::MAX, JobId::new(4, 11), 500, 512));
        assert_eq!(tracker.total_count(), 0);

        // Normal allocation still starts at 1 (not poisoned by u64::MAX).
        let seq1 = tracker.record(wid, JobId::new(4, 1), 1000, 1024);
        assert_eq!(seq1, 1);

        // Duplicate (worker_id, shard_seq) is idempotent and NEVER double-counts totals.
        assert!(!tracker.record_with_seq(wid, seq1, JobId::new(4, 1), 1000, 1024));
        assert_eq!(
            tracker.totals_for(wid),
            WorkerReservedTotals {
                cpu_millis: 1000,
                memory_mib: 1024,
                active_jobs: 1,
            }
        );

        let seq2 = tracker.record(wid, JobId::new(4, 2), 500, 512);
        let seq3 = tracker.record(wid, JobId::new(4, 3), 500, 512);
        assert_eq!(seq2, 2);
        assert_eq!(seq3, 3);

        // Telemetry seq=50 under LeaseTerm(1) with duplicate shard_watermarks takes `.max()`.
        let b1 = WorkerTelemetryBatch {
            worker_id: wid,
            lease_term: lt1,
            telemetry_seq: 50,
            observed_at_ms: 1000,
            free_cpu_millis: 3000,
            free_memory_mib: 7168,
            active_jobs: 1,
            draining: false,
            reclaim_notice_ms: 0,
            shard_watermarks: vec![
                ShardWatermark {
                    shard_id: 4,
                    last_applied_sequence: 0,
                },
                ShardWatermark {
                    shard_id: 4,
                    last_applied_sequence: 2,
                },
                ShardWatermark {
                    shard_id: 4,
                    last_applied_sequence: 1,
                },
            ],
        };
        assert_eq!(
            tracker.reconcile_telemetry(&b1, lt1),
            TelemetryReconcileOutcome::Applied {
                dropped_reservations: 2,
                remaining_reservations: 1,
                effective_watermark: 2,
            }
        );

        // Duplicate non-zero telemetry_seq=50 is rejected.
        assert_eq!(
            tracker.reconcile_telemetry(&b1, lt1),
            TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq
        );

        // Mismatched future lease_term != current_lease_term is rejected.
        let b_future = WorkerTelemetryBatch {
            lease_term: lt2,
            telemetry_seq: 1,
            ..b1.clone()
        };
        assert_eq!(
            tracker.reconcile_telemetry(&b_future, lt1),
            TelemetryReconcileOutcome::IgnoredStaleLease
        );

        // Worker rejoins under LeaseTerm(2) and resets telemetry_seq to 1: MUST be accepted!
        let b_rejoin = WorkerTelemetryBatch {
            lease_term: lt2,
            telemetry_seq: 1,
            observed_at_ms: 2000,
            shard_watermarks: vec![ShardWatermark {
                shard_id: 4,
                last_applied_sequence: 3,
            }],
            ..b1
        };
        assert_eq!(
            tracker.reconcile_telemetry(&b_rejoin, lt2),
            TelemetryReconcileOutcome::Applied {
                dropped_reservations: 1,
                remaining_reservations: 0,
                effective_watermark: 3,
            }
        );
        // Duplicate telemetry_seq=1 under LeaseTerm(2) is rejected.
        assert_eq!(
            tracker.reconcile_telemetry(&b_rejoin, lt2),
            TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq
        );
    }
}
