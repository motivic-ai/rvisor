#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_protocol::JobId;
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::sandbox::{GpuFlags, SandboxDevices};
use rvisor_warden_gpu::scrub::{
    DirtyReason, GpuLeaseState, GpuSlotKey, MockGpuHealthChecker, MockGpuScrubber,
};
use rvisor_worker::{
    ACCESS_READ, ACCESS_WRITE, DeviceCgroupFactory, DeviceCgroupHandle, DeviceRule,
    GpuBrokerCleaner, GpuBrokerConfig, GpuBrokerError, GpuBrokerManager, GpuCleanupHook,
    GpuCleanupReason, PersistedGpuScrubAdapter, resolve_nvidia_driver_profile,
};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        // Ensure non-root broker uid (e.g. nobody when CI runs as root) can traverse and execute.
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

/// Ensures any spawned fake brokers tracked by `manager` are cleaned up even if a test panics.
struct BrokerCleanupGuard {
    manager: Arc<GpuBrokerManager>,
    jobs: Vec<JobId>,
}

impl BrokerCleanupGuard {
    fn new(manager: Arc<GpuBrokerManager>) -> Self {
        Self {
            manager,
            jobs: Vec::new(),
        }
    }

    fn track(&mut self, job_id: JobId) {
        self.jobs.push(job_id);
    }
}

