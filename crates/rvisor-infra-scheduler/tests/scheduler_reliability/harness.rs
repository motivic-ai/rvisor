use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, thread};

use rvisor_infra_log::{JobState, SharedShardLog};
use rvisor_infra_scheduler::SchedulerServer;
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, FrameHeader,
    HashAlgorithm, HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier,
    JoinRequest, JoinResponse, PROTOCOL_VERSION, PreemptionOutcome, RECORD_VERSION, WorkerMessage,
};

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TempDir {
    pub(crate) path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        let id = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64
}

pub(crate) fn default_probe(cpu_millis: u32, mem_mib: u32) -> HostProbe {
    HostProbe {
        arch: HostArch::Arm64,
        total_cpu_millis: cpu_millis,
        total_memory_mib: mem_mib,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count: 0,
        has_kvm: false,
        vivid: false,
        vivid_partial_restore: false,
        kernel_major: 6,
        kernel_minor: 10,
        page_size_bytes: 4096,
        user_va_bits: 48,
        cpu_feature_fingerprint: [0x22; 32],
        warden_build_digest: [0x11; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

pub(crate) fn make_create(
    request_id: [u8; 16],
    cpu_millis: u32,
    memory_mib: u32,
) -> JobCreateRequest {
    let now = now_unix_ms();
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        shape_class: 1,
        tenant_id: 7,
        request_id,
        manifest_digest: [0u8; 32],
        spec_digest: [0x33; 32],
        cpu_millis,
        memory_mib,
        deadline_unix_ms: now + 60_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

pub(crate) fn send_frame(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let bytes = msg.encode_frame(corr).expect("encode");
    stream.write_all(&bytes).expect("write frame");
}

pub(crate) fn read_frame_with_hdr(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    full.extend_from_slice(&payload);
    WorkerMessage::decode_frame(&full).expect("decode payload")
}

pub(crate) fn read_frame(stream: &mut TcpStream) -> WorkerMessage {
    read_frame_with_hdr(stream).1
}

pub(crate) fn join_worker(
    addr: SocketAddr,
    identity: &str,
    probe: HostProbe,
) -> (TcpStream, JoinResponse) {
    let mut stream = TcpStream::connect(addr).expect("connect worker");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    let join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe,
    });
    send_frame(&mut stream, &join, 1);
    match read_frame(&mut stream) {
        WorkerMessage::JoinResponse(resp) => (stream, resp),
        other => panic!("expected JoinResponse, got {other:?}"),
    }
}

pub(crate) fn wait_for_worker_count(sched: &SchedulerServer, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if sched.worker_count() == expected {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "timed out waiting for worker_count == {expected}, got {}",
        sched.worker_count()
    );
}

pub(crate) fn wait_for_exited(
    shared_log: &SharedShardLog,
    job_id: JobId,
    timeout: Duration,
) -> ExitReason {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let q = shared_log.query_job(job_id);
        if q.state == JobState::Exited {
            assert_eq!(q.exit_count, 1, "expected exactly 1 exit: {q:?}");
            return q.exit.expect("exit record").reason;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for job {:?} to reach Exited; status={:?}",
        job_id,
        shared_log.query_job(job_id)
    );
}

pub(crate) fn wait_for_zero_reservations(sched: &SchedulerServer, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && sched.total_reservations() != 0 {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        sched.total_reservations(),
        0,
        "reservation must be freed once exit is recorded"
    );
}
