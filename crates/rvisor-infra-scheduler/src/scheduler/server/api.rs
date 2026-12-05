//! Public operator, plugin, telemetry, blackout, and inspection APIs on [`SchedulerServer`].

use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rvisor_infra_log::SharedShardLog;
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_membership::{RegionStatusEvent, RegionStatusRecord};
use rvisor_protocol::{
    ExitReason, JobId, LeaseTerm, PlacementEpoch, PlacementRecord, ShapeClassId, WorkerId,
    format_worker_id,
};

use crate::admission_policy::{WorkerCatalogSnapshot, WorkerJoinAdmissionPolicy};
use crate::batch::effective_batch_room_shards;
use crate::blackout::{BlackoutJobSpec, BlackoutPlan, BlackoutStats};
use crate::hook_chain::{BurstPlacementContext, HookChainHandle};
use crate::membership_bridge::{
    MembershipBridgeConfig, MembershipBridgeHandle, MembershipBridgeStats, MembershipWorkerBridge,
};
use crate::plugin::{
    BatchDecisionTrace, BatchPlacementRequest, BatchPlacementResult, PluginError, PluginHost,
    RecordedBatch, ShadowDiffReport, ShadowMetrics,
};
use crate::reservations::{TelemetryReconcileOutcome, WorkerReservedTotals, WorkerTelemetryBatch};
use crate::table::{WorkerLocality, WorkerRow};

use super::super::config::RefusalKind;
use super::super::exit_pipeline::{claim_scheduler_exits, commit_exit, placement_exit};
use super::super::session::apply_telemetry_internal;
use super::super::state::JobPhase;
use super::SchedulerServer;
use super::bridge::SchedulerBridgeSink;

impl SchedulerServer {
    /// Return the bound TCP listener address (resolved when bound to port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Select serial exit handling for benchmark sessions started after this call.
    #[doc(hidden)]
    pub fn set_serial_exits(&self, serial: bool) {
        self.shared.serial_exits.store(serial, Ordering::Release);
    }

    /// Access the colocated [`SharedShardLog`] when running in embedded log mode.
    pub fn shared_log(&self) -> Option<&SharedShardLog> {
        self.shared.log.embedded()
    }

    /// Return the current number of active connected workers in the worker table.
    pub fn worker_count(&self) -> usize {
        self.shared.lock_state().workers.len()
    }

    /// Return summaries of all currently connected workers sorted by [`WorkerId`].
    pub fn workers(&self) -> Vec<WorkerSummary> {
        let state = self.shared.lock_state();
        let mut list: Vec<WorkerSummary> = state
            .workers
            .values()
            .map(|w| w.to_summary(&state.worker_table, &state.reservations))
            .collect();
        list.sort_unstable_by_key(|w| w.worker_id);
        list
    }

    /// Snapshot all 64-byte columnar [`WorkerRow`] entries sorted by `worker_id`.
    pub fn worker_table_rows(&self) -> Vec<WorkerRow> {
        self.shared.lock_state().worker_table.rows_sorted()
    }

    /// Return the current number of workers in the columnar [`crate::table::WorkerTable`].
    pub fn worker_table_len(&self) -> usize {
        self.shared.lock_state().worker_table.len()
    }

    /// Look up one 64-byte [`WorkerRow`] in the columnar [`crate::table::WorkerTable`].
    pub fn worker_table_row(&self, worker_id: WorkerId) -> Option<WorkerRow> {
        self.shared.lock_state().worker_table.row_by_id(worker_id)
    }

    /// Return the interned [`rvisor_protocol::GpuSlotClass`] inventory advertised by `worker_id`.
    pub fn worker_gpu_classes(&self, worker_id: WorkerId) -> Vec<rvisor_protocol::GpuSlotClass> {
        self.shared
            .lock_state()
            .worker_table
            .worker_gpu_classes(worker_id)
    }

    /// Return all worker IDs in the columnar [`crate::table::WorkerTable`] matching `req`.
    pub fn filter_workers_by_gpu_requirement(
        &self,
        req: &crate::gpu_class::GpuClassRequirement,
    ) -> Vec<WorkerId> {
        self.shared
            .lock_state()
            .worker_table
            .filter_workers_by_gpu_requirement(req)
    }