impl Drop for BrokerCleanupGuard {
    fn drop(&mut self) {
        for job_id in self.jobs.drain(..) {
            let _ = self.manager.cleanup_job(job_id);
        }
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

#[derive(Clone, Debug, Eq, PartialEq)]
enum MockCgroupOp {
    Create {
        parent: PathBuf,
        name: String,
        rules: Vec<DeviceRule>,
    },
    Confine(PathBuf),
    Adopt(PathBuf),
    Kill(PathBuf),
    Remove(PathBuf),
}

#[derive(Debug, Default)]
struct MockCgroupState {
    ops: Vec<MockCgroupOp>,
    fail_create: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct MockCgroupFactory {
    state: Arc<Mutex<MockCgroupState>>,
}

impl MockCgroupFactory {
    fn new() -> Self {
        Self::default()
    }

    fn failing_create(msg: &str) -> Self {
        let f = Self::new();
        f.state.lock().unwrap().fail_create = Some(msg.to_owned());
        f
    }

    fn ops(&self) -> Vec<MockCgroupOp> {
        self.state.lock().unwrap().ops.clone()
    }
}

#[derive(Debug)]
struct MockCgroupHandle {
    path: PathBuf,
    state: Arc<Mutex<MockCgroupState>>,
    released: bool,
}

impl DeviceCgroupHandle for MockCgroupHandle {
    fn path(&self) -> &Path {
        &self.path
    }

    fn confine(&self, _cmd: &mut Command) -> io::Result<()> {
        self.state
            .lock()
            .unwrap()
            .ops
            .push(MockCgroupOp::Confine(self.path.clone()));
        Ok(())
    }

    fn kill(&self) -> io::Result<()> {
        self.state
            .lock()
            .unwrap()
            .ops
            .push(MockCgroupOp::Kill(self.path.clone()));
        Ok(())
    }

    fn remove(mut self: Box<Self>) -> io::Result<()> {
        self.released = true;
        self.state
            .lock()
            .unwrap()
            .ops
            .push(MockCgroupOp::Remove(self.path.clone()));
        let _ = fs::remove_dir(&self.path);
        Ok(())
    }

    fn into_path(mut self: Box<Self>) -> PathBuf {
        self.released = true;
        self.path.clone()
    }
}

impl Drop for MockCgroupHandle {
    fn drop(&mut self) {
        if !self.released {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

impl DeviceCgroupFactory for MockCgroupFactory {
    fn create(
        &self,
        parent: &Path,
        name: &str,
        rules: &[DeviceRule],
    ) -> io::Result<Box<dyn DeviceCgroupHandle>> {
        let mut guard = self.state.lock().unwrap();
        if let Some(ref msg) = guard.fail_create {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg.clone()));
        }
        let path = parent.join(name);
        fs::create_dir_all(&path)?;
        guard.ops.push(MockCgroupOp::Create {
            parent: parent.to_path_buf(),
            name: name.to_owned(),
            rules: rules.to_vec(),
        });
        Ok(Box::new(MockCgroupHandle {
            path,
            state: Arc::clone(&self.state),
            released: false,
        }))
    }

    fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle> {
        self.state
            .lock()
            .unwrap()
            .ops
            .push(MockCgroupOp::Adopt(path.clone()));
        Box::new(MockCgroupHandle {
            path,
            state: Arc::clone(&self.state),
            released: true,
        })
    }
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, contents).expect("write file");
}

fn write_fake_broker_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    assert!(
        Command::new("sh")
            .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
            .arg(&path)
            .arg(body)
            .status()
            .unwrap()
            .success()
    );
    path
}

fn setup_mock_nvidia_sysfs(root: &Path, include_errored_gpu: bool) -> (GpuSlotKey, GpuSlotKey) {
    write_file(
        &root.join("proc/devices"),
        "Character devices:\n195 nvidia\n236 nvidia-uvm\n510 nvidia-caps\n\nBlock devices:\n",
    );
    write_file(
        &root.join("proc/driver/nvidia/version"),
        "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.105.08  Release Build\n",
    );

    // Healthy GPU 0 (whole GPU)
    let uuid0_str = "GPU-11111111-2222-3333-4444-555555555555";
    write_file(
        &root.join("proc/driver/nvidia/gpus/0000:01:00.0/information"),
        &format!(
            "Model: \t\t NVIDIA H100 80GB HBM3\n\
             IRQ: \t\t 42\n\
             GPU UUID: \t {uuid0_str}\n\
             Video BIOS: \t 96.00.89.00.01\n\
             Bus Type: \t PCIe\n\
             DMA Size: \t 52 bits\n\
             DMA Mask: \t 0xfffffffffffff\n\
             Bus Location: \t 0000:01:00.0\n\
             Device Minor: \t 0\n\
             GPU Excluded: \t No\n"
        ),
    );
    write_file(
        &root.join("sys/bus/pci/devices/0000:01:00.0/vendor"),
        "0x10de\n",
    );
    write_file(
        &root.join("sys/bus/pci/devices/0000:01:00.0/device"),
        "0x2330\n",
    );

    // Healthy GPU 2 with MIG GI 1 / CI 0 capability nodes
    let uuid2_str = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    write_file(
        &root.join("proc/driver/nvidia/gpus/0000:02:00.0/information"),
        &format!(
            "Model: \t\t NVIDIA A100-SXM4-80GB\n\
             GPU UUID: \t {uuid2_str}\n\
             Bus Location: \t 0000:02:00.0\n\
             Device Minor: \t 2\n\
             GPU Excluded: \t No\n"
        ),
    );
    write_file(
        &root.join("sys/bus/pci/devices/0000:02:00.0/vendor"),
        "0x10de\n",
    );
    write_file(
        &root.join("sys/bus/pci/devices/0000:02:00.0/device"),
        "0x20b2\n",
    );
    write_file(
        &root.join("proc/driver/nvidia/capabilities/gpu2/mig/gi1/access"),
        "DeviceFileMinor: 12\nDeviceFileMode: 292\nDeviceFileModify: 0\n",
    );
    write_file(
        &root.join("proc/driver/nvidia/capabilities/gpu2/mig/gi1/ci0/access"),
        "DeviceFileMinor: 13\nDeviceFileMode: 292\nDeviceFileModify: 0\n",
    );

    if include_errored_gpu {
        // Directory with malformed/empty `information` -> lands in `inventory.gpu_errors`.
        write_file(
            &root.join("proc/driver/nvidia/gpus/0000:03:00.0/information"),
            "",
        );
    }

    let uuid0 = rvisor_warden_gpu::inventory::parse_gpu_uuid(uuid0_str).unwrap();
    let uuid2 = rvisor_warden_gpu::inventory::parse_gpu_uuid(uuid2_str).unwrap();
    (
        GpuSlotKey::whole_gpu(0, uuid0),
        GpuSlotKey::mig_slice(2, uuid2, 1, 0),
    )
}

#[test]
fn refuses_root_uid_and_empty_slots() {
    let tmp = TempDir::new("rvisor-gpu-broker-root");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let factory = Arc::new(MockCgroupFactory::new());

    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        "/bin/true",
        0, // root uid MUST be refused
        0,
    );
    cfg.sysfs_root = sysfs;

    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory.clone());
    let err = mgr
        .prepare_and_spawn(JobId::new(1, 1), &[slot0])
        .expect_err("uid 0 must be refused");
    assert!(
        matches!(err, GpuBrokerError::RootUidRefused),
        "expected RootUidRefused, got {err:?}"
    );
    assert!(factory.ops().is_empty(), "must not create cgroup on uid 0");

