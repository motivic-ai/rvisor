use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_scheduler::{SchedulerServer, WorkerRow};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, FrameHeader, HashAlgorithm,
    HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobTier, JoinRequest, JoinResponse,
    PreemptionOutcome, RECORD_VERSION, WorkerMessage,
};

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_000, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn make_request(
    seq: u64,
    tier: JobTier,
    cpu: u32,
    mem: u32,
    shape_class: u32,
) -> JobCreateRequest {
    let mut req_id = [0u8; 16];
    req_id[0..8].copy_from_slice(&seq.to_le_bytes());
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Warden,
        shape_class,
        tenant_id: 7,
        request_id: req_id,
        manifest_digest: [0u8; 32],
        spec_digest: [0x5A; 32],
        cpu_millis: cpu,
        memory_mib: mem,
        deadline_unix_ms: now_unix_ms() + 120_000,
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn make_worker_row(
    worker_id: u64,
    shape_class: u32,
    region_id: u16,
    az_id: u32,
    vpc_id: u32,
    reclaimable: bool,
    free_cpu: u32,
    free_mem: u32,
) -> WorkerRow {
    WorkerRow {
        worker_id,
        lease_term: 1,
        last_telemetry_ms: 100,
        shape_class,
        az_id,
        vpc_id,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        free_cpu_millis: free_cpu,
        free_memory_mib: free_mem,
        total_cpu_millis: 4000,
        total_memory_mib: 8192,
        active_jobs: 0,
        region_id,
        reclaimable: u8::from(reclaimable),
        draining: 0,
    }
}

pub(crate) fn send_frame(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    stream
        .write_all(&msg.encode_frame(corr).expect("encode frame"))
        .expect("write frame");
}

pub(crate) fn read_frame(stream: &mut TcpStream) -> WorkerMessage {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read hdr");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode hdr");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    full.extend_from_slice(&payload);
    WorkerMessage::decode_frame(&full)
        .expect("decode WorkerMessage")
        .1
}

pub(crate) fn join_mock_worker(
    sched_addr: SocketAddr,
    identity: &str,
    reclaimable: bool,
    total_cpu: u32,
    total_mem: u32,
) -> (TcpStream, JoinResponse) {
    let mut stream = TcpStream::connect(sched_addr).expect("connect scheduler");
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
            probe: HostProbe {
                arch: HostArch::X86_64,
                cpu_feature_fingerprint: [0x11; 32],
                total_memory_mib: total_mem,
                total_cpu_millis: total_cpu,
                has_kvm: true,
                vivid: false,
                vivid_partial_restore: false,
                reclaimable,
                reclaim_notice_ms: if reclaimable { 60_000 } else { 0 },
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 18,
                page_size_bytes: 4096,
                user_va_bits: 47,
                warden_build_digest: [0x22; 32],
                gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
                gpu_classes: Vec::new(),
                vivid_machine_view_digest: [0; 32],
                vivid_cpu_tags: Vec::new(),
            },
        }),
        1,
    );
    match read_frame(&mut stream) {
        WorkerMessage::JoinResponse(resp) => (stream, resp),
        other => panic!("expected JoinResponse, got {other:?}"),
    }
}

pub(crate) fn wait_for_workers(sched: &SchedulerServer, expected: usize) {
    let dl = Instant::now() + Duration::from_secs(2);
    while Instant::now() < dl {
        if sched.worker_count() == expected {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sched.worker_count(), expected);
}
