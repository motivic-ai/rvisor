//! Pure state machine bridging `rvisor-infra-membership` snapshots/events into
//! [`WorkerTable`], [`ReservationTracker`], and regional blackout notifications.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_membership::{
    EventSubscription, MembershipEvent, RegionStatusEvent, RenewLeaseOutcome, WorkerRecord,
    WorkerStatus,
};
use rvisor_protocol::{LeaseTerm, ShapeClassId, WorkerId};

use crate::scheduler::MAX_LEASE_DURATION_MS;

use crate::reservations::ReservationTracker;
use crate::table::{
    DEFAULT_JOIN_SHAPE_CLASS, WorkerHostMeta, WorkerLocality, WorkerRow, WorkerTable,
};

use super::config::{
    AtomicBridgeStats, MIN_SNAPSHOT_REFRESH_INTERVAL, MembershipBridgeConfig, MembershipBridgeStats,
};
use super::loops::{MembershipBridgeHandle, run_bridge_loop};
use super::{MembershipWorkerSink, membership_locality_to_worker_locality};

/// while `Draining` and `Departed` are irreversible forward transitions
/// (`Active | Cordoned -> Draining -> Departed`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum WorkerPhase {
    Active = 0,
    Cordoned = 1,
    Draining = 2,
    Departed = 3,
}

