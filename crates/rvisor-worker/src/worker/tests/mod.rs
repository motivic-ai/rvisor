//! Unit tests for `rvisor_worker::worker`, split by subsystem.

mod core_lifecycle;
mod exit_outbox_and_cleanup;
mod gpu_retry_series;
mod gpu_scrub;
mod hooks_and_gpu;
mod snapshot;
mod spec_options;
mod spec_options_errors;
mod state_and_reclaim;
mod telemetry_reattach;
mod telemetry_series;
#[cfg(target_os = "linux")]
mod vivid_images_cases;
#[cfg(target_os = "linux")]
mod vivid_images_lifecycle;
mod vivid_monitor;

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ConsoleAttachRequest, ConsoleReadRequest,
    ExitReason, ExitRecord, JobId, JobLimits, JobRuntime, LeaderTerm, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, PreemptionOutcome, ReadyOutcome, RefusalReason, SnapshotMode, SnapshotParts,
    SnapshotRequest, SnapshotStatus, SpawnBatch, SpawnItem, SpawnReadyEvent, SpawnSource,
    TerminateRequest, TerminateStatus, WorkerMessage,
};

use rvisor_infra_svid::SvidRoleKind;

use crate::bare;
use crate::cgroup::{CgroupPolicy, CgroupV2Hook};
use crate::cli::VividConfig;
use crate::console::Console;
use crate::exposure::{
    ExposureConfig, ExposureTracker, LocalSnapshotBackend, SnapshotBackend, SnapshotTask,
};
use crate::gpu_broker::{GpuBrokerConfig, GpuBrokerManager};
use crate::hooks::{
    CommandGpuScrubber, GpuCleanupHook, GpuCleanupReason, JobLifecycleHook, JobSpawnContext,
    PersistedGpuScrubAdapter, SnapshotCommitEvent, SnapshotCommittedHook, WorkerHooks,
};
use crate::job_series::JobSeriesStore;
use crate::journal::{
    ActiveSandboxRecord, CompletedOutcome, ExitOutboxRecord, JournalData, JournalStore, now_unix_ms,
};
use crate::net::WorkerNet;
use crate::pager_hook::PagerLifecycleHook;
use crate::pool::WardenPool;
use crate::supervisor::{
    FreshLaunchSpec, RecoveryOutcome, SandboxControl, spawn_fresh_supervisor,
    spawn_reattached_supervisor,
};
use crate::telemetry::{JobActivityTracker, WatermarkTracker, WorkerLocality};
use crate::vivid::Monitor;
use crate::wire::{FrameWriter, read_worker_frame};

use super::console_cache::ExitedConsoleCache;
use super::exec;
use super::exit_outbox::{ExitOutboxScheduler, run_exit_outbox_flusher};
use super::gpu_reconcile::{
    host_gpu_inventory, open_host_gpu_cleanup, open_host_gpu_cleanup_from_root_with_log,
    queried_gpu_slots, reconcile_gpu_jobs,
};
use super::inbound::{Peer, inbound_peer};
use super::lifecycle::handle_terminate_request;
use super::loops::{run_pass_scheduler_once, run_telemetry_loop};
use super::session::run_with;
use super::shared::{SNAPSHOT_MANIFEST_BLOB_TAG, WorkerShared, resolve_exit_result};
use super::snapshot::{
    execute_snapshot_fenced, handle_snapshot_request, try_acquire_snapshot_slot,
};
use super::spawn::{
    ItemAdmission, admit_fresh_item, check_locked_fence_or_existing, handle_spawn_batch,
    process_single_spawn_item,
};
use super::state::{
    ActiveSandboxEntry, ExitOutboxKey, LeaseWake, RequestOutcome, TelemetryWake, WardenRenewQueue,
    WorkerState,
};
use super::*;

pub(super) fn test_worker_state(lease_duration_ms: u64, fence_margin_ms: u64) -> WorkerState {
    WorkerState {
        worker_id: 1,
        lease_term: LeaseTerm(1),
        lease_granted_at: Instant::now(),
        lease_duration_ms,
        fence_margin_ms,
        self_fenced: false,
        rejoin_on_fence: false,
        pending_lease_renews: VecDeque::new(),
        last_renew_sent_at: None,
        locality: WorkerLocality::default(),
        total_cpu_millis: 4000,
        total_memory_mib: 4096,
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
        exposure: ExposureTracker::new(ExposureConfig::from_worker_flags(false, 0, None, None)),
    }
}

