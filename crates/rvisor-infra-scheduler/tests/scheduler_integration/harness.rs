use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, thread};

use rvisor_infra_scheduler::SchedulerServer;
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, FrameHeader, HashAlgorithm,
    HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobTier, JoinRequest, JoinResponse,
    PreemptionOutcome, RECORD_VERSION, RequestId, WorkerMessage,
};

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_000, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn send_frame(stream: &mut TcpStream, msg: &WorkerMessage, correlation_id: u64) {
    stream
        .write_all(&msg.encode_frame(correlation_id).expect("encode frame"))
        .expect("write frame");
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
    WorkerMessage::decode_frame(&full).expect("decode WorkerMessage")
}

pub(crate) fn read_frame(stream: &mut TcpStream) -> WorkerMessage {
    read_frame_with_hdr(stream).1
}

pub(crate) fn try_read_frame(stream: &mut TcpStream, timeout: Duration) -> Option<WorkerMessage> {
    let prev = stream.read_timeout().ok().flatten();
    stream.set_read_timeout(Some(timeout)).unwrap();
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let res = match stream.read_exact(&mut hdr_buf) {
        Ok(()) => {
            let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
            let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
            full.extend_from_slice(&hdr_buf);
            let mut payload = vec![0u8; hdr.payload_len as usize];
            stream.read_exact(&mut payload).expect("read payload");
            full.extend_from_slice(&payload);
            let (_, msg) = WorkerMessage::decode_frame(&full).expect("decode WorkerMessage");
            Some(msg)
        }
        Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => None,
        Err(err) => panic!("unexpected read error: {err}"),
    };
    let _ = stream.set_read_timeout(prev);
    res
}

pub(crate) fn wait_for_worker_count(sched: &SchedulerServer, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if sched.worker_count() == expected {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        sched.worker_count(),
        expected,
        "worker_count did not reach {expected} within {timeout:?}"
    );
}

pub(crate) fn default_probe(arch: HostArch, reclaimable: bool) -> HostProbe {
    HostProbe {
        arch,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: 8192,
        total_cpu_millis: 4000,
        has_kvm: false,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 30_000 } else { 0 },
        gpu_count: 0,
        kernel_major: 6,
        kernel_minor: 12,
        page_size_bytes: 4096,
        user_va_bits: match arch {
            HostArch::Arm64 => 48,
            HostArch::X86_64 => 47,
        },
        warden_build_digest: [0x22; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

pub(crate) fn join_worker(
    sched_addr: SocketAddr,
    identity: &str,
    probe: HostProbe,
) -> (TcpStream, JoinResponse) {
    let mut stream = TcpStream::connect(sched_addr).expect("connect to scheduler");
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();

    send_frame(
        &mut stream,
        &WorkerMessage::JoinRequest(JoinRequest {
            min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            identity: identity.into(),
            listen_addr: "127.0.0.1:0".into(),
            tunnel_addr: String::new(),
            probe,
        }),
        1,
    );
    match read_frame(&mut stream) {
        WorkerMessage::JoinResponse(resp) => (stream, resp),
        other => panic!("expected JoinResponse for {identity}, got {other:?}"),
    }
}

pub(crate) fn make_create(
    req_id: RequestId,
    tier: JobTier,
    deadline_unix_ms: u64,
) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Warden,
        shape_class: 1,
        tenant_id: 7,
        request_id: req_id,
        manifest_digest: [0u8; 32],
        spec_digest: [0xCD; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms,
        flags: CreateFlags::new(CreateMode::Create, tier, PreemptionOutcome::Move, false),
        policy_id: 1,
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

pub(crate) fn make_image_build_create(
    req_id: RequestId,
    deadline_unix_ms: u64,
) -> JobCreateRequest {
    let mut req = make_create(req_id, JobTier::OnDemand, deadline_unix_ms);
    req.kind = JobKind::ImageBuild;
    req.spec_digest = [0x42; 32];
    req.manifest_digest = [0u8; 32];
    req
}

pub(crate) fn wait_for_socket_eof(stream: &mut TcpStream, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 256];
    loop {
        let now = Instant::now();
        assert!(
            now < deadline,
            "timed out waiting for scheduler to close lapsed worker socket"
        );
        stream
            .set_read_timeout(Some(deadline.saturating_duration_since(now)))
            .unwrap();
        match stream.read(&mut buf) {
            Ok(0) => return,
            Ok(_) => continue,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::Interrupted) => {
                continue;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                return;
            }
            Err(e) => panic!("unexpected read error waiting for EOF: {e}"),
        }
    }
}
