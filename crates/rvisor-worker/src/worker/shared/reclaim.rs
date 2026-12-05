//! Exposure accounting, GPU checkpointability tracking, standalone harness setup,
//! spot reclaim drain, and synchronous snapshot evaluation on `WorkerShared`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    BlobId, JobId, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome,
    SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotResponse, SnapshotStatus, WorkerId,
};

use crate::exposure::{
    ExposureConfig, ExposureTracker, SnapshotBackend, SnapshotTask, is_not_checkpointable_error,
    warden_snapshot_timeout,
};
use crate::hooks::{SnapshotCommitEvent, WorkerHooks};
use crate::job_series::JobSeriesStore;
use crate::journal::{ActiveSandboxRecord, JournalStore};
use crate::pool::WardenPool;
use crate::supervisor::SandboxControl;
use crate::telemetry::{JobActivityTracker, WatermarkTracker, WorkerLocality};
use crate::worker::console_cache::ExitedConsoleCache;
use crate::worker::exec;
use crate::worker::inbound::Peer;
use crate::worker::snapshot::{
    SnapshotLookup, execute_snapshot_fenced, invoke_snapshot_committed_hook,
    lookup_snapshot_request,
};
use crate::worker::state::{
    ActiveSandboxEntry, LeaseWake, TelemetryWake, WardenRenewQueue, WorkerState,
};
use crate::worker::{EXITED_CONSOLE_BUDGET_BYTES, ReclaimDrainReport};

use super::{WorkerShared, is_valid_snapshot_manifest};

impl WorkerShared {
    /// Feed live tracked GPU VRAM bytes (`tracked_gpu_bytes`) into `exposure.gpu_bytes`
    /// for `job_id` so spot reclaim exposure accounting and pass triggers include GPU VRAM.
    pub fn update_job_gpu_bytes(&self, job_id: JobId, tracked_gpu_bytes: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.exposure.set_job_gpu_bytes(job_id, tracked_gpu_bytes);
    }

    /// Current total unshipped exposure bytes across all tracked non-`Terminate` jobs
    /// (including live GPU VRAM exposure).
    pub fn total_exposure_bytes(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .exposure
            .total_exposure_bytes()
    }

    /// Returns `true` when this reclaimable worker has reached its pass-trigger
    /// exposure threshold.
    pub fn should_trigger_pass(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .exposure
            .should_trigger_pass()
    }

    /// Return whether `job_id` is currently marked checkpointable for spot reclaim.
    pub fn is_job_checkpointable(&self, job_id: JobId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sandboxes
            .get(&job_id)
            .is_some_and(|e| e.is_checkpointable)
    }

    /// Return whether `job_id` has attached GPUs.
    pub fn job_has_gpu(&self, job_id: JobId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sandboxes
            .get(&job_id)
            .is_some_and(|e| e.has_gpu)
    }

    /// Update whether `job_id` has attached GPUs (e.g., on GPU broker adoption).
    pub fn set_job_has_gpu(&self, job_id: JobId, has_gpu: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.sandboxes.get_mut(&job_id) {
            entry.has_gpu = has_gpu;
        }
    }

    /// Record total attached GPU VRAM (MiB) for `job_id` so snapshot timeouts scale
    /// with device memory (Issue #1951).
    pub fn set_job_gpu_vram_mib(&self, job_id: JobId, vram_mib: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.sandboxes.get_mut(&job_id) {
            entry.gpu_vram_mib = vram_mib;
        }
    }