    let err_empty = mgr
        .prepare_and_spawn(JobId::new(1, 2), &[])
        .expect_err("empty slots must be refused");
    assert!(matches!(err_empty, GpuBrokerError::EmptySlots));
}

#[test]
fn refuses_gpu_in_gpu_errors() {
    let tmp = TempDir::new("rvisor-gpu-broker-err");
    let sysfs = tmp.path().join("sysfs");
    let _ = setup_mock_nvidia_sysfs(&sysfs, true);
    let (uid, gid) = non_root_uid_gid();
    let factory = Arc::new(MockCgroupFactory::new());

    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        "/bin/true",
        uid,
        gid,
    );
    cfg.sysfs_root = sysfs;
    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory.clone());

    // Minor 3 corresponds to the errored GPU (0000:03:00.0) in `gpu_errors`.
    let bad_slot = GpuSlotKey::whole_gpu(3, GpuUuid::from_bytes([0x33; 16]));
    let err = mgr
        .prepare_and_spawn(JobId::new(1, 10), &[bad_slot])
        .expect_err("GPU in gpu_errors must be refused");
    assert!(
        matches!(err, GpuBrokerError::GpuInErrorState { .. }),
        "expected GpuInErrorState, got {err:?}"
    );
    assert!(
        err.to_string().contains("0000:03:00.0"),
        "error should name the errored PCI address: {err}"
    );
    assert!(factory.ops().is_empty());
}

#[test]
fn refuses_placement_when_device_cgroup_create_fails() {
    let tmp = TempDir::new("rvisor-gpu-broker-cgfail");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let (uid, gid) = non_root_uid_gid();
    let factory = Arc::new(MockCgroupFactory::failing_create("EPERM: CAP_BPF required"));

    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        "/bin/true",
        uid,
        gid,
    );
    cfg.sysfs_root = sysfs;
    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory);

    let err = mgr
        .prepare_and_spawn(JobId::new(2, 9), &[slot0])
        .expect_err("cgroup create failure must refuse placement");
    assert!(
        matches!(err, GpuBrokerError::DeviceCgroupCreate { .. }),
        "expected DeviceCgroupCreate, got {err:?}"
    );
    assert!(mgr.list_persisted_records().unwrap().is_empty());
}

