//! Shared worker state handle (`WorkerShared`) and atomic state/journal transitions.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_svid::SvidRoleKind;
use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, HashAlgorithm, JobId, JobRuntime,
    LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome, ReadyOutcome,
    RequestId, SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotResponse, SnapshotStatus,
    SpawnItem, SpawnReadyEvent, TenantId, WorkerId, WorkerMessage,
};

use crate::bare;
use crate::cgroup::{CgroupSeriesFds, CgroupSeriesSample, CgroupV2Hook, SERIES_READ_BUF_LEN};
use crate::console::{Console, ConsoleHub};
use crate::exposure::{
    ExposureConfig, ExposureTracker, SnapshotBackend, SnapshotTask, is_not_checkpointable_error,
    warden_snapshot_timeout,
};
use crate::gpu_broker::GpuBrokerManager;
use crate::hooks::{
    GpuCleanupReason, JobLifecycleHook, JobSpawnContext, SnapshotCommitEvent,
    SnapshotCommittedHook, SpecValidatorHook, WorkerHooks,
};
use crate::job_series::{JobSeriesStore, SeriesRead};
#[cfg(test)]
use crate::journal::JournalData;
use crate::journal::{ActiveSandboxRecord, ExitOutboxRecord, JournalStore, now_unix_ms};
use crate::live_upgrade::{HandoverEnvelope, HandoverJobRecord};
use crate::net::WorkerNet;
use crate::peer_auth::{PeerKey, peer_authorized};
use crate::pool::WardenPool;
use crate::supervisor::SandboxControl;
use crate::telemetry::{
    TelemetrySnapshotInput, WatermarkTracker, WorkerLocality, build_telemetry_batch,
};
use crate::vivid::Monitor;
use crate::wire::FrameWriter;

use super::console_cache::ExitedConsoleCache;
use super::exec::{self};
use super::inbound::Peer;
use super::lifecycle::run_self_fence_cleanup;
use super::snapshot::{
    SnapshotLookup, execute_snapshot_fenced, invoke_snapshot_committed_hook,
    lookup_snapshot_request,
};
use super::state::{
    ActiveSandboxEntry, LeaseWake, RequestOutcome, TelemetryWake, WardenRenewJob, WardenRenewQueue,
    WorkerState,
};
use super::{
    EXITED_CONSOLE_BUDGET_BYTES, MAX_COMPLETED_ERROR_MESSAGE_BYTES, ReclaimDrainReport,
    WardenDataConfig, remove_job_dir, sandbox_paths, truncate_utf8,
};

pub struct WorkerShared {
    pub(super) blob_dir: PathBuf,
    pub(super) warden_bin: PathBuf,
    pub(super) inherit_warden_stdout: bool,
    pub(super) consoles: Option<Arc<ConsoleHub>>,
    pub(super) peer_key: Option<PeerKey>,
    pub(super) journal: JournalStore,
    pub(super) negotiated_protocol_version: u16,
    pub(super) telemetry_interval_ms: u32,
    pub(super) pool: WardenPool,
    pub(super) net: Option<WorkerNet>,
    /// Set when this worker advertises the `vivid` runtime.
    pub(super) vivid: Option<Monitor>,
    pub(super) data_config: Option<WardenDataConfig>,
    pub(super) snapshot_backend: Arc<dyn SnapshotBackend>,
    pub(super) spec_validator: Option<Arc<dyn SpecValidatorHook>>,
    pub(super) snapshot_committed_hook: Option<Arc<dyn SnapshotCommittedHook>>,
    pub(super) cgroup_hook: Option<Arc<CgroupV2Hook>>,
    pub(super) job_series: JobSeriesStore,
    pub(super) job_lifecycle_hooks: Vec<Arc<dyn JobLifecycleHook>>,
    pub(super) gpu_broker: Option<Arc<GpuBrokerManager>>,
    pub(super) hooks: WorkerHooks,
    pub(super) state: Mutex<WorkerState>,
    pub(super) outbox_cv: Condvar,
    pub(super) outbox_ack_cv: Condvar,
    pub(super) telemetry_mu: Mutex<TelemetryWake>,
    pub(super) telemetry_cv: Condvar,
    pub(super) lease_mu: Mutex<LeaseWake>,
    pub(super) lease_cv: Condvar,
    pub(super) warden_renew_mu: Mutex<WardenRenewQueue>,
    pub(super) warden_renew_cv: Condvar,
    pub(super) shutdown_mu: Mutex<bool>,
    pub(super) shutdown_cv: Condvar,
    pub(super) shutdown: AtomicBool,
    pub(super) active_supervisors: AtomicUsize,
    pub(super) self_fence_cleanup_active: AtomicUsize,
    pub(super) session_threads: Mutex<Vec<JoinHandle<()>>>,
    pub(super) in_flight_snapshots: AtomicUsize,
    pub(super) in_flight_execs: AtomicUsize,
    pub(super) exec_replay: Mutex<exec::ExecReplayCache>,
    pub(super) next_corr_id: AtomicU64,
    pub(super) next_snapshot_id: AtomicU64,
}

