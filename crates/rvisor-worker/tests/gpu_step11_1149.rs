#![forbid(unsafe_code)]

//! Step 11 GPU Worker Wiring integration tests (issue #1149, Items 1 & 2).
//!
//! All tests are self-contained and deterministic (no root, real GPUs, or eBPF
//! required): they use synthetic sysfs roots, mock `DeviceCgroupFactory`,
//! ephemeral `127.0.0.1:0` sockets, unique temporary directories cleaned up on
//! drop, and explicit RAII child/broker teardown guards.

use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader,
    HashAlgorithm, HostArch, HostProbe, JOIN_GPU_CLASSES_VERSION, JobId, JobLimits, JobRuntime,
    JoinRequest, JoinResponse, LeaderTerm, LeaseTerm, MIN_SUPPORTED_PROTOCOL_VERSION,
    PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome, RECORD_VERSION, ReadyOutcome, SpawnBatch,
    SpawnItem, SpawnMode, SpawnSource, WardenControlMessage, WorkerMessage,
};
use rvisor_warden_gpu::inventory::{host_gpu_inventory, parse_gpu_uuid};
use rvisor_warden_gpu::nvidia::PciLocation;
use rvisor_warden_gpu::sandbox::{GpuFlags, SandboxDevices};
use rvisor_warden_gpu::scrub::{
    DirtyReason, GpuLeaseState, GpuSlotKey, MockGpuHealthChecker, MockGpuScrubber,
};
use rvisor_worker::{
    DEFAULT_IMDS_POLL_INTERVAL_MS, DeviceCgroupFactory, DeviceCgroupHandle, DeviceRule,
    ExposureConfig, ExposureTracker, GpuBrokerCleaner, GpuBrokerConfig, GpuBrokerManager,
    GpuCleanupHook, GpuCleanupReason, GpuCleanupReport, GpuScrubAdapter, PersistedGpuScrubAdapter,
    WorkerConfig, format_nvidia_gpu_spec, join_request_frame_version, probe_gpu_classes_from_root,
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, contents).expect("write file");
}

fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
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

fn setup_synthetic_nvidia_sysfs(root: &Path) -> (GpuSlotKey, GpuSlotKey) {
    write_file(
        &root.join("proc/devices"),
        "Character devices:\n195 nvidia\n236 nvidia-uvm\n510 nvidia-caps\n\nBlock devices:\n",
    );
    write_file(
        &root.join("proc/driver/nvidia/version"),
        "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.105.08  Release Build\n",
    );

    // Whole GPU 0
    let uuid0_str = "GPU-11111111-2222-3333-4444-555555555555";
    write_file(
        &root.join("proc/driver/nvidia/gpus/0000:01:00.0/information"),
        &format!(
            "Model: \t\t NVIDIA H100 80GB HBM3\n\
             IRQ: \t\t 42\n\
             GPU UUID: \t {uuid0_str}\n\
             Video BIOS: \t 96.00.89.00.01\n\
             Bus Type: \t PCIe\n\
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

    // MIG-sliced GPU 2 (GI 1 / CI 0)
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

    let uuid0 = parse_gpu_uuid(uuid0_str).expect("uuid0");
    let uuid2 = parse_gpu_uuid(uuid2_str).expect("uuid2");
    (
        GpuSlotKey::whole_gpu(0, uuid0),
        GpuSlotKey::mig_slice(2, uuid2, 1, 0),
    )
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum MockCgroupOp {
    Create { name: String },
    Confine(PathBuf),
    Adopt(PathBuf),
    Kill(PathBuf),
    Remove(PathBuf),
}

#[derive(Clone, Debug, Default)]
struct MockCgroupFactory {
    crash_before_spawn: bool,
    ops: Arc<Mutex<Vec<MockCgroupOp>>>,
}

impl MockCgroupFactory {
    fn new() -> Self {
        Self::default()
    }

    fn ops(&self) -> Vec<MockCgroupOp> {
        self.ops.lock().unwrap().clone()
    }
}

#[derive(Debug)]
struct MockCgroupHandle {
    crash_before_spawn: bool,
    path: PathBuf,
    ops: Arc<Mutex<Vec<MockCgroupOp>>>,
    released: bool,
}

impl DeviceCgroupHandle for MockCgroupHandle {
    fn path(&self) -> &Path {
        &self.path
    }

    fn confine(&self, _cmd: &mut Command) -> io::Result<()> {
        assert!(!self.crash_before_spawn, "simulated crash before spawn");
        self.ops
            .lock()
            .unwrap()
            .push(MockCgroupOp::Confine(self.path.clone()));
        Ok(())
    }

    fn kill(&self) -> io::Result<()> {
        self.ops
            .lock()
            .unwrap()
            .push(MockCgroupOp::Kill(self.path.clone()));
        Ok(())
    }

    fn remove(mut self: Box<Self>) -> io::Result<()> {
        self.released = true;
        self.ops
            .lock()
            .unwrap()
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
        _rules: &[DeviceRule],
    ) -> io::Result<Box<dyn DeviceCgroupHandle>> {
        let path = parent.join(name);
        fs::create_dir_all(&path)?;
        self.ops.lock().unwrap().push(MockCgroupOp::Create {
            name: name.to_owned(),
        });
        Ok(Box::new(MockCgroupHandle {
            crash_before_spawn: self.crash_before_spawn,
            path,
            ops: Arc::clone(&self.ops),
            released: false,
        }))
    }

    fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle> {
        self.ops
            .lock()
            .unwrap()
            .push(MockCgroupOp::Adopt(path.clone()));
        Box::new(MockCgroupHandle {
            crash_before_spawn: self.crash_before_spawn,
            path,
            ops: Arc::clone(&self.ops),
            released: true,
        })
    }
}

fn send_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode worker msg");
    stream.write_all(&frame).expect("write worker frame");
    stream.flush().expect("flush");
}

fn recv_worker_msg(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read hdr");
    let hdr = FrameHeader::decode_worker(&hdr_buf).expect("decode hdr");
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    let msg = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .expect("decode worker msg");
    (hdr, msg)
}

fn accept_and_join(listener: &TcpListener) -> TcpStream {
    accept_and_join_with_probe(listener).0
}

fn accept_and_join_with_probe(listener: &TcpListener) -> (TcpStream, HostProbe) {
    accept_and_join_until_with_probe(listener, Instant::now() + Duration::from_secs(10), 30_000)
}

fn accept_and_join_until(
    listener: &TcpListener,
    deadline: Instant,
    lease_duration_ms: u64,
) -> TcpStream {
    accept_and_join_until_with_probe(listener, deadline, lease_duration_ms).0
}

fn accept_and_join_until_with_probe(
    listener: &TcpListener,
    deadline: Instant,
    lease_duration_ms: u64,
) -> (TcpStream, HostProbe) {
    listener.set_nonblocking(true).unwrap();
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept worker failed: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
        .unwrap();
    let (hdr, msg) = recv_worker_msg(&mut stream);
    let WorkerMessage::JoinRequest(join) = msg else {
        panic!("expected join")
    };
    send_worker_msg(
        &mut stream,
        &WorkerMessage::JoinResponse(JoinResponse {
            worker_id: 7,
            lease_term: LeaseTerm(1),
            lease_duration_ms,
            fence_margin_ms: 5_000,
            telemetry_interval_ms: 60_000,
            tunnel_key: [0u8; 32],
            negotiated_protocol_version: PROTOCOL_VERSION,
        }),
        hdr.correlation_id,
    );
    (stream, join.probe)
}

fn make_spawn_item(job_id: JobId, tenant_id: u64, epoch: u64) -> SpawnItem {
    let mut request_id = [0u8; 16];
    request_id[..8].copy_from_slice(&job_id.sequence.to_le_bytes());
    request_id[8..].copy_from_slice(&epoch.to_le_bytes());
    SpawnItem {
        gpu_count: 1,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id,
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xAA; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis: 1500,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id,
        environment_id: 0,
        mesh_ids: [0; 4],
    }
}

fn wait_for_ready_or_fail(stream: &mut TcpStream, job_id: JobId) -> ReadyOutcome {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let (_, msg) = recv_worker_msg(stream);
        if let WorkerMessage::SpawnReadyEvent(ev) = msg
            && ev.job_id == job_id
        {
            return ev.outcome;
        }
    }
    panic!("timed out waiting for SpawnReadyEvent for {job_id:?}");
}

fn wait_for_exit_report(stream: &mut TcpStream, job_id: JobId) -> ExitRecord {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let (hdr, msg) = recv_worker_msg(stream);
        if let WorkerMessage::ExitReport(rep) = msg
            && rep.record.job_id == job_id
        {
            send_worker_msg(
                stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
            return rep.record;
        }
    }
    panic!("timed out waiting for ExitReport for {job_id:?}");
}

fn send_warden_msg(stream: &mut UnixStream, msg: &WardenControlMessage, corr: u64) {
    let frame = msg.encode_frame(corr).expect("encode warden msg");
    stream.write_all(&frame).expect("write warden frame");
    stream.flush().expect("flush warden");
}

fn recv_warden_msg(stream: &mut UnixStream) -> io::Result<(FrameHeader, WardenControlMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf)?;
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| io::Error::other(format!("{e:?}")))?;
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload)?;
    let msg = WardenControlMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|e| io::Error::other(format!("{e:?}")))?;
    Ok((hdr, msg))
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    f()
}

