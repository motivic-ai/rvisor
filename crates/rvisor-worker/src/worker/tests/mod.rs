//! Unit tests for `rvisor_worker::worker`, split by subsystem.

mod core_and_snapshot;
mod hooks_and_gpu;
mod series_and_cleanup;
mod vivid_and_monitor;

use core_and_snapshot::starting_entry;
use vivid_and_monitor::{VIVID_COLD_BOOT, spawn_one, vivid_item, vivid_test_worker};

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
use crate::telemetry::{WatermarkTracker, WorkerLocality};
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
    })
}