impl WorkerPhase {
    const fn blocks_placement(self) -> bool {
        !matches!(self, Self::Active)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct WorkerFenceState {
    lease_term: LeaseTerm,
    lease_renewal_seq: u64,
    lease_duration_ms: u64,
    phase: WorkerPhase,
}

/// Exact state transition committed into [`WorkerTable`] / [`ReservationTracker`],
/// used to drive [`MembershipWorkerSink`] callbacks without split-brain deadlines
/// or spurious/stale notifications.
#[derive(Clone, Debug)]
pub(super) enum AppliedTransition {
    Synced {
        record: Box<WorkerRecord>,
        locality: WorkerLocality,
        lease_expires_at: Instant,
        became_draining: bool,
    },
    Cordoned,
    Uncordoned,
    Draining {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
    Departed {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
    RegionStatusChanged(RegionStatusEvent),
}

/// Summary of mutations applied during a single snapshot reconciliation pass.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SnapshotReconcileSummary {
    pub upserted: usize,
    pub evicted: usize,
    pub stale_ignored: usize,
}

/// Stateful membership-to-scheduler translator and live bridge launcher.
///
/// Can be driven directly in deterministic unit tests via [`Self::apply_snapshot`],
/// [`Self::apply_event`], and [`Self::apply_renew_outcome`], or spawned on a background
/// thread via [`Self::spawn`] / [`Self::spawn_for_tables`] /
/// [`crate::SchedulerServer::attach_membership_bridge`].
#[derive(Clone, Debug)]
pub struct MembershipWorkerBridge {
    default_shape_class: ShapeClassId,
    observed: HashMap<WorkerId, WorkerFenceState>,
    pub(super) stats: MembershipBridgeStats,
}

impl Default for MembershipWorkerBridge {
    fn default() -> Self {
        Self::new(DEFAULT_JOIN_SHAPE_CLASS)
    }
}

impl MembershipWorkerBridge {
    /// Construct a fresh bridge translator with the given default [`ShapeClassId`].
    pub fn new(default_shape_class: ShapeClassId) -> Self {
        Self {
            default_shape_class,
            observed: HashMap::new(),
            stats: MembershipBridgeStats::default(),
        }
    }

    /// Spawn a background membership bridge updating `sink` with RAII shutdown.
    pub fn spawn<S: MembershipWorkerSink>(
        config: MembershipBridgeConfig,
        sink: S,
    ) -> io::Result<MembershipBridgeHandle> {
        config.validate()?;
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let stats = Arc::new(AtomicBridgeStats::default());
        let active_sub: Arc<Mutex<Option<Arc<EventSubscription>>>> = Arc::new(Mutex::new(None));

        let stop_bg = Arc::clone(&stop);
        let wake_bg = Arc::clone(&wake);
        let stats_bg = Arc::clone(&stats);
        let active_sub_bg = Arc::clone(&active_sub);

        let handle = thread::Builder::new()
            .name("rvisor-sched-mb-bridge".into())
            .spawn(move || {
                run_bridge_loop(config, sink, stop_bg, wake_bg, stats_bg, active_sub_bg);
            })?;

        Ok(MembershipBridgeHandle {
            stop,
            wake,
            stats,
            active_sub,
            thread: Mutex::new(Some(handle)),
        })
    }

    /// Spawn a background membership bridge directly updating standalone
    /// `(WorkerTable, ReservationTracker)` locks with RAII shutdown.
    pub fn spawn_for_tables(
        config: MembershipBridgeConfig,
        table: Arc<Mutex<WorkerTable>>,
        reservations: Arc<Mutex<ReservationTracker>>,
    ) -> io::Result<MembershipBridgeHandle> {
        Self::spawn(config, (table, reservations))
    }

    /// Snapshot cumulative bridge statistics.
    pub fn stats(&self) -> MembershipBridgeStats {
        self.stats
    }

    /// Return the highest monotonic [`LeaseTerm`] observed for `worker_id`, if any.
    pub fn observed_lease_term(&self, worker_id: WorkerId) -> Option<LeaseTerm> {
        self.observed.get(&worker_id).map(|s| s.lease_term)
    }

    /// Compute the effective periodic snapshot refresh interval clamped to
    /// `<= min_active_lease_duration_ms / 3` (with a 50ms floor unless `configured`
    /// is explicitly smaller) so C0 lease renewals are always observed before local
    /// deadlines expire.
    pub fn effective_snapshot_refresh_interval(&self, configured: Duration) -> Duration {
        let mut interval = configured;
        let min_live_ms = self
            .observed
            .values()
            .filter(|st| st.phase != WorkerPhase::Departed && st.lease_duration_ms > 0)
            .map(|st| st.lease_duration_ms)
            .min();
        if let Some(min_ms) = min_live_ms {
            let ttl_cap = Duration::from_millis((min_ms / 3).max(1));
            interval = interval.min(ttl_cap).max(MIN_SNAPSHOT_REFRESH_INTERVAL);
        }
        interval.min(configured)
    }

    /// Reconcile a full worker snapshot from C0 membership into `table` and `reservations`.
    ///
    /// - Upserts every live (`Active` / `Draining`) worker respecting monotonic `LeaseTerm` fencing.
    /// - Records `Departed` tombstones in the fence map so queued pre-snapshot `WorkerJoined`
    ///   events can never resurrect a departed worker, without spuriously counting historical
    ///   departures that were never live in this bridge.
    /// - Evicts any previously bridged non-departed worker absent from `workers` and clears
    ///   its pending reservations (handling departures that occurred while disconnected).
    pub fn apply_snapshot(
        &mut self,
        workers: &[WorkerRecord],
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> SnapshotReconcileSummary {
        let (summary, _) = self.apply_snapshot_with_deltas(workers, table, reservations, now);
        summary
    }

    pub(super) fn apply_snapshot_with_deltas(
        &mut self,
        workers: &[WorkerRecord],
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> (SnapshotReconcileSummary, Vec<AppliedTransition>) {
        let mut summary = SnapshotReconcileSummary::default();
        let mut deltas = Vec::new();
        let mut live_ids: HashSet<WorkerId> = HashSet::with_capacity(workers.len());

        for rec in workers {
            if !rec.status.is_departed() {
                live_ids.insert(rec.worker_id);
            }
            match self.apply_worker_record_inner(rec, table, reservations, now, true) {
                RecordApplyOutcome::Applied(delta) => {
                    summary.upserted += 1;
                    deltas.push(delta);
                }
                RecordApplyOutcome::Evicted(delta) => {
                    summary.evicted += 1;
                    deltas.push(delta);
                }
                RecordApplyOutcome::Unchanged | RecordApplyOutcome::HistoricalDeparted => {}
                RecordApplyOutcome::StaleIgnored => summary.stale_ignored += 1,
            }
        }

        // Evict any previously active/draining bridged workers missing from the authoritative snapshot.
        let missing_ids: Vec<(WorkerId, LeaseTerm)> = self
            .observed
            .iter()
            .filter_map(|(&wid, st)| {
                (st.phase != WorkerPhase::Departed && !live_ids.contains(&wid))
                    .then_some((wid, st.lease_term))
            })
            .collect();

        for (wid, lt) in missing_ids {
            if let Some(st) = self.observed.get_mut(&wid) {
                st.phase = WorkerPhase::Departed;
            }
            table.remove(wid);
            reservations.clear_worker(wid);
            self.stats.workers_departed = self.stats.workers_departed.saturating_add(1);
            summary.evicted += 1;
            deltas.push(AppliedTransition::Departed {
                worker_id: wid,
                lease_term: lt,
            });
        }

        self.stats.snapshots_synced = self.stats.snapshots_synced.saturating_add(1);
        (summary, deltas)
    }

    /// Apply a single live [`MembershipEvent`] into `table` and `reservations`.
    ///
    /// Returns `true` if the event mutated state, or `false` if it was ignored (e.g. stale
    /// `LeaseTerm`, unchanged replay, already departed, or non-worker group event).
    pub fn apply_event(
        &mut self,
        event: &MembershipEvent,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> bool {
        self.apply_event_with_delta(event, table, reservations, now)
            .is_some()
    }

    pub(super) fn apply_event_with_delta(
        &mut self,
        event: &MembershipEvent,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> Option<AppliedTransition> {
        match event {
            MembershipEvent::WorkerJoined(rec) => {
                match self.apply_worker_record_inner(rec, table, reservations, now, false) {
                    RecordApplyOutcome::Applied(delta) | RecordApplyOutcome::Evicted(delta) => {
                        self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                        Some(delta)
                    }
                    RecordApplyOutcome::Unchanged
                    | RecordApplyOutcome::HistoricalDeparted
                    | RecordApplyOutcome::StaleIgnored => None,
                }
            }
            MembershipEvent::WorkerCordoned {
                worker_id,
                lease_term,
            } => {
                let delta = self.apply_cordoned_inner(*worker_id, *lease_term, table)?;
                self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                Some(delta)
            }
            MembershipEvent::WorkerUncordoned {
                worker_id,
                lease_term,
            } => {
                let delta = self.apply_uncordoned_inner(*worker_id, *lease_term, table)?;
                self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                Some(delta)
            }
            MembershipEvent::WorkerDraining {
                worker_id,
                lease_term,
                ..
            } => {
                let delta = self.apply_draining_inner(*worker_id, *lease_term, table)?;
                self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                Some(delta)
            }
            MembershipEvent::WorkerDeparted {
                worker_id,
                lease_term,
                ..
            } => {
                let delta =
                    self.apply_departed_inner(*worker_id, *lease_term, table, reservations)?;
                self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                Some(delta)
            }
            MembershipEvent::GroupReplicasUpdated { .. } => None,
            MembershipEvent::RegionStatusChanged(region_event) => {
                self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                Some(AppliedTransition::RegionStatusChanged(region_event.clone()))
            }
        }
    }

    /// Apply a committed [`RenewLeaseOutcome`] directly, extending the worker's monotonic
    /// lease deadline and propagating draining state while enforcing monotonic
    /// `(LeaseTerm, lease_renewal_seq)` fencing.
    pub fn apply_renew_outcome(
        &mut self,
        outcome: &RenewLeaseOutcome,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> bool {
        if let Some(prev) = self.observed.get(&outcome.worker_id) {
            if outcome.lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return false;
            }
            if outcome.lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return false;
            }
            if outcome.lease_term == prev.lease_term
                && outcome.lease_renewal_seq <= prev.lease_renewal_seq
            {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return false;
            }
        }

        if outcome.status.is_departed() {
            return self
                .apply_departed_inner(outcome.worker_id, outcome.lease_term, table, reservations)
                .is_some();
        }

        let Some(expires_at) = compute_lease_deadline(now, outcome.lease_duration_ms) else {
            return false;
        };

        let incoming_phase = match outcome.status {
            WorkerStatus::Active => WorkerPhase::Active,
            WorkerStatus::Cordoned => WorkerPhase::Cordoned,
            WorkerStatus::Draining { .. } => WorkerPhase::Draining,
            WorkerStatus::Departed { .. } => WorkerPhase::Departed,
        };

        let prev = self.observed.get(&outcome.worker_id).copied();
        let effective_phase = match prev {
            Some(p) if p.lease_term == outcome.lease_term && p.phase >= WorkerPhase::Draining => {
                p.phase.max(incoming_phase)
            }
            _ => incoming_phase,
        };
        let became_draining = effective_phase == WorkerPhase::Draining
            && prev.is_none_or(|p| {
                p.lease_term != outcome.lease_term || p.phase < WorkerPhase::Draining
            });

        self.observed.insert(
            outcome.worker_id,
            WorkerFenceState {
                lease_term: outcome.lease_term,
                lease_renewal_seq: outcome.lease_renewal_seq,
                lease_duration_ms: outcome.lease_duration_ms,
                phase: effective_phase,
            },
        );

        reservations.advance_lease_term(outcome.worker_id, outcome.lease_term);
        let updated_deadline = table.set_lease_expires_at(outcome.worker_id, expires_at);
        if effective_phase.blocks_placement() {
            table.set_draining(outcome.worker_id, true);
        } else if prev.is_some_and(|p| p.phase == WorkerPhase::Cordoned) {
            table.set_draining(outcome.worker_id, false);
        }
        if updated_deadline {
            self.stats.workers_renewed = self.stats.workers_renewed.saturating_add(1);
            if became_draining {
                self.stats.workers_draining = self.stats.workers_draining.saturating_add(1);
            }
            self.stats.events_applied = self.stats.events_applied.saturating_add(1);
        }
        updated_deadline
    }

    fn apply_worker_record_inner(
        &mut self,
        rec: &WorkerRecord,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
        from_snapshot: bool,
    ) -> RecordApplyOutcome {
        let incoming_phase = match rec.status {
            WorkerStatus::Active => WorkerPhase::Active,
            WorkerStatus::Cordoned => WorkerPhase::Cordoned,
            WorkerStatus::Draining { .. } => WorkerPhase::Draining,
            WorkerStatus::Departed { .. } => WorkerPhase::Departed,
        };

        let prev_fence = self.observed.get(&rec.worker_id).copied();
        if let Some(prev) = prev_fence {
            if rec.lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return RecordApplyOutcome::StaleIgnored;
            }
            if rec.lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                if incoming_phase == WorkerPhase::Departed {
                    // Idempotent repeat of an already-recorded departed tombstone in snapshots.
                    return RecordApplyOutcome::HistoricalDeparted;
                }
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return RecordApplyOutcome::StaleIgnored;
            }
        }

        if incoming_phase == WorkerPhase::Departed {
            self.observed.insert(
                rec.worker_id,
                WorkerFenceState {
                    lease_term: rec.lease_term,
                    lease_renewal_seq: 0,
                    lease_duration_ms: rec.lease_duration_ms,
                    phase: WorkerPhase::Departed,
                },
            );
            let was_in_table = table.remove(rec.worker_id).is_some();
            reservations.clear_worker(rec.worker_id);
            let was_live_observed = prev_fence.is_some_and(|p| p.phase != WorkerPhase::Departed);
            if was_in_table || was_live_observed {
                self.stats.workers_departed = self.stats.workers_departed.saturating_add(1);
                return RecordApplyOutcome::Evicted(AppliedTransition::Departed {
                    worker_id: rec.worker_id,
                    lease_term: rec.lease_term,
                });
            }
            return RecordApplyOutcome::HistoricalDeparted;
        }

        let locality = membership_locality_to_worker_locality(&rec.locality);
        let is_same_term = prev_fence.is_some_and(|p| p.lease_term == rec.lease_term);
        let effective_phase = if is_same_term {
            let prev_phase = prev_fence.unwrap().phase;
            if prev_phase >= WorkerPhase::Draining {
                prev_phase.max(incoming_phase)
            } else if from_snapshot {
                incoming_phase
            } else {
                prev_phase.max(incoming_phase)
            }
        } else {
            incoming_phase
        };

        let existing_idx = table.index_of(rec.worker_id);
        let existing_same_term_idx =
            existing_idx.filter(|&idx| table.lease_term[idx] == rec.lease_term.0);

        let is_renewal = if is_same_term {
            rec.lease_renewal_seq > prev_fence.unwrap().lease_renewal_seq
        } else {
            existing_same_term_idx.is_some() && rec.lease_renewal_seq > 0
        };

        let Some(fresh_deadline) = compute_lease_deadline(now, rec.lease_duration_ms) else {
            return RecordApplyOutcome::StaleIgnored;
        };

        let became_draining = effective_phase == WorkerPhase::Draining
            && prev_fence
                .is_none_or(|p| p.lease_term != rec.lease_term || p.phase < WorkerPhase::Draining);

        // Preserve live capacity/telemetry and existing lease deadline when re-syncing the
        // exact same `(lease_term, lease_renewal_seq)` so snapshot refreshes never artificially
        // extend an unrenewed lease, wipe live capacity figures, or dirty the columnar table.
        let (row, lease_expires_at, row_changed) = if let Some(idx) = existing_same_term_idx {
            let orig = table.row(idx);
            let mut existing = orig;
            existing.region_id = locality.region_id;
            existing.az_id = locality.az_id;
            existing.vpc_id = locality.vpc_id;
            existing.reclaimable = u8::from(rec.probe.reclaimable);
            existing.reclaim_notice_ms = rec.probe.reclaim_notice_ms;
            existing.total_cpu_millis = rec.probe.total_cpu_millis;
            existing.total_memory_mib = rec.probe.total_memory_mib;
            existing.draining = u8::from(effective_phase.blocks_placement());

            let deadline = if is_renewal {
                fresh_deadline
            } else {
                table.host_meta[idx].lease_expires_at
            };
            (existing, deadline, existing != orig)
        } else {
            let shape_class = existing_idx
                .map(|idx| table.shape_class[idx])
                .unwrap_or(self.default_shape_class);
            let mut row = WorkerRow::from_probe(
                rec.worker_id,
                rec.lease_term,
                shape_class,
                locality,
                &rec.probe,
            );
            row.draining = u8::from(effective_phase.blocks_placement());
            (row, fresh_deadline, true)
        };

        let next_renewal_seq = if is_same_term {
            prev_fence
                .unwrap()
                .lease_renewal_seq
                .max(rec.lease_renewal_seq)
        } else {
            rec.lease_renewal_seq
        };

        self.observed.insert(
            rec.worker_id,
            WorkerFenceState {
                lease_term: rec.lease_term,
                lease_renewal_seq: next_renewal_seq,
                lease_duration_ms: rec.lease_duration_ms,
                phase: effective_phase,
            },
        );

        let gpu_classes_changed = table.worker_gpu_count(rec.worker_id)
            != Some(rec.probe.gpu_count)
            || table.worker_gpu_classes(rec.worker_id) != rec.probe.gpu_classes
            || table.gpu_topology_of(rec.worker_id) != rec.probe.gpu_topology;

        let vivid_unchanged = existing_same_term_idx.is_some_and(|idx| {
            let meta = table.host_meta[idx];
            meta.vivid == rec.probe.vivid
                && meta.vivid_partial_restore == rec.probe.vivid_partial_restore
                && table.vivid_machine_view_digest_of(rec.worker_id)
                    == rec.probe.vivid_machine_view_digest
                && table.vivid_cpu_tags_of(rec.worker_id) == rec.probe.vivid_cpu_tags.as_slice()
        });
        if is_same_term
            && vivid_unchanged
            && !is_renewal
            && !became_draining
            && !row_changed
            && !gpu_classes_changed
        {
            return RecordApplyOutcome::Unchanged;
        }

        let host_meta = WorkerHostMeta::from_probe(&rec.probe, lease_expires_at);
        table.upsert(row, host_meta);
        table.set_worker_gpu_classes(rec.worker_id, rec.probe.gpu_count, &rec.probe.gpu_classes);
        table.set_worker_gpu_topology(rec.worker_id, rec.probe.gpu_topology);
        table.set_worker_vivid_view(
            rec.worker_id,
            rec.probe.vivid_machine_view_digest,
            &rec.probe.vivid_cpu_tags,
        );
        reservations.advance_lease_term(rec.worker_id, rec.lease_term);

        if !is_same_term {
            self.stats.workers_joined = self.stats.workers_joined.saturating_add(1);
        } else if is_renewal {
            self.stats.workers_renewed = self.stats.workers_renewed.saturating_add(1);
        }
        if became_draining {
            self.stats.workers_draining = self.stats.workers_draining.saturating_add(1);
        }

        let mut effective_record = rec.clone();
        if effective_phase == WorkerPhase::Draining && !effective_record.status.is_draining() {
            effective_record.status = WorkerStatus::Draining { drain_until_ms: 0 };
        } else if effective_phase == WorkerPhase::Cordoned && !effective_record.status.is_cordoned()
        {
            effective_record.status = WorkerStatus::Cordoned;
        }

        RecordApplyOutcome::Applied(AppliedTransition::Synced {
            record: Box::new(effective_record),
            locality,
            lease_expires_at,
            became_draining,
        })
    }

    fn apply_cordoned_inner(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        table: &mut WorkerTable,
    ) -> Option<AppliedTransition> {
        let prev = self.observed.get(&worker_id).copied();
        if let Some(prev) = prev {
            if lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
            if lease_term == prev.lease_term && prev.phase >= WorkerPhase::Draining {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
        }

        let already_cordoned =
            prev.is_some_and(|p| p.lease_term == lease_term && p.phase == WorkerPhase::Cordoned);
        let renewal_seq = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_renewal_seq);
        let lease_duration_ms = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_duration_ms);
        self.observed.insert(
            worker_id,
            WorkerFenceState {
                lease_term,
                lease_renewal_seq: renewal_seq,
                lease_duration_ms,
                phase: WorkerPhase::Cordoned,
            },
        );

        let was_blocked_in_table = table
            .index_of(worker_id)
            .is_some_and(|idx| table.row(idx).is_draining());
        // Stop new placements on the worker without evicting running jobs or triggering drain hooks.
        let updated = table.set_draining(worker_id, true);
        if updated && (!already_cordoned || !was_blocked_in_table) {
            Some(AppliedTransition::Cordoned)
        } else {
            None
        }
    }

    fn apply_uncordoned_inner(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        table: &mut WorkerTable,
    ) -> Option<AppliedTransition> {
        let prev = self.observed.get(&worker_id).copied();
        if let Some(prev) = prev {
            if lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
            if lease_term == prev.lease_term && prev.phase >= WorkerPhase::Draining {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
        }

        let already_active =
            prev.is_some_and(|p| p.lease_term == lease_term && p.phase == WorkerPhase::Active);
        let renewal_seq = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_renewal_seq);
        let lease_duration_ms = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_duration_ms);
        self.observed.insert(
            worker_id,
            WorkerFenceState {
                lease_term,
                lease_renewal_seq: renewal_seq,
                lease_duration_ms,
                phase: WorkerPhase::Active,
            },
        );

        let was_blocked_in_table = table
            .index_of(worker_id)
            .is_some_and(|idx| table.row(idx).is_draining());
        // Re-admit the uncordoned worker for new placements immediately.
        let updated = table.set_draining(worker_id, false);
        if updated && (!already_active || was_blocked_in_table) {
            Some(AppliedTransition::Uncordoned)
        } else {
            None
        }
    }

    fn apply_draining_inner(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        table: &mut WorkerTable,
    ) -> Option<AppliedTransition> {
        let prev = self.observed.get(&worker_id).copied();
        if let Some(prev) = prev {
            if lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
            if lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
        }

        let already_draining =
            prev.is_some_and(|p| p.lease_term == lease_term && p.phase >= WorkerPhase::Draining);
        let renewal_seq = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_renewal_seq);
        let lease_duration_ms = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_duration_ms);
        self.observed.insert(
            worker_id,
            WorkerFenceState {
                lease_term,
                lease_renewal_seq: renewal_seq,
                lease_duration_ms,
                phase: WorkerPhase::Draining,
            },
        );

        let was_draining_in_table = table
            .index_of(worker_id)
            .is_some_and(|idx| table.row(idx).is_draining());
        // Immediately cordon the worker in `WorkerTable` without evicting running jobs.
        let updated = table.set_draining(worker_id, true);
        if updated && (!already_draining || !was_draining_in_table) {
            self.stats.workers_draining = self.stats.workers_draining.saturating_add(1);
            Some(AppliedTransition::Draining {
                worker_id,
                lease_term,
            })
        } else {
            None
        }
    }