/// Stand-in warden helper invoked via `exec` from a launcher script so
/// `rvisor-worker` owns the helper PID directly.
///
/// Controlled by env vars:
/// - `RVISOR_GPU11_WARDEN_SOCKET`: control socket path
/// - `RVISOR_GPU11_ATTEMPT_FILE`: path to a counter file; attempt 1 fails
///   before `Ready` with `WardenControlMessage::Error`, attempt 2+ sends
///   `Ready` and then `Exited(Exited, 0)`.
#[test]
fn gpu_step11_fake_warden_helper() {
    let Ok(sock_path) = std::env::var("RVISOR_GPU11_WARDEN_SOCKET") else {
        return;
    };
    let attempt_file = std::env::var("RVISOR_GPU11_ATTEMPT_FILE").ok();

    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind fake warden socket");
    let (mut stream, _) = listener.accept().expect("accept worker connection");

    let (_, first) = match recv_warden_msg(&mut stream) {
        Ok(m) => m,
        Err(_) => return,
    };

    let (job_id, worker_id, attempt, epoch) = match first {
        WardenControlMessage::StartColdBoot(s) => (s.job_id, s.worker_id, s.attempt, s.epoch),
        WardenControlMessage::StartFromManifest(s) => (s.job_id, s.worker_id, s.attempt, s.epoch),
        _ => return,
    };

    // Only increment attempt counter once Start* is received (so idle pool
    // wardens that never receive Start* don't consume attempt 1).
    let attempt_num = if let Some(ref path) = attempt_file {
        let prev: u32 = fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let next = prev + 1;
        let _ = fs::write(path, format!("{next}\n"));
        next
    } else {
        2
    };

    if attempt_num == 1 {
        send_warden_msg(
            &mut stream,
            &WardenControlMessage::Error {
                code: 77,
                message: "simulated transient warden launch failure before Ready".into(),
            },
            1,
        );
        return;
    }

    send_warden_msg(&mut stream, &WardenControlMessage::Ready, 1);
    thread::sleep(Duration::from_millis(30));
    send_warden_msg(
        &mut stream,
        &WardenControlMessage::Exited(ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Exited,
            worker_id,
            epoch,
            attempt,
            exit_code: 0,
            exited_at_unix_ms: now_unix_ms(),
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        }),
        2,
    );
}

#[test]
fn probe_gpu_classes_and_join_request_framing_v1_vs_v4() {
    let empty_dir = TempDir::new("gpu11-empty-sysfs");
    let empty_classes = probe_gpu_classes_from_root(empty_dir.path());
    assert!(
        empty_classes.is_empty(),
        "non-GPU host root must produce empty gpu_classes"
    );

    let gpu_dir = TempDir::new("gpu11-nvidia-sysfs");
    setup_synthetic_nvidia_sysfs(gpu_dir.path());
    let classes = probe_gpu_classes_from_root(gpu_dir.path());
    assert_eq!(classes.len(), 2, "expected 1 whole GPU + 1 MIG slice");
    assert!(
        classes
            .iter()
            .any(|c| c.class.pci_device_id == 0x2330 && c.class.mig_profile.is_empty()),
        "expected whole H100 class: {classes:?}"
    );
    assert!(
        classes
            .iter()
            .any(|c| c.class.pci_device_id == 0x20b2 && !c.class.mig_profile.is_empty()),
        "expected MIG A100 class: {classes:?}"
    );

    // 1. Empty gpu_classes -> frame JoinRequest at MIN_SUPPORTED_PROTOCOL_VERSION (v1)
    let probe_no_gpu = HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0u8; 32],
        total_memory_mib: 8192,
        total_cpu_millis: 4000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count: 0,
        kernel_major: 6,
        kernel_minor: 8,
        page_size_bytes: 4096,
        user_va_bits: 48,
        warden_build_digest: [0u8; 32],
        gpu_classes: Vec::new(),
    };
    let v_no_gpu = join_request_frame_version(&probe_no_gpu);
    assert_eq!(v_no_gpu, MIN_SUPPORTED_PROTOCOL_VERSION);

    let join_v1 = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "w-cpu".into(),
        listen_addr: "127.0.0.1:9000".into(),
        tunnel_addr: String::new(),
        probe: probe_no_gpu,
    });
    let frame_v1 = join_v1
        .encode_frame_with_version(v_no_gpu, 1)
        .expect("encode v1 JoinRequest");
    let hdr_v1 =
        FrameHeader::decode_worker(&frame_v1[..FrameHeader::WIRE_LEN]).expect("decode hdr v1");
    assert_eq!(hdr_v1.version, MIN_SUPPORTED_PROTOCOL_VERSION);
    let decoded_v1 = WorkerMessage::decode_payload(
        hdr_v1.version,
        hdr_v1.msg_type,
        &frame_v1[FrameHeader::WIRE_LEN..],
    )
    .expect("decode v1 payload");
    match decoded_v1 {
        WorkerMessage::JoinRequest(req) => {
            assert!(req.probe.gpu_classes.is_empty());
            assert_eq!(req.probe.gpu_count, 0);
        }
        other => panic!("expected JoinRequest, got {other:?}"),
    }

    // 2. Non-empty gpu_classes -> frame JoinRequest at PROTOCOL_VERSION
    let probe_with_gpu = HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0u8; 32],
        total_memory_mib: 32768,
        total_cpu_millis: 8000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count: u16::try_from(classes.len()).unwrap(),
        kernel_major: 6,
        kernel_minor: 8,
        page_size_bytes: 4096,
        user_va_bits: 48,
        warden_build_digest: [0u8; 32],
        gpu_classes: classes.clone(),
    };
    let v_with_gpu = join_request_frame_version(&probe_with_gpu);
    assert_eq!(v_with_gpu, JOIN_GPU_CLASSES_VERSION);
    assert_eq!(v_with_gpu, PROTOCOL_VERSION);

    let join_v4 = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "w-gpu".into(),
        listen_addr: "127.0.0.1:9001".into(),
        tunnel_addr: String::new(),
        probe: probe_with_gpu,
    });
    let frame_v4 = join_v4
        .encode_frame_with_version(v_with_gpu, 2)
        .expect("encode v4 JoinRequest");
    let hdr_v4 =
        FrameHeader::decode_worker(&frame_v4[..FrameHeader::WIRE_LEN]).expect("decode hdr v4");
    assert_eq!(hdr_v4.version, JOIN_GPU_CLASSES_VERSION);
    let decoded_v4 = WorkerMessage::decode_payload(
        hdr_v4.version,
        hdr_v4.msg_type,
        &frame_v4[FrameHeader::WIRE_LEN..],
    )
    .expect("decode v4 payload");
    match decoded_v4 {
        WorkerMessage::JoinRequest(req) => {
            assert_eq!(req.probe.gpu_classes, classes);
            assert_eq!(req.probe.gpu_count, 2);
        }
        other => panic!("expected JoinRequest, got {other:?}"),
    }
}