pub(crate) struct ActiveSupervisorGuard(Arc<WorkerShared>);

impl Drop for ActiveSupervisorGuard {
    fn drop(&mut self) {
        self.0.active_supervisors.fetch_sub(1, Ordering::AcqRel);
        self.0.notify_lease_updated();
    }
}

/// Resolves the `ExitReport::result` for an exiting job.
///
pub(super) const SNAPSHOT_MANIFEST_BLOB_TAG: BlobTag =
    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);

pub(super) fn is_valid_snapshot_manifest(manifest: BlobId) -> bool {
    manifest.tag == SNAPSHOT_MANIFEST_BLOB_TAG && manifest.digest != [0u8; 32]
}

/// Resolve the [`ExitReport::result`] blob for a completed job.
///
/// - For `JobKind::ImageBuild`: only a successful exit (`Exited` with exit code 0)
///   carries a non-zero result, read from `<job_dir>/result` before the job
///   directory is removed. If that file is missing, unreadable, invalid, or
///   zero, the exit is downgraded to `ExitReason::Failed` (exit code `-1`) with
///   `BlobId::ZERO` so a build never reports success without a durable receipt.
/// - For non-build jobs: a [`ExitReason::Moved`] exit after a committed `Stop`
///   or `Move` snapshot carries that snapshot's manifest blob; any other exit
///   reason (or a `Moved` exit with no committed stop/move behind it) carries
///   [`BlobId::ZERO`].
pub(super) fn resolve_exit_result(
    is_image_build: bool,
    record: &mut ExitRecord,
    exit_journal_path: &Path,
    stop_manifest: Option<BlobId>,
) -> BlobId {
    if !is_image_build {
        return if record.reason == ExitReason::Moved {
            stop_manifest
                .filter(|m| is_valid_snapshot_manifest(*m))
                .unwrap_or(BlobId::ZERO)
        } else {
            BlobId::ZERO
        };
    }
    if record.reason == ExitReason::Exited && record.exit_code == 0 {
        let job_dir = bare::job_dir(exit_journal_path);
        if let Some(result) = bare::read_result(&job_dir) {
            return result;
        }
        record.reason = ExitReason::Failed;
        record.exit_code = -1;
    }
    BlobId::ZERO
}

impl WorkerShared {
    /// The console thread, absent when wardens inherit the worker's stdout.
    pub(crate) fn consoles(&self) -> Option<&Arc<ConsoleHub>> {
        self.consoles.as_ref()
    }

    pub(crate) fn run_after_spawn_hooks(&self, ctx: &JobSpawnContext) -> io::Result<()> {
        for hook in &self.job_lifecycle_hooks {
            hook.after_spawn(ctx)?;
        }
        if ctx.runtime == JobRuntime::Bare {
            self.job_series
                .register_bare(ctx.job_id, ctx.attempt, ctx.epoch);
        } else if let Some(fds) = self
            .cgroup_hook
            .as_ref()
            .and_then(|hook| hook.guest_cgroup_path(ctx.job_id, ctx.attempt.0, ctx.epoch))
            .and_then(|dir| CgroupSeriesFds::open(&dir))
        {
            self.job_series.register_live_with_fds(
                ctx.job_id,
                ctx.attempt,
                ctx.epoch,
                Arc::new(fds),
            );
        } else {
            self.job_series
                .register_live(ctx.job_id, ctx.attempt, ctx.epoch);
        }
        Ok(())
    }