    /// Evaluate a batch of placement requests against this scheduler's live columnar
    /// [`crate::table::WorkerTable`], active [`crate::reservations::ReservationTracker`],
    /// and live WebAssembly [`PluginHost`].
    pub fn place_batch(&self, requests: &[BatchPlacementRequest]) -> BatchPlacementResult {
        let mut state = self.shared.lock_state();
        let now = Instant::now();
        state.worker_table.refresh_host_eligibility(now);
        state.worker_table.sync_soa_bytes();
        let seed = state.placement_seed;
        self.shared.plugin_host.place_batch(
            &state.worker_table,
            &state.reservations,
            requests,
            seed,
            now,
        )
    }

    /// Batch jobs waiting for room, with their wall-clock start deadlines from the create record.
    pub fn deferred_batch_jobs(&self) -> Vec<(JobId, u64)> {
        let state = self.shared.lock_state();
        state
            .batch_backlog
            .iter()
            .filter_map(|(at, job_id)| {
                let job = state.jobs.get(&job_id)?;
                (job.phase == JobPhase::Pending && job.batch_promote_at == Some(at))
                    .then_some((job_id, job.request.batch_start_deadline_unix_ms))
            })
            .collect()
    }

    /// Record an unreflected pending placement reservation against `worker_id`,
    /// returning the assigned monotonic shard sequence number.
    pub fn record_reservation(
        &self,
        worker_id: WorkerId,
        job_id: JobId,
        cpu_millis: u32,
        memory_mib: u32,
    ) -> u64 {
        self.shared
            .lock_state()
            .reservations
            .record(worker_id, job_id, cpu_millis, memory_mib)
    }

    /// Return the aggregated unreflected reservations currently held for `worker_id`.
    pub fn reservation_totals(&self, worker_id: WorkerId) -> WorkerReservedTotals {
        self.shared.lock_state().reservations.totals_for(worker_id)
    }

    /// Return the total count of unreflected reservations across all workers.
    pub fn total_reservations(&self) -> usize {
        self.shared.lock_state().reservations.total_count()
    }

    /// Return the cumulative count of ingested jobs refused because their
    /// [`rvisor_protocol::JobKind`] is unsupported by this scheduler (e.g. `JobKind::ImageBuild`).
    pub fn unsupported_kind_refusals(&self) -> u64 {
        self.shared
            .unsupported_kind_refusals
            .load(Ordering::Acquire)
    }

    /// Return the permanent refusal reason for `job_id`, if this scheduler
    /// explicitly refused it without placing or enqueueing it (retained up to
    /// [`super::super::MAX_REFUSED_JOBS_HISTORY`] entries in FIFO order).
    pub fn refused_job_reason(&self, job_id: JobId) -> Option<RefusalKind> {
        let state = self.shared.lock_state();
        state.refused_jobs.get(&job_id).map(|&(_, reason)| reason)
    }

    /// Attach a live [`MembershipWorkerBridge`] keeping this scheduler's columnar
    /// [`crate::table::WorkerTable`] and [`crate::reservations::ReservationTracker`]
    /// synchronized with C0 membership.
    ///
    /// Replaces and cleanly shuts down any previously attached bridge. The attached
    /// bridge is shut down and joined automatically when [`Self::shutdown`] or `Drop` runs.
    pub fn attach_membership_bridge(&self, config: MembershipBridgeConfig) -> io::Result<()> {
        let sink = SchedulerBridgeSink {
            shared: Arc::clone(&self.shared),
        };
        let handle = MembershipWorkerBridge::spawn(config, sink)?;
        let prev = self
            .membership_bridge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(handle);
        if let Some(old) = prev {
            old.shutdown();
        }
        Ok(())
    }

    /// Snapshot statistics for the currently attached membership bridge, if any.
    pub fn membership_bridge_stats(&self) -> Option<MembershipBridgeStats> {
        self.membership_bridge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(MembershipBridgeHandle::stats)
    }

