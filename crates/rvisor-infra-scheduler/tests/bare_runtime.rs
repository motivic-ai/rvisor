#![forbid(unsafe_code)]

//! Placement of `bare` jobs: the tier decides reclaimability as for any job, and the worker is
//! told the runtime through `SpawnSource::Bare`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_scheduler::{
    BatchPlacementRequest, SchedulerConfig, SchedulerServer, build_spawn_item,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, FrameHeader,
    HashAlgorithm, HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier,
    JoinRequest, PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome, RECORD_VERSION, SpawnSource,
    WorkerId, WorkerMessage,
};

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn read_frame(stream: &mut TcpStream) -> WorkerMessage {
    read_versioned_frame(stream).1
}

fn read_versioned_frame(stream: &mut TcpStream) -> (u16, WorkerMessage) {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr).expect("read header");
    let len = FrameHeader::decode(&hdr).unwrap().payload_len as usize;
    let mut frame = hdr.to_vec();
    frame.resize(FrameHeader::WIRE_LEN + len, 0);
    stream
        .read_exact(&mut frame[FrameHeader::WIRE_LEN..])
        .expect("read payload");
    let (header, msg) = WorkerMessage::decode_frame(&frame).unwrap();
    (header.version, msg)
}

fn join(addr: SocketAddr, identity: &str, reclaimable: bool) -> (TcpStream, WorkerId) {
    join_at(addr, identity, reclaimable, PROTOCOL_VERSION)
}

fn join_at(
    addr: SocketAddr,
    identity: &str,
    reclaimable: bool,
    max_protocol_version: u16,
) -> (TcpStream, WorkerId) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let probe = HostProbe {
        arch: HostArch::X86_64,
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
        user_va_bits: 47,
        warden_build_digest: [0x22; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    };
    let join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        max_protocol_version,
        identity: identity.into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe,
    });
    stream.write_all(&join.encode_frame(1).unwrap()).unwrap();
    match read_frame(&mut stream) {
        WorkerMessage::JoinResponse(resp) => {
            assert_eq!(resp.negotiated_protocol_version, max_protocol_version);
            (stream, resp.worker_id)
        }
        other => panic!("expected JoinResponse, got {other:?}"),
    }
}

fn wait_for_workers(sched: &SchedulerServer, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while sched.worker_count() != n {
        assert!(Instant::now() < deadline, "workers did not join");
        thread::sleep(Duration::from_millis(5));
    }
}

fn bare_create(seq: u8, tier: JobTier) -> JobCreateRequest {
    create(JobRuntime::Bare, seq, tier)
}

fn create(runtime: JobRuntime, seq: u8, tier: JobTier) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime,
        shape_class: 1,
        tenant_id: 0,
        request_id: [seq; 16],
        manifest_digest: [0; 32],
        spec_digest: [0xBA; 32],
        cpu_millis: 500,
        memory_mib: 256,
        deadline_unix_ms: now_unix_ms() + 60_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            tier,
            PreemptionOutcome::Terminate,
            false,
        ),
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

fn place(sched: &SchedulerServer, seq: u8, tier: JobTier) -> Option<WorkerId> {
    let req =
        BatchPlacementRequest::new(JobId::new(0, 1000 + u64::from(seq)), bare_create(seq, tier));
    sched.place_batch(&[req]).decisions[0].worker_id
}

#[test]
fn bare_jobs_follow_their_tier_and_reach_the_worker_as_bare() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let (_spot_stream, spot_worker) = join(sched.local_addr(), "spot-1", true);
    wait_for_workers(&sched, 1);

    // Only reclaimable capacity: an on-demand bare job has nowhere to go, a spot one does.
    for seq in 0..16 {
        assert_eq!(place(&sched, seq, JobTier::OnDemand), None);
        assert_eq!(place(&sched, seq, JobTier::Spot), Some(spot_worker));
    }

    let (mut od_stream, od_worker) = join(sched.local_addr(), "on-demand-1", false);
    wait_for_workers(&sched, 2);
    for seq in 0..16 {
        assert_eq!(place(&sched, seq, JobTier::OnDemand), Some(od_worker));
    }

    // The spawn the scheduler pushes names the runtime, so the worker starts no warden.
    let spec = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0xBA; 32],
    );
    let item = build_spawn_item(
        JobId::new(0, 1),
        &bare_create(1, JobTier::OnDemand),
        Attempt(1),
        PlacementEpoch(1),
    )
    .unwrap();
    assert_eq!(item.source, SpawnSource::Bare { spec });
    assert_eq!(item.runtime, JobRuntime::Bare);

    let log = sched.shared_log().expect("embedded log").clone();
    let job = log
        .append_create(None, bare_create(0xEE, JobTier::OnDemand), now_unix_ms())
        .expect("append bare create")
        .job_id;
    match read_frame(&mut od_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            assert_eq!(batch.items[0].job_id, job);
            assert_eq!(batch.items[0].source, SpawnSource::Bare { spec });
        }
        other => panic!("expected SpawnBatch on the on-demand worker, got {other:?}"),
    }
}

/// A worker advertising a protocol version below `PROTOCOL_VERSION` (5) is refused at join,
/// and a bare job waits until a v5 worker joins and receives it at version 5.
#[test]
fn an_older_worker_cannot_join_and_a_v5_worker_receives_bare_jobs() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");

    // A peer advertising max_protocol_version < PROTOCOL_VERSION (5) cannot negotiate a session
    // and its connection is closed without registering a worker.
    let mut old_stream = TcpStream::connect(sched.local_addr()).unwrap();
    old_stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let old_join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: 1,
        max_protocol_version: PROTOCOL_VERSION - 1,
        identity: "old-1".into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 8192,
            total_cpu_millis: 4000,
            has_kvm: false,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 12,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x22; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
    });
    old_stream
        .write_all(&old_join.encode_frame(1).unwrap())
        .unwrap();
    let mut byte = [0u8; 1];
    assert_eq!(
        old_stream.read(&mut byte).unwrap_or(0),
        0,
        "worker advertising protocol < 5 must be refused at join"
    );
    assert_eq!(sched.worker_count(), 0);

    let log = sched.shared_log().expect("embedded log").clone();
    let bare = log
        .append_create(None, bare_create(0xB1, JobTier::OnDemand), now_unix_ms())
        .expect("append bare create")
        .job_id;
    let sandbox = log
        .append_create(
            None,
            create(JobRuntime::Warden, 0xB2, JobTier::OnDemand),
            now_unix_ms(),
        )
        .expect("append sandbox create")
        .job_id;

    let (mut new_stream, _) = join(sched.local_addr(), "new-1", false);
    wait_for_workers(&sched, 1);

    let mut seen_bare = false;
    let mut seen_sandbox = false;
    while !seen_bare || !seen_sandbox {
        let (version, msg) = read_versioned_frame(&mut new_stream);
        assert_eq!(version, PROTOCOL_VERSION);
        if let WorkerMessage::SpawnBatch(batch) = msg {
            for item in batch.items {
                if item.job_id == bare {
                    assert!(matches!(item.source, SpawnSource::Bare { .. }));
                    seen_bare = true;
                } else if item.job_id == sandbox {
                    seen_sandbox = true;
                }
            }
        }
    }
}
