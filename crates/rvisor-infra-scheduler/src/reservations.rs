//! Per-shard watermark-reconciled reservation tracking (`M5 C3`, `A:F17.2`).
//!
//! When this scheduler shard places a job onto a worker, it records an in-flight
//! [`ShardReservation`] tagged with a strictly monotonic `shard_seq`. Because
//! worker telemetry is batched and may be sampled *before* a placement arrives at
//! the worker, naive "clear reservations on telemetry arrival" undercounts in-flight
//! placements and spikes worker admission refusals (`A:F17.2`).
//!
//! [`ReservationTracker`] drops a reservation ONLY when a telemetry batch from that
//! worker explicitly reports `last_applied_sequence >= shard_seq` for THIS shard
//! (or when the placement is explicitly refused, cancelled, failed, or exited).
//! Out-of-order / stale telemetry batches never drop newer reservations.

use std::collections::HashMap;

use rvisor_protocol::{JobId, LeaseTerm, ShardId, WorkerId};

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

/// Batched capacity and liveness telemetry emitted by a worker (`contracts.md` §§5, 7).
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
    /// Batch carried an older `LeaseTerm` than the worker's active lease; ignored.
    IgnoredStaleLease,
    /// Batch carried an older `telemetry_seq` than already processed; ignored so
    /// out-of-order telemetry never regresses capacity or drops newer reservations.
    IgnoredStaleTelemetrySeq,
}

#[derive(Clone, Debug, Default)]
struct WorkerReservationState {
    entries: Vec<ShardReservation>,
    high_watermark_applied: u64,
    last_telemetry_seq: u64,
    totals: WorkerReservedTotals,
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

/// Per-shard in-flight reservation table reconciled strictly by worker telemetry watermarks (`A:F17.2`).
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
        self.next_seq = self.next_seq.saturating_add(1);
        self.record_with_seq(worker_id, seq, job_id, cpu_millis, memory_mib);
        seq
    }

    /// Record a reservation with an explicit `shard_seq`.
    ///
    /// If telemetry for `worker_id` has already reported `high_watermark_applied >= shard_seq`,
    /// the placement is already reflected in telemetry and is not re-reserved.
    pub fn record_with_seq(
        &mut self,
        worker_id: WorkerId,
        shard_seq: u64,
        job_id: JobId,
        cpu_millis: u32,
        memory_mib: u32,
    ) {
        if shard_seq >= self.next_seq {
            self.next_seq = shard_seq.saturating_add(1);
        }
        let state = self.per_worker.entry(worker_id).or_default();
        if shard_seq <= state.high_watermark_applied {
            return;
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

    /// Reconcile a [`WorkerTelemetryBatch`] against this shard's in-flight reservations (`A:F17.2`).
    ///
    /// - Rejects stale `LeaseTerm` and stale out-of-order `telemetry_seq` batches.
    /// - Drops ONLY reservations with `shard_seq <= last_applied_sequence` for `self.shard_id`.
    /// - If this shard is absent from `shard_watermarks`, drops ZERO reservations.
    pub fn reconcile_telemetry(
        &mut self,
        batch: &WorkerTelemetryBatch,
        current_lease_term: LeaseTerm,
    ) -> TelemetryReconcileOutcome {
        if batch.lease_term < current_lease_term {
            return TelemetryReconcileOutcome::IgnoredStaleLease;
        }
        let state = self.per_worker.entry(batch.worker_id).or_default();
        if batch.telemetry_seq != 0 && batch.telemetry_seq < state.last_telemetry_seq {
            return TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq;
        }
        if batch.telemetry_seq > state.last_telemetry_seq {
            state.last_telemetry_seq = batch.telemetry_seq;
        }

        if let Some(wm) = batch
            .shard_watermarks
            .iter()
            .find(|wm| wm.shard_id == self.shard_id)
            && wm.last_applied_sequence > state.high_watermark_applied
        {
            state.high_watermark_applied = wm.last_applied_sequence;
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
}