    /// Return the effective shard divisor currently applied to batch fleet headroom
    /// (`max(batch_room_shards, membership_shards, telemetry_shards, 1)`).
    pub fn effective_batch_room_shards(&self) -> u16 {
        let mut state = self.shared.lock_state();
        state.worker_table.refresh_host_eligibility(Instant::now());
        let membership = self.shared.membership_shard_count.load(Ordering::Acquire);
        let telemetry = state
            .reservations
            .telemetry_shard_count(&state.worker_table);
        effective_batch_room_shards(state.batch_room_shards, membership, telemetry)
    }

    /// Update a connected worker's shape class and `(region, az, vpc)` locality metadata.
    pub fn set_worker_metadata(
        &self,
        worker_id: WorkerId,
        shape_class: ShapeClassId,
        locality: WorkerLocality,
    ) -> bool {
        let mut state = self.shared.lock_state();
        if let Some(worker) = state.workers.get_mut(&worker_id) {
            worker.shape_class = shape_class;
            worker.locality = locality;
        }
        let updated = state
            .worker_table
            .set_metadata(worker_id, shape_class, locality);
        if updated {
            self.shared.placement_cv.notify_all();
        }
        updated
    }

    /// Apply a worker telemetry batch, updating the columnar worker table, reconciling
    /// ONLY reservations with `shard_seq <= last_applied_sequence`, clearing transient
    /// `NoCapacity` exclusions when capacity frees up (`Issue #521`), and reconciling
    /// stale prior-term placements when a rejoined worker reports zero active jobs (`Issue #520`).
    pub fn apply_telemetry(&self, batch: WorkerTelemetryBatch) -> TelemetryReconcileOutcome {
        apply_telemetry_internal(&self.shared, batch, 0, None, &[])
    }

    /// Apply a worker telemetry batch along with its per-job dataplane activity samples.
    pub fn apply_telemetry_with_activity(
        &self,
        batch: WorkerTelemetryBatch,
        job_activity: &[rvisor_protocol::JobActivitySample],
    ) -> TelemetryReconcileOutcome {
        apply_telemetry_internal(&self.shared, batch, 0, None, job_activity)
    }

    /// Return the latest worker-reported dataplane `last_active_ms` for `job_id`, if any.
    pub fn job_last_active_ms(&self, job_id: JobId) -> Option<u64> {
        let state = self.shared.lock_state();
        state.job_last_active_ms.get(&job_id).copied()
    }

    /// Snapshot all tracked live-job dataplane `last_active_ms` samples sorted by [`JobId`].
    pub fn snapshot_job_activity(&self) -> Vec<rvisor_protocol::JobActivitySample> {
        let state = self.shared.lock_state();
        let mut out: Vec<rvisor_protocol::JobActivitySample> = state
            .job_last_active_ms
            .iter()
            .map(
                |(&job_id, &last_active_ms)| rvisor_protocol::JobActivitySample {
                    job_id,
                    last_active_ms,
                },
            )
            .collect();
        out.sort_by_key(|s| s.job_id);
        out
    }

    /// Install or clear a telemetry activity hook invoked outside the scheduler lock whenever
    /// accepted worker telemetry advances a live job's dataplane `last_active_ms`.
    pub fn set_job_activity_sink(&self, sink: Option<super::super::shared::JobActivitySink>) {
        *self
            .shared
            .job_activity_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = sink;
    }

