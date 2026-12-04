#![forbid(unsafe_code)]

//! Step 13 GPU spot reclaim `NotCheckpointable` policy/fallback &
//! `WorkerUpgradeCoordinator` live-upgrade `GpuBrokerManager` re-attachment
//! integration tests (issue #1178).
//!
//! All tests are deterministic and self-contained (no root, real GPUs, or eBPF
//! required): they use unique temp directories cleaned on drop, synthetic sysfs
//! roots, mock `DeviceCgroupFactory`, real `UnixStream::pair()` handovers, and
//! explicit RAII broker/child teardown guards.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, JobId, JobLimits, JobRuntime, LeaderTerm, LeaseTerm, PlacementEpoch,
    PreemptionOutcome, SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotStatus,
};
use rvisor_warden_gpu::inventory::parse_gpu_uuid;
use rvisor_warden_gpu::scrub::{GpuLeaseState, GpuSlotKey, MockGpuHealthChecker, MockGpuScrubber};
use rvisor_worker::journal::ActiveSandboxRecord;
use rvisor_worker::supervisor::SandboxControl;
use rvisor_worker::{
    DeviceCgroupFactory, DeviceCgroupHandle, DeviceRule, ExposureConfig, GpuBrokerConfig,
    GpuBrokerManager, GpuCleanupHook, GpuCleanupReason, GpuCleanupReport, GpuScrubAdapter,
    HandoverAck, HandoverEnvelope, HandoverJobRecord, LocalSnapshotBackend,
    PersistedGpuScrubAdapter, ReclaimDrainReport, SnapshotBackend, SnapshotExecution, SnapshotTask,
    StandbyHandoverSession, WorkerShared, WorkerUpgradeCoordinator, WorkerUpgradeState,
    is_broker_alive, is_not_checkpointable_error,
};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn non_root_uid_gid() -> (u32, u32) {
    let uid = Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(65534);
    let gid = Command::new("id")
        .arg("-g")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(65534);
    if uid == 0 { (65534, 65534) } else { (uid, gid) }
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, contents).expect("write file");
}

fn build_synthetic_nvidia_sysfs(root: &Path, gpus: &[(u32, &str, &str)]) {
    write_file(
        &root.join("proc/driver/nvidia/version"),
        "NVRM version: NVIDIA UNIX x86_64 Kernel Module  580.196.11  Mon Jan  1 00:00:00 UTC 2026\n",
    );
    write_file(
        &root.join("sys/class/nvidia-caps/nvidia-cap1/dev"),
        "job-03p0000000000001\n",
    );
    write_file(
        &root.join("sys/dev/char/195:255/uevent"),
        "MAJOR=195\nMINOR=255\n",
    );
    write_file(&root.join("dev/nvidiactl"), "");

    for &(minor, bus, uuid) in gpus {
        let info = format!(
            "Model: NVIDIA H100 80GB HBM3\n\
             IRQ: 100\n\
             GPU UUID: {uuid}\n\
             Video BIOS: 96.00.00.00.01\n\
             Bus Type: PCIe\n\
             DMA Size: 52 bits\n\
             DMA Mask: 0xfffffffffffff\n\
             Bus Location: {bus}\n\
             Device Minor: {minor}\n"
        );
        write_file(
            &root.join(format!("proc/driver/nvidia/gpus/{bus}/information")),
            &info,
        );
        write_file(
            &root.join(format!("sys/bus/pci/devices/{bus}/vendor")),
            "0x10de\n",
        );
        write_file(
            &root.join(format!("sys/bus/pci/devices/{bus}/device")),
            "0x2330\n",
        );
        write_file(
            &root.join(format!("sys/dev/char/195:{minor}/uevent")),
            &format!("MAJOR=195\nMINOR={minor}\n"),
        );
        write_file(&root.join(format!("dev/nvidia{minor}")), "");
    }
}

