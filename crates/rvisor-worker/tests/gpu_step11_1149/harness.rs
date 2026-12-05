use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader, HashAlgorithm,
    HostProbe, JobId, JobLimits, JobRuntime, JoinResponse, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, RECORD_VERSION, ReadyOutcome, RuntimeControlMessage, SpawnItem, SpawnMode,
    SpawnSource, WorkerMessage,
};
use rvisor_warden_gpu::inventory::parse_gpu_uuid;
use rvisor_warden_gpu::scrub::GpuSlotKey;
use rvisor_worker::{DeviceCgroupFactory, DeviceCgroupHandle, DeviceRule, GpuBrokerManager};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        Self(dir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct BrokerCleanupGuard {
    manager: Arc<GpuBrokerManager>,
    jobs: Vec<JobId>,
}

impl BrokerCleanupGuard {
    pub(crate) fn new(manager: Arc<GpuBrokerManager>) -> Self {
        Self {
            manager,
            jobs: Vec::new(),
        }
    }

    pub(crate) fn track(&mut self, job_id: JobId) {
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

pub(crate) fn non_root_uid_gid() -> (u32, u32) {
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

pub(crate) fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, contents).expect("write file");
}

pub(crate) fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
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

pub(crate) fn setup_synthetic_nvidia_sysfs(root: &Path) -> (GpuSlotKey, GpuSlotKey) {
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
pub(crate) enum MockCgroupOp {
    Create { name: String },
    Confine(PathBuf),
    Adopt(PathBuf),
    Kill(PathBuf),
    Remove(PathBuf),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct MockCgroupFactory {
    pub(crate) crash_before_spawn: bool,
    pub(crate) ops: Arc<Mutex<Vec<MockCgroupOp>>>,
}

impl MockCgroupFactory {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn ops(&self) -> Vec<MockCgroupOp> {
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

pub(crate) fn send_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode worker msg");
    stream.write_all(&frame).expect("write worker frame");
    stream.flush().expect("flush");
}

pub(crate) fn recv_worker_msg(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read hdr");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode hdr");
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    let msg = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .expect("decode worker msg");
    (hdr, msg)
}

#[cfg(target_os = "linux")]
pub(crate) fn accept_and_join(listener: &TcpListener) -> TcpStream {
    accept_and_join_with_probe(listener).0
}

pub(crate) fn accept_and_join_with_probe(listener: &TcpListener) -> (TcpStream, HostProbe) {
    accept_and_join_until_with_probe(listener, Instant::now() + Duration::from_secs(10), 30_000)
}

#[cfg(target_os = "linux")]
pub(crate) fn accept_and_join_until(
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

pub(crate) fn make_spawn_item(job_id: JobId, tenant_id: u64, epoch: u64) -> SpawnItem {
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
        runtime: JobRuntime::Warden,
        limits: JobLimits {
            cpu_millis: 1500,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    }
}

pub(crate) fn wait_for_ready_or_fail(stream: &mut TcpStream, job_id: JobId) -> ReadyOutcome {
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

pub(crate) fn wait_for_exit_report(stream: &mut TcpStream, job_id: JobId) -> ExitRecord {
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

fn send_warden_msg(stream: &mut UnixStream, msg: &RuntimeControlMessage, corr: u64) {
    let frame = msg.encode_frame(corr).expect("encode warden msg");
    stream.write_all(&frame).expect("write warden frame");
    stream.flush().expect("flush warden");
}

fn recv_warden_msg(stream: &mut UnixStream) -> io::Result<(FrameHeader, RuntimeControlMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf)?;
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| io::Error::other(format!("{e:?}")))?;
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload)?;
    let msg = RuntimeControlMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|e| io::Error::other(format!("{e:?}")))?;
    Ok((hdr, msg))
}

pub(crate) fn wait_until<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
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
///   before `Ready` with `RuntimeControlMessage::Error`, attempt 2+ sends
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
        RuntimeControlMessage::StartColdBoot(s) => (s.job_id, s.worker_id, s.attempt, s.epoch),
        RuntimeControlMessage::StartFromManifest(s) => (s.job_id, s.worker_id, s.attempt, s.epoch),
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
            &RuntimeControlMessage::Error {
                code: 77,
                message: "simulated transient warden launch failure before Ready".into(),
            },
            1,
        );
        return;
    }

    send_warden_msg(&mut stream, &RuntimeControlMessage::Ready, 1);
    thread::sleep(Duration::from_millis(30));
    send_warden_msg(
        &mut stream,
        &RuntimeControlMessage::Exited(ExitRecord {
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
