//! Shared worker state handle (`WorkerShared`) and core accessors, hooks, and helpers.

mod reclaim;
mod transitions;

use std::io;
use std::net::SocketAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use rvisor_blob::{BucketMountGrant, BucketMountSpec};
use rvisor_infra_svid::{SEALED_SECRETS_KEY_LEN, SvidRoleKind};
use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, HashAlgorithm, JobId, JobRuntime,
    PROTOCOL_VERSION, PlacementEpoch, ProjectId, SpawnItem, WorkerMessage,
};

use crate::bare;
use crate::bucket_mounts::{
    BucketCredentialResolver, CloudBucketMountSpec, StaticBucketCredentialResolver,
    resolve_bucket_grants,
};
use crate::cgroup::{CgroupSeriesFds, CgroupSeriesSample, CgroupV2Hook, SERIES_READ_BUF_LEN};
use crate::console::{Console, ConsoleHub};
use crate::drain_control::DrainControl;
use crate::exposure::SnapshotBackend;
use crate::gpu_broker::GpuBrokerManager;
use crate::hooks::{
    EgressSecretProxyHook, JobLifecycleHook, JobSpawnContext, SnapshotCommittedHook,
    SpecValidatorHook, WorkerHooks,
};
use crate::job_series::{JobSeriesStore, SeriesRead};
#[cfg(test)]
use crate::journal::JournalData;
use crate::journal::{ActiveSandboxRecord, JournalStore};
use crate::live_upgrade::{HandoverEnvelope, HandoverJobRecord};
use crate::net::WorkerNet;
use crate::pager_hook::PagerLifecycleHook;
use crate::peer_auth::{PeerKey, peer_authorized};
use crate::pool::WardenPool;
use crate::supervisor::SandboxControl;
use crate::telemetry::{TelemetrySnapshotInput, build_telemetry_batch};
use crate::vivid::Monitor;

use super::exec;
use super::inbound::Peer;
use super::state::{LeaseWake, TelemetryWake, WardenRenewJob, WardenRenewQueue, WorkerState};
use super::{WardenDataConfig, sandbox_paths};

pub struct WorkerShared {
    pub(super) blob_dir: PathBuf,
    pub(super) warden_bin: PathBuf,
    pub(super) pager_sock: Option<PathBuf>,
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
    pub(super) pager_hook: Option<Arc<PagerLifecycleHook>>,
    pub(super) egress_secret_hook: Option<Arc<EgressSecretProxyHook>>,
    pub(super) secrets_seal_key: Option<[u8; SEALED_SECRETS_KEY_LEN]>,
    pub(super) bucket_credential_resolver: Option<Arc<dyn BucketCredentialResolver>>,
    pub(super) job_series: JobSeriesStore,
    pub(super) job_lifecycle_hooks: Vec<Arc<dyn JobLifecycleHook>>,
    pub(super) gpu_broker: Option<Arc<GpuBrokerManager>>,
    pub(super) hooks: WorkerHooks,
    pub(super) drain_control: Arc<DrainControl>,
    pub(super) state: Mutex<WorkerState>,
    pub(super) outbox_cv: Condvar,
    pub(super) outbox_ack_cv: Condvar,
    pub(super) telemetry_mu: Mutex<TelemetryWake>,
    pub(super) telemetry_cv: Condvar,
    pub(super) lease_mu: Mutex<LeaseWake>,
    pub(super) lease_cv: Condvar,
    pub(super) warden_renew_mu: Mutex<WardenRenewQueue>,
    pub(super) warden_renew_cv: Condvar,
    pub(crate) shutdown_mu: Mutex<bool>,
    pub(crate) shutdown_cv: Condvar,
    pub(crate) shutdown: AtomicBool,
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

    pub(crate) fn secrets_seal_key(&self) -> Option<&[u8; SEALED_SECRETS_KEY_LEN]> {
        self.secrets_seal_key.as_ref()
    }

    pub(crate) fn egress_secret_hook(&self) -> Option<&EgressSecretProxyHook> {
        self.egress_secret_hook.as_deref()
    }

    pub(crate) fn stage_job_volume_allowlist(&self, job_id: JobId, allowlist: Vec<u64>) {
        if let Some(ref hook) = self.pager_hook {
            hook.set_job_volume_allowlist(job_id, allowlist);
        }
    }

    pub(crate) fn clear_job_volume_allowlist(&self, job_id: JobId) {
        if let Some(ref hook) = self.pager_hook {
            hook.clear_job_volume_allowlist(job_id);
        }
    }