    /// Register a re-attached live attempt with the series store (starting a
    /// fresh series from re-attach; earlier pre-restart history is not persisted).
    pub(crate) fn register_reattached_job_series(&self, record: &ActiveSandboxRecord) {
        if record.runtime == JobRuntime::Bare {
            self.job_series
                .register_bare(record.job_id, record.attempt, record.epoch);
        } else if let Some(fds) = self
            .cgroup_hook
            .as_ref()
            .and_then(|hook| {
                hook.existing_guest_cgroup_path(record.job_id, record.attempt.0, record.epoch)
            })
            .and_then(|dir| CgroupSeriesFds::open(&dir))
        {
            self.job_series.register_live_with_fds(
                record.job_id,
                record.attempt,
                record.epoch,
                Arc::new(fds),
            );
        } else {
            self.job_series
                .register_live(record.job_id, record.attempt, record.epoch);
        }
    }

    /// Discard a live attempt's series entry and drop its held descriptors
    /// (used before retry cgroup teardown and on re-attach rollback).
    pub(crate) fn discard_job_series(&self, job_id: JobId, attempt: Attempt) {
        self.job_series.discard_live(job_id, attempt);
    }

    /// Read the bounded CPU and memory series for `(job_id, attempt)` within
    /// `[t0_unix_ms, t1_unix_ms]`.
    pub fn read_job_series(
        &self,
        job_id: JobId,
        attempt: Attempt,
        t0_unix_ms: u64,
        t1_unix_ms: u64,
    ) -> SeriesRead {
        self.job_series
            .read(job_id, attempt, t0_unix_ms, t1_unix_ms)
    }

    /// Access the worker's per-attempt CPU and memory series store.
    pub fn job_series(&self) -> &JobSeriesStore {
        &self.job_series
    }

    pub(super) fn finish_job_series(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        runtime: JobRuntime,
    ) {
        if runtime == JobRuntime::Bare {
            self.job_series.finish_bare(job_id, attempt, epoch);
            return;
        }
        let mut stack_buf = [0u8; SERIES_READ_BUF_LEN];
        let final_sample = self
            .job_series
            .fds_for_live(job_id, attempt)
            .map(|fds| fds.sample_with_buf(false, &mut stack_buf));
        self.job_series
            .finish_attempt(job_id, attempt, epoch, final_sample.as_ref());
    }

    pub(crate) fn run_on_exit_committed_hooks(
        &self,
        job_id: JobId,
        attempt: u32,
        epoch: PlacementEpoch,
    ) {
        for hook in self.job_lifecycle_hooks.iter().rev() {
            if catch_unwind(AssertUnwindSafe(|| {
                hook.on_exit_committed(job_id, attempt, epoch)
            }))
            .is_err()
            {
                eprintln!(
                    "rvisor-worker: job lifecycle hook panicked in on_exit_committed \
                     for job {}/{} attempt {} epoch {}",
                    job_id.shard, job_id.sequence, attempt, epoch.0
                );
            }
        }
    }