    /// Reconcile a live worker's reported active `(job_id, epoch)` set against this
    /// scheduler's tracked prior-term placements (`active.lease_term < lease_term`).
    ///
    /// - Placements present in `active_jobs` are updated to `lease_term` and remain tracked
    ///   (so `terminate_job` and later departure sweeps work).
    /// - Prior-term placements absent from `active_jobs` (e.g. worker rejoined after losing
    ///   its journal) are ended cleanly via the exit-retry queue (`Issue #520` + `#523`).
    ///
    /// Returns the number of stranded prior-term placements scheduled for exit.
    pub fn reconcile_worker_jobs(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        active_jobs: &[(JobId, PlacementEpoch)],
    ) -> usize {
        let active_set: HashSet<(JobId, PlacementEpoch)> = active_jobs.iter().copied().collect();
        let stale_exits = {
            let mut state = self
                .shared
                .after_worker_exits(worker_id, |term| term < lease_term);
            if state.shutdown
                || !state
                    .workers
                    .get(&worker_id)
                    .is_some_and(|w| w.lease_term == lease_term)
            {
                return 0;
            }
            let mut exits = Vec::new();
            for (&job_id, job) in state.jobs.iter_mut() {
                if job.exiting {
                    continue;
                }
                let Some(a) = job.active_placement.as_mut() else {
                    continue;
                };
                if a.worker_id != worker_id || a.lease_term >= lease_term || a.committing {
                    continue;
                }
                if active_set.contains(&(job_id, a.epoch)) {
                    a.lease_term = lease_term;
                } else {
                    let reason = if a.ready {
                        ExitReason::Killed
                    } else {
                        ExitReason::Failed
                    };
                    let rec = placement_exit(job_id, a, reason);
                    let msg = (reason == ExitReason::Failed).then(|| {
                        format!(
                            "worker {} rejoined under lease {} without job {}",
                            format_worker_id(worker_id),
                            lease_term.0,
                            job_id
                        )
                    });
                    job.exiting = true;
                    exits.push((rec, msg));
                }
            }
            claim_scheduler_exits(&self.shared, &mut state, exits)
        };

        let count = stale_exits.len();
        for (flight, rec, msg) in stale_exits {
            commit_exit(flight, rec, msg, false);
        }
        count
    }