fn write_fake_broker_script(path: &Path, stay_alive: bool) {
    let body = if stay_alive {
        "#!/bin/sh\n\
         sock=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           if [ \"$1\" = \"--socket\" ]; then sock=\"$2\"; shift 2; continue; fi\n\
           shift\n\
         done\n\
         if [ -n \"$sock\" ]; then : > \"$sock\"; fi\n\
         if [ -n \"$RVISOR_TEST_CGROUP_DIR\" ]; then echo $$ >> \"$RVISOR_TEST_CGROUP_DIR/cgroup.procs\"; fi\n\
         echo \"READY\"\n\
         exec sleep 300\n"
    } else {
        "#!/bin/sh\n\
         sock=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           if [ \"$1\" = \"--socket\" ]; then sock=\"$2\"; shift 2; continue; fi\n\
           shift\n\
         done\n\
         if [ -n \"$sock\" ]; then : > \"$sock\"; fi\n\
         if [ -n \"$RVISOR_TEST_CGROUP_DIR\" ]; then echo $$ >> \"$RVISOR_TEST_CGROUP_DIR/cgroup.procs\"; fi\n\
         echo \"READY\"\n\
         exit 0\n"
    };
    write_file(path, body);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod fake broker");
}

fn kill_pid(pid: u32) {
    if pid > 0 {
        let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
    }
}

#[derive(Debug, Default)]
struct MockCgroupLog {
    events: Mutex<Vec<String>>,
    tracked_pids: Mutex<Vec<u32>>,
}