    /// Return the current tracked [`PreemptionOutcome`] for `job_id`, if registered.
    pub fn job_preemption_outcome(&self, job_id: JobId) -> Option<PreemptionOutcome> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .exposure
            .job_preemption_outcome(job_id)
    }

    /// Update whether `job_id` is checkpointable (e.g. `false` for MIG slices,
    /// `/dev/dxg`, or dynamic runtime disqualification).
    ///
    /// When `checkpointable` is `false`, also downgrades the job's
    /// [`PreemptionOutcome`] in [`ExposureTracker`] to
    /// [`PreemptionOutcome::Terminate`], immediately zeroing its exposure
    /// contribution and excluding it from pass snapshots.
    pub fn set_job_checkpointable(&self, job_id: JobId, checkpointable: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.sandboxes.get_mut(&job_id) {
            entry.is_checkpointable = checkpointable;
        }
        if !checkpointable {
            state
                .exposure
                .set_job_preemption_outcome(job_id, PreemptionOutcome::Terminate);
        }
    }

    /// Construct a standalone [`WorkerShared`] with a pluggable [`SnapshotBackend`]
    /// (useful for deterministic reclaim/snapshot integration tests without a live
    /// control-plane socket).
    pub fn new_standalone(
        worker_id: WorkerId,
        blob_dir: PathBuf,
        journal_dir: PathBuf,
        exposure_config: ExposureConfig,
        snapshot_backend: Arc<dyn SnapshotBackend>,
    ) -> io::Result<Arc<Self>> {
        fs::create_dir_all(&blob_dir)?;
        let journal = JournalStore::open(journal_dir)?;
        let state = WorkerState {
            worker_id,
            lease_term: LeaseTerm(1),
            lease_granted_at: Instant::now(),
            lease_duration_ms: 60_000,
            fence_margin_ms: 5_000,
            self_fenced: false,
            rejoin_on_fence: false,
            pending_lease_renews: VecDeque::new(),
            last_renew_sent_at: None,
            locality: WorkerLocality::default(),
            total_cpu_millis: 16_000,
            total_memory_mib: 65_536,
            used_cpu_millis: 0,
            used_memory_mib: 0,
            draining: false,
            shutdown: false,
            drain_deadline: None,
            reclaim_notice_received: false,
            reclaim_deadline: None,
            rebalance_notice_received: false,
            highest_leader_term: LeaderTerm(1),
            tombstones: HashMap::new(),
            terminate_tombstones: HashSet::new(),
            terminate_tombstone_order: VecDeque::new(),
            sandboxes: HashMap::new(),
            request_index: HashMap::new(),
            exited_sandboxes: HashMap::new(),
            exited_sandbox_order: VecDeque::new(),
            exited_consoles: ExitedConsoleCache::new(EXITED_CONSOLE_BUDGET_BYTES),
            exit_outbox: HashMap::new(),
            rewritten_exit_min_corr: HashMap::new(),
            outbox_flush_gen: 0,
            watermarks: WatermarkTracker::new(),
            job_activity: JobActivityTracker::new(),
            exposure: ExposureTracker::new(exposure_config),
        };
        Ok(Arc::new(Self {
            blob_dir,
            warden_bin: PathBuf::from("/nonexistent/warden"),
            inherit_warden_stdout: false,
            consoles: None,
            peer_key: None,
            journal,
            negotiated_protocol_version: PROTOCOL_VERSION,
            telemetry_interval_ms: 1_000,
            pool: WardenPool::disabled(),
            net: None,
            vivid: None,
            data_config: None,
            snapshot_backend,
            spec_validator: None,
            snapshot_committed_hook: None,
            cgroup_hook: None,
            job_series: JobSeriesStore::new(false),
            job_lifecycle_hooks: Vec::new(),
            egress_secret_hook: None,
            secrets_seal_key: None,
            pager_hook: None,
            bucket_credential_resolver: None,
            pager_sock: None,
            gpu_broker: None,
            hooks: WorkerHooks::default_for_gpu_count(0),
            drain_control: Arc::new(crate::drain_control::DrainControl::new()),
            state: Mutex::new(state),
            outbox_cv: Condvar::new(),
            outbox_ack_cv: Condvar::new(),
            telemetry_mu: Mutex::new(TelemetryWake::default()),
            telemetry_cv: Condvar::new(),
            lease_mu: Mutex::new(LeaseWake::default()),
            lease_cv: Condvar::new(),
            warden_renew_mu: Mutex::new(WardenRenewQueue::default()),
            warden_renew_cv: Condvar::new(),
            shutdown_mu: Mutex::new(false),
            shutdown_cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            active_supervisors: AtomicUsize::new(0),
            self_fence_cleanup_active: AtomicUsize::new(0),
            session_threads: Mutex::new(Vec::new()),
            in_flight_snapshots: AtomicUsize::new(0),
            in_flight_execs: AtomicUsize::new(0),
            exec_replay: Mutex::new(exec::ExecReplayCache::new()),
            next_corr_id: AtomicU64::new(1),
            next_snapshot_id: AtomicU64::new(1),
        }))
    }

    /// Register a live sandbox in `self` (for standalone/reclaim harnesses).
    pub fn register_live_sandbox(
        &self,
        record: ActiveSandboxRecord,
        control: Arc<SandboxControl>,
        outcome: PreemptionOutcome,
        initial_dirty_bytes: u64,
        has_gpu: bool,
        is_checkpointable: bool,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let job_id = record.job_id;
        let effective_outcome = if is_checkpointable {
            outcome
        } else {
            PreemptionOutcome::Terminate
        };
        state.exposure.register_job(
            job_id,
            initial_dirty_bytes,
            effective_outcome,
            Instant::now(),
        );
        state.sandboxes.insert(
            job_id,
            ActiveSandboxEntry {
                record,
                control,
                console: None,
                tenant_id: 0,
                is_checkpointable,
                has_gpu,
                gpu_vram_mib: 0,
                vivid_cpu_tag: None,
            },
        );
    }

    /// Execute spot reclaim drain across all live sandboxes without stalling.
    ///
    /// - Non-checkpointable sandboxes or sandboxes with [`PreemptionOutcome::Terminate`]
    ///   are terminated immediately (`control.request_terminate(grace_ms)`).
    /// - Checkpointable sandboxes (`Move` / `Stop`) are checkpointed in
    ///   smallest-residue-first order using [`SnapshotParts::FULL_GPU`] when
    ///   `has_gpu` is `true` and [`SnapshotParts::FS_AND_MEMORY`] otherwise.
    /// - If the warden refuses a checkpoint with a `NotCheckpointable` error
    ///   (e.g., guest opened UVM / graphics / video after startup), the job is
    ///   immediately downgraded via [`Self::set_job_checkpointable`] (`false`,
    ///   which switches `ExposureTracker` to [`PreemptionOutcome::Terminate`])
    ///   and terminated immediately without stalling the drain loop.
    /// - Any other checkpoint failure during reclaim also falls back to
    ///   `Terminate` so `report.unaccounted_jobs` is always `0`.
    pub fn drain_for_reclaim(&self, grace_period: Duration) -> ReclaimDrainReport {
        struct DrainItem {
            worker_id: WorkerId,
            job_id: JobId,
            epoch: PlacementEpoch,
            dirty_bytes: u64,
            has_gpu: bool,
            gpu_vram_mib: u64,
            is_checkpointable: bool,
            outcome: PreemptionOutcome,
            control: Arc<SandboxControl>,
        }

        let grace_ms = u32::try_from(grace_period.as_millis()).unwrap_or(u32::MAX);
        let items: Vec<DrainItem> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.draining = true;
            state.reclaim_notice_received = true;

            let mut terminate_now = Vec::new();
            let mut checkpoint_candidates = Vec::new();
            let mut seen = HashSet::new();

            // Order checkpointable jobs smallest-residue-first via ExposureTracker.
            for jid in state.exposure.jobs_ordered_for_drain() {
                if let Some(entry) = state.sandboxes.get(&jid)
                    && entry.control.is_alive()
                {
                    seen.insert(jid);
                    let outcome = state
                        .exposure
                        .job_preemption_outcome(jid)
                        .unwrap_or(PreemptionOutcome::Move);
                    let item = DrainItem {
                        worker_id: state.worker_id,
                        job_id: jid,
                        epoch: entry.record.epoch,
                        dirty_bytes: state.exposure.job_exposure_bytes(jid),
                        has_gpu: entry.has_gpu,
                        gpu_vram_mib: entry.gpu_vram_mib,
                        is_checkpointable: entry.is_checkpointable,
                        outcome,
                        control: Arc::clone(&entry.control),
                    };
                    if !item.is_checkpointable
                        || matches!(item.outcome, PreemptionOutcome::Terminate)
                    {
                        terminate_now.push(item);
                    } else {
                        checkpoint_candidates.push(item);
                    }
                }
            }

            // Include any remaining live sandboxes (e.g., Terminate-outcome jobs
            // excluded from `jobs_ordered_for_drain`).
            let mut remaining: Vec<DrainItem> = state
                .sandboxes
                .iter()
                .filter(|(jid, entry)| !seen.contains(jid) && entry.control.is_alive())
                .map(|(&jid, entry)| {
                    let outcome = state
                        .exposure
                        .job_preemption_outcome(jid)
                        .unwrap_or(PreemptionOutcome::Terminate);
                    DrainItem {
                        worker_id: state.worker_id,
                        job_id: jid,
                        epoch: entry.record.epoch,
                        dirty_bytes: state.exposure.job_exposure_bytes(jid),
                        has_gpu: entry.has_gpu,
                        gpu_vram_mib: entry.gpu_vram_mib,
                        is_checkpointable: entry.is_checkpointable,
                        outcome,
                        control: Arc::clone(&entry.control),
                    }
                })
                .collect();
            remaining.sort_by_key(|item| item.job_id);
            terminate_now.extend(remaining);
            terminate_now.extend(checkpoint_candidates);
            terminate_now
        };

        let mut report = ReclaimDrainReport {
            total_jobs: items.len(),
            ..ReclaimDrainReport::default()
        };

        for item in items {
            if !item.is_checkpointable || matches!(item.outcome, PreemptionOutcome::Terminate) {
                let _ = item.control.request_terminate(grace_ms);
                report.terminated += 1;
                continue;
            }

            let mode = match item.outcome {
                PreemptionOutcome::Stop => SnapshotMode::Stop,
                PreemptionOutcome::Move | PreemptionOutcome::Terminate => SnapshotMode::Move,
            };
            let parts = if item.has_gpu {
                SnapshotParts::FULL_GPU
            } else {
                SnapshotParts::FS_AND_MEMORY
            };

            match self.snapshot_backend.execute_snapshot(SnapshotTask {
                worker_id: item.worker_id,
                job_id: item.job_id,
                epoch: item.epoch,
                mode,
                parts,
                dirty_bytes: item.dirty_bytes,
                blob_dir: &self.blob_dir,
                warden: &item.control,
                timeout: warden_snapshot_timeout(item.has_gpu, item.gpu_vram_mib),
            }) {
                Ok(exec)
                    if is_valid_snapshot_manifest(exec.manifest)
                        && exec.captured_parts.validate().is_ok() =>
                {
                    let committed = {
                        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        let now = Instant::now();
                        if !state.shutdown
                            && !state.self_fenced
                            && !state.lease_expired(now)
                            && state.sandboxes.get(&item.job_id).is_some_and(|e| {
                                e.record.epoch == item.epoch && e.control.is_alive()
                            })
                        {
                            state.exposure.record_snapshot_committed(
                                item.job_id,
                                mode,
                                exec.uploaded_bytes,
                                exec.elapsed,
                                now,
                            );
                            true
                        } else {
                            false
                        }
                    };
                    if committed {
                        let event = SnapshotCommitEvent {
                            job_id: item.job_id,
                            snapshot_id: self.next_snapshot_id(),
                            epoch: item.epoch,
                            mode,
                            manifest_blob_id: exec.manifest,
                            captured_parts: exec.captured_parts,
                            duration_ms: u64::try_from(exec.elapsed.as_millis())
                                .unwrap_or(u64::MAX),
                        };
                        let stopping = item.control.begin_stop(exec.manifest);
                        invoke_snapshot_committed_hook(self, event);
                        let _ = stopping && item.control.finish_stop();
                        report.checkpointed += 1;
                    } else {
                        let _ = item.control.request_terminate(grace_ms);
                        report.fallback_terminated += 1;
                    }
                }
                Ok(_) => {
                    let _ = item.control.request_terminate(grace_ms);
                    report.fallback_terminated += 1;
                }
                Err(msg) => {
                    if is_not_checkpointable_error(&msg) {
                        self.set_job_checkpointable(item.job_id, false);
                    }
                    let _ = item.control.request_terminate(grace_ms);
                    report.fallback_terminated += 1;
                }
            }
        }

        report.unaccounted_jobs = report
            .total_jobs
            .saturating_sub(report.checkpointed + report.terminated + report.fallback_terminated);
        report
    }

    /// Synchronously evaluate and execute a [`SnapshotRequest`] as if received from
    /// the control plane (sharing the exact validation, GPU parts pairing, and
    /// `NotCheckpointable` handling of `handle_snapshot_request`).
    pub fn handle_snapshot_request_sync(&self, req: SnapshotRequest) -> SnapshotResponse {
        match lookup_snapshot_request(self, req, Peer::ControlPlane) {
            Ok(SnapshotLookup::Immediate(status, message)) => SnapshotResponse {
                job_id: req.job_id,
                epoch: req.epoch,
                status,
                captured_parts: SnapshotParts::NONE,
                manifest: BlobId::ZERO,
                dirty_bytes: 0,
                message,
                vivid_cpu_tag: None,
                vivid_machine_view_digest: [0; 32],
            },
            Ok(SnapshotLookup::Execute {
                worker_id,
                req,
                dirty_bytes,
                control,
                timeout,
                is_vivid,
                vivid_cpu_tag,
            }) => execute_snapshot_fenced(
                self,
                worker_id,
                req,
                dirty_bytes,
                &control,
                timeout,
                is_vivid,
                vivid_cpu_tag,
            ),
            Err(err) => SnapshotResponse {
                job_id: req.job_id,
                epoch: req.epoch,
                status: SnapshotStatus::Failed,
                captured_parts: SnapshotParts::NONE,
                manifest: BlobId::ZERO,
                dirty_bytes: 0,
                message: format!("journal persist failed: {err}"),
                vivid_cpu_tag: None,
                vivid_machine_view_digest: [0; 32],
            },
        }
    }
}