    /// Atomically swap the active placement plugin to raw `.wasm` bytes (zero downtime).
    pub fn swap_plugin_bytes(
        &self,
        name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<u64, PluginError> {
        self.shared.plugin_host.swap_plugin_bytes(name, wasm_bytes)
    }

    /// Atomically swap the active placement plugin to the built-in compiled `pack.wasm` policy.
    pub fn swap_builtin_pack(&self) -> Result<u64, PluginError> {
        self.shared.plugin_host.swap_builtin_pack()
    }

    /// Atomically swap the active placement plugin to the built-in compiled `spread.wasm` policy.
    pub fn swap_builtin_spread(&self) -> Result<u64, PluginError> {
        self.shared.plugin_host.swap_builtin_spread()
    }

    /// Return the active plugin's `(name, version)`.
    pub fn active_plugin_info(&self) -> Option<(String, u64)> {
        self.shared.plugin_host.active_plugin_info()
    }

    /// Install a candidate shadow plugin running in parallel without affecting live placements.
    pub fn set_shadow_plugin_bytes(
        &self,
        name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<(), PluginError> {
        self.shared
            .plugin_host
            .set_shadow_plugin_bytes(name, wasm_bytes)
    }

    /// Detach any active shadow plugin.
    pub fn clear_shadow_plugin(&self) {
        self.shared.plugin_host.clear_shadow_plugin();
    }

    /// Wait for all queued shadow evaluations to finish.
    pub fn flush_shadow(&self) {
        self.shared.plugin_host.flush_shadow();
    }

    /// Read cumulative shadow-mode agreement and fallback metrics.
    pub fn shadow_metrics(&self) -> ShadowMetrics {
        self.shared.plugin_host.shadow_metrics()
    }

    /// Drain completed shadow diff reports.
    pub fn take_shadow_reports(&self) -> Vec<ShadowDiffReport> {
        self.shared.plugin_host.take_shadow_reports()
    }

    /// Enable or disable deterministic batch recording for offline replay.
    pub fn set_recording_enabled(&self, enabled: bool) {
        self.shared.plugin_host.set_recording_enabled(enabled);
    }

    /// Snapshot retained [`RecordedBatch`]es.
    pub fn recorded_batches(&self) -> Vec<RecordedBatch> {
        self.shared.plugin_host.recorded_batches()
    }

    /// Return retained recent [`BatchDecisionTrace`]s.
    pub fn recent_traces(&self) -> Vec<BatchDecisionTrace> {
        self.shared.plugin_host.recent_traces()
    }

    /// Set the deterministic tie-breaking `seed` used for placement batches (`0` = lowest worker ID).
    pub fn set_placement_seed(&self, seed: u64) {
        self.shared.lock_state().placement_seed = seed;
    }

    /// Access the underlying [`PluginHost`].
    pub fn plugin_host(&self) -> &PluginHost {
        &self.shared.plugin_host
    }

    /// Access the active placement [`HookChainHandle`], if configured.
    pub fn placement_hook_chain(
        &self,
    ) -> Option<&HookChainHandle<BurstPlacementContext, Option<WorkerId>>> {
        self.shared.placement_hook_chain.as_ref()
    }

    /// Total number of live placement evaluations executed via [`Self::placement_hook_chain`].
    pub fn hook_chain_evaluations(&self) -> u64 {
        self.shared.hook_chain_evals.load(Ordering::Acquire)
    }

    /// Access the configured [`WorkerJoinAdmissionPolicy`], if any.
    pub fn admission_policy(&self) -> Option<&Arc<WorkerJoinAdmissionPolicy>> {
        self.shared.admission_policy.as_ref()
    }

    /// Access the configured [`WorkerCatalogSnapshot`], if any.
    pub fn worker_catalog(&self) -> Option<&Arc<WorkerCatalogSnapshot>> {
        self.shared.worker_catalog.as_ref()
    }

    /// Apply a replicated [`RegionStatusEvent`] directly into the scheduler's
    /// [`crate::blackout::RegionBlackoutCoordinator`] (if configured) and wake placement.
    pub fn apply_region_status_event(&self, event: &RegionStatusEvent) -> bool {
        let applied = {
            let mut state = self.shared.lock_state();
            state
                .blackout_coordinator
                .as_mut()
                .is_some_and(|coord| coord.apply_event(event))
        };
        if applied {
            self.shared.placement_cv.notify_all();
        }
        applied
    }

    /// Apply a replicated [`RegionStatusRecord`] snapshot into the scheduler's
    /// [`crate::blackout::RegionBlackoutCoordinator`] (if configured) and wake placement.
    pub fn apply_region_status_record(&self, record: &RegionStatusRecord) -> bool {
        let applied = {
            let mut state = self.shared.lock_state();
            state
                .blackout_coordinator
                .as_mut()
                .is_some_and(|coord| coord.apply_record(record))
        };
        if applied {
            self.shared.placement_cv.notify_all();
        }
        applied
    }

    /// Returns `true` if `region_id` is currently admitting new placements (or if no
    /// [`crate::blackout::RegionBlackoutCoordinator`] is configured).
    pub fn is_region_admitting(&self, region_id: u16) -> bool {
        let state = self.shared.lock_state();
        state
            .blackout_coordinator
            .as_ref()
            .is_none_or(|coord| coord.is_admitting_new_placements(region_id))
    }

    /// Produce a deterministic [`BlackoutPlan`] for `jobs` in `region_id` using the
    /// scheduler's [`crate::blackout::RegionBlackoutCoordinator`], if configured.
    pub fn plan_region_blackout(
        &self,
        region_id: u16,
        jobs: &[BlackoutJobSpec],
    ) -> Option<BlackoutPlan> {
        let mut state = self.shared.lock_state();
        state
            .blackout_coordinator
            .as_mut()
            .map(|coord| coord.plan_blackout(region_id, jobs))
    }

    /// Return cumulative [`BlackoutStats`] tracked by the scheduler's blackout coordinator.
    pub fn blackout_stats(&self) -> Option<BlackoutStats> {
        let state = self.shared.lock_state();
        state
            .blackout_coordinator
            .as_ref()
            .map(|coord| coord.stats())
    }

    /// Look up the current live [`PlacementRecord`] for `job_id` in the backing log.
    pub fn placement(&self, job_id: JobId) -> Result<Option<PlacementRecord>, String> {
        self.shared.log.placement(job_id)
    }
}
