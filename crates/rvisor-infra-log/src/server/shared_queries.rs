use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, Digest, GpuClass, JobId, JobTier, PlacementEpoch, PreemptionOutcome, ProjectId,
    WorkerId, format_worker_id,
};

use super::handler::{
    collect_pending_creates, effective_state_and_endpoint, snapshot_ready_status,
};
use super::shared::{ReadinessEntry, SharedShardLog};
use super::{
    JobLocation, JobQueryStatus, JobReadyStatus, MAX_LONG_POLL_WAIT_MS, MAX_POLL_PENDING_BATCH,
    PendingCreatesBatch, ReadyReport, WorkerNetworks,
};
use crate::error::LogError;
use crate::log::{LiveJobRoot, ShardCapabilities};
use crate::rpc::{JobSummary, WorkerSummary};

impl SharedShardLog {
    /// Long-poll for pending create/resume items committed with `log_index > after_log_index`.
    ///
    /// Returns immediately if matching pending items already exist (capped at
    /// [`MAX_POLL_PENDING_BATCH`] items with a pagination cursor in `log_index`),
    /// otherwise blocks on a condition variable for up to
    /// `wait_ms.min(MAX_LONG_POLL_WAIT_MS)` milliseconds until a new create/resume
    /// commits or shutdown is signaled.
    pub fn poll_pending_creates(&self, after_log_index: u64, wait_ms: u64) -> PendingCreatesBatch {
        let mut guard = self.lock_state();
        let clamped_wait_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait_ms == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(clamped_wait_ms))
        };

        loop {
            let (items, cursor) =
                collect_pending_creates(&guard.log, after_log_index, MAX_POLL_PENDING_BATCH);
            if !items.is_empty() || guard.shutdown {
                return PendingCreatesBatch {
                    log_index: cursor,
                    leader_term: guard.log.leader_term(),
                    items,
                };
            }
            let Some(dl) = deadline else {
                return PendingCreatesBatch {
                    log_index: cursor,
                    leader_term: guard.log.leader_term(),
                    items,
                };
            };
            let now = Instant::now();
            if now >= dl {
                return PendingCreatesBatch {
                    log_index: cursor,
                    leader_term: guard.log.leader_term(),
                    items,
                };
            }
            let (next_guard, wait_res) = self
                .inner
                .pending_cv
                .wait_timeout(guard, dl.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next_guard;
            if wait_res.timed_out() {
                let (items, cursor) =
                    collect_pending_creates(&guard.log, after_log_index, MAX_POLL_PENDING_BATCH);
                return PendingCreatesBatch {
                    log_index: cursor,
                    leader_term: guard.log.leader_term(),
                    items,
                };
            }
        }
    }

    /// Update ephemeral readiness/failure state for a job's active placement
    /// `(attempt, epoch)` and wake any [`Self::wait_ready`] waiters immediately.
    pub fn report_ready(&self, report: ReadyReport) {
        let mut guard = self.lock_state();
        let matches_current = guard
            .log
            .job(report.job_id)
            .and_then(|e| e.current_placement)
            .is_some_and(|p| p.attempt == report.attempt && p.epoch == report.epoch);
        if matches_current {
            guard.readiness.insert(
                report.job_id.sequence,
                ReadinessEntry {
                    attempt: report.attempt,
                    epoch: report.epoch,
                    ready: report.ready,
                    control_endpoint: report.control_endpoint,
                    error_code: report.error_code,
                    error_message: report.error_message,
                },
            );
            self.inner.ready_cv.notify_all();
        }
    }

    /// Wait up to `wait_ms.min(MAX_LONG_POLL_WAIT_MS)` milliseconds until
    /// `job_id` reports ready, reports a spawn failure, or records a terminal exit.
    pub fn wait_ready(&self, job_id: JobId, wait_ms: u64) -> JobReadyStatus {
        let mut guard = self.lock_state();
        let clamped_wait_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait_ms == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(clamped_wait_ms))
        };

        loop {
            let (status, done) = snapshot_ready_status(&guard, job_id);
            if done || guard.shutdown {
                return status;
            }
            let Some(dl) = deadline else {
                return status;
            };
            let now = Instant::now();
            if now >= dl {
                return status;
            }
            let (next_guard, wait_res) = self
                .inner
                .ready_cv
                .wait_timeout(guard, dl.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next_guard;
            if wait_res.timed_out() {
                return snapshot_ready_status(&guard, job_id).0;
            }
        }
    }

    /// Query full status and create request for `job_id` without blocking.
    pub fn query_job(&self, job_id: JobId) -> JobQueryStatus {
        let guard = self.lock_state();
        let (status, _) = snapshot_ready_status(&guard, job_id);
        let (create_request, last_snapshot, last_snapshot_incarnation, incarnation, result) =
            match guard.log.job(job_id) {
                Some(e) => (
                    Some(e.create_request),
                    e.last_snapshot,
                    e.last_snapshot_incarnation,
                    e.incarnation,
                    e.result,
                ),
                None => (None, None, 0, 0, None),
            };
        JobQueryStatus {
            found: status.found,
            job_id: status.job_id,
            state: status.state,
            create_request,
            placement: status.placement,
            ready: status.ready,
            control_endpoint: status.control_endpoint,
            failed_code: status.failed_code,
            failed_message: status.failed_message,
            exit: status.exit,
            exit_count: status.exit_count,
            last_snapshot,
            last_snapshot_incarnation,
            incarnation,
            result,
        }
    }

    /// Query the shard identity, create request, current placement, and hosting worker of
    /// `job_id` under a single lock acquisition (Issue #2247).
    pub fn query_job_location(&self, job_id: JobId) -> JobLocation {
        let guard = self.lock_state();
        let shard_id = guard.log.shard_id();
        match guard.log.job(job_id) {
            Some(entry) => {
                let placement = entry.current_placement;
                let worker = placement.and_then(|p| guard.workers.get(&p.worker_id).cloned());
                JobLocation {
                    shard_id,
                    found: true,
                    job_id,
                    incarnation: entry.incarnation,
                    create_request: Some(entry.create_request),
                    placement,
                    worker,
                }
            }
            None => JobLocation {
                shard_id,
                found: false,
                job_id,
                incarnation: 0,
                create_request: None,
                placement: None,
                worker: None,
            },
        }
    }

    /// Return summaries of all tracked jobs sorted by [`JobId`].
    pub fn list_jobs(&self) -> Vec<JobSummary> {
        let guard = self.lock_state();
        let mut summaries = Vec::with_capacity(guard.log.job_count());
        for entry in guard.log.jobs() {
            let (state, control_endpoint) = effective_state_and_endpoint(&guard, entry);
            let (worker_id, attempt, epoch) = if let Some(p) = entry.current_placement {
                (p.worker_id, p.attempt, p.epoch)
            } else if let Some(e) = entry.last_exit {
                (e.worker_id, e.attempt, e.epoch)
            } else {
                (0, Attempt(0), PlacementEpoch(0))
            };
            summaries.push(JobSummary {
                job_id: entry.job_id,
                tenant_id: entry.create_request.tenant_id,
                runtime: entry.create_request.runtime,
                tier: entry
                    .create_request
                    .flags
                    .tier()
                    .unwrap_or(JobTier::OnDemand),
                preemption_outcome: entry
                    .create_request
                    .flags
                    .preemption_outcome()
                    .unwrap_or(PreemptionOutcome::Move),
                cpu_millis: entry.create_request.cpu_millis,
                memory_mib: entry.create_request.memory_mib,
                state,
                worker_id,
                attempt,
                epoch,
                control_endpoint,
                exit_code: entry.last_exit.map(|e| e.exit_code),
                exit_reason: entry.last_exit.map(|e| e.reason),
            });
        }
        summaries.sort_unstable_by_key(|s| s.job_id);
        summaries
    }

    /// Insert or update a worker entry in the ephemeral worker directory.
    pub fn register_worker(&self, worker: WorkerSummary) {
        self.lock_state().workers.insert(worker.worker_id, worker);
    }

    /// Remove a worker entry from the ephemeral worker directory.
    pub fn unregister_worker(&self, worker_id: WorkerId) {
        self.lock_state().workers.remove(&worker_id);
    }

    /// List all registered workers sorted by [`WorkerId`].
    pub fn list_workers(&self) -> Vec<WorkerSummary> {
        let guard = self.lock_state();
        let mut workers: Vec<WorkerSummary> = guard.workers.values().cloned().collect();
        workers.sort_unstable_by_key(|w| w.worker_id);
        workers
    }

    /// Return manifest/spec/result blob roots for every live job, stopped job with a snapshot,
    /// job with a recorded result, and owner-recorded snapshot manifest, sorted deterministically.
    pub fn live_job_roots(&self) -> Vec<LiveJobRoot> {
        let guard = self.lock_state();
        let mut roots = guard.log.live_job_roots();
        roots.sort_unstable_by_key(|r| (r.job_id, r.manifest_blob, r.spec_blob, r.result_blob));
        roots
    }

    /// Record `manifest` as a snapshot of `job_id`, owned by the job's tenant (idempotent).
    pub fn record_manifest_owner(
        &self,
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    ) -> Result<(), LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_ref() {
            wal.check_poisoned()?;
        }
        let rec = {
            let guard = self.lock_state();
            let term = guard.log.leader_term();
            guard
                .log
                .prepare_record_manifest_owner(term, job_id, manifest, capture_incarnation)?
        };
        let Some(rec) = rec else {
            return Ok(());
        };
        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let start = Instant::now();
            let res = wal.append(&rec);
            let now = Instant::now();
            solo.record_if_slow(
                "record_manifest_owner",
                now.saturating_duration_since(start),
                now,
            );
            if let Err(err) = res {
                solo.set_wal_touched(false);
                return Err(err);
            }
        }
        {
            let mut guard = self.lock_state();
            guard.log.apply_wal_record_committed(&rec);
            if let Some(gc) = guard.job_gpu_classes.get(&job_id.sequence).cloned() {
                guard.snapshot_gpu_classes.insert(manifest, gc);
            }
        }
        solo.set_wal_touched(false);
        Ok(())
    }

    /// Remove `(tenant_id, manifest)` ownership and clear `last_snapshot` on matching jobs
    /// belonging to `tenant_id`. Returns `Ok(true)` if anything was removed, `Ok(false)` if
    /// already absent (idempotent).
    pub fn remove_manifest_owner(
        &self,
        tenant_id: ProjectId,
        manifest: Digest,
    ) -> Result<bool, LogError> {
        let mut solo = self.acquire_solo_write();
        let mut wal_guard = self.lock_wal();
        if let Some(wal) = wal_guard.as_ref() {
            wal.check_poisoned()?;
        }
        let rec = {
            let guard = self.lock_state();
            let term = guard.log.leader_term();
            guard
                .log
                .prepare_remove_manifest_owner(term, tenant_id, manifest)?
        };
        let Some(rec) = rec else {
            return Ok(false);
        };
        if let Some(wal) = wal_guard.as_mut() {
            solo.set_wal_touched(true);
            let start = Instant::now();
            let res = wal.append(&rec);
            let now = Instant::now();
            solo.record_if_slow(
                "remove_manifest_owner",
                now.saturating_duration_since(start),
                now,
            );
            if let Err(err) = res {
                solo.set_wal_touched(false);
                return Err(err);
            }
        }
        self.lock_state().log.apply_wal_record_committed(&rec);
        solo.set_wal_touched(false);
        Ok(true)
    }

    /// Whether `manifest` is a recorded snapshot of one of `tenant_id`'s jobs.
    pub fn manifest_owned(&self, tenant_id: ProjectId, manifest: &Digest) -> bool {
        self.lock_state().log.manifest_owned(tenant_id, manifest)
    }

    /// Return this shard's supported and effective state-machine capabilities.
    pub fn capabilities(&self) -> ShardCapabilities {
        self.lock_state().log.capabilities()
    }

    /// Record the exact [`GpuClass`] of a live GPU job once ready on a worker (#1778).
    pub fn record_job_gpu_class(&self, job_id: JobId, gpu_class: GpuClass) {
        self.lock_state()
            .job_gpu_classes
            .insert(job_id.sequence, gpu_class);
    }

    /// Record the exact [`GpuClass`] captured for a GPU snapshot manifest (#1778).
    pub fn record_snapshot_gpu_class(&self, manifest: Digest, gpu_class: GpuClass) {
        self.lock_state()
            .snapshot_gpu_classes
            .insert(manifest, gpu_class);
    }

    /// Query the exact [`GpuClass`] recorded for a GPU snapshot manifest (#1778).
    pub fn query_snapshot_gpu_class(&self, manifest: &Digest) -> Option<GpuClass> {
        self.lock_state()
            .snapshot_gpu_classes
            .get(manifest)
            .cloned()
    }

    /// Query the durably recorded Vivid CPU generation tag and `machine_view_digest` for
    /// a Vivid snapshot manifest (`#2156`).
    pub fn query_snapshot_vivid_view(&self, manifest: &Digest) -> Option<super::VividSnapshotView> {
        self.lock_state().log.snapshot_vivid_view(manifest).cloned()
    }

    /// Query all home network IDs and mesh IDs hosted by live placements on `worker_identity` (#2352).
    pub fn query_worker_networks(&self, worker_identity: &str) -> WorkerNetworks {
        let guard = self.lock_state();
        let matching_workers: Vec<WorkerId> = guard
            .workers
            .values()
            .filter(|w| {
                w.identity == worker_identity
                    || format_worker_id(w.worker_id).as_str() == worker_identity
            })
            .map(|w| w.worker_id)
            .collect();
        if matching_workers.is_empty() {
            return WorkerNetworks::default();
        }
        let mut network_ids = Vec::new();
        let mut mesh_ids = Vec::new();
        for entry in guard.log.jobs() {
            let Some(placement) = entry.current_placement else {
                continue;
            };
            if !matching_workers.contains(&placement.worker_id) {
                continue;
            }
            if placement.network_id != 0 {
                network_ids.push(placement.network_id);
            }
            for &mid in &entry.create_request.mesh_ids {
                if mid != 0 {
                    mesh_ids.push(mid);
                }
            }
        }
        network_ids.sort_unstable();
        network_ids.dedup();
        mesh_ids.sort_unstable();
        mesh_ids.dedup();
        WorkerNetworks {
            network_ids,
            mesh_ids,
        }
    }
}