impl MockCgroupLog {
    fn record(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

impl Drop for MockCgroupLog {
    fn drop(&mut self) {
        for pid in self.tracked_pids.lock().unwrap().drain(..) {
            kill_pid(pid);
        }
    }
}

#[derive(Debug)]
struct MockDeviceCgroupHandle {
    path: PathBuf,
    log: Arc<MockCgroupLog>,
}

impl DeviceCgroupHandle for MockDeviceCgroupHandle {
    fn path(&self) -> &Path {
        &self.path
    }

    fn confine(&self, cmd: &mut Command) -> io::Result<()> {
        cmd.env("RVISOR_TEST_CGROUP_DIR", &self.path);
        Ok(())
    }

    fn kill(&self) -> io::Result<()> {
        self.log
            .record(format!("cgroup.kill:{}", self.path.display()));
        let procs_path = self.path.join("cgroup.procs");
        if let Ok(contents) = fs::read_to_string(&procs_path) {
            for line in contents.lines() {
                if let Ok(pid) = line.trim().parse::<u32>() {
                    kill_pid(pid);
                }
            }
        }
        Ok(())
    }

    fn remove(self: Box<Self>) -> io::Result<()> {
        self.log
            .record(format!("cgroup.remove:{}", self.path.display()));
        match fs::remove_dir_all(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn into_path(self: Box<Self>) -> PathBuf {
        self.path
    }
}

#[derive(Debug)]
struct MockDeviceCgroupFactory {
    log: Arc<MockCgroupLog>,
}

impl DeviceCgroupFactory for MockDeviceCgroupFactory {
    fn create(
        &self,
        parent: &Path,
        name: &str,
        _rules: &[DeviceRule],
    ) -> io::Result<Box<dyn DeviceCgroupHandle>> {
        let path = parent.join(name);
        fs::create_dir_all(&path)?;
        self.log.record(format!("cgroup.create:{}", path.display()));
        Ok(Box::new(MockDeviceCgroupHandle {
            path,
            log: Arc::clone(&self.log),
        }))
    }

    fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle> {
        self.log.record(format!("cgroup.adopt:{}", path.display()));
        Box::new(MockDeviceCgroupHandle {
            path,
            log: Arc::clone(&self.log),
        })
    }
}

/// Wrapper around [`PersistedGpuScrubAdapter`] that logs `adapter.on_job_cleanup`
/// into a shared [`MockCgroupLog`] so tests can assert strict broker-first ordering.
#[derive(Debug)]
struct OrderingScrubAdapter {
    inner: Arc<PersistedGpuScrubAdapter>,
    log: Arc<MockCgroupLog>,
}

impl GpuScrubAdapter for OrderingScrubAdapter {
    fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String> {
        self.inner.on_job_assign(job_id, device_minors)
    }

    fn acquire_clean_slots(
        &self,
        job_id: JobId,
        count: u16,
        eligible: &dyn Fn(&GpuSlotKey) -> bool,
    ) -> Result<Vec<GpuSlotKey>, String> {
        self.inner.acquire_clean_slots(job_id, count, eligible)
    }

    fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        self.inner.adopt_leased_slots(job_id, slots)
    }

    fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf) {
        self.inner.register_gpuio_broker(job_id, broker_socket);
    }

    fn on_job_cleanup(&self, job_id: JobId, reason: GpuCleanupReason) -> GpuCleanupReport {
        self.log
            .record(format!("adapter.on_job_cleanup:{}", job_id));
        self.inner.on_job_cleanup(job_id, reason)
    }

    fn on_worker_drain(&self) -> usize {
        self.inner.on_worker_drain()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RecordedSnapshotCall {
    job_id: JobId,
    mode: SnapshotMode,
    parts: SnapshotParts,
}

struct RecordingSnapshotBackend {
    calls: Mutex<Vec<RecordedSnapshotCall>>,
    fail_jobs: Mutex<HashMap<JobId, String>>,
}

impl RecordingSnapshotBackend {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail_jobs: Mutex::new(HashMap::new()),
        }
    }

    fn fail_job(&self, job_id: JobId, error: impl Into<String>) {
        self.fail_jobs.lock().unwrap().insert(job_id, error.into());
    }

    fn calls(&self) -> Vec<RecordedSnapshotCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl SnapshotBackend for RecordingSnapshotBackend {
    fn execute_snapshot(&self, task: SnapshotTask<'_>) -> Result<SnapshotExecution, String> {
        self.calls.lock().unwrap().push(RecordedSnapshotCall {
            job_id: task.job_id,
            mode: task.mode,
            parts: task.parts,
        });
        if let Some(err) = self.fail_jobs.lock().unwrap().get(&task.job_id).cloned() {
            return Err(err);
        }
        LocalSnapshotBackend.execute_snapshot(task)
    }
}

fn sample_sandbox_record(dir: &Path, job_id: JobId, epoch: PlacementEpoch) -> ActiveSandboxRecord {
    ActiveSandboxRecord {
        job_id,
        request_id: [0x11; 16],
        attempt: Attempt(1),
        epoch,
        worker_id: 7,
        limits: JobLimits {
            cpu_millis: 1000,
            memory_mib: 512,
        },
        deadline_unix_ms: 4_000_000_000_000,
        control_socket_path: dir.join(format!("warden-{}-{}.sock", job_id.shard, job_id.sequence)),
        exit_journal_path: dir.join(format!("warden-{}-{}.exit", job_id.shard, job_id.sequence)),
        runtime: JobRuntime::Rvisor,
        is_image_build: false,
        process_pid: 0,
        process_start_ticks: 0,
    }
}

// ---------------------------------------------------------------------------
// Test 1: Non-checkpointable GPU sandbox -> Terminate + zero exposure
// ---------------------------------------------------------------------------

#[test]
fn non_checkpointable_gpu_sandbox_defaults_to_terminate_and_zero_exposure() {
    let tmp = TempDir::new("rvisor-step13-non-ckpt");
    let backend = Arc::new(RecordingSnapshotBackend::new());
    let exposure_cfg =
        ExposureConfig::from_worker_flags(true, 120_000, Some(15_000), Some(10 * 1024 * 1024));
    let shared = WorkerShared::new_standalone(
        7,
        tmp.path().join("blobs"),
        tmp.path().join("journal"),
        exposure_cfg,
        Arc::clone(&backend) as Arc<dyn SnapshotBackend>,
    )
    .expect("create standalone worker");

    let job_id = JobId::new(1, 101);
    let epoch = PlacementEpoch(2);
    let control = Arc::new(SandboxControl::new());
    shared.register_live_sandbox(
        sample_sandbox_record(tmp.path(), job_id, epoch),
        Arc::clone(&control),
        PreemptionOutcome::Move,
        64 * 1024 * 1024,
        true,
        true,
    );
    shared.update_job_gpu_bytes(job_id, 256 * 1024 * 1024);
    assert!(shared.total_exposure_bytes() > 0);
    assert_eq!(
        shared.job_preemption_outcome(job_id),
        Some(PreemptionOutcome::Move)
    );

    // Disqualify as non-checkpointable (e.g., MIG slice or /dev/dxg).
    shared.set_job_checkpointable(job_id, false);
    assert!(!shared.is_job_checkpointable(job_id));
    assert_eq!(
        shared.job_preemption_outcome(job_id),
        Some(PreemptionOutcome::Terminate)
    );
    assert_eq!(
        shared.total_exposure_bytes(),
        0,
        "non-checkpointable GPU sandbox must contribute 0 exposure bytes"
    );
    assert!(!shared.should_trigger_pass());

    // Move and Stop snapshot requests are refused immediately with NotCheckpointable
    // without invoking the snapshot backend.
    for mode in [SnapshotMode::Move, SnapshotMode::Stop] {
        let resp = shared.handle_snapshot_request_sync(SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch,
            mode,
            parts: SnapshotParts::FULL_GPU,
        });
        assert_eq!(resp.status, SnapshotStatus::Failed);
        assert!(
            is_not_checkpointable_error(&resp.message),
            "expected NotCheckpointable refusal for {mode:?}, got `{}`",
            resp.message
        );
    }
    assert!(
        backend.calls().is_empty(),
        "snapshot backend must not be invoked for non-checkpointable Move/Stop"
    );

    // Reclaim drain immediately terminates the non-checkpointable job with 0 unaccounted.
    let report = shared.drain_for_reclaim(Duration::from_secs(5));
    assert_eq!(
        report,
        ReclaimDrainReport {
            total_jobs: 1,
            checkpointed: 0,
            terminated: 1,
            fallback_terminated: 0,
            unaccounted_jobs: 0,
        }
    );
    assert!(control.was_terminated());
    assert!(backend.calls().is_empty());
}

// ---------------------------------------------------------------------------
// Test 2: Checkpointable GPU sandbox uses FS_AND_MEMORY | GPU on reclaim
// ---------------------------------------------------------------------------

#[test]
fn checkpointable_gpu_sandbox_uses_memory_and_gpu_parts_on_reclaim() {
    let tmp = TempDir::new("rvisor-step13-gpu-parts");
    let backend = Arc::new(RecordingSnapshotBackend::new());
    let exposure_cfg =
        ExposureConfig::from_worker_flags(true, 120_000, Some(15_000), Some(100 * 1024 * 1024));
    let shared = WorkerShared::new_standalone(
        7,
        tmp.path().join("blobs"),
        tmp.path().join("journal"),
        exposure_cfg,
        Arc::clone(&backend) as Arc<dyn SnapshotBackend>,
    )
    .expect("create standalone worker");

    let job_id = JobId::new(1, 202);
    let epoch = PlacementEpoch(4);
    let control = Arc::new(SandboxControl::new());
    shared.register_live_sandbox(
        sample_sandbox_record(tmp.path(), job_id, epoch),
        Arc::clone(&control),
        PreemptionOutcome::Move,
        32 * 1024 * 1024,
        true,
        true,
    );
    shared.update_job_gpu_bytes(job_id, 128 * 1024 * 1024);
    assert!(shared.job_has_gpu(job_id));
    assert!(shared.is_job_checkpointable(job_id));

    let report = shared.drain_for_reclaim(Duration::from_secs(5));
    assert_eq!(
        report,
        ReclaimDrainReport {
            total_jobs: 1,
            checkpointed: 1,
            terminated: 0,
            fallback_terminated: 0,
            unaccounted_jobs: 0,
        }
    );

    let calls = backend.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].job_id, job_id);
    assert_eq!(calls[0].mode, SnapshotMode::Move);
    assert_eq!(
        calls[0].parts,
        SnapshotParts::FS_AND_MEMORY.union(SnapshotParts::GPU),
        "checkpointable GPU sandbox must request FS_AND_MEMORY | GPU on reclaim"
    );
}