    pub(super) fn inbound_peer_authorized(
        &self,
        peer: Peer,
        peer_addr: Option<SocketAddr>,
        msg: &WorkerMessage,
    ) -> bool {
        match peer {
            Peer::Mtls(role) => match role {
                SvidRoleKind::Api | SvidRoleKind::Scheduler => matches!(
                    msg,
                    WorkerMessage::TerminateRequest(_)
                        | WorkerMessage::AuthenticatedTerminateRequest(_)
                        | WorkerMessage::SnapshotRequest(_)
                        | WorkerMessage::AuthenticatedSnapshotRequest(_)
                        | WorkerMessage::ExecRequest(_)
                        | WorkerMessage::ConsoleAttachRequest(_)
                        | WorkerMessage::ConsoleReadRequest(_)
                ),
                SvidRoleKind::Edge => matches!(
                    msg,
                    WorkerMessage::ConsoleAttachRequest(_) | WorkerMessage::ConsoleReadRequest(_)
                ),
                _ => false,
            },
            Peer::ControlPlane => true,
            Peer::Loopback | Peer::Remote => {
                peer_addr.is_some_and(|p| peer_authorized(self.peer_key.as_ref(), p.ip(), msg))
            }
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn build_handover_envelope(&self) -> HandoverEnvelope {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut jobs: Vec<HandoverJobRecord> = state
            .sandboxes
            .values()
            .map(|entry| HandoverJobRecord {
                job_id: entry.record.job_id,
                attempt: entry.record.attempt.0,
                epoch: entry.record.epoch.0,
                runtime_is_bare: entry.record.runtime == JobRuntime::Bare,
                warden_pid: 0,
                fd_count: 0,
            })
            .collect();
        jobs.sort_by_key(|j| j.job_id);
        HandoverEnvelope {
            worker_id: state.worker_id,
            lease_term: state.lease_term,
            highest_leader_term: state.highest_leader_term,
            worker_binary_version: u64::from(PROTOCOL_VERSION),
            listen_fd_count: 1,
            standby_switch_fd_count: 0,
            jobs,
        }
    }

    pub(super) fn drain_console(&self, console: Option<&Arc<Console>>) {
        if let (Some(hub), Some(console)) = (&self.consoles, console) {
            hub.drain(console);
        }
    }

    pub(super) fn complete_console_exit(
        &self,
        console: Option<&Arc<Console>>,
        reason: ExitReason,
        code: i32,
    ) {
        if let (Some(hub), Some(console)) = (&self.consoles, console) {
            hub.complete_exit(console, reason, code);
        }
    }

    pub(super) fn finish_console(
        &self,
        console: Option<&Arc<Console>>,
        reason: ExitReason,
        code: i32,
    ) {
        if let (Some(hub), Some(console)) = (&self.consoles, console) {
            hub.finish(console, reason, code);
        }
    }

    /// Access the cross-swath TLS signer and GPU cleanup hooks owned by this worker.
    pub fn hooks(&self) -> &WorkerHooks {
        &self.hooks
    }

    /// Access the confined `gpuio` broker manager if configured for this worker.
    pub fn gpu_broker(&self) -> Option<&Arc<GpuBrokerManager>> {
        self.gpu_broker.as_ref()
    }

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
    #[cfg(test)]
    pub(crate) fn load_journal_for_test(&self) -> io::Result<JournalData> {
        self.journal.load()
    }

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
            gpu_broker: None,
            hooks: WorkerHooks::default_for_gpu_count(0),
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
            },
            Ok(SnapshotLookup::Execute {
                worker_id,
                req,
                dirty_bytes,
                control,
                timeout,
            }) => execute_snapshot_fenced(self, worker_id, req, dirty_bytes, &control, timeout),
            Err(err) => SnapshotResponse {
                job_id: req.job_id,
                epoch: req.epoch,
                status: SnapshotStatus::Failed,
                captured_parts: SnapshotParts::NONE,
                manifest: BlobId::ZERO,
                dirty_bytes: 0,
                message: format!("journal persist failed: {err}"),
            },
        }
    }

    pub(crate) fn net(&self) -> Option<&WorkerNet> {
        self.net.as_ref()
    }

    pub(crate) fn has_data_endpoint(&self) -> bool {
        self.data_config.is_some()
    }

    pub(crate) fn vivid(&self) -> Option<&Monitor> {
        self.vivid.as_ref()
    }

    pub(crate) fn warden_data_args(&self, tenant_id: TenantId) -> Vec<String> {
        self.data_config
            .as_ref()
            .map(|cfg| cfg.to_warden_args(tenant_id))
            .unwrap_or_default()
    }

    /// The tenant the spawn push names, on a control-plane session new enough to carry one.
    pub(crate) fn pushed_tenant(&self, item: &SpawnItem) -> Option<TenantId> {
        (self.negotiated_protocol_version >= PROTOCOL_VERSION).then_some(item.tenant_id)
    }

    /// Persist the current state snapshot into `--journal-dir` atomically while
    /// holding `state` so journal writes are strictly linearizable.
    pub(super) fn persist_locked(&self, state: &WorkerState) -> io::Result<()> {
        let data = state.snapshot_journal();
        self.journal.save(&data)
    }

    /// Wake the telemetry thread immediately to push an out-of-band
    /// `TelemetryBatch` (e.g., on IMDS reclaim notice).
    pub(super) fn request_immediate_telemetry(&self) {
        {
            let mut wake = self.telemetry_mu.lock().unwrap_or_else(|e| e.into_inner());
            wake.urgent = true;
        }
        self.telemetry_cv.notify_all();
    }

    /// Wake the lease monitor so it recalculates renewal/fence timers immediately.
    pub(super) fn notify_lease_updated(&self) {
        {
            let mut wake = self.lease_mu.lock().unwrap_or_else(|e| e.into_inner());
            wake.updated = true;
        }
        self.lease_cv.notify_all();
    }

    /// Enqueue a `WardenControlMessage::RenewLease` fan-out batch onto the
    /// dedicated `"warden-renew"` worker so a slow or wedged warden socket
    /// can never block the control-plane read loop.
    pub(super) fn enqueue_warden_renew(
        &self,
        deadline: Option<Instant>,
        fallback_ms: u64,
        controls: Vec<Arc<SandboxControl>>,
    ) {
        if controls.is_empty() {
            return;
        }
        {
            let mut queue = self
                .warden_renew_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if queue.shutdown {
                return;
            }
            queue.latest = Some(WardenRenewJob {
                deadline,
                fallback_ms,
                controls,
            });
        }
        self.warden_renew_cv.notify_all();
    }

    /// Immediately self-fence the worker:
    /// - Phase 1 (pure lock-only, zero I/O): mark `self_fenced = true`, arm
    ///   `force_fence_killed` and a zero-slack hard-kill deadline across ALL
    ///   active sandboxes so every supervisor thread `SIGKILL`s its warden in
    ///   parallel, and revoke TLS signing keys.
    /// - Phase 2 (off-critical-path background cleanup): send best-effort
    ///   short-timeout `Terminate(0)` frames (for re-attached wardens), drain
    ///   pre-started idle wardens, and notify the GPU adapter of the drain.
    pub(crate) fn trigger_self_fence(self: &Arc<Self>, reason: &str) {
        self.trigger_self_fence_inner(reason, true);
    }

    pub(super) fn trigger_self_fence_no_rejoin(self: &Arc<Self>, reason: &str) {
        self.trigger_self_fence_inner(reason, false);
    }

    pub(super) fn trigger_self_fence_inner(self: &Arc<Self>, reason: &str, rejoin_after: bool) {
        let live_controls: Vec<Arc<SandboxControl>> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let already_fenced = state.self_fenced;
            state.self_fenced = true;
            if rejoin_after {
                state.rejoin_on_fence = true;
            }
            state.pending_lease_renews.clear();
            let controls: Vec<_> = state
                .sandboxes
                .values()
                .map(|entry| Arc::clone(&entry.control))
                .collect();
            if already_fenced && controls.is_empty() {
                drop(state);
                if rejoin_after {
                    self.notify_lease_updated();
                }
                return;
            }
            controls
        };

        eprintln!(
            "rvisor-worker: self-fencing ({reason}); stopping {} active sandbox(es)",
            live_controls.len()
        );

        // Phase 1: zero blocking I/O across all active sandboxes.
        for control in &live_controls {
            control.mark_force_fence_killed();
        }
        self.hooks.tls_signer.revoke_all();

        // Phase 2: off-critical-path socket notification, pool drain, and GPU cleanup.
        // Increment `self_fence_cleanup_active` BEFORE waking `lease_cv` so the lease
        // monitor waits for cleanup to finish before closing the session to rejoin.
        self.self_fence_cleanup_active
            .fetch_add(1, Ordering::AcqRel);
        self.notify_lease_updated();

        let cleanup_shared = Arc::clone(self);
        let fallback_controls = live_controls.clone();
        match thread::Builder::new()
            .name("self-fence-cleanup".into())
            .spawn(move || {
                struct CleanupGuard(Arc<WorkerShared>);
                impl Drop for CleanupGuard {
                    fn drop(&mut self) {
                        self.0
                            .self_fence_cleanup_active
                            .fetch_sub(1, Ordering::AcqRel);
                        self.0.notify_lease_updated();
                    }
                }
                let _guard = CleanupGuard(Arc::clone(&cleanup_shared));
                run_self_fence_cleanup(&cleanup_shared, live_controls);
            }) {
            Ok(handle) => self.track_session_thread(handle),
            Err(_) => {
                // Every operation inside `run_self_fence_cleanup` is bounded
                // (25ms write timeout / async GPU detach), so inline fallback stays safe.
                run_self_fence_cleanup(self, fallback_controls);
                self.self_fence_cleanup_active
                    .fetch_sub(1, Ordering::AcqRel);
                self.notify_lease_updated();
            }
        }
    }

    pub(crate) fn enter_active_supervisor(self: &Arc<Self>) -> ActiveSupervisorGuard {
        self.active_supervisors.fetch_add(1, Ordering::AcqRel);
        ActiveSupervisorGuard(Arc::clone(self))
    }

    pub(super) fn track_session_thread(&self, handle: JoinHandle<()>) {
        let mut threads = self
            .session_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < threads.len() {
            if threads[i].is_finished() {
                let done = threads.swap_remove(i);
                let _ = done.join();
            } else {
                i += 1;
            }
        }
        threads.push(handle);
    }

    pub(super) fn join_session_threads(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut threads = self
                .session_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *threads)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }

    pub(super) fn should_rejoin_after_fence(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.self_fenced && state.rejoin_on_fence
    }

    pub(super) fn build_telemetry_snapshot(&self, now: Instant) -> rvisor_protocol::TelemetryBatch {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        build_telemetry_batch(&TelemetrySnapshotInput {
            worker_id: state.worker_id,
            lease_term: state.lease_term,
            locality: state.locality,
            total_cpu_millis: state.total_cpu_millis,
            used_cpu_millis: state.used_cpu_millis,
            total_memory_mib: state.total_memory_mib,
            used_memory_mib: state.used_memory_mib,
            active_jobs: state.sandboxes.len(),
            pending_exits: state.exit_outbox.len(),
            draining: state.draining || state.self_fenced,
            drain_deadline: state.drain_deadline,
            reclaim_notice_received: state.reclaim_notice_received,
            reclaim_deadline: state.reclaim_deadline,
            exposure_bytes: state.exposure.total_exposure_bytes(),
            drain_rate_bps: state.exposure.drain_rate_bps(),
            watermarks: &state.watermarks,
            now,
        })
    }

    pub(super) fn sample_job_series_round(
        &self,
        due_fds: &mut Vec<(JobId, Attempt, Arc<CgroupSeriesFds>)>,
        samples_buf: &mut Vec<(JobId, Attempt, CgroupSeriesSample)>,
    ) {
        if !self.job_series.cgroup_enabled() {
            return;
        }
        let now_ms = self.job_series.now_unix_ms();
        self.job_series.collect_due_fds(now_ms, due_fds);
        if due_fds.is_empty() {
            return;
        }
        samples_buf.clear();
        let mut stack_buf = [0u8; SERIES_READ_BUF_LEN];
        for (job_id, attempt, fds) in due_fds.iter() {
            let sample = fds.sample_with_buf(true, &mut stack_buf);
            samples_buf.push((*job_id, *attempt, sample));
        }
        due_fds.clear();
        self.job_series.record_samples_batch(samples_buf, now_ms);
    }

    /// Persist the OS process identity (`pid`, `/proc/<pid>/stat` start ticks) of a
    /// supervised child so restart recovery can verify and terminate an unresponsive
    /// process before reporting it killed (#2551).
    pub(crate) fn record_sandbox_process_identity(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        pid: u32,
        start_ticks: u64,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = state.sandboxes.get_mut(&job_id) else {
            return;
        };
        if entry.record.attempt != attempt || entry.record.epoch != epoch {
            return;
        }
        if entry.record.process_pid == pid && entry.record.process_start_ticks == start_ticks {
            return;
        }
        entry.record.process_pid = pid;
        entry.record.process_start_ticks = start_ticks;
        let _ = self.persist_locked(&state);
    }

    /// Atomically transition a starting sandbox to `RequestOutcome::Running`
    /// ONLY if the worker has not self-fenced and the sandbox is still registered.
    /// Returns `false` if the worker self-fenced concurrently, instructing the
    /// supervisor to kill the child and suppress `SpawnReadyEvent::Ready`.
    pub(crate) fn mark_sandbox_running_if_unfenced(
        &self,
        job_id: JobId,
        request_id: RequestId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        control_endpoint: String,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.self_fenced || !state.sandboxes.contains_key(&job_id) {
            return false;
        }
        state.request_index.insert(
            (request_id, attempt),
            RequestOutcome::Running {
                job_id,
                epoch,
                control_endpoint,
            },
        );
        true
    }

    /// Journal the failure and its `Failed` exit in one write, then send the failed ready
    /// event, then wake the outbox: the scheduler logs why before it logs the exit.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_startup_failure(
        &self,
        reply_writer: &FrameWriter,
        correlation_id: u64,
        job_id: JobId,
        request_id: RequestId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        deadline_unix_ms: u64,
        code: i32,
        message: String,
    ) {
        let failed_event = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id,
            job_id,
            attempt,
            epoch,
            outcome: ReadyOutcome::Failed {
                code,
                message: message.clone(),
            },
        });
        let (console, runtime, cleaning) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let cleaning = self.hooks.gpu_cleanup.begin_cleanup(job_id);
            let mut console = None;
            let mut runtime = JobRuntime::Rvisor;
            let effective_deadline = if let Some(entry) = state.sandboxes.remove(&job_id) {
                state.release(entry.record.limits);
                console = entry.console;
                runtime = entry.record.runtime;
                entry.record.deadline_unix_ms
            } else {
                deadline_unix_ms
            };
            state.exposure.unregister_job(job_id);
            let now_ms = now_unix_ms();
            if effective_deadline > now_ms {
                state.request_index.insert(
                    (request_id, attempt),
                    RequestOutcome::Failed {
                        job_id,
                        epoch,
                        code,
                        message: truncate_utf8(message, MAX_COMPLETED_ERROR_MESSAGE_BYTES),
                        deadline_unix_ms: effective_deadline,
                    },
                );
            } else {
                state.request_index.remove(&(request_id, attempt));
            }
            state.prune_expired_entries(now_ms);
            state.record_exited_sandbox(job_id, epoch);
            let exit = ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id,
                reason: ExitReason::Failed,
                worker_id: state.worker_id,
                epoch,
                attempt,
                exit_code: code,
                exited_at_unix_ms: now_ms,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            state.exit_outbox.insert(
                (job_id, attempt, epoch),
                ExitOutboxRecord {
                    record: exit,
                    result: BlobId::ZERO,
                },
            );
            if let Err(err) = self.persist_locked(&state) {
                eprintln!(
                    "rvisor-worker: failed to persist worker journal on startup failure: {err}"
                );
            }
            (console, runtime, cleaning)
        };
        self.finish_console(console.as_ref(), ExitReason::Failed, code);
        // Before the failure report reaches the control plane, mirroring `record_sandbox_exit`.
        self.detach_net(job_id);
        let _ = reply_writer.send(&failed_event, correlation_id);
        self.outbox_cv.notify_all();
        let _ = self.hooks.tls_signer.revoke_job_keys(job_id);
        let _ = self
            .hooks
            .gpu_cleanup
            .on_job_cleanup(job_id, GpuCleanupReason::StartupFailed);
        drop(cleaning);
        self.finish_job_series(job_id, attempt, epoch, runtime);
        self.run_on_exit_committed_hooks(job_id, attempt.0, epoch);
    }

    pub(crate) fn rollback_reattached_in_memory(&self, job_id: JobId) {
        let attempt = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let attempt = if let Some(entry) = state.sandboxes.remove(&job_id) {
                state.release(entry.record.limits);
                state
                    .request_index
                    .remove(&(entry.record.request_id, entry.record.attempt));
                Some(entry.record.attempt)
            } else {
                None
            };
            state.exposure.unregister_job(job_id);
            attempt
        };
        if let Some(attempt) = attempt {
            self.job_series.discard_live(job_id, attempt);
        }
    }

    pub(crate) fn detach_net(&self, job_id: JobId) {
        if let Some(net) = &self.net {
            net.detach(job_id);
        }
    }

    pub(crate) fn record_sandbox_exit(
        &self,
        control: &SandboxControl,
        mut record: ExitRecord,
        socket_path: &Path,
        exit_journal_path: &Path,
    ) -> ExitReason {
        control.wait_stop_published();
        // The exit is reported only once the output is drained, so whoever sees the job
        // exited can read all of it.
        let console = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .sandboxes
                .get(&record.job_id)
                .and_then(|entry| entry.console.clone())
        };
        self.drain_console(console.as_ref());
        crate::stage_trace::emit("exit_recorded", record.job_id);
        // Before the exit reaches the outbox, so no exit report precedes the unregistration.
        self.detach_net(record.job_id);
        let _ = fs::remove_file(crate::net::nic_socket_path(socket_path));
        let (persisted, runtime, cleaning) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let cleaning = self.hooks.gpu_cleanup.begin_cleanup(record.job_id);
            let stop_manifest = control.finalize_exit(&mut record);
            let now_ms = now_unix_ms();
            let (tenant_id, is_image_build, runtime) =
                if let Some(entry) = state.sandboxes.remove(&record.job_id) {
                    state.release(entry.record.limits);
                    if entry.record.deadline_unix_ms > now_ms {
                        state.request_index.insert(
                            (entry.record.request_id, entry.record.attempt),
                            RequestOutcome::Exited {
                                job_id: record.job_id,
                                epoch: record.epoch,
                                deadline_unix_ms: entry.record.deadline_unix_ms,
                            },
                        );
                    } else {
                        state
                            .request_index
                            .remove(&(entry.record.request_id, entry.record.attempt));
                    }
                    (
                        entry.tenant_id,
                        entry.record.is_image_build,
                        entry.record.runtime,
                    )
                } else {
                    (0, false, JobRuntime::Rvisor)
                };
            let result = resolve_exit_result(
                is_image_build,
                &mut record,
                exit_journal_path,
                stop_manifest,
            );
            state.exposure.unregister_job(record.job_id);
            state.prune_expired_entries(now_ms);
            state.record_exited_sandbox(record.job_id, record.epoch);
            if let Some(console) = console.clone() {
                state.keep_exited_console(record.job_id, record.epoch, tenant_id, console);
            }
            state.exit_outbox.insert(
                (record.job_id, record.attempt, record.epoch),
                ExitOutboxRecord { record, result },
            );
            (self.persist_locked(&state), runtime, cleaning)
        };
        self.complete_console_exit(console.as_ref(), record.reason, record.exit_code);

        let _ = self.hooks.tls_signer.revoke_job_keys(record.job_id);
        let gpu_reason = if matches!(record.reason, ExitReason::Killed | ExitReason::Signaled) {
            GpuCleanupReason::SandboxKilled
        } else {
            GpuCleanupReason::SandboxExited
        };
        let _ = self
            .hooks
            .gpu_cleanup
            .on_job_cleanup(record.job_id, gpu_reason);
        drop(cleaning);
        self.finish_job_series(record.job_id, record.attempt, record.epoch, runtime);
        self.run_on_exit_committed_hooks(record.job_id, record.attempt.0, record.epoch);

        match persisted {
            Ok(()) => {
                // Remove per-sandbox files ONLY after the worker journal has durably
                // captured the ExitRecord in `exit_outbox`.
                let _ = fs::remove_file(socket_path);
                remove_job_dir(&bare::job_dir(exit_journal_path));
                let _ = fs::remove_file(exit_journal_path);
            }
            Err(err) => {
                // Keep `exit_journal_path` (and socket) intact on disk so a restart
                // can still recover the `ExitRecord` from the warden's exit journal.
                eprintln!(
                    "rvisor-worker: failed to persist worker journal on sandbox exit \
                     (preserving exit journal {}): {err}",
                    exit_journal_path.display()
                );
            }
        }

        self.outbox_cv.notify_all();
        record.reason
    }

    pub(crate) fn remaining_fenced_lease_ms(&self) -> u64 {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.self_fenced {
            return 0;
        }
        state.remaining_fenced_lease_ms(Instant::now())
    }

    pub(super) fn next_correlation_id(&self) -> u64 {
        self.next_corr_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn next_snapshot_id(&self) -> u64 {
        self.next_snapshot_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn sandbox_paths(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
    ) -> (PathBuf, PathBuf) {
        sandbox_paths(self.journal.dir(), job_id, attempt, epoch)
    }
}