    fn apply_departed_inner(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
    ) -> Option<AppliedTransition> {
        let prev = self.observed.get(&worker_id).copied();
        if let Some(prev) = prev {
            if lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
            if lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                // Idempotent duplicate departure for the same lease term.
                return None;
            }
        }

        self.observed.insert(
            worker_id,
            WorkerFenceState {
                lease_term,
                lease_renewal_seq: 0,
                lease_duration_ms: prev.map_or(0, |p| p.lease_duration_ms),
                phase: WorkerPhase::Departed,
            },
        );
        let was_in_table = table.remove(worker_id).is_some();
        reservations.clear_worker(worker_id);
        let was_live_observed = prev.is_some_and(|p| p.phase != WorkerPhase::Departed);
        if was_in_table || was_live_observed {
            self.stats.workers_departed = self.stats.workers_departed.saturating_add(1);
            Some(AppliedTransition::Departed {
                worker_id,
                lease_term,
            })
        } else {
            None
        }
    }
}

enum RecordApplyOutcome {
    Applied(AppliedTransition),
    Evicted(AppliedTransition),
    Unchanged,
    HistoricalDeparted,
    StaleIgnored,
}

fn compute_lease_deadline(now: Instant, lease_duration_ms: u64) -> Option<Instant> {
    let clamped = lease_duration_ms.clamp(1, MAX_LEASE_DURATION_MS);
    now.checked_add(Duration::from_millis(clamped))
}