// ---------------------------------------------------------------------------
// Test 3: Reclaim drain falls back to Terminate on warden NotCheckpointable
// ---------------------------------------------------------------------------

#[test]
fn reclaim_drain_falls_back_to_terminate_on_warden_not_checkpointable_refusal() {
    let tmp = TempDir::new("rvisor-step13-fallback");
    let backend = Arc::new(RecordingSnapshotBackend::new());
    let exposure_cfg =
        ExposureConfig::from_worker_flags(true, 120_000, Some(15_000), Some(100 * 1024 * 1024));
    let shared = WorkerShared::new_standalone(
        7,
        tmp.path().join("blobs"),
        tmp.path().join("journal"),
        exposure_cfg,
        Arc::clone(&backend) as Arc<dyn SnapshotBackend>,
    )
    .expect("create standalone worker");

    let job_uvm = JobId::new(1, 301);
    let job_ok = JobId::new(1, 302);
    let ctrl_uvm = Arc::new(SandboxControl::new());
    let ctrl_ok = Arc::new(SandboxControl::new());

    shared.register_live_sandbox(
        sample_sandbox_record(tmp.path(), job_uvm, PlacementEpoch(1)),
        Arc::clone(&ctrl_uvm),
        PreemptionOutcome::Move,
        16 * 1024 * 1024,
        true,
        true,
    );
    shared.register_live_sandbox(
        sample_sandbox_record(tmp.path(), job_ok, PlacementEpoch(1)),
        Arc::clone(&ctrl_ok),
        PreemptionOutcome::Move,
        32 * 1024 * 1024,
        true,
        true,
    );

    // Warden returns pre-lock `NotCheckpointable: UVM active` for `job_uvm`.
    backend.fail_job(job_uvm, "NotCheckpointable: UVM active");

    let report = shared.drain_for_reclaim(Duration::from_secs(5));
    assert_eq!(
        report,
        ReclaimDrainReport {
            total_jobs: 2,
            checkpointed: 1,
            terminated: 0,
            fallback_terminated: 1,
            unaccounted_jobs: 0,
        }
    );

    // `job_uvm` was immediately downgraded to non-checkpointable / Terminate and terminated.
    assert!(!shared.is_job_checkpointable(job_uvm));
    assert_eq!(
        shared.job_preemption_outcome(job_uvm),
        Some(PreemptionOutcome::Terminate)
    );
    assert!(ctrl_uvm.was_terminated());

    // `job_ok` was checkpointed cleanly with FULL_GPU without being stalled by `job_uvm`.
    let calls = backend.calls();
    assert_eq!(calls.len(), 2);
    let ok_call = calls
        .iter()
        .find(|c| c.job_id == job_ok)
        .expect("job_ok snapshot call");
    assert_eq!(ok_call.parts, SnapshotParts::FULL_GPU);

    // Subsequent Move request for `job_uvm` is refused immediately without invoking backend.
    let resp = shared.handle_snapshot_request_sync(SnapshotRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: job_uvm,
        epoch: PlacementEpoch(1),
        mode: SnapshotMode::Move,
        parts: SnapshotParts::FULL_GPU,
    });
    assert_eq!(resp.status, SnapshotStatus::Failed);
    assert!(is_not_checkpointable_error(&resp.message));
    assert_eq!(backend.calls().len(), 2);
}