pub(super) struct TestTempDir(pub(super) PathBuf);

impl TestTempDir {
    pub(super) fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) struct MidFlightFencingBackend {
    pub(super) on_execute: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl SnapshotBackend for MidFlightFencingBackend {
    fn execute_snapshot(
        &self,
        task: SnapshotTask<'_>,
    ) -> Result<crate::exposure::SnapshotExecution, String> {
        if let Some(cb) = self
            .on_execute
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            cb();
        }
        LocalSnapshotBackend.execute_snapshot(task)
    }
}

pub(super) fn make_test_shared(
    tmp: &TestTempDir,
    state: WorkerState,
    backend: Arc<dyn SnapshotBackend>,
    snapshot_committed_hook: Option<Arc<dyn SnapshotCommittedHook>>,
) -> Arc<WorkerShared> {
    // One journal directory per worker state: some tests build several on one `tmp`.
    static JOURNALS: AtomicU64 = AtomicU64::new(0);
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join(format!(
        "journal-{}",
        JOURNALS.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&blob_dir).unwrap();
    let journal = JournalStore::open(journal_dir).unwrap();
    Arc::new(WorkerShared {
        blob_dir,
        warden_bin: PathBuf::from("/nonexistent/warden"),
        pager_sock: None,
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
        snapshot_backend: backend,
        spec_validator: None,
        snapshot_committed_hook,
        cgroup_hook: None,
        pager_hook: None,
        egress_secret_hook: None,
        secrets_seal_key: None,
        bucket_credential_resolver: None,
        job_series: JobSeriesStore::new(false),
        job_lifecycle_hooks: Vec::new(),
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
    })
}

pub(super) fn starting_entry(job_id: JobId, epoch: PlacementEpoch) -> ActiveSandboxEntry {
    ActiveSandboxEntry {
        record: ActiveSandboxRecord {
            job_id,
            request_id: [0x5A; 16],
            attempt: Attempt(1),
            epoch,
            worker_id: 1,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: now_unix_ms() + 60_000,
            control_socket_path: PathBuf::from("/nonexistent/sock"),
            exit_journal_path: PathBuf::from("/nonexistent/exit"),
            runtime: JobRuntime::Rvisor,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        },
        tenant_id: 1,
        control: Arc::new(SandboxControl::new()),
        console: None,
        is_checkpointable: true,
        has_gpu: false,
        gpu_vram_mib: 0,
        vivid_cpu_tag: None,
    }
}

pub(super) fn vivid_item(job_id: JobId, source: SpawnSource) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [job_id.sequence as u8; 16],
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(2),
        source,
        mode: rvisor_protocol::SpawnMode::Clone,
        runtime: JobRuntime::Vivid,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 64,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id: 7,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    }
}

/// A worker with `vivid` set, a control-plane writer, and the end its replies arrive on.
pub(super) fn vivid_test_worker(
    tmp: &TestTempDir,
    vivid: Option<Monitor>,
    hooks: Vec<Arc<dyn JobLifecycleHook>>,
) -> (Arc<WorkerShared>, Arc<FrameWriter>, TcpStream) {
    let mut inner = Arc::try_unwrap(make_test_shared(
        tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    inner.vivid = vivid;
    inner.job_lifecycle_hooks = hooks;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let writer = Arc::new(FrameWriter::with_protocol_version(client, PROTOCOL_VERSION));
    (Arc::new(inner), writer, server)
}

pub(super) fn spawn_one(shared: &Arc<WorkerShared>, writer: &Arc<FrameWriter>, item: SpawnItem) {
    let batch = SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![item],
    };
    handle_spawn_batch(shared, writer, 9, batch).unwrap();
}

pub(super) const VIVID_COLD_BOOT: SpawnSource = SpawnSource::ColdBoot { spec: BlobId::ZERO };
