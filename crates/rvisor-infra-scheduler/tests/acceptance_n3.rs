#![forbid(unsafe_code)]

//! Black-box acceptance tests for Package N3 (`rvisor-infra-scheduler`).
//!
//! Launches `rvisor-infra-scheduler` on an ephemeral port (`127.0.0.1:0`) and
//! connects mock workers speaking `rvisor_protocol::WorkerMessage`.
//! Do not weaken these tests; remove `#[ignore]` once passing.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::{JobState, LogClient};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, ExitReason,
    ExitRecord, ExitReport, FrameHeader, HashAlgorithm, HostArch, HostProbe, JobCreateRequest,
    JobId, JobKind, JobTier, JoinRequest, JoinResponse, PreemptionOutcome, RECORD_VERSION,
    ReadyOutcome, RefusalReason, RequestId, SpawnAdmitReply, SpawnReadyEvent, SpawnSource,
    WorkerMessage,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-scheduler");
        Self(Some(child))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path)
            && let Ok(addr) = content.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "rvisor-infra-scheduler did not write bound address to {} within {:?}",
        path.display(),
        timeout
    );
}

fn read_worker_frame(stream: &mut TcpStream) -> WorkerMessage {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    full.extend_from_slice(&payload);
    let (_, msg) = WorkerMessage::decode_frame(&full).expect("decode WorkerMessage");
    msg
}

fn try_read_worker_frame(stream: &mut TcpStream, timeout: Duration) -> Option<WorkerMessage> {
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
        Err(err) => panic!("unexpected error reading worker frame: {err}"),
    };
    let _ = stream.set_read_timeout(prev);
    res
}

fn send_worker_frame(stream: &mut TcpStream, msg: &WorkerMessage, correlation_id: u64) {
    stream
        .write_all(&msg.encode_frame(correlation_id).expect("encode frame"))
        .expect("write worker frame");
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_000, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn make_create_request(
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
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 42,
        request_id: req_id,
        manifest_digest: [0u8; 32],
        spec_digest: [0xAB; 32],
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

fn join_mock_worker(
    sched_addr: SocketAddr,
    identity: &str,
    reclaimable: bool,
) -> (TcpStream, JoinResponse) {
    let mut stream = TcpStream::connect(sched_addr).expect("connect to scheduler");
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();

    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: identity.into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::Arm64,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 8192,
            total_cpu_millis: 4000,
            has_kvm: false,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable,
            reclaim_notice_ms: if reclaimable { 60_000 } else { 0 },
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 12,
            page_size_bytes: 4096,
            user_va_bits: 48,
            warden_build_digest: [0x22; 32],
            gpu_classes: Vec::new(),
        },
    });
    send_worker_frame(&mut stream, &join_req, 1);

    match read_worker_frame(&mut stream) {
        WorkerMessage::JoinResponse(resp) => (stream, resp),
        other => panic!("expected one-round-trip JoinResponse for {identity}, got {other:?}"),
    }
}

#[test]
fn n3_one_round_trip_join_and_worker_table_registration() {
    let tmp = TempDir::new("rvisor-n3");
    let state_dir = tmp.0.join("state");
    let addr_file = tmp.0.join("sched.addr");
    fs::create_dir_all(&state_dir).unwrap();

    let _sched = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--addr-file")
            .arg(&addr_file),
    );

    let sched_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));
    let mut stream = TcpStream::connect(sched_addr).expect("connect to scheduler");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();

    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: "mock-worker-1".into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::Arm64,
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
            user_va_bits: 48,
            warden_build_digest: [0x22; 32],
            gpu_classes: Vec::new(),
        },
    });
    stream
        .write_all(&join_req.encode_frame(1).unwrap())
        .expect("send JoinRequest");

    match read_worker_frame(&mut stream) {
        WorkerMessage::JoinResponse(resp) => {
            assert_ne!(resp.worker_id, 0, "worker_id must be assigned");
            assert_ne!(resp.lease_term.0, 0, "lease_term must be non-zero");
            assert!(
                resp.lease_duration_ms > 0,
                "monotonic lease duration required"
            );
            assert!(
                resp.fence_margin_ms < resp.lease_duration_ms,
                "fence margin must be strictly shorter than lease duration"
            );
        }
        other => panic!("expected one-round-trip JoinResponse, got {other:?}"),
    }
}