#[test]
fn warden_gpu_flags_roundtrip_with_guest_identity_mig_and_driver_layer() {
    let dir = TempDir::new("gpu11-flags");
    let sysfs = dir.path().join("sysfs");
    let (whole_slot, mig_slot) = setup_synthetic_nvidia_sysfs(&sysfs);
    let cgroup_parent = dir.path().join("cgroup");
    let state_dir = dir.path().join("state");
    let driver_layer = dir.path().join("nvidia-driver-580");
    fs::create_dir_all(&cgroup_parent).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&driver_layer).unwrap();

    let broker_bin = write_executable_script(
        dir.path(),
        "fake-gpuio.sh",
        "#!/bin/sh\necho READY\nexec sleep 60\n",
    );
    let (uid, gid) = non_root_uid_gid();
    let factory = MockCgroupFactory::new();

    let mut cfg = GpuBrokerConfig::new(&cgroup_parent, &state_dir, &broker_bin, uid, gid);
    cfg.sysfs_root = sysfs.clone();
    cfg.nvidia_driver_layer = Some(driver_layer.clone());

    let mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(
        cfg,
        Arc::new(factory),
    ));
    let mut guard = BrokerCleanupGuard::new(Arc::clone(&mgr));

    // Whole GPU: checkpointable == true, initial_gpu_bytes == 0, --nvidia-driver-layer emitted
    let whole_job = JobId::new(1, 101);
    guard.track(whole_job);
    let whole_handle = mgr
        .spawn_for_job(whole_job, &[whole_slot])
        .expect("spawn whole GPU broker");
    assert!(whole_handle.is_checkpointable);
    assert_eq!(whole_handle.initial_gpu_bytes, 0);
    let whole_args = whole_handle.warden_flags.to_args();
    assert!(
        whole_args
            .windows(2)
            .any(|w| { w[0] == "--nvidia-driver-layer" && w[1] == driver_layer.to_string_lossy() })
    );
    assert!(whole_args.windows(2).any(|w| w[0] == "--gpu-broker"));
    assert!(
        whole_args
            .windows(2)
            .any(|w| w[0] == "--nvidia-driver" && w[1] == "580.196.11")
    );

    // MIG slice: checkpointable == false, --nvidia-gpu carries `mig=1:0`
    let mig_job = JobId::new(1, 102);
    guard.track(mig_job);
    let mig_handle = mgr
        .spawn_for_job(mig_job, &[mig_slot])
        .expect("spawn MIG broker");
    assert!(!mig_handle.is_checkpointable);
    assert_eq!(mig_handle.initial_gpu_bytes, 0);
    let mig_args = mig_handle.warden_flags.to_args();
    let mig_gpu_arg = mig_args
        .windows(2)
        .find(|w| w[0] == "--nvidia-gpu")
        .map(|w| w[1].clone())
        .expect("--nvidia-gpu arg");
    assert!(
        mig_gpu_arg.contains("mig=1:0"),
        "expected mig=1:0 in {mig_gpu_arg}"
    );

    // Verify `format_nvidia_gpu_spec` with guest-uuid, guest-pci, and mig parses cleanly
    // through `rvisor_warden_gpu::sandbox::GpuFlags::resolve()`.
    let inv = host_gpu_inventory(&sysfs).expect("synthetic inventory");
    let mig_gpu = inv
        .nvidia
        .as_ref()
        .expect("nvidia host")
        .gpus
        .iter()
        .find(|g| g.device.minor == 2)
        .expect("mig gpu minor 2 in synthetic inventory");
    let guest_uuid = parse_gpu_uuid("GPU-99999999-8888-7777-6666-555555555555").unwrap();
    let spec = format_nvidia_gpu_spec(mig_gpu, &mig_slot, Some(guest_uuid), Some("0000:00:04.0"))
        .expect("format spec");

    let mut flags = GpuFlags::default();
    flags
        .set(
            "--gpu-broker",
            mig_handle.socket_path.to_string_lossy().into_owned(),
        )
        .unwrap();
    flags.set("--nvidia-driver", "580.196.11".into()).unwrap();
    flags
        .set(
            "--nvidia-driver-layer",
            driver_layer.to_string_lossy().into_owned(),
        )
        .unwrap();
    flags.set("--nvidia-gpu", spec).unwrap();

    let resolved = flags
        .resolve()
        .expect("GpuFlags::resolve")
        .expect("Some(SandboxGpus)");
    match resolved.devices {
        SandboxDevices::Nvidia {
            driver_layer: resolved_layer,
            gpus,
            ..
        } => {
            assert_eq!(gpus.len(), 1);
            assert_eq!(gpus[0].guest_uuid, Some(guest_uuid));
            assert_eq!(
                gpus[0].guest_pci,
                Some(PciLocation {
                    domain: 0,
                    bus: 0,
                    slot: 4,
                    function: 0,
                })
            );
            let mig_slice = gpus[0].mig_slice.as_ref().expect("mig_slice");
            assert_eq!(mig_slice.gi_id, 1);
            assert_eq!(mig_slice.ci_id, 0);
            assert_eq!(resolved_layer.as_deref(), Some(driver_layer.as_path()));
        }
        other => panic!("expected SandboxDevices::Nvidia, got {other:?}"),
    }
}