    pub(crate) fn stage_job_bucket_grants(&self, job_id: JobId, grants: Vec<BucketMountGrant>) {
        if let Some(ref hook) = self.pager_hook {
            hook.set_job_bucket_grants(job_id, grants);
        }
    }

    pub(crate) fn clear_job_bucket_grants(&self, job_id: JobId) {
        if let Some(ref hook) = self.pager_hook {
            hook.clear_job_bucket_grants(job_id);
        }
    }

    pub(crate) fn resolve_job_bucket_grants(
        &self,
        tenant_id: ProjectId,
        mounts: &[BucketMountSpec],
    ) -> Result<Vec<BucketMountGrant>, String> {
        if mounts.is_empty() {
            return Ok(Vec::new());
        }
        let specs: Vec<CloudBucketMountSpec> = mounts
            .iter()
            .map(|m| CloudBucketMountSpec {
                mount_path: m.mount_path.clone(),
                uri: m.uri.clone(),
                read_only: m.read_only,
                secret_name: m.secret_name.clone(),
                endpoint: m.endpoint.clone(),
                region: m.region.clone(),
                max_object_bytes: None,
            })
            .collect();
        let fallback;
        let resolver: &dyn BucketCredentialResolver = match &self.bucket_credential_resolver {
            Some(r) => r.as_ref(),
            None => {
                fallback = StaticBucketCredentialResolver::new();
                &fallback
            }
        };
        resolve_bucket_grants(tenant_id, &specs, resolver)
            .map_err(|err| format!("failed to resolve bucket mounts: {err}"))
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
                        | WorkerMessage::ExecHandleRequest(_)
                        | WorkerMessage::FsRequest(_)
                        | WorkerMessage::ConsoleAttachRequest(_)
                        | WorkerMessage::ConsoleReadRequest(_)
                        | WorkerMessage::JobSeriesRequest(_)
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
                warden_pid: entry.record.process_pid,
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

    #[cfg(test)]
    pub(crate) fn load_journal_for_test(&self) -> io::Result<JournalData> {
        self.journal.load()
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

    pub(crate) fn warden_data_args(&self, tenant_id: ProjectId) -> Vec<String> {
        self.data_config
            .as_ref()
            .map(|cfg| cfg.to_warden_args(tenant_id))
            .unwrap_or_default()
    }

    /// The tenant the spawn push names, on a control-plane session new enough to carry one.
    pub(crate) fn pushed_tenant(&self, item: &SpawnItem) -> Option<ProjectId> {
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

    /// Enqueue a `RuntimeControlMessage::RenewLease` fan-out batch onto the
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

    /// Returns `true` when either the worker's internal drain state (shutdown/reclaim)
    /// or the runtime [`DrainControl`] admin switch is currently draining.
    pub(super) fn is_draining(&self, state: &WorkerState) -> bool {
        state.draining || self.drain_control.is_draining()
    }

    /// Record authoritative dataplane activity (exec, managed exec, FS proxy) for `job_id`.
    pub(super) fn record_job_activity(&self, job_id: JobId) {
        let now_ms = crate::journal::now_unix_ms();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.job_activity.record_activity(job_id, now_ms);
    }

    pub(super) fn build_telemetry_snapshot(&self, now: Instant) -> rvisor_protocol::TelemetryBatch {
        let net_frames = self
            .net
            .as_ref()
            .map(|n| n.sample_port_frame_totals())
            .unwrap_or_default();
        let now_ms = crate::journal::now_unix_ms();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for (job_id, total_frames) in net_frames {
            state
                .job_activity
                .observe_network_frames(job_id, total_frames, now_ms);
        }
        let console_updates: Vec<(JobId, u64)> = state
            .sandboxes
            .iter()
            .filter_map(|(&job_id, entry)| {
                let ts = entry.console.as_ref()?.last_activity_unix_ms();
                (ts > 0).then_some((job_id, ts))
            })
            .collect();
        for (job_id, ts) in console_updates {
            state.job_activity.record_activity(job_id, ts);
        }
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
            draining: self.is_draining(&state) || state.self_fenced,
            drain_deadline: state.drain_deadline,
            reclaim_notice_received: state.reclaim_notice_received,
            reclaim_deadline: state.reclaim_deadline,
            exposure_bytes: state.exposure.total_exposure_bytes(),
            drain_rate_bps: state.exposure.drain_rate_bps(),
            watermarks: &state.watermarks,
            job_activity: &state.job_activity,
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