#[test]
fn nvidia_and_mig_allowlist_spawn_ready_warden_flags_and_cleanup() {
    let tmp = TempDir::new("rvisor-gpu-broker-nv");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, slot2_mig) = setup_mock_nvidia_sysfs(&sysfs, false);
    let (uid, gid) = non_root_uid_gid();

    let args_log = tmp.path().join("broker_args.txt");
    let fake_broker = write_fake_broker_script(
        tmp.path(),
        "fake-gpuio.sh",
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > \"{}\"\n\
             echo \"READY socket=test arena_base=0x300000000000 arena_size=16777216\"\n\
             exec sleep 30\n",
            args_log.display()
        ),
    );
    // Allow non-root broker uid to write args_log when tests run as root in Docker.
    let _ = fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o777));

    let factory = Arc::new(MockCgroupFactory::new());
    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        &fake_broker,
        uid,
        gid,
    );
    cfg.sysfs_root = sysfs;
    cfg.ready_timeout = Duration::from_secs(5);

    let mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(cfg, factory.clone()));
    let mut guard = BrokerCleanupGuard::new(Arc::clone(&mgr));

    let job_id = JobId::new(3, 42);
    guard.track(job_id);
    let handle = mgr
        .prepare_and_spawn(job_id, &[slot0, slot2_mig])
        .expect("prepare_and_spawn should succeed");

    // 1. Exact DeviceRule allowlist: nvidiactl (195:255), nvidia-uvm (236:0),
    //    nvidia0 (195:0), nvidia2 (195:2), nvidia-cap12 (510:12), nvidia-cap13 (510:13).
    let rw = ACCESS_READ | ACCESS_WRITE;
    let expected_rules = vec![
        DeviceRule::char(195, 255, rw),
        DeviceRule::char(236, 0, rw),
        DeviceRule::char(195, 0, rw),
        DeviceRule::char(195, 2, rw),
        DeviceRule::char(510, 12, rw),
        DeviceRule::char(510, 13, rw),
    ];
    assert_eq!(handle.device_rules, expected_rules);

    // 2. Verify cgroup create + confine were invoked with exact name and rules.
    let ops = factory.ops();
    assert!(matches!(
        &ops[0],
        MockCgroupOp::Create { name, rules, .. }
            if name == "gpuio-3-42" && rules == &expected_rules
    ));
    assert_eq!(ops[1], MockCgroupOp::Confine(handle.cgroup_path.clone()));

    // 3. Verify broker CLI invocation received `--personality gpuio --socket ... --job-id job-001g00000000001a`.
    let recorded_args = fs::read_to_string(&args_log).expect("read broker args");
    let arg_lines: Vec<&str> = recorded_args.lines().collect();
    assert_eq!(
        arg_lines,
        vec![
            "--personality",
            "gpuio",
            "--socket",
            handle.socket_path.to_str().unwrap(),
            "--job-id",
            "job-001g00000000001a",
        ]
    );

    // 4. Verify exact #489 WardenGpuFlags and that rvisor-warden-gpu's own GpuFlags parser accepts them!
    assert_eq!(
        handle.warden_flags.nvidia_driver.as_deref(),
        Some("580.196.11")
    );
    assert_eq!(handle.warden_flags.nvidia_gpus.len(), 2);
    assert!(
        handle.warden_flags.nvidia_gpus[0].contains("pci=0000:01:00.0"),
        "pci= is required: {:?}",
        handle.warden_flags.nvidia_gpus[0]
    );
    assert!(handle.warden_flags.nvidia_gpus[0].contains("pci-id=10de:2330"));
    assert!(handle.warden_flags.nvidia_gpus[1].contains("pci=0000:02:00.0"));

    let raw_args = handle.warden_flags.to_args();
    let mut parsed_flags = GpuFlags::default();
    let mut iter = raw_args.iter();
    while let Some(flag) = iter.next() {
        let val = iter.next().expect("flag value");
        parsed_flags
            .set(flag, val.clone())
            .expect("GpuFlags::set must accept emitted flag");
    }
    let resolved = parsed_flags
        .resolve()
        .expect("GpuFlags::resolve must accept emitted flags")
        .expect("Some(SandboxGpus)");
    assert_eq!(resolved.broker, handle.socket_path);
    match resolved.devices {
        SandboxDevices::Nvidia { driver, gpus, .. } => {
            assert_eq!(driver, "580.196.11");
            assert_eq!(gpus.len(), 2);
            assert_eq!(gpus[0].host_minor, 0);
            assert_eq!(gpus[0].pci_bus, 1);
            assert_eq!(gpus[1].host_minor, 2);
            assert_eq!(gpus[1].pci_bus, 2);
        }
        other => panic!("expected SandboxDevices::Nvidia, got {other:?}"),
    }

    // 5. Verify persisted record exists on disk.
    let persisted = mgr
        .load_record(job_id)
        .unwrap()
        .expect("persisted record must exist");
    assert_eq!(persisted.job_id, job_id);
    assert_eq!(persisted.cgroup_path, handle.cgroup_path);
    assert_eq!(persisted.socket_path, handle.socket_path);
    assert_eq!(persisted.pid, Some(handle.pid));

    // 6. Cleanup performs adopt -> kill -> reap -> remove and clears persisted record.
    assert!(mgr.cleanup_job(job_id).expect("cleanup_job"));
    assert!(mgr.load_record(job_id).unwrap().is_none());
    let ops_after = factory.ops();
    assert_eq!(
        &ops_after[2..],
        &[
            MockCgroupOp::Adopt(handle.cgroup_path.clone()),
            MockCgroupOp::Kill(handle.cgroup_path.clone()),
            MockCgroupOp::Remove(handle.cgroup_path.clone()),
        ]
    );
}

#[test]
fn nvidia_lease_cannot_use_a_dxg_backend() {
    let tmp = TempDir::new("rvisor-gpu-broker-dxg");
    let sysfs = tmp.path().join("sysfs");
    let (slot, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    fs::remove_file(sysfs.join("proc/driver/nvidia/version")).unwrap();
    write_file(&sysfs.join("proc/misc"), "122 dxg\n");
    let factory = Arc::new(MockCgroupFactory::new());
    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cg"),
        tmp.path().join("state"),
        "/bin/false",
        1,
        1,
    );
    cfg.sysfs_root = sysfs;
    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory.clone());
    let err = mgr
        .prepare_and_spawn(JobId::new(4, 7), &[slot])
        .unwrap_err();
    assert!(err.to_string().contains("DXG"), "{err}");
    assert!(factory.ops().is_empty());
}