#[test]
fn persisted_clean_mark_survives_restart_and_cleanup_waits_for_broker_before_scrub() {
    let dir = TempDir::new("gpu11-clean-marks");
    let mark_dir = dir.path().join("clean-marks");
    let uuid0 = parse_gpu_uuid("GPU-11111111-2222-3333-4444-555555555555").unwrap();
    let slot = GpuSlotKey::whole_gpu(0, uuid0);

    // 1. Fresh boot with no clean mark -> starts Dirty; after scrub -> Clean.
    {
        let adapter = PersistedGpuScrubAdapter::open(
            [slot],
            "boot-1",
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("init adapter");
        assert_eq!(
            adapter.slot_state(&slot),
            Some(GpuLeaseState::Dirty {
                reason: DirtyReason::ColdStartNoCleanMark,
            })
        );
        let scrubbed = adapter.scrub_all_dirty();
        assert_eq!(scrubbed.len(), 1);
        assert!(adapter.slot_state(&slot).unwrap().is_clean());
    }

    // 2. Restart with the same boot_id -> persisted clean mark keeps slot Clean.
    {
        let adapter = PersistedGpuScrubAdapter::open(
            [slot],
            "boot-1",
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("reopen adapter same boot");
        assert!(adapter.slot_state(&slot).unwrap().is_clean());
    }

    // 3. Restart with a new boot_id -> clean mark is stale, slot starts Dirty.
    {
        let adapter = PersistedGpuScrubAdapter::open(
            [slot],
            "boot-2",
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("reopen adapter new boot");
        assert!(adapter.slot_state(&slot).unwrap().is_dirty());
    }

    // 4. Verify GpuCleanupHook strictly cleans up broker BEFORE scrubbing/releasing slot.
    let events: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));

    #[derive(Debug)]
    struct RecordingCleaner(Arc<Mutex<Vec<&'static str>>>);
    impl GpuBrokerCleaner for RecordingCleaner {
        fn cleanup_job_broker(&self, _job_id: JobId) -> Result<bool, String> {
            self.0.lock().unwrap().push("broker_cleanup");
            Ok(true)
        }
    }

    #[derive(Debug)]
    struct RecordingAdapter(Arc<Mutex<Vec<&'static str>>>);
    impl GpuScrubAdapter for RecordingAdapter {
        fn on_job_assign(&self, _job_id: JobId, _gpu_minors: &[u32]) -> Result<(), String> {
            Ok(())
        }
        fn register_gpuio_broker(&self, _job_id: JobId, _socket_path: PathBuf) {}
        fn on_job_cleanup(&self, job_id: JobId, _reason: GpuCleanupReason) -> GpuCleanupReport {
            self.0.lock().unwrap().push("slot_release_and_scrub");
            GpuCleanupReport {
                job_id,
                slots_marked_dirty: 1,
                brokers_detached: 1,
            }
        }
        fn on_worker_drain(&self) -> usize {
            0
        }
    }

    let hook = GpuCleanupHook::new(Arc::new(RecordingAdapter(Arc::clone(&events))))
        .with_broker_cleaner(Arc::new(RecordingCleaner(Arc::clone(&events))));
    let report = hook.on_job_cleanup(JobId::new(1, 7), GpuCleanupReason::SandboxExited);
    assert_eq!(report.slots_marked_dirty, 1);

    assert_eq!(
        *events.lock().unwrap(),
        vec!["broker_cleanup", "slot_release_and_scrub"],
        "broker teardown MUST complete before slot release/scrub"
    );
}

#[test]
fn worker_gpu_job_bypasses_pool_restarts_broker_on_failed_launch_and_cleans_up_in_order() {
    run_broker_job(BrokerJob::Gpu);
}

#[test]
fn gpu_scrub_no_card_by_accident() {
    run_broker_job(BrokerJob::Cpu);
}

#[test]
fn gpu_scrub_changed_uuid_fails_start_and_releases_dirty() {
    run_broker_job(BrokerJob::ReplaceUuid);
}

#[test]
fn gpu_scrub_disappearing_nvidia_fails_broker_restart() {
    run_broker_job(BrokerJob::RemoveNvidiaOnRetry);
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum BrokerJob {
    Cpu,
    Gpu,
    ReplaceUuid,
    RemoveNvidiaOnRetry,
    Mixed,
}

#[test]
fn gpu_request_mixed_models_from_admission_to_warden() {
    run_broker_job(BrokerJob::Mixed);
}

fn run_broker_job(case: BrokerJob) {
    let requests_gpu = case != BrokerJob::Cpu;
    let dir = TempDir::new("gpu11-e2e");
    let sysfs = dir.path().join("sysfs");
    let (first, mig) = setup_synthetic_nvidia_sysfs(&sysfs);
    let whole_slot = if case == BrokerJob::Mixed {
        fs::remove_dir_all(sysfs.join("proc/driver/nvidia/capabilities/gpu2")).unwrap();
        GpuSlotKey::whole_gpu(mig.host_minor, mig.uuid)
    } else {
        first
    };

    let cgroup_parent = dir.path().join("broker-cgroups");
    let state_dir = dir.path().join("broker-state");
    let driver_layer = dir.path().join("nvidia-driver-layer");
    let mark_dir = dir.path().join("clean-marks");
    let blob_dir = dir.path().join("blobs");
    let journal_dir = dir.path().join("journal");
    fs::create_dir_all(&cgroup_parent).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&driver_layer).unwrap();
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let broker_log = dir.path().join("broker-spawns.log");
    let broker_script = write_executable_script(
        dir.path(),
        "fake-gpuio-broker.sh",
        &format!(
            "#!/bin/sh\necho \"pid=$$ args=$*\" >> \"{}\"\necho READY\nexec sleep 60\n",
            broker_log.display()
        ),
    );

    let warden_args_log = dir.path().join("warden-args.log");
    let attempt_file = dir.path().join("warden-attempt.txt");
    if !requests_gpu {
        fs::write(&attempt_file, "1").unwrap();
    }
    let test_exe = std::env::current_exe().expect("current_exe");
    let before_warden = if case == BrokerJob::RemoveNvidiaOnRetry {
        format!(
            "case \" $* \" in *' --gpu-broker '*) rm -f '{}';; esac",
            sysfs.join("proc/driver/nvidia/version").display()
        )
    } else {
        String::new()
    };
    let warden_script = write_executable_script(
        dir.path(),
        "fake-warden.sh",
        &format!(
            "#!/bin/sh\n\
             {before_warden}\n\
             echo \"ARGS: $*\" >> \"{args_log}\"\n\
             SOCK=\"\"\n\
             PREV=\"\"\n\
             for arg in \"$@\"; do\n\
               if [ \"$PREV\" = \"--control-socket\" ]; then SOCK=\"$arg\"; fi\n\
               PREV=\"$arg\"\n\
             done\n\
             export RVISOR_GPU11_WARDEN_SOCKET=\"$SOCK\"\n\
             export RVISOR_GPU11_ATTEMPT_FILE=\"{attempt}\"\n\
             exec \"{exe}\" --exact gpu_step11_fake_warden_helper --nocapture\n",
            args_log = warden_args_log.display(),
            attempt = attempt_file.display(),
            exe = test_exe.display(),
        ),
    );

    // Set up injected GpuBrokerManager + PersistedGpuScrubAdapter (1 clean whole-GPU slot).
    let (uid, gid) = non_root_uid_gid();
    let cgroup_factory = MockCgroupFactory::new();
    let mut broker_cfg = GpuBrokerConfig::new(&cgroup_parent, &state_dir, &broker_script, uid, gid);
    broker_cfg.sysfs_root = sysfs;
    broker_cfg.nvidia_driver_layer = Some(driver_layer.clone());
    let broker_mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(
        broker_cfg,
        Arc::new(cgroup_factory.clone()),
    ));

    let scrub_adapter = Arc::new(
        PersistedGpuScrubAdapter::open(
            if case == BrokerJob::Mixed {
                vec![first, whole_slot]
            } else {
                vec![whole_slot]
            },
            "boot-e2e",
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("scrub adapter"),
    );
    scrub_adapter.scrub_slot(&first).unwrap();
    assert!(scrub_adapter.slot_state(&first).unwrap().is_clean());

    if case == BrokerJob::ReplaceUuid {
        let info = dir
            .path()
            .join("sysfs/proc/driver/nvidia/gpus/0000:01:00.0/information");
        let text = fs::read_to_string(&info).unwrap().replace(
            &whole_slot.uuid.to_string(),
            "GPU-bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        );
        fs::write(info, text).unwrap();
    }

    // Fake control plane TCP listener on ephemeral 127.0.0.1:0.
    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind control plane");
    let cp_addr: SocketAddr = cp_listener.local_addr().expect("local_addr");

    let cfg = WorkerConfig {
        control_plane: cp_addr.to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir,
        journal_dir,
        warden_bin: Some(warden_script),
        identity: Some("w-gpu-step11".into()),
        reclaimable: false,
        reclaim_notice_ms: 0,
        addr_file: None,
        region_id: 0,
        az_id: 0,
        vpc_id: 0,
        imds_endpoint: None,
        imds_poll_interval_ms: DEFAULT_IMDS_POLL_INTERVAL_MS,
        warden_pool_size: usize::from(requests_gpu), // GPU jobs must bypass the idle pool.
        exposure_reserve_ms: None,
        initial_drain_rate_bps: None,
        pass_interval_ms: 0,
        inherit_warden_stdout: false,
        peer_key_file: None,
        cgroup_root: None,
        pager_admin_sock: None,
        data_socket: None,
        data_worker_socket: None,
        data_namespace_prefix: None,
        gpu_scrub_command: (case == BrokerJob::Mixed).then(|| "/bin/false".into()),
        gpu_scrub_timeout_ms: 60_000,
        gpu_broker_cgroup_parent: None,
        gpu_broker_uid: None,
        gpu_broker_gid: None,
        nvidia_driver_layer: Some(driver_layer.clone()),
        net: None,
        vivid: None,
        tls: None,
        upgrade_handover_sock: None,
        spec_validator: None,
        snapshot_committed_hook: None,
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: Some(Arc::clone(&broker_mgr)),
        gpu_scrub_adapter: Some(Arc::clone(&scrub_adapter) as Arc<dyn GpuScrubAdapter>),
    };

    let job_id = JobId::new(3, 42);
    let mut broker_guard = BrokerCleanupGuard::new(broker_mgr.clone());
    broker_guard.track(job_id);
    thread::scope(|scope| {
        let worker_handle = scope.spawn(move || rvisor_worker::worker::run(cfg));
        let (mut cp, probe) = accept_and_join_with_probe(&cp_listener);
        if case == BrokerJob::Mixed {
            assert_eq!(probe.gpu_count, 2);
            assert_eq!(probe.gpu_classes.len(), 2);
        } else {
            assert_eq!(probe.gpu_count, 0);
            assert!(probe.gpu_classes.is_empty());
        }

        if case == BrokerJob::Mixed {
            for (seq, count, kind, bare, reason) in [
                (
                    31,
                    1,
                    "a100",
                    false,
                    rvisor_protocol::RefusalReason::NoCapacity,
                ),
                (
                    32,
                    1,
                    "l40s",
                    false,
                    rvisor_protocol::RefusalReason::NoCapacity,
                ),
                (33, 2, "", false, rvisor_protocol::RefusalReason::NoCapacity),
                (34, 1, "", true, rvisor_protocol::RefusalReason::InvalidSpec),
            ] {
                let mut item = make_spawn_item(JobId::new(3, seq), 99, 1);
                item.gpu_count = count;
                if !kind.is_empty() {
                    item.gpu_kind = rvisor_protocol::GpuKind::new(kind).unwrap();
                }
                if bare {
                    let SpawnSource::ColdBoot { spec } = item.source else {
                        unreachable!()
                    };
                    item.source = SpawnSource::Bare { spec };
                    item.runtime = rvisor_protocol::JobRuntime::Bare;
                }
                send_worker_msg(
                    &mut cp,
                    &WorkerMessage::SpawnBatch(SpawnBatch {
                        leader_term: LeaderTerm(1),
                        lease_term: LeaseTerm(1),
                        items: vec![item],
                    }),
                    seq,
                );
                let (_, reply) = recv_worker_msg(&mut cp);
                assert!(
                    matches!(reply, WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(reason)),
                    "{reply:?}"
                );
            }
            scrub_adapter.scrub_slot(&whole_slot).unwrap();
        }
        let mut item = make_spawn_item(job_id, 99, 1);
        if case == BrokerJob::Mixed {
            item.gpu_kind = rvisor_protocol::GpuKind::new("a100").unwrap();
        }
        item.gpu_count = u16::from(requests_gpu);
        send_worker_msg(
            &mut cp,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![item],
            }),
            10,
        );

        let (_, admit) = recv_worker_msg(&mut cp);
        assert!(matches!(
            admit,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));

        let outcome = wait_for_ready_or_fail(&mut cp, job_id);
        if matches!(
            case,
            BrokerJob::ReplaceUuid | BrokerJob::RemoveNvidiaOnRetry
        ) {
            let difference = if case == BrokerJob::ReplaceUuid {
                "GPU-bbbbbbbb"
            } else {
                "backend is absent"
            };
            assert!(
                matches!(&outcome, ReadyOutcome::Failed { message, .. } if message.contains(&whole_slot.uuid.to_string()) && message.contains(difference)),
                "{outcome:?}"
            );
            assert!(wait_until(Duration::from_secs(3), || scrub_adapter
                .slot_state(&whole_slot)
                .unwrap()
                .is_dirty()));
            assert_eq!(
                fs::read_to_string(&broker_log)
                    .unwrap_or_default()
                    .lines()
                    .count(),
                usize::from(case == BrokerJob::RemoveNvidiaOnRetry)
            );
            return;
        }
        assert!(
            matches!(outcome, ReadyOutcome::Ready { .. }),
            "expected Ready after broker restart + retry, got {outcome:?}"
        );

        let exit_rec = wait_for_exit_report(&mut cp, job_id);
        assert_eq!(exit_rec.reason, ExitReason::Exited);
        assert_eq!(exit_rec.exit_code, 0);

        if !requests_gpu {
            drop(cp);
            worker_handle.join().unwrap().unwrap();
            assert!(scrub_adapter.slot_state(&whole_slot).unwrap().is_clean());
            assert!(!broker_log.exists(), "CPU job started a broker");
            let args = fs::read_to_string(warden_args_log).unwrap();
            assert!(args.contains("--control-socket"), "{args}");
            assert!(
                !args.contains("--gpu-") && !args.contains("--nvidia-"),
                "{args}"
            );
            return;
        }

        // Wait for cleanup hook to finish broker teardown + slot dirty mark.
        assert!(
            wait_until(Duration::from_secs(3), || {
                scrub_adapter.slot_state(&whole_slot).unwrap().is_dirty()
                    && cgroup_factory
                        .ops()
                        .iter()
                        .filter(|op| matches!(op, MockCgroupOp::Remove(_)))
                        .count()
                        >= 2
            }),
            "timed out waiting for GPU slot cleanup & broker teardown; slot={:?} ops={:?}",
            scrub_adapter.slot_state(&whole_slot),
            cgroup_factory.ops()
        );

        drop(cp);
        worker_handle
            .join()
            .expect("worker thread")
            .expect("worker exit");

        // 1. Verify broker was spawned TWICE (initial spawn + restart_for_job before warden retry)
        //    with distinct PIDs.
        let broker_lines: Vec<String> = fs::read_to_string(&broker_log)
            .expect("read broker log")
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(
            broker_lines.len(),
            2,
            "expected 2 broker spawns (initial + restart before retry), got: {broker_lines:?}"
        );
        let pids: HashSet<&str> = broker_lines
            .iter()
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        assert_eq!(
            pids.len(),
            2,
            "restarted broker must have a fresh PID: {broker_lines:?}"
        );

        // 2. Verify cgroup ops show 2 creates and >= 2 kills & removes (restart + final cleanup).
        let ops = cgroup_factory.ops();
        let create_count = ops
            .iter()
            .filter(|op| matches!(op, MockCgroupOp::Create { .. }))
            .count();
        let kill_count = ops
            .iter()
            .filter(|op| matches!(op, MockCgroupOp::Kill(_)))
            .count();
        let remove_count = ops
            .iter()
            .filter(|op| matches!(op, MockCgroupOp::Remove(_)))
            .count();
        assert_eq!(create_count, 2, "expected 2 cgroup creates: {ops:?}");
        assert!(
            kill_count >= 2 && remove_count >= 2,
            "expected both initial and restarted brokers to be killed and removed: {ops:?}"
        );

        // 3. Verify warden was invoked with GPU flags (bypassing the idle pool!) on BOTH attempts.
        let warden_lines: Vec<String> = fs::read_to_string(&warden_args_log)
            .expect("read warden args log")
            .lines()
            .map(String::from)
            .collect();
        let gpu_warden_lines: Vec<&String> = warden_lines
            .iter()
            .filter(|l| l.contains("--gpu-broker"))
            .collect();
        assert_eq!(
            gpu_warden_lines.len(),
            2,
            "expected 2 GPU warden launches (attempt 1 fail + attempt 2 retry), got: {warden_lines:?}"
        );
        if case == BrokerJob::Mixed {
            assert!(scrub_adapter.slot_state(&first).unwrap().is_clean());
        }
        for line in &gpu_warden_lines {
            if case == BrokerJob::Mixed {
                assert!(
                    line.contains(&whole_slot.uuid.to_string())
                        && line.contains("model=NVIDIA A100"),
                    "{line}"
                );
                assert!(!line.contains(&first.uuid.to_string()), "{line}");
            }
            assert!(
                line.contains("--nvidia-driver 580.196.11"),
                "missing driver: {line}"
            );
            assert!(
                line.contains("--nvidia-gpu "),
                "missing --nvidia-gpu: {line}"
            );
            assert!(
                line.contains(&format!("--nvidia-driver-layer {}", driver_layer.display())),
                "missing --nvidia-driver-layer: {line}"
            );
        }

        // 4. After job exit and cleanup hook, the slot is marked Dirty awaiting scrub;
        //    scrubbing transitions it cleanly back to Clean.
        assert!(scrub_adapter.slot_state(&whole_slot).unwrap().is_dirty());
        let after_scrub = scrub_adapter.scrub_slot(&whole_slot).expect("scrub slot");
        assert!(after_scrub.is_clean());
    });
}

/// A worker over the fake inventory under `root/sysfs` that scrubs with `command`.
#[cfg(target_os = "linux")]
fn scrub_worker_config(root: &Path, addr: &str, command: &Path, timeout_ms: &str) -> WorkerConfig {
    fs::create_dir_all(root.join("cg")).unwrap();
    let (uid, gid) = non_root_uid_gid();
    let mut broker = GpuBrokerConfig::new(
        root.join("cg"),
        root.join("brokers"),
        root.join("unused"),
        uid,
        gid,
    );
    broker.sysfs_root = root.join("sysfs");
    let rvisor_worker::CliAction::RunWorker(mut cfg) = rvisor_worker::parse_args(
        "rvisor-worker",
        [
            "--control-plane",
            addr,
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            root.join("blobs").to_str().unwrap(),
            "--journal-dir",
            root.join("journal").to_str().unwrap(),
            "--gpu-broker-cgroup-parent",
            root.join("cg").to_str().unwrap(),
            "--gpu-broker-uid",
            "1",
            "--gpu-broker-gid",
            "1",
            "--gpu-scrub-command",
            command.to_str().unwrap(),
            "--gpu-scrub-timeout-ms",
            timeout_ms,
        ],
    )
    .unwrap() else {
        panic!("worker config")
    };
    cfg.gpu_broker_manager = Some(Arc::new(GpuBrokerManager::new(broker)));
    cfg
}

#[cfg(target_os = "linux")]
fn run_scrub_worker(cfg: WorkerConfig) -> io::Result<()> {
    rvisor_worker::worker::run_with_worker_binary(cfg, env!("CARGO_BIN_EXE_rvisor-worker").into())
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_runs_again_at_every_worker_start() {
    check_scrub_restart("gpu_scrub_runs_again_at_every_worker_start", true);
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_restart_without_command_refuses_old_mark() {
    check_scrub_restart("gpu_scrub_restart_without_command_refuses_old_mark", false);
}

#[cfg(target_os = "linux")]
fn check_scrub_restart(test: &str, second_command: bool) {
    if run_in_isolated_process(test) {
        return;
    }
    let dir = TempDir::new("gpu-restart");
    let root = dir.path();
    let (card, _) = setup_synthetic_nvidia_sysfs(&root.join("sysfs"));
    fs::create_dir(root.join("blobs")).unwrap();
    let calls = root.join("calls");
    let command = write_executable_script(
        root,
        "scrub",
        &format!(
            "#!/bin/sh\necho \"$1\" >> \"{}\"\necho \"scrub: clean card=$1 stub\"\n",
            calls.display()
        ),
    );
    let scrubs = || {
        fs::read_to_string(&calls)
            .unwrap_or_default()
            .lines()
            .filter(|line| *line == card.uuid.to_string())
            .count()
    };
    // The first start must end with the card marked clean, or the second scrub shows nothing.
    let mark = root
        .join("journal/gpu-clean-marks")
        .join(card.stable_filename());
    for start in 1..=2 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let mut cfg = scrub_worker_config(root, &addr, &command, "10000");
        let enabled = start == 1 || second_command;
        if !enabled {
            cfg.gpu_scrub_command = None;
        }
        thread::scope(|scope| {
            let worker = scope.spawn(|| run_scrub_worker(cfg));
            let mut cp = accept_and_join(&listener);
            let scrubbed = if enabled {
                wait_until(Duration::from_secs(10), || {
                    scrubs() == start && mark.exists()
                })
            } else {
                assert_refused(&mut cp);
                scrubs() == 1 && !mark.exists()
            };
            drop(cp);
            worker.join().unwrap().unwrap();
            assert!(scrubbed, "start {start}: {} scrubs of the card", scrubs());
        });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_dirty_worker_refuses_at_admission() {
    for body in ["exit 9", "exec sleep 60"] {
        let dir = TempDir::new("gpu-refusal");
        let root = dir.path();
        setup_synthetic_nvidia_sysfs(&root.join("sysfs"));
        fs::create_dir(root.join("blobs")).unwrap();
        let command = write_executable_script(
            root,
            "scrub",
            &format!(
                "#!/bin/sh\necho $$ > \"{}\"\n{body}\n",
                root.join("pid").display()
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let cfg = scrub_worker_config(root, &addr, &command, "250");
        thread::scope(|scope| {
            let worker = scope.spawn(|| run_scrub_worker(cfg));
            let mut cp = accept_and_join(&listener);
            assert!(
                wait_until(Duration::from_secs(4), || {
                    fs::read_to_string(root.join("pid"))
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists())
                }),
                "scrub child must have been reaped"
            );
            let item = make_spawn_item(JobId::new(1, 1), 1, 1);
            send_worker_msg(
                &mut cp,
                &WorkerMessage::SpawnBatch(SpawnBatch {
                    leader_term: LeaderTerm(1),
                    lease_term: LeaseTerm(1),
                    items: vec![item],
                }),
                10,
            );
            let (_, reply) = recv_worker_msg(&mut cp);
            assert!(
                matches!(reply, WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(rvisor_protocol::RefusalReason::NoCapacity)),
                "{reply:?}"
            );
            drop(cp);
            worker.join().unwrap().unwrap();
        });
    }
}

#[test]
fn exposure_gpu_bytes_updates_tracker_and_triggers_reclaim_pass() {
    // Reclaimable worker with 10s notice, 2s reserve (8s budget), 100 bytes/s drain rate
    // -> max_exposure_bytes = 800, trigger threshold (70%) = 560 bytes.
    let cfg = ExposureConfig::from_worker_flags(true, 10_000, Some(2_000), Some(100));
    let mut tracker = ExposureTracker::new(cfg);
    let job = JobId::new(1, 99);
    tracker.register_job(job, 0, PreemptionOutcome::Move, Instant::now());
    tracker.set_job_extra_exposure(job, 200, 0);
    assert_eq!(tracker.total_exposure_bytes(), 200);
    assert!(!tracker.should_trigger_pass());

    // Add live tracked GPU VRAM exposure while preserving pending_upload_bytes (200).
    tracker.set_job_gpu_bytes(job, 500);
    assert_eq!(tracker.total_exposure_bytes(), 700);
    assert!(
        tracker.should_trigger_pass(),
        "gpu_bytes + pending_upload_bytes above pass trigger must trigger reclaim pass"
    );

    // Lowering gpu_bytes back below threshold clears trigger while preserving pending_upload_bytes.
    tracker.set_job_gpu_bytes(job, 100);
    assert_eq!(tracker.total_exposure_bytes(), 300);
    assert!(!tracker.should_trigger_pass());
}

#[cfg(target_os = "linux")]
struct ChildGuard(std::process::Child);

#[cfg(target_os = "linux")]
impl ChildGuard {
    fn reap(&mut self) -> std::process::ExitStatus {
        self.reap_until(Instant::now() + Duration::from_secs(4))
    }

    fn reap_until(&mut self, deadline: Instant) -> std::process::ExitStatus {
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "child did not exit");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        self.reap();
    }
}

#[cfg(target_os = "linux")]
fn send_gpu_spawn(cp: &mut TcpStream) {
    send_worker_msg(
        cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(JobId::new(3, 2), 1, 1)],
        }),
        10,
    );
}

#[cfg(target_os = "linux")]
fn assert_refused(cp: &mut TcpStream) {
    send_gpu_spawn(cp);
    let (_, reply) = recv_worker_msg(cp);
    assert!(
        matches!(reply, WorkerMessage::SpawnAdmitReply(ref r) if r.decision == AdmitDecision::Refused(rvisor_protocol::RefusalReason::NoCapacity)),
        "{reply:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_disconnect_while_reading_the_driver_report() {
    use rustix::fs::{CWD, Mode, OFlags, mkfifoat, open};

    let deadline = Instant::now() + Duration::from_secs(60);
    let dir = TempDir::new("gpu-report");
    let root = dir.path();
    let sysfs = root.join("sysfs");
    setup_synthetic_nvidia_sysfs(&sysfs);
    fs::create_dir(root.join("blobs")).unwrap();
    let version = sysfs.join("proc/driver/nvidia/version");
    let contents = fs::read(&version).unwrap();
    fs::remove_file(&version).unwrap();
    let fifo = || mkfifoat(CWD, &version, Mode::RUSR | Mode::WUSR).unwrap();
    let writer = || {
        loop {
            match open(&version, OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()) {
                Ok(fd) => return fs::File::from(fd),
                Err(rustix::io::Errno::NXIO) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("waiting for inventory reader: {e}"),
            }
        }
    };

    fifo();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut worker = spawn_scrub_worker(root, &listener);
    // Replace the FIFO before letting the startup inventory probe finish so the scrub thread's
    // driver report blocks on the second FIFO across join, spawn refusal, renewal, and disconnect.
    let mut startup = writer();
    fs::remove_file(&version).unwrap();
    fifo();
    startup.write_all(&contents).unwrap();
    drop(startup);
    let mut cp = accept_and_join_until(&listener, deadline, 70_000);
    let report = writer();

    send_gpu_spawn(&mut cp);
    let (mut refused, mut renewed) = (false, false);
    while !refused || !renewed {
        cp.set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
            .unwrap();
        match recv_worker_msg(&mut cp).1 {
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(
                    r.decision,
                    AdmitDecision::Refused(rvisor_protocol::RefusalReason::NoCapacity)
                );
                refused = true;
            }
            WorkerMessage::LeaseRenewRequest(_) => renewed = true,
            WorkerMessage::TelemetryBatch(_) => {}
            other => panic!("unexpected worker frame {other:?}"),
        }
    }
    drop(cp);
    assert!(worker.reap_until(deadline).success());
    drop(report);
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_pre_spawn_record_holds_after_parent_changes() {
    let dir = TempDir::new("gpu-pending");
    let root = dir.path();
    let (card, _) = setup_synthetic_nvidia_sysfs(&root.join("sysfs"));
    fs::create_dir(root.join("blobs")).unwrap();
    write_executable_script(root, "scrub", "#!/bin/sh\necho \"scrub: clean card=$1\"\n");
    let job = JobId::new(1, 17);
    let old = root.join("old/gpuio-1-17");
    fs::create_dir_all(&old).unwrap();
    let mut stand_in = ChildGuard(
        Command::new("sleep")
            .arg("120")
            .current_dir(&old)
            .spawn()
            .unwrap(),
    );
    fs::write(old.join("cgroup.procs"), stand_in.0.id().to_string()).unwrap();
    fs::write(old.join("cgroup.kill"), "").unwrap();
    let (uid, gid) = non_root_uid_gid();
    let mut cfg = GpuBrokerConfig::new(
        root.join("old"),
        root.join("brokers"),
        "/bin/false",
        uid,
        gid,
    );
    cfg.sysfs_root = root.join("sysfs");
    let manager = GpuBrokerManager::with_cgroup_factory(
        cfg,
        Arc::new(MockCgroupFactory {
            crash_before_spawn: true,
            ..Default::default()
        }),
    );
    let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        manager.prepare_and_spawn(job, &[card])
    }));
    assert!(crash.is_err());
    let pending = manager.load_record(job).unwrap().expect("pre-spawn record");
    assert_eq!(pending.pid, None);
    assert_eq!(pending.cgroup_path, old);
    drop(manager);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut worker = spawn_scrub_worker(root, &listener);
    let mut cp = accept_and_join(&listener);
    assert_refused(&mut cp);
    drop(cp);
    assert!(worker.reap().success());
    assert_eq!(fs::read_to_string(old.join("cgroup.kill")).unwrap(), "1");
    assert!(stand_in.0.try_wait().unwrap().is_none());
    assert!(root.join("brokers/broker-1-17.state").is_file());
    assert!(
        !root
            .join("journal/gpu-clean-marks")
            .join(card.stable_filename())
            .exists()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_failed_orphan_teardown_holds_two_restarts() {
    let dir = TempDir::new("gpu-orphan");
    let root = dir.path();
    setup_synthetic_nvidia_sysfs(&root.join("sysfs"));
    fs::create_dir(root.join("blobs")).unwrap();
    write_executable_script(
        root,
        "scrub",
        &format!("#!/bin/sh\ntouch '{}'\n", root.join("ran").display()),
    );
    let mut broker = ChildGuard(Command::new("sleep").arg("120").spawn().unwrap());
    let job = JobId::new(1, 17);
    let cgroup = root.join("cg/gpuio-1-17");
    fs::create_dir_all(&cgroup).unwrap();
    // On a normal filesystem this file prevents rmdir. The stand-in keeps its access.
    fs::write(cgroup.join("cgroup.kill"), "").unwrap();
    let record = root.join("brokers/broker-1-17.state");
    let socket = root.join("brokers/gpuio-1-17.sock");
    write_file(
        &record,
        &format!(
            "rvisor-gpu-broker-v1\njob_id={job}\npid={}\ncgroup_path={}\nsocket_path={}\n",
            broker.0.id(),
            cgroup.display(),
            socket.display()
        ),
    );
    for _ in 0..2 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut worker = spawn_scrub_worker(root, &listener);
        let mut cp = accept_and_join(&listener);
        assert_refused(&mut cp);
        drop(cp);
        assert!(worker.reap().success());
        assert_eq!(fs::read_to_string(cgroup.join("cgroup.kill")).unwrap(), "1");
        assert!(record.is_file(), "failed teardown lost its record");
        assert!(broker.0.try_wait().unwrap().is_none());
        assert!(!root.join("ran").exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_unreadable_inventory_has_no_capacity_without_command() {
    let dir = TempDir::new("gpu-unknown");
    let root = dir.path();
    let sysfs = root.join("sysfs");
    let (slot, _) = setup_synthetic_nvidia_sysfs(&sysfs);
    fs::remove_dir_all(sysfs.join("proc/driver/nvidia/gpus/0000:02:00.0")).unwrap();
    let info = sysfs.join("proc/driver/nvidia/gpus/0000:01:00.0/information");
    let text = fs::read_to_string(&info)
        .unwrap()
        .replace(&slot.uuid.to_string(), "unreadable");
    fs::write(info, text).unwrap();
    fs::create_dir(root.join("blobs")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut cfg = scrub_worker_config(
        root,
        &listener.local_addr().unwrap().to_string(),
        Path::new("unused"),
        "10000",
    );
    cfg.gpu_scrub_command = None;
    thread::scope(|scope| {
        let worker = scope.spawn(|| run_scrub_worker(cfg).unwrap());
        let mut cp = accept_and_join(&listener);
        assert_refused(&mut cp);
        drop(cp);
        worker.join().unwrap();
    });
}

/// Run the worker in a child so the test can kill it through its own handle.
#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_worker_child() {
    let Some(root) = std::env::var_os("SCRUB_TEST_WORKER_ROOT") else {
        return;
    };
    let root = Path::new(&root);
    let cfg = scrub_worker_config(
        root,
        &std::env::var("SCRUB_TEST_ADDR").unwrap(),
        &root.join("scrub"),
        "60000",
    );
    run_scrub_worker(cfg).unwrap();
}

#[cfg(target_os = "linux")]
fn spawn_scrub_worker(root: &Path, listener: &TcpListener) -> ChildGuard {
    ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "gpu_scrub_worker_child", "--nocapture"])
            .env("SCRUB_TEST_WORKER_ROOT", root)
            .env(
                "SCRUB_TEST_ADDR",
                listener.local_addr().unwrap().to_string(),
            )
            .spawn()
            .unwrap(),
    )
}

#[cfg(target_os = "linux")]
fn run_in_isolated_process(test: &str) -> bool {
    if std::env::var_os("SCRUB_TEST_ISOLATED").is_none() {
        let mut helper = ChildGuard(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env("SCRUB_TEST_ISOLATED", "1")
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = helper.0.try_wait().unwrap() {
                assert!(status.success());
                return true;
            }
            assert!(Instant::now() < deadline, "isolated test did not exit");
            thread::sleep(Duration::from_millis(10));
        }
    }

    false
}

#[cfg(target_os = "linux")]
fn check_scrub_lifetime(test: &str, kill_worker: bool) {
    use rustix::process::{Pid, Signal, WaitOptions, kill_process, set_child_subreaper, waitpid};
    if run_in_isolated_process(test) {
        return;
    }

    set_child_subreaper(Some(Pid::INIT)).unwrap();
    struct Adopted(Pid);
    impl Drop for Adopted {
        fn drop(&mut self) {
            if let Ok(None) = waitpid(Some(self.0), WaitOptions::NOHANG) {
                let _ = kill_process(self.0, Signal::KILL);
                assert!(wait_until(Duration::from_secs(4), || waitpid(
                    Some(self.0),
                    WaitOptions::NOHANG
                )
                .unwrap()
                .is_some()));
            }
        }
    }

    let dir = TempDir::new("gpu-lifetime");
    let root = dir.path();
    let (card, _) = setup_synthetic_nvidia_sysfs(&root.join("sysfs"));
    fs::create_dir(root.join("blobs")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let body = if kill_worker {
        "echo $$ > pid; exec sleep 60"
    } else {
        "exec 3>held; flock -x 3 || exit 1; sleep 60 & echo $! > pid; echo \"scrub: clean card=$1 stub\"; exit 0"
    };
    write_executable_script(
        root,
        "scrub",
        &format!("#!/bin/sh\ncd '{}' || exit 1\n{body}\n", root.display()),
    );
    let mut worker = spawn_scrub_worker(root, &listener);
    let cp = accept_and_join(&listener);
    let pid = || {
        fs::read_to_string(root.join("pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
            .and_then(Pid::from_raw)
    };
    assert!(wait_until(Duration::from_secs(4), || pid().is_some()));
    let adopted = Adopted(pid().unwrap());
    if kill_worker {
        worker.0.kill().unwrap();
        worker.reap();
    } else {
        let mark = root
            .join("journal/gpu-clean-marks")
            .join(card.stable_filename());
        assert!(wait_until(Duration::from_secs(4), || mark.exists()));
        let held = fs::File::open(root.join("held")).unwrap();
        held.try_lock()
            .expect("slot marked clean with descendant holding file");
    }
    assert!(
        wait_until(Duration::from_secs(4), || waitpid(
            Some(adopted.0),
            WaitOptions::NOHANG
        )
        .is_ok_and(|status| status.is_some())),
        "scrub process survived"
    );
    drop(cp);
    if !kill_worker {
        assert!(worker.reap().success());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_worker_death_kills_command() {
    check_scrub_lifetime("gpu_scrub_worker_death_kills_command", true);
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_clean_exit_kills_descendant_before_mark() {
    check_scrub_lifetime("gpu_scrub_clean_exit_kills_descendant_before_mark", false);
}