#[test]
fn n3_placement_refusal_retry_and_on_demand_tier_excludes_reclaimable_workers() {
    // Required black-box behaviour alongside one-round-trip join:
    // (1) Place a JobTier::OnDemand create when only a reclaimable worker is joined ->
    //     not placed on the reclaimable worker; place a JobTier::Spot create -> placed.
    // (2) When worker A answers SpawnAdmitReply::Refused(NoCapacity), scheduler
    //     re-places onto worker B (excluding worker A) and accepts Admitted + Ready.
    // (3) Duplicate ExitReport for the same JobId is acknowledged and recorded once.
    let tmp = TempDir::new("rvisor-n3-place");
    let state_dir = tmp.0.join("state");
    let addr_file = tmp.0.join("sched.addr");
    fs::create_dir_all(&state_dir).unwrap();

    let _sched = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--addr-file")
            .arg(&addr_file),
    );
    let sched_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));

    let mut log_client =
        LogClient::connect(sched_addr, Duration::from_secs(3)).expect("connect LogClient");

    // (1) Join ONLY a reclaimable worker first.
    let (mut reclaim_stream, reclaim_join) = join_mock_worker(sched_addr, "worker-reclaim", true);
    let reg_deadline = Instant::now() + Duration::from_secs(1);
    let mut registered = false;
    while Instant::now() < reg_deadline {
        let workers = log_client.list_workers().expect("list_workers");
        if workers
            .iter()
            .any(|w| w.worker_id == reclaim_join.worker_id && w.reclaimable)
        {
            registered = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        registered,
        "reclaimable worker must be registered immediately on join"
    );

    let now = now_unix_ms();
    let deadline = now + 120_000;

    // Submit an on-demand-tier job -> MUST NOT be placed on the reclaimable worker.
    let on_demand_req = make_create_request([0x01; 16], JobTier::OnDemand, deadline);
    let on_demand_create = log_client
        .append_create(None, on_demand_req, now)
        .expect("append_create on-demand rpc")
        .expect("append_create on-demand ok");
    let on_demand_job_id = on_demand_create.job_id;

    assert!(
        try_read_worker_frame(&mut reclaim_stream, Duration::from_millis(150)).is_none(),
        "JobTier::OnDemand create MUST NEVER be placed onto a reclaimable worker"
    );
    let on_demand_status = log_client
        .query_job(on_demand_job_id)
        .expect("query_job on-demand");
    assert_eq!(on_demand_status.state, JobState::Pending);
    assert!(on_demand_status.placement.is_none());

    // Submit a Spot-tier job -> MUST be placed onto the reclaimable worker immediately.
    let spot_req = make_create_request([0x02; 16], JobTier::Spot, deadline);
    let spot_create = log_client
        .append_create(None, spot_req, now)
        .expect("append_create spot rpc")
        .expect("append_create spot ok");
    let spot_job_id = spot_create.job_id;

    let spot_item = match read_worker_frame(&mut reclaim_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.lease_term, reclaim_join.lease_term);
            assert_eq!(batch.items.len(), 1);
            let item = batch.items[0];
            assert_eq!(item.job_id, spot_job_id);
            assert!(matches!(item.source, SpawnSource::ColdBoot { .. }));
            item
        }
        other => panic!("expected SpawnBatch on reclaimable worker for Spot job, got {other:?}"),
    };
    send_worker_frame(
        &mut reclaim_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: spot_item.request_id,
            job_id: spot_item.job_id,
            attempt: spot_item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        10,
    );
    send_worker_frame(
        &mut reclaim_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: spot_item.request_id,
            job_id: spot_item.job_id,
            attempt: spot_item.attempt,
            epoch: spot_item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/spot-ready.sock".into(),
            },
        }),
        11,
    );
    let spot_ready = log_client
        .wait_ready(spot_job_id, 3_000)
        .expect("wait_ready spot");
    assert!(spot_ready.ready);
    assert_eq!(spot_ready.state, JobState::Running);
    assert_eq!(spot_ready.control_endpoint, "unix:///tmp/spot-ready.sock");
    assert_eq!(
        spot_ready.placement.expect("spot placement").worker_id,
        reclaim_join.worker_id
    );

    // On-demand job is STILL pending until a non-reclaimable worker joins.
    assert_eq!(
        log_client
            .query_job(on_demand_job_id)
            .expect("query on-demand")
            .state,
        JobState::Pending
    );

    // Join non-reclaimable Worker A -> pending on-demand job must place onto it IMMEDIATELY!
    let join_start = Instant::now();
    let (mut worker_a_stream, worker_a_join) =
        join_mock_worker(sched_addr, "worker-steady-a", false);
    let on_demand_item = match read_worker_frame(&mut worker_a_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.lease_term, worker_a_join.lease_term);
            assert_eq!(batch.items.len(), 1);
            assert_eq!(batch.items[0].job_id, on_demand_job_id);
            batch.items[0]
        }
        other => panic!("expected immediate SpawnBatch on steady Worker A, got {other:?}"),
    };
    assert!(
        join_start.elapsed() < Duration::from_secs(1),
        "pending on-demand create must place immediately on worker join, took {:?}",
        join_start.elapsed()
    );
    send_worker_frame(
        &mut worker_a_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: on_demand_item.request_id,
            job_id: on_demand_item.job_id,
            attempt: on_demand_item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        20,
    );
    send_worker_frame(
        &mut worker_a_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: on_demand_item.request_id,
            job_id: on_demand_item.job_id,
            attempt: on_demand_item.attempt,
            epoch: on_demand_item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/on-demand-a.sock".into(),
            },
        }),
        21,
    );
    let on_demand_ready = log_client
        .wait_ready(on_demand_job_id, 3_000)
        .expect("wait_ready on-demand");
    assert!(on_demand_ready.ready);
    assert_eq!(
        on_demand_ready
            .placement
            .expect("on-demand placement")
            .worker_id,
        worker_a_join.worker_id
    );

    // Exit on_demand_job_id on Worker A so Worker A and Worker B start Part (2) with equal load.
    send_worker_frame(
        &mut worker_a_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: worker_a_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: on_demand_item.job_id,
                reason: ExitReason::Exited,
                worker_id: worker_a_join.worker_id,
                epoch: on_demand_item.epoch,
                attempt: on_demand_item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 100,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        22,
    );
    assert_eq!(
        read_worker_frame(&mut worker_a_stream),
        WorkerMessage::ExitAck {
            job_id: on_demand_item.job_id,
            attempt: on_demand_item.attempt,
            epoch: on_demand_item.epoch,
        }
    );

    // (2) Join non-reclaimable Worker B alongside Worker A.
    // Both have 0 active jobs; Worker A has lower worker_id so it is selected first.
    let (mut worker_b_stream, worker_b_join) =
        join_mock_worker(sched_addr, "worker-steady-b", false);
    assert!(worker_a_join.worker_id < worker_b_join.worker_id);

    let retry_req = make_create_request([0x03; 16], JobTier::OnDemand, deadline);
    let retry_job_id = log_client
        .append_create(None, retry_req, now)
        .expect("append_create retry rpc")
        .expect("append_create retry ok")
        .job_id;

    let first_attempt = match read_worker_frame(&mut worker_a_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            assert_eq!(batch.items[0].job_id, retry_job_id);
            batch.items[0]
        }
        other => panic!("expected first SpawnBatch on Worker A, got {other:?}"),
    };

    // Worker A refuses with NoCapacity.
    send_worker_frame(
        &mut worker_a_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: first_attempt.request_id,
            job_id: first_attempt.job_id,
            attempt: first_attempt.attempt,
            decision: AdmitDecision::Refused(RefusalReason::NoCapacity),
        }),
        30,
    );

    // Scheduler must immediately re-place onto Worker B (excluding Worker A) with strictly higher epoch.
    let second_attempt = match read_worker_frame(&mut worker_b_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.lease_term, worker_b_join.lease_term);
            assert_eq!(batch.items.len(), 1);
            let item = batch.items[0];
            assert_eq!(item.job_id, retry_job_id);
            assert!(
                item.epoch > first_attempt.epoch,
                "re-placement must strictly increment PlacementEpoch ({:?} > {:?})",
                item.epoch,
                first_attempt.epoch
            );
            assert!(
                item.attempt > first_attempt.attempt,
                "re-placement must increment Attempt ({:?} > {:?})",
                item.attempt,
                first_attempt.attempt
            );
            item
        }
        other => panic!("expected re-placed SpawnBatch on Worker B, got {other:?}"),
    };
    assert!(
        try_read_worker_frame(&mut worker_a_stream, Duration::from_millis(80)).is_none(),
        "refusing Worker A must be excluded from re-placement"
    );

    // Worker B admits and reports ready.
    send_worker_frame(
        &mut worker_b_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: second_attempt.request_id,
            job_id: second_attempt.job_id,
            attempt: second_attempt.attempt,
            decision: AdmitDecision::Admitted,
        }),
        40,
    );
    send_worker_frame(
        &mut worker_b_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: second_attempt.request_id,
            job_id: second_attempt.job_id,
            attempt: second_attempt.attempt,
            epoch: second_attempt.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/worker-b-ready.sock".into(),
            },
        }),
        41,
    );

    let retry_ready = log_client
        .wait_ready(retry_job_id, 3_000)
        .expect("wait_ready retry_job_id");
    assert!(retry_ready.ready);
    assert_eq!(retry_ready.state, JobState::Running);
    assert_eq!(
        retry_ready.control_endpoint,
        "unix:///tmp/worker-b-ready.sock"
    );
    let retry_placement = retry_ready.placement.expect("retry placement");
    assert_eq!(retry_placement.worker_id, worker_b_join.worker_id);
    assert_eq!(retry_placement.epoch, second_attempt.epoch);

    // (3) Duplicate ExitReport for the same (job_id, attempt, epoch):
    // BOTH frames must receive ExitAck, and LogClient::query_job must show exit_count == 1.
    let exit_msg = WorkerMessage::ExitReport(ExitReport {
        lease_term: worker_b_join.lease_term,
        record: ExitRecord {
            record_version: RECORD_VERSION,
            job_id: second_attempt.job_id,
            reason: ExitReason::Exited,
            worker_id: worker_b_join.worker_id,
            epoch: second_attempt.epoch,
            attempt: second_attempt.attempt,
            exit_code: 0,
            exited_at_unix_ms: now + 250,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        result: BlobId::ZERO,
    });
    let expected_ack = WorkerMessage::ExitAck {
        job_id: second_attempt.job_id,
        attempt: second_attempt.attempt,
        epoch: second_attempt.epoch,
    };

    send_worker_frame(&mut worker_b_stream, &exit_msg, 50);
    assert_eq!(
        read_worker_frame(&mut worker_b_stream),
        expected_ack,
        "first ExitReport must receive ExitAck"
    );

    send_worker_frame(&mut worker_b_stream, &exit_msg, 51);
    assert_eq!(
        read_worker_frame(&mut worker_b_stream),
        expected_ack,
        "duplicate ExitReport must also receive ExitAck"
    );

    let final_status = log_client
        .query_job(retry_job_id)
        .expect("query_job after duplicate exits");
    assert!(final_status.found);
    assert_eq!(final_status.state, JobState::Exited);
    assert_eq!(
        final_status.exit_count, 1,
        "duplicate ExitReport must be recorded exactly once"
    );
    let recorded_exit = final_status.exit.expect("recorded exit");
    assert_eq!(recorded_exit.worker_id, worker_b_join.worker_id);
    assert_eq!(recorded_exit.epoch, second_attempt.epoch);
    assert_eq!(recorded_exit.exit_code, 0);
}