#[test]
fn failed_broker_before_ready_cleans_up_cgroup_and_leaves_no_record() {
    let tmp = TempDir::new("rvisor-gpu-broker-early-exit");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let (uid, gid) = non_root_uid_gid();

    let crashing_broker = write_fake_broker_script(
        tmp.path(),
        "crash-broker.sh",
        "#!/bin/sh\necho 'fatal bind error' >&2\nexit 1\n",
    );

    let factory = Arc::new(MockCgroupFactory::new());
    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        &crashing_broker,
        uid,
        gid,
    );
    cfg.sysfs_root = sysfs;

    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory.clone());
    let job_id = JobId::new(5, 1);
    let err = mgr
        .prepare_and_spawn(job_id, &[slot0])
        .expect_err("crashing broker must return error");
    assert!(
        matches!(err, GpuBrokerError::BrokerExitedBeforeReady { .. }),
        "expected BrokerExitedBeforeReady, got {err:?}"
    );
    assert!(err.to_string().contains("fatal bind error"), "{err}");
    assert!(mgr.list_persisted_records().unwrap().is_empty());

    let ops = factory.ops();
    assert!(ops.iter().any(|op| matches!(op, MockCgroupOp::Kill(_))));
    assert!(ops.iter().any(|op| matches!(op, MockCgroupOp::Remove(_))));

    fs::remove_file(crashing_broker).unwrap();
    assert!(matches!(
        mgr.prepare_and_spawn(job_id, &[slot0]),
        Err(GpuBrokerError::SpawnFailed(_))
    ));
    assert!(mgr.load_record(job_id).unwrap().is_none());
}