// ---------------------------------------------------------------------------
// Test 4: Live upgrade preserves running GPU broker & slot lease across cutover
// ---------------------------------------------------------------------------

#[test]
fn live_upgrade_preserves_running_gpu_broker_and_slot_lease_across_cutover() {
    let tmp = TempDir::new("rvisor-step13-live-upgrade");
    let sysfs = tmp.path().join("sysfs");
    let cgroup_parent = tmp.path().join("cgroup");
    let state_dir = tmp.path().join("brokers");
    let mark_dir = tmp.path().join("clean-marks");
    let broker_bin = tmp.path().join("fake-gpuio-broker.sh");

    let uuid0_str = "GPU-11111111-2222-3333-4444-555555555555";
    let uuid1_str = "GPU-66666666-7777-8888-9999-aaaaaaaaaaaa";
    let uuid0 = parse_gpu_uuid(uuid0_str).unwrap();
    let uuid1 = parse_gpu_uuid(uuid1_str).unwrap();
    build_synthetic_nvidia_sysfs(
        &sysfs,
        &[
            (0, "0000:01:00.0", uuid0_str),
            (1, "0000:02:00.0", uuid1_str),
        ],
    );
    write_fake_broker_script(&broker_bin, true);

    let slot0 = GpuSlotKey::whole_gpu(0, uuid0);
    let slot1 = GpuSlotKey::whole_gpu(1, uuid1);
    let boot_id = "step13-test-boot-id";
    let (uid, gid) = non_root_uid_gid();

    let cgroup_log = Arc::new(MockCgroupLog::default());
    let cgroup_factory: Arc<dyn DeviceCgroupFactory> = Arc::new(MockDeviceCgroupFactory {
        log: Arc::clone(&cgroup_log),
    });

    let mut broker_cfg = GpuBrokerConfig::new(&cgroup_parent, &state_dir, &broker_bin, uid, gid);
    broker_cfg.sysfs_root = sysfs.clone();
    broker_cfg.ready_timeout = Duration::from_secs(5);

    // Blue worker initializes scrub adapter, scrubs both slots Clean, and spawns two brokers:
    // - `handed_job` on `slot0` (included in HandoverEnvelope)
    // - `orphan_job` on `slot1` (NOT in HandoverEnvelope -> must be cleaned up by green)
    let blue_adapter = Arc::new(
        PersistedGpuScrubAdapter::open(
            [slot0, slot1],
            boot_id,
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("open blue scrub adapter"),
    );
    let _ = blue_adapter.scrub_all_dirty();
    assert_eq!(blue_adapter.assignable_slots().len(), 2);

    let blue_broker = Arc::new(GpuBrokerManager::with_cgroup_factory(
        broker_cfg.clone(),
        Arc::clone(&cgroup_factory),
    ));

    let handed_job = JobId::new(1, 401);
    let orphan_job = JobId::new(1, 402);

    blue_adapter
        .assign_slots(handed_job, &[slot0])
        .expect("assign slot0");
    let handed_handle = blue_broker
        .spawn_for_job(handed_job, &[slot0])
        .expect("spawn handed broker");
    cgroup_log
        .tracked_pids
        .lock()
        .unwrap()
        .push(handed_handle.pid);

    blue_adapter
        .assign_slots(orphan_job, &[slot1])
        .expect("assign slot1");
    let orphan_handle = blue_broker
        .spawn_for_job(orphan_job, &[slot1])
        .expect("spawn orphan broker");
    cgroup_log
        .tracked_pids
        .lock()
        .unwrap()
        .push(orphan_handle.pid);

    // Perform real AF_UNIX SCM_RIGHTS blue -> green handover with `handed_job` in envelope.
    let (blue_sock, green_sock) = UnixStream::pair().expect("unix stream pair");
    let (job_fd_a, _job_fd_b) = UnixStream::pair().expect("dummy job fd pair");
    let envelope = HandoverEnvelope {
        worker_id: 7,
        lease_term: LeaseTerm(3),
        highest_leader_term: LeaderTerm(2),
        worker_binary_version: 10,
        listen_fd_count: 0,
        standby_switch_fd_count: 0,
        jobs: vec![HandoverJobRecord {
            job_id: handed_job,
            attempt: 1,
            epoch: 1,
            runtime_is_bare: false,
            warden_pid: 12345,
            fd_count: 1,
        }],
    };

    let green_thread = thread::spawn(move || {
        let session = StandbyHandoverSession::prepare(&green_sock, None).expect("green prepare");
        session
            .accept_and_commit(&green_sock, std::process::id(), 11)
            .expect("green accept_and_commit")
    });

    let mut coordinator = WorkerUpgradeCoordinator::new();
    coordinator.begin_upgrade().expect("begin upgrade");
    let fds = [job_fd_a.as_fd()];
    let (ack, released) = coordinator
        .execute_handover_with_gpu(
            &blue_sock,
            &envelope,
            &fds,
            Some(&blue_broker),
            Duration::from_secs(5),
        )
        .expect("blue execute_handover_with_gpu");
    assert!(matches!(ack, HandoverAck::Accepted { .. }));
    assert_eq!(coordinator.state(), WorkerUpgradeState::HandedOff);
    assert_eq!(released, 1, "blue must detach handed_job broker handle");

    let committed = green_thread.join().expect("join green thread");

    // Verify blue released ownership WITHOUT killing the handed-over broker or touching its files.
    let rec_after_release = blue_broker
        .load_record(handed_job)
        .expect("load record")
        .expect("persisted record must remain intact");
    assert!(
        is_broker_alive(&rec_after_release),
        "handed-over broker PID {} must remain alive after blue release",
        handed_handle.pid
    );
    assert!(handed_handle.cgroup_path.exists());
    assert!(handed_handle.socket_path.exists());

    // Green opens fresh PersistedGpuScrubAdapter + GpuBrokerManager + GpuCleanupHook.
    let green_adapter = Arc::new(
        PersistedGpuScrubAdapter::open(
            [slot0, slot1],
            boot_id,
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("open green scrub adapter"),
    );
    let green_broker = Arc::new(GpuBrokerManager::with_cgroup_factory(
        broker_cfg,
        Arc::clone(&cgroup_factory),
    ));
    let ordering_adapter = Arc::new(OrderingScrubAdapter {
        inner: Arc::clone(&green_adapter),
        log: Arc::clone(&cgroup_log),
    });
    let green_cleanup_hook = GpuCleanupHook::new(ordering_adapter)
        .with_broker_cleaner(Arc::clone(&green_broker) as Arc<dyn rvisor_worker::GpuBrokerCleaner>);

    let mut job_gpu_slots = HashMap::new();
    job_gpu_slots.insert(handed_job, vec![slot0]);

    let summary = committed.adopt_gpu_state(&green_broker, &green_cleanup_hook, &job_gpu_slots);
    assert_eq!(summary.broker_report.adopted.len(), 1);
    assert_eq!(summary.broker_report.adopted[0].job_id, handed_job);
    assert_eq!(summary.broker_report.adopted[0].pid, handed_handle.pid);
    assert!(summary.broker_report.dead_cleaned.is_empty());
    assert_eq!(summary.broker_report.orphans_cleaned.len(), 1);
    assert_eq!(summary.broker_report.orphans_cleaned[0].job_id, orphan_job);
    assert!(summary.broker_report.orphans_cleaned[0].error.is_none());
    assert_eq!(summary.leased_slots_restored, 1);
    assert!(summary.lease_restore_errors.is_empty());

    // Orphan broker was cleaned up (cgroup, socket, record gone).
    assert!(!orphan_handle.cgroup_path.exists());
    assert!(!orphan_handle.socket_path.exists());
    assert!(green_broker.load_record(orphan_job).unwrap().is_none());

    // Handed-over broker is STILL alive and `slot0` is actively leased to `handed_job`.
    assert!(is_broker_alive(&rec_after_release));
    assert!(matches!(
        green_adapter.slot_state(&slot0),
        Some(GpuLeaseState::Assigned { job_id, .. }) if job_id == handed_job
    ));
    // A new job CANNOT acquire or scrub `slot0` while `handed_job` is still alive.
    let new_job = JobId::new(1, 999);
    assert!(green_adapter.assign_slots(new_job, &[slot0]).is_err());
    assert!(green_adapter.scrub_slot(&slot0).is_err());

    // Now `handed_job` exits on green -> broker MUST be torn down FIRST, then slot released to Dirty.
    cgroup_log.events.lock().unwrap().clear();
    let cleanup_report =
        green_cleanup_hook.on_job_cleanup(handed_job, GpuCleanupReason::SandboxExited);
    assert_eq!(cleanup_report.slots_marked_dirty, 1);
    assert_eq!(cleanup_report.brokers_detached, 1);

    let events = cgroup_log.events();
    let kill_idx = events
        .iter()
        .position(|e| e.starts_with("cgroup.kill:"))
        .expect("cgroup.kill event");
    let remove_idx = events
        .iter()
        .position(|e| e.starts_with("cgroup.remove:"))
        .expect("cgroup.remove event");
    let adapter_idx = events
        .iter()
        .position(|e| e.starts_with("adapter.on_job_cleanup:"))
        .expect("adapter.on_job_cleanup event");
    assert!(
        kill_idx < adapter_idx && remove_idx < adapter_idx,
        "broker teardown must complete BEFORE slot release to Dirty; events={events:?}"
    );

    assert!(!handed_handle.cgroup_path.exists());
    assert!(!handed_handle.socket_path.exists());
    assert!(green_broker.load_record(handed_job).unwrap().is_none());
    assert!(
        green_adapter
            .slot_state(&slot0)
            .is_some_and(|st| st.is_dirty()),
        "slot0 must transition to Dirty awaiting scrub after handed_job exits"
    );

    // Slot0 can now be scrubbed back to Clean.
    let after_scrub = green_adapter
        .scrub_slot(&slot0)
        .expect("scrub slot0 after handed_job exit");
    assert!(after_scrub.is_clean());
}

// ---------------------------------------------------------------------------
// Test 5: Live upgrade cleans up dead handed-over broker & marks slot Dirty
// ---------------------------------------------------------------------------

#[test]
fn live_upgrade_cleans_up_dead_handed_over_broker_and_marks_slot_dirty() {
    let tmp = TempDir::new("rvisor-step13-dead-broker");
    let sysfs = tmp.path().join("sysfs");
    let cgroup_parent = tmp.path().join("cgroup");
    let state_dir = tmp.path().join("brokers");
    let mark_dir = tmp.path().join("clean-marks");
    let broker_bin = tmp.path().join("dying-gpuio-broker.sh");

    let uuid0_str = "GPU-11111111-2222-3333-4444-555555555555";
    let uuid0 = parse_gpu_uuid(uuid0_str).unwrap();
    build_synthetic_nvidia_sysfs(&sysfs, &[(0, "0000:01:00.0", uuid0_str)]);
    // Script emits READY and exits immediately so the broker dies before green adopts it.
    write_fake_broker_script(&broker_bin, false);

    let slot0 = GpuSlotKey::whole_gpu(0, uuid0);
    let boot_id = "step13-dead-boot-id";
    let (uid, gid) = non_root_uid_gid();

    let cgroup_log = Arc::new(MockCgroupLog::default());
    let cgroup_factory: Arc<dyn DeviceCgroupFactory> = Arc::new(MockDeviceCgroupFactory {
        log: Arc::clone(&cgroup_log),
    });

    let mut broker_cfg = GpuBrokerConfig::new(&cgroup_parent, &state_dir, &broker_bin, uid, gid);
    broker_cfg.sysfs_root = sysfs;
    broker_cfg.ready_timeout = Duration::from_secs(5);

    let blue_adapter = Arc::new(
        PersistedGpuScrubAdapter::open(
            [slot0],
            boot_id,
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("open blue adapter"),
    );
    let _ = blue_adapter.scrub_all_dirty();

    let blue_broker = Arc::new(GpuBrokerManager::with_cgroup_factory(
        broker_cfg.clone(),
        Arc::clone(&cgroup_factory),
    ));

    let dead_job = JobId::new(1, 501);
    blue_adapter
        .assign_slots(dead_job, &[slot0])
        .expect("assign slot0");
    let dead_handle = blue_broker
        .spawn_for_job(dead_job, &[slot0])
        .expect("spawn dying broker");

    // Wait briefly until the broker process has exited (or become zombie) so `is_broker_alive`
    // deterministically observes it as dead.
    let rec = blue_broker
        .load_record(dead_job)
        .expect("load record")
        .expect("record present");
    let deadline = Instant::now() + Duration::from_secs(5);
    while is_broker_alive(&rec) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !is_broker_alive(&rec),
        "expected dying fake broker PID {} to exit before adoption",
        dead_handle.pid
    );

    // Blue releases ownership for `dead_job` as part of handover.
    let mut handed_over = HashSet::new();
    handed_over.insert(dead_job);
    let _ = blue_broker.release_handover_ownership(&handed_over);

    // Green adopts handover state and detects `dead_job`'s broker is dead.
    let green_adapter = Arc::new(
        PersistedGpuScrubAdapter::open(
            [slot0],
            boot_id,
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("open green adapter"),
    );
    let green_broker = Arc::new(GpuBrokerManager::with_cgroup_factory(
        broker_cfg,
        Arc::clone(&cgroup_factory),
    ));
    let green_cleanup_hook = GpuCleanupHook::with_persisted_adapter(
        Arc::clone(&green_adapter),
        Some(Arc::clone(&green_broker) as Arc<dyn rvisor_worker::GpuBrokerCleaner>),
    );

    let envelope = HandoverEnvelope {
        worker_id: 7,
        lease_term: LeaseTerm(3),
        highest_leader_term: LeaderTerm(2),
        worker_binary_version: 10,
        listen_fd_count: 0,
        standby_switch_fd_count: 0,
        jobs: vec![HandoverJobRecord {
            job_id: dead_job,
            attempt: 1,
            epoch: 1,
            runtime_is_bare: false,
            warden_pid: 54321,
            fd_count: 0,
        }],
    };
    let mut job_gpu_slots = HashMap::new();
    job_gpu_slots.insert(dead_job, vec![slot0]);

    let summary = rvisor_worker::adopt_handover_gpu_state(
        &envelope,
        &green_broker,
        &green_cleanup_hook,
        &job_gpu_slots,
    );

    assert!(summary.broker_report.adopted.is_empty());
    assert_eq!(summary.broker_report.dead_cleaned.len(), 1);
    assert_eq!(summary.broker_report.dead_cleaned[0].job_id, dead_job);
    assert!(summary.broker_report.dead_cleaned[0].error.is_none());
    assert!(summary.broker_report.orphans_cleaned.is_empty());
    assert_eq!(summary.leased_slots_restored, 0);

    // Dead broker's cgroup, socket, and persisted record were all cleaned up.
    assert!(!dead_handle.cgroup_path.exists());
    assert!(!dead_handle.socket_path.exists());
    assert!(green_broker.load_record(dead_job).unwrap().is_none());

    // Slot0 was NOT leased; it remains Dirty and is immediately eligible for scrubbing.
    assert!(
        green_adapter
            .slot_state(&slot0)
            .is_some_and(|st| st.is_dirty()),
        "slot0 must be Dirty and eligible for scrub after dead broker cleanup"
    );
    let scrubbed = green_adapter
        .scrub_slot(&slot0)
        .expect("scrub slot0 after dead broker cleanup");
    assert!(scrubbed.is_clean());
}