#[test]
fn restart_orphan_reconciliation_cleans_orphans_and_preserves_reattached() {
    let tmp = TempDir::new("rvisor-gpu-broker-orphan");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let (uid, gid) = non_root_uid_gid();

    let fake_broker = write_fake_broker_script(
        tmp.path(),
        "fake-orphan-broker.sh",
        "#!/bin/sh\necho READY\nexec sleep 30\n",
    );

    let state_dir = tmp.path().join("state");
    let cgroup_parent = tmp.path().join("cgroup");
    let mut cfg = GpuBrokerConfig::new(&cgroup_parent, &state_dir, &fake_broker, uid, gid);
    cfg.sysfs_root = sysfs;

    let factory1 = Arc::new(MockCgroupFactory::new());
    let mgr1 = Arc::new(GpuBrokerManager::with_cgroup_factory(cfg.clone(), factory1));
    let mut guard = BrokerCleanupGuard::new(Arc::clone(&mgr1));

    let keep_job = JobId::new(1, 100);
    let orphan_a = JobId::new(1, 101);
    let orphan_b = JobId::new(2, 200);
    guard.track(keep_job);
    guard.track(orphan_a);
    guard.track(orphan_b);

    let keep_handle = mgr1.prepare_and_spawn(keep_job, &[slot0]).unwrap();
    let orphan_a_handle = mgr1.prepare_and_spawn(orphan_a, &[slot0]).unwrap();
    let orphan_b_handle = mgr1.prepare_and_spawn(orphan_b, &[slot0]).unwrap();

    // Create dummy socket files to verify orphan reconciliation removes them.
    fs::write(&keep_handle.socket_path, b"sock").unwrap();
    fs::write(&orphan_a_handle.socket_path, b"sock").unwrap();
    fs::write(&orphan_b_handle.socket_path, b"sock").unwrap();

    // Simulate a worker restart with a fresh GpuBrokerManager on the same state_dir.
    let factory2 = Arc::new(MockCgroupFactory::new());
    let mgr2 = GpuBrokerManager::with_cgroup_factory(cfg, factory2.clone());

    let mut reattached = HashSet::new();
    reattached.insert(keep_job);

    assert_eq!(
        mgr2.reconcile_orphaned_brokers(&reattached).unwrap(),
        reattached
    );

    // Orphan records and sockets are gone; reattached job record and socket remain.
    assert!(mgr2.load_record(orphan_a).unwrap().is_none());
    assert!(mgr2.load_record(orphan_b).unwrap().is_none());
    assert!(!orphan_a_handle.socket_path.exists());
    assert!(!orphan_b_handle.socket_path.exists());

    assert!(mgr2.load_record(keep_job).unwrap().is_some());
    assert!(keep_handle.socket_path.exists());

    // Verify adopt -> kill -> remove occurred for both orphans and NOT for keep_job.
    let ops = factory2.ops();
    assert!(ops.contains(&MockCgroupOp::Adopt(orphan_a_handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Kill(orphan_a_handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Remove(orphan_a_handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Adopt(orphan_b_handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Kill(orphan_b_handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Remove(orphan_b_handle.cgroup_path.clone())));
    assert!(!ops.contains(&MockCgroupOp::Adopt(keep_handle.cgroup_path.clone())));
}

#[test]
fn persisted_gpu_scrub_adapter_survives_clean_restart_and_marks_unclean_crash_dirty() {
    let tmp = TempDir::new("rvisor-gpu-scrub-persist");
    let mark_dir = tmp.path().join("clean-marks");
    let boot_id = "boot-uuid-1234";
    let slot0 = GpuSlotKey::whole_gpu(0, GpuUuid::from_bytes([0x11; 16]));
    let slot1 = GpuSlotKey::whole_gpu(1, GpuUuid::from_bytes([0x22; 16]));

    // 1. Fresh worker startup with no clean marks on disk -> both slots start Dirty.
    let adapter1 = PersistedGpuScrubAdapter::open(
        [slot0, slot1],
        boot_id,
        &mark_dir,
        Box::new(MockGpuScrubber::new()),
        Box::new(MockGpuHealthChecker::new()),
    )
    .expect("open persisted scrub adapter");

    assert_eq!(
        adapter1.slot_state(&slot0),
        Some(GpuLeaseState::Dirty {
            reason: DirtyReason::ColdStartNoCleanMark
        })
    );
    assert!(adapter1.assignable_slots().is_empty());

    // Cannot assign Dirty slot before scrubbing.
    let job1 = JobId::new(1, 1);
    assert!(adapter1.assign_slots(job1, &[slot0]).is_err());

    // 2. Scrub both slots -> both become Clean with clean marks persisted on disk.
    let scrubbed = adapter1.scrub_all_dirty();
    assert_eq!(scrubbed.len(), 2);
    assert!(adapter1.slot_state(&slot0).unwrap().is_clean());
    assert!(adapter1.slot_state(&slot1).unwrap().is_clean());

    // 3. Assign slot0 to job1 (durably removes slot0's clean mark BEFORE lease),
    //    leaving slot1 Clean on disk.
    adapter1
        .assign_slots(job1, &[slot0])
        .expect("assign clean slot0");
    assert!(matches!(
        adapter1.slot_state(&slot0),
        Some(GpuLeaseState::Assigned { job_id, .. }) if job_id == job1
    ));

    // 4. Simulate sudden worker crash/restart mid-workload on the SAME boot_id.
    drop(adapter1);
    let adapter2 = PersistedGpuScrubAdapter::open(
        [slot0, slot1],
        boot_id,
        &mark_dir,
        Box::new(MockGpuScrubber::new()),
        Box::new(MockGpuHealthChecker::new()),
    )
    .expect("reopen persisted scrub adapter");

    // slot0 had its clean mark removed before assignment -> MUST restart Dirty!
    assert_eq!(
        adapter2.slot_state(&slot0),
        Some(GpuLeaseState::Dirty {
            reason: DirtyReason::ColdStartNoCleanMark
        })
    );
    // slot1 was never assigned since scrub -> survives clean restart as Clean!
    assert!(adapter2.slot_state(&slot1).unwrap().is_clean());

    // Scrubbing slot0 brings it back to Clean so it can be re-leased.
    let after = adapter2.scrub_slot(&slot0).expect("scrub slot0");
    assert!(after.is_clean());
    adapter2
        .assign_slots(JobId::new(1, 2), &[slot0])
        .expect("re-lease scrubbed slot0");
}

#[test]
fn gpu_cleanup_hook_persisted_tears_down_confined_broker_and_marks_slot_dirty() {
    let tmp = TempDir::new("rvisor-gpu-hook-e2e");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, second) = setup_mock_nvidia_sysfs(&sysfs, false);
    let (uid, gid) = non_root_uid_gid();

    let fake_broker = write_fake_broker_script(
        tmp.path(),
        "fake-hook-broker.sh",
        "#!/bin/sh\necho READY\nexec sleep 30\n",
    );

    let factory = Arc::new(MockCgroupFactory::new());
    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        &fake_broker,
        uid,
        gid,
    );
    cfg.sysfs_root = sysfs;

    let broker_mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(cfg, factory.clone()));
    let mut guard = BrokerCleanupGuard::new(Arc::clone(&broker_mgr));

    use std::sync::mpsc;
    #[derive(Debug)]
    struct PauseAfterTeardown {
        manager: Arc<GpuBrokerManager>,
        done: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }
    impl GpuBrokerCleaner for PauseAfterTeardown {
        fn cleanup_job_broker(&self, job: JobId) -> Result<bool, String> {
            let cleaned = self.manager.cleanup_job_broker(job)?;
            self.done.send(()).unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            Ok(cleaned)
        }
    }
    let (done, torn_down) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let (hook, scrub_adapter) = GpuCleanupHook::persisted(
        [slot0, second],
        "boot-hook-test",
        tmp.path().join("marks"),
        Box::new(MockGpuScrubber::new()),
        Box::new(MockGpuHealthChecker::new()),
        Some(Arc::new(PauseAfterTeardown {
            manager: broker_mgr.clone(),
            done,
            resume: Mutex::new(resume),
        })),
    )
    .expect("construct persisted GpuCleanupHook");

    // Scrub slot0 so it is Clean and assignable.
    scrub_adapter.scrub_slot(&slot0).unwrap();
    scrub_adapter.scrub_slot(&second).unwrap();

    let job = JobId::new(7, 77);
    guard.track(job);
    hook.on_job_assign(job, &[0]).unwrap();
    let handle = broker_mgr.prepare_and_spawn(job, &[slot0]).unwrap();
    hook.register_gpuio_broker(job, handle.socket_path.clone());

    // Job exit triggers both slot dirty transition AND confined broker cgroup teardown.
    let report = std::thread::scope(|scope| {
        let cleanup = scope.spawn(|| hook.on_job_cleanup(job, GpuCleanupReason::SandboxExited));
        torn_down.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!handle.cgroup_path.exists());
        for err in [
            hook.acquire_clean_slots(job, 1, rvisor_protocol::GpuKind::ANY)
                .unwrap_err(),
            hook.on_job_assign(job, &[second.host_minor]).unwrap_err(),
            hook.adopt_leased_slots(job, &[second]).unwrap_err(),
        ] {
            assert!(
                err.contains("earlier GPU cleanup") && err.contains("has not finished"),
                "{err}"
            );
        }
        assert_eq!(scrub_adapter.assignable_slots(), [second]);
        release.send(()).unwrap();
        cleanup.join().unwrap()
    });
    assert_eq!(report.job_id, job);
    assert_eq!(report.slots_marked_dirty, 1);
    assert_eq!(report.brokers_detached, 1);
    assert!(scrub_adapter.slot_state(&slot0).unwrap().is_dirty());
    assert!(broker_mgr.load_record(job).unwrap().is_none());
    assert_eq!(scrub_adapter.assignable_slots(), [second]);
    assert_eq!(
        hook.acquire_clean_slots(job, 1, rvisor_protocol::GpuKind::ANY)
            .unwrap(),
        [second]
    );

    let ops = factory.ops();
    assert!(ops.contains(&MockCgroupOp::Adopt(handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Kill(handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Remove(handle.cgroup_path.clone())));
}

#[test]
fn resolve_nvidia_driver_profile_maps_exact_unqualified_and_branch_versions() {
    assert_eq!(
        resolve_nvidia_driver_profile("580.196.11").unwrap(),
        "580.196.11"
    );
    assert_eq!(
        resolve_nvidia_driver_profile("580.105.08").unwrap(),
        "580.196.11"
    );
    assert_eq!(
        resolve_nvidia_driver_profile("570.172.08").unwrap(),
        "570.133.07"
    );
    assert!(resolve_nvidia_driver_profile("470.199.02").is_err());
    assert!(resolve_nvidia_driver_profile("not-a-version").is_err());
}

#[test]
fn gpu_scrub_recovery_accounts_for_cgroups_without_records_and_rejects_bad_records() {
    let tmp = TempDir::new("gpu-recovery");
    let group = tmp.path().join("cg");
    let state = tmp.path().join("state");
    let cfg = GpuBrokerConfig::new(&group, &state, "/bin/false", 1, 1);
    let factory = Arc::new(MockCgroupFactory::new());
    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory.clone());
    let live = JobId::new(1, 1);
    let kept = group.join("gpuio-1-1");
    let orphan = group.join("gpuio-2-3");
    let unrelated = group.join("unrelated");
    let jobs = HashSet::from([live, JobId::new(1, 9)]);
    assert!(mgr.reconcile_orphaned_brokers(&jobs).is_err());
    for path in [&kept, &orphan, &unrelated, &state] {
        fs::create_dir_all(path).unwrap();
    }
    assert_eq!(
        mgr.reconcile_orphaned_brokers(&jobs).unwrap(),
        HashSet::from([live])
    );
    assert!(kept.is_dir() && unrelated.is_dir());
    assert!(!orphan.exists());
    assert!(factory.ops().contains(&MockCgroupOp::Kill(orphan)));
    let record = state.join("broker-1-1.state");
    fs::write(&record, "invalid record").unwrap();
    assert_eq!(
        mgr.load_record(live).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(mgr.reconcile_orphaned_brokers(&jobs).is_err());
    fs::remove_file(&record).unwrap();
    fs::create_dir(&record).unwrap();
    assert!(mgr.reconcile_orphaned_brokers(&jobs).is_err());
    fs::remove_dir(record).unwrap();
    assert!(mgr.cleanup_job(live).unwrap());
    assert!(!kept.exists());
}

#[test]
fn gpu_scrub_record_read_failure_keeps_child_tracked() {
    let tmp = TempDir::new("gpu-record-child");
    let sysfs = tmp.path().join("sysfs");
    let (slot, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let broker = write_fake_broker_script(
        tmp.path(),
        "broker",
        "#!/bin/sh\necho READY\nexec sleep 60\n",
    );
    let (uid, gid) = non_root_uid_gid();
    let state = tmp.path().join("state");
    let mut cfg = GpuBrokerConfig::new(tmp.path().join("cg"), &state, broker, uid, gid);
    cfg.sysfs_root = sysfs;
    let mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(
        cfg,
        Arc::new(MockCgroupFactory::new()),
    ));
    let mut guard = BrokerCleanupGuard::new(mgr.clone());
    let job = JobId::new(1, 1);
    guard.track(job);
    let handle = mgr.prepare_and_spawn(job, &[slot]).unwrap();
    let record = state.join("broker-1-1.state");
    let backup = state.join("saved");
    fs::rename(&record, &backup).unwrap();
    fs::create_dir(&record).unwrap();
    let result = mgr.cleanup_job(job);
    fs::remove_dir(&record).unwrap();
    fs::rename(backup, &record).unwrap();
    assert!(result.is_err());
    assert!(mgr.cleanup_job(job).unwrap());
    assert!(!handle.cgroup_path.exists());
    #[cfg(target_os = "linux")]
    assert!(!Path::new(&format!("/proc/{}", handle.pid)).exists());
}

#[test]
fn gpu_scrub_ambiguous_cgroup_names_hold_recovery() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let tmp = TempDir::new("gpu-group-names");
    let groups = tmp.path().join("groups");
    let broker = GpuBrokerManager::with_cgroup_factory(
        GpuBrokerConfig::new(&groups, tmp.path().join("records"), "/bin/false", 1, 1),
        Arc::new(MockCgroupFactory::new()),
    );
    let unrelated = groups.join("another-service");
    fs::create_dir_all(&unrelated).unwrap();
    for name in [b"gpuio-65536-1".as_slice(), b"gpuio-0-01", b"gpuio-0-\xff"] {
        let path = groups.join(OsStr::from_bytes(name));
        fs::create_dir(&path).unwrap();
        let err = broker
            .reconcile_orphaned_brokers(&HashSet::new())
            .unwrap_err();
        assert!(err.to_string().contains("invalid broker cgroup"), "{err}");
        fs::remove_dir(path).unwrap();
    }
    assert!(
        broker
            .reconcile_orphaned_brokers(&HashSet::new())
            .unwrap()
            .is_empty()
    );
    assert!(unrelated.is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_bad_record_does_not_prevent_orphan_teardown() {
    let tmp = TempDir::new("gpu-mixed-orphans");
    let sysfs = tmp.path().join("sysfs");
    let (slot, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let script = write_fake_broker_script(
        tmp.path(),
        "broker",
        "#!/bin/sh\necho READY\nexec sleep 60\n",
    );
    let (uid, gid) = non_root_uid_gid();
    let state = tmp.path().join("state");
    let mut cfg = GpuBrokerConfig::new(tmp.path().join("groups"), &state, script, uid, gid);
    cfg.sysfs_root = sysfs;
    let broker = Arc::new(GpuBrokerManager::with_cgroup_factory(
        cfg,
        Arc::new(MockCgroupFactory::new()),
    ));
    let mut guard = BrokerCleanupGuard::new(broker.clone());
    let job = JobId::new(1, 2);
    guard.track(job);
    let handle = broker.prepare_and_spawn(job, &[slot]).unwrap();
    fs::write(state.join("broker-1-1.state"), "invalid").unwrap();
    assert!(broker.reconcile_orphaned_brokers(&HashSet::new()).is_err());
    assert!(!Path::new(&format!("/proc/{}", handle.pid)).exists());
    assert!(!handle.cgroup_path.exists());
    assert!(broker.load_record(job).unwrap().is_none());
}
