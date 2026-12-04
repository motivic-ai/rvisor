#![forbid(unsafe_code)]

//! Integration and regression tests for Package N3 (`rvisor-infra-scheduler`):
//! - Standalone `--log` remote log server mode and CLI flags
//! - Host capability filter guardrails (#18: 4 KiB pages, arm64 >= 48-bit VA, x86-64 >= 47-bit VA)
//! - Zero head-of-line blocking across concurrent admitted spawns
//! - Safe re-placement via `CancelRequest` (`Cancelled` vs `Running` vs monotonic lease expiry)
//! - `Refused` after `Admitted`/`Ready` ignored (no double placement)
//! - Cross-worker spoofed `ExitReport` rejected without terminating victim job
//! - Pre-handshake silent TCP / slowloris peers and prompt `SchedulerServer::shutdown()`
//! - Concurrent `cancel_placement` calls without `ReplySlot` clobbering
//! - Immediate `CreateMode::Resume` after exit without clobbering or capacity leaks
//! - `SpawnBatch` chunking (`<= MAX_SPAWN_BATCH_ITEMS`) and `StaleLeaderTerm` refresh without WAL spin
//! - Protocol negotiation rejection, same-identity re-join superseding, terminate after rejoin, and stale `ExitReport` ack

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::{JobState, LogClient, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{
    BatchPlacementRequest, CancelPlacementOutcome, MAX_SPAWN_BATCH_ITEMS, RefusalKind,
    SchedulerConfig, SchedulerServer, SpawnBuildError, UnsupportedJobKind, build_spawn_item,
};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, Attempt, BlobClass, BlobId, BlobTag, CancelResponse, CancelStatus,
    CreateFlags, CreateMode, DrainResponse, ExitReason, ExitRecord, ExitReport, FRAME_MAGIC,
    FrameHeader, HashAlgorithm, HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobTier,
    JoinRequest, JoinResponse, LeaderTerm, LeaseRenewRequest, LeaseRenewResponse, LeaseTerm,
    PlacementEpoch, PreemptionOutcome, RECORD_VERSION, ReadyOutcome, RefusalReason, RequestId,
    SpawnAdmitReply, SpawnMode, SpawnReadyEvent, SpawnSource, TerminateResponse, TerminateStatus,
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_000, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn send_frame(stream: &mut TcpStream, msg: &WorkerMessage, correlation_id: u64) {
    stream
        .write_all(&msg.encode_frame(correlation_id).expect("encode frame"))
        .expect("write frame");
}

fn read_frame_with_hdr(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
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

fn read_frame(stream: &mut TcpStream) -> WorkerMessage {
    read_frame_with_hdr(stream).1
}

fn try_read_frame(stream: &mut TcpStream, timeout: Duration) -> Option<WorkerMessage> {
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

fn wait_for_worker_count(sched: &SchedulerServer, expected: usize, timeout: Duration) {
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

fn default_probe(arch: HostArch, reclaimable: bool) -> HostProbe {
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
        gpu_classes: Vec::new(),
    }
}

fn join_worker(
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
            min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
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

fn make_create(req_id: RequestId, tier: JobTier, deadline_unix_ms: u64) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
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

#[test]
fn standalone_remote_log_mode_end_to_end() {
    let tmp = TempDir::new("rvisor-sched-remote");
    let shard_log = ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(3)).expect("open shard log");
    let shared_log = SharedShardLog::new(shard_log);
    let log_server = LogServer::bind("127.0.0.1:0", shared_log).expect("bind LogServer");
    let log_addr = log_server.local_addr();

    let sched =
        SchedulerServer::start(SchedulerConfig::remote("127.0.0.1:0", log_addr.to_string()))
            .expect("start remote-mode scheduler");
    assert!(sched.shared_log().is_none());

    // In remote mode, `"RVSC"` connections to the scheduler's `--listen` port are closed cleanly.
    let mut stray_log = LogClient::connect(sched.local_addr(), Duration::from_secs(1))
        .expect("connect tcp to scheduler");
    assert!(
        stray_log.ping().is_err(),
        "scheduler in remote --log mode must not serve RVSC on --listen"
    );

    let mut log_client =
        LogClient::connect(log_addr, Duration::from_secs(3)).expect("connect LogClient to log");

    let (mut w_stream, w_join) = join_worker(
        sched.local_addr(),
        "remote-worker-1",
        default_probe(HostArch::X86_64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let dl = Instant::now() + Duration::from_secs(1);
    let mut found_in_log = false;
    while Instant::now() < dl {
        let workers = log_client.list_workers().expect("list_workers");
        if workers.len() == 1 && workers[0].worker_id == w_join.worker_id {
            found_in_log = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(found_in_log, "worker must register in remote log directory");

    let now = now_unix_ms();
    let create = log_client
        .append_create(
            None,
            make_create([0xA1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("rpc")
        .expect("create ok");

    let item = match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.leader_term, LeaderTerm(3));
            assert_eq!(batch.lease_term, w_join.lease_term);
            assert_eq!(batch.items.len(), 1);
            assert_eq!(batch.items[0].job_id, create.job_id);
            batch.items[0]
        }
        other => panic!("expected SpawnBatch, got {other:?}"),
    };

    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        2,
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            epoch: item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/remote-ready.sock".into(),
            },
        }),
        3,
    );

    let ready = log_client
        .wait_ready(create.job_id, 3_000)
        .expect("wait_ready");
    assert!(ready.ready);
    assert_eq!(ready.state, JobState::Running);
    assert_eq!(ready.control_endpoint, "unix:///tmp/remote-ready.sock");

    send_frame(
        &mut w_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: item.job_id,
                reason: ExitReason::Exited,
                worker_id: w_join.worker_id,
                epoch: item.epoch,
                attempt: item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 50,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        4,
    );
    assert_eq!(
        read_frame(&mut w_stream),
        WorkerMessage::ExitAck {
            job_id: item.job_id,
            attempt: item.attempt,
            epoch: item.epoch,
        }
    );

    let q = log_client.query_job(create.job_id).expect("query_job");
    assert_eq!(q.state, JobState::Exited);
    assert_eq!(q.exit_count, 1);
}

#[test]
fn host_capability_guardrails_reject_non_4k_and_narrow_va() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    // Non-compliant worker 1: 16 KiB pages.
    let mut p_16k = default_probe(HostArch::Arm64, false);
    p_16k.page_size_bytes = 16_384;
    let (mut w_16k, _) = join_worker(sched.local_addr(), "bad-16k", p_16k);

    // Non-compliant worker 2: Arm64 with 39-bit user VA.
    let mut p_arm39 = default_probe(HostArch::Arm64, false);
    p_arm39.user_va_bits = 39;
    let (mut w_arm39, _) = join_worker(sched.local_addr(), "bad-arm39", p_arm39);

    // Non-compliant worker 3: x86-64 with 46-bit user VA.
    let mut p_x86_46 = default_probe(HostArch::X86_64, false);
    p_x86_46.user_va_bits = 46;
    let (mut w_x86_46, _) = join_worker(sched.local_addr(), "bad-x86-46", p_x86_46);

    wait_for_worker_count(&sched, 3, Duration::from_secs(1));

    let now = now_unix_ms();
    let create = shared_log
        .append_create(
            None,
            make_create([0xB1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create");

    // None of the three non-compliant hosts may receive the placement.
    assert!(try_read_frame(&mut w_16k, Duration::from_millis(120)).is_none());
    assert!(try_read_frame(&mut w_arm39, Duration::from_millis(50)).is_none());
    assert!(try_read_frame(&mut w_x86_46, Duration::from_millis(50)).is_none());
    assert_eq!(shared_log.query_job(create.job_id).state, JobState::Pending);

    // Compliant x86-64 4 KiB / 47-bit VA worker joins -> job places immediately.
    let (mut w_ok, w_ok_join) = join_worker(
        sched.local_addr(),
        "good-x86",
        default_probe(HostArch::X86_64, false),
    );
    match read_frame(&mut w_ok) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.lease_term, w_ok_join.lease_term);
            assert_eq!(batch.items.len(), 1);
            assert_eq!(batch.items[0].job_id, create.job_id);
        }
        other => panic!("expected SpawnBatch on compliant worker, got {other:?}"),
    }
}

#[test]
fn no_head_of_line_blocking_for_independent_admitted_jobs() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w_stream, _w_join) = join_worker(
        sched.local_addr(),
        "worker-hol",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let now = now_unix_ms();
    let job1 = shared_log
        .append_create(
            None,
            make_create([0xC1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create job1")
        .job_id;
    let job2 = shared_log
        .append_create(
            None,
            make_create([0xC2; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create job2")
        .job_id;

    let mut items = Vec::new();
    while items.len() < 2 {
        match read_frame(&mut w_stream) {
            WorkerMessage::SpawnBatch(batch) => items.extend(batch.items),
            other => panic!("expected SpawnBatch, got {other:?}"),
        }
    }
    assert_ne!(job1, job2);
    for job_id in [job1, job2] {
        let status = shared_log.query_job(job_id);
        let network_id = status.placement.unwrap().network_id;
        assert_eq!(Some(network_id), job_id.private_network_id());
        assert_ne!(network_id, status.create_request.unwrap().tenant_id);
    }
    let item1 = *items.iter().find(|i| i.job_id == job1).expect("job1 item");
    let item2 = *items.iter().find(|i| i.job_id == job2).expect("job2 item");

    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item1.request_id,
            job_id: item1.job_id,
            attempt: item1.attempt,
            decision: AdmitDecision::Admitted,
        }),
        10,
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item2.request_id,
            job_id: item2.job_id,
            attempt: item2.attempt,
            decision: AdmitDecision::Admitted,
        }),
        11,
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item2.request_id,
            job_id: item2.job_id,
            attempt: item2.attempt,
            epoch: item2.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/job2-fast.sock".into(),
            },
        }),
        12,
    );

    let t0 = Instant::now();
    let st2 = shared_log.wait_ready(job2, 3_000);
    assert!(
        st2.ready,
        "job2 must become ready without waiting for slow job1"
    );
    assert_eq!(st2.control_endpoint, "unix:///tmp/job2-fast.sock");
    assert!(t0.elapsed() < Duration::from_secs(1));

    let st1_pending = shared_log.query_job(job1);
    assert!(!st1_pending.ready);
    assert_eq!(st1_pending.state, JobState::Placed);

    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item1.request_id,
            job_id: item1.job_id,
            attempt: item1.attempt,
            epoch: item1.epoch,
            outcome: ReadyOutcome::Failed {
                code: -2,
                message: "spec missing".into(),
            },
        }),
        13,
    );
    let st1_failed = shared_log.wait_ready(job1, 3_000);
    assert!(!st1_failed.ready);
    assert_eq!(st1_failed.failed_code, -2);
    assert_eq!(st1_failed.failed_message, "spec missing");

    let workers = sched.workers();
    assert_eq!(workers[0].active_jobs, 1);
    assert_eq!(workers[0].free_cpu_millis, 3000);
    assert_eq!(workers[0].free_memory_mib, 8192 - 512);
}

#[test]
fn safe_replacement_cancel_running_vs_cancelled_and_lease_expiry() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut wa, wa_join) = join_worker(
        sched.local_addr(),
        "cancel-a",
        default_probe(HostArch::Arm64, false),
    );
    let (mut wb, wb_join) = join_worker(
        sched.local_addr(),
        "cancel-b",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(1));
    assert!(wa_join.worker_id < wb_join.worker_id);

    let now = now_unix_ms();
    let job_running = shared_log
        .append_create(
            None,
            make_create([0xD1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create job_running")
        .job_id;

    let item_running = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on A, got {other:?}"),
    };

    let mut wa_cancel_clone = wa.try_clone().expect("clone wa");
    let responder_running = thread::spawn(move || {
        let (hdr, msg) = read_frame_with_hdr(&mut wa_cancel_clone);
        match msg {
            WorkerMessage::CancelRequest(req) => {
                assert_eq!(req.request_id, item_running.request_id);
                assert_eq!(req.attempt, item_running.attempt);
                send_frame(
                    &mut wa_cancel_clone,
                    &WorkerMessage::CancelResponse(CancelResponse {
                        request_id: req.request_id,
                        attempt: req.attempt,
                        status: CancelStatus::Running,
                    }),
                    hdr.correlation_id,
                );
            }
            other => panic!("expected CancelRequest, got {other:?}"),
        }
    });

    let outcome = sched
        .cancel_placement(job_running, Duration::from_secs(2))
        .expect("cancel_placement");
    responder_running.join().unwrap();
    assert_eq!(outcome, CancelPlacementOutcome::AlreadyRunning);

    assert!(
        try_read_frame(&mut wb, Duration::from_millis(120)).is_none(),
        "job reported Running MUST NOT be re-placed while worker lease is live"
    );
    assert_eq!(
        shared_log.placement(job_running).unwrap().worker_id,
        wa_join.worker_id
    );

    let job_cancel = shared_log
        .append_create(
            None,
            make_create([0xD2; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create job_cancel")
        .job_id;
    let item_cancel = match read_frame(&mut wb) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on B, got {other:?}"),
    };
    assert_eq!(item_cancel.job_id, job_cancel);

    let mut wb_cancel_clone = wb.try_clone().expect("clone wb");
    let responder_cancel = thread::spawn(move || {
        let (hdr, msg) = read_frame_with_hdr(&mut wb_cancel_clone);
        match msg {
            WorkerMessage::CancelRequest(req) => {
                assert_eq!(req.request_id, item_cancel.request_id);
                assert_eq!(req.attempt, item_cancel.attempt);
                send_frame(
                    &mut wb_cancel_clone,
                    &WorkerMessage::CancelResponse(CancelResponse {
                        request_id: req.request_id,
                        attempt: req.attempt,
                        status: CancelStatus::Cancelled,
                    }),
                    hdr.correlation_id,
                );
            }
            other => panic!("expected CancelRequest on B, got {other:?}"),
        }
    });

    let outcome2 = sched
        .cancel_placement(job_cancel, Duration::from_secs(2))
        .expect("cancel_placement cancelled");
    responder_cancel.join().unwrap();
    assert_eq!(outcome2, CancelPlacementOutcome::CancelledAndRequeued);

    let replaced = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected re-placed SpawnBatch on A, got {other:?}"),
    };
    assert_eq!(replaced.job_id, job_cancel);
    assert!(replaced.epoch > item_cancel.epoch);
    assert!(replaced.attempt > item_cancel.attempt);

    // Part C: Unresponsive worker with short monotonic lease.
    let mut short_cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    short_cfg.lease_duration_ms = 220;
    short_cfg.fence_margin_ms = 50;
    let short_sched = SchedulerServer::start(short_cfg).expect("start short-lease scheduler");
    let short_log = short_sched.shared_log().expect("embedded log").clone();

    let (mut silent_a, _silent_join) = join_worker(
        short_sched.local_addr(),
        "silent-a",
        default_probe(HostArch::Arm64, false),
    );
    let job_expire = short_log
        .append_create(
            None,
            make_create([0xD3; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create job_expire")
        .job_id;
    let first_item = match read_frame(&mut silent_a) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on silent-a, got {other:?}"),
    };

    let live_res = short_sched
        .cancel_placement(job_expire, Duration::from_millis(40))
        .expect("cancel while lease live");
    assert_eq!(live_res, CancelPlacementOutcome::TimedOutLeaseLive);

    // Once silent_a's lease lapses without renewing, the scheduler closes its connection and
    // ends its unready placement via the departure sweep (`ExitReason::Failed`).
    wait_for_socket_eof(&mut silent_a, Duration::from_secs(2));
    let _ = first_item;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let q = short_log.query_job(job_expire);
        if q.state == JobState::Exited {
            assert_eq!(q.exit.expect("exit record").reason, ExitReason::Failed);
            assert_eq!(short_sched.worker_count(), 0);
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "job_expire never reached Exited after silent_a lease lapse: {:?}",
        short_log.query_job(job_expire)
    );
}

#[test]
fn protocol_rejection_rejoin_superseding_and_stale_exit_ack() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    // 1. Incompatible protocol version must be closed cleanly without registering.
    let mut bad_proto = TcpStream::connect(sched.local_addr()).expect("connect");
    bad_proto
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    send_frame(
        &mut bad_proto,
        &WorkerMessage::JoinRequest(JoinRequest {
            min_protocol_version: 99,
            max_protocol_version: 100,
            identity: "future-worker".into(),
            listen_addr: "127.0.0.1:0".into(),
            tunnel_addr: String::new(),
            probe: default_probe(HostArch::Arm64, false),
        }),
        1,
    );
    let mut byte = [0u8; 1];
    assert_eq!(
        bad_proto.read(&mut byte).unwrap_or(0),
        0,
        "incompatible protocol version must close stream cleanly"
    );
    assert_eq!(sched.worker_count(), 0);

    // 2. Same identity re-join assigns strictly newer LeaseTerm and supersedes old connection.
    let (mut old_conn, old_join) = join_worker(
        sched.local_addr(),
        "rejoin-host",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let (mut new_conn, new_join) = join_worker(
        sched.local_addr(),
        "rejoin-host",
        default_probe(HostArch::Arm64, false),
    );
    assert_eq!(new_join.worker_id, old_join.worker_id);
    assert!(
        new_join.lease_term > old_join.lease_term,
        "re-join must assign strictly newer LeaseTerm"
    );
    old_conn
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut scratch = [0u8; 16];
    let _ = old_conn.read(&mut scratch);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(sched.worker_count(), 1);

    // 3. Stale ExitReport on the SAME authenticated worker (obsolete epoch/attempt)
    //    receives ExitAck without disturbing the live placement.
    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0xE1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut new_conn) {
        WorkerMessage::SpawnBatch(b) => {
            assert_eq!(b.lease_term, new_join.lease_term);
            b.items[0]
        }
        other => panic!("expected SpawnBatch on superseding connection, got {other:?}"),
    };

    let stale_exit = WorkerMessage::ExitReport(ExitReport {
        lease_term: new_join.lease_term,
        record: ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Killed,
            worker_id: new_join.worker_id,
            epoch: PlacementEpoch(999),
            attempt: Attempt(99),
            exit_code: 137,
            exited_at_unix_ms: now + 10,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        result: BlobId::ZERO,
    });
    send_frame(&mut new_conn, &stale_exit, 88);
    assert_eq!(
        read_frame(&mut new_conn),
        WorkerMessage::ExitAck {
            job_id,
            attempt: Attempt(99),
            epoch: PlacementEpoch(999),
        },
        "stale-epoch ExitReport from owning worker must still receive ExitAck"
    );

    let live = shared_log.query_job(job_id);
    assert_eq!(live.state, JobState::Placed);
    assert_eq!(live.exit_count, 0);
    assert_eq!(live.placement.unwrap().worker_id, new_join.worker_id);
    assert_eq!(live.placement.unwrap().epoch, item.epoch);

    // 4. Rejoin again while job is live: `terminate_job` must deliver using the newer LeaseTerm!
    let (mut third_conn, third_join) = join_worker(
        sched.local_addr(),
        "rejoin-host",
        default_probe(HostArch::Arm64, false),
    );
    assert_eq!(third_join.worker_id, new_join.worker_id);
    assert!(third_join.lease_term > new_join.lease_term);
    // Wait until the superseding session is published in the worker table.
    let dl = Instant::now() + Duration::from_secs(1);
    while Instant::now() < dl {
        if sched
            .workers()
            .first()
            .is_some_and(|w| w.lease_term == third_join.lease_term)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let expected_lt = third_join.lease_term;
    let term_responder = thread::spawn(move || {
        let (hdr, msg) = read_frame_with_hdr(&mut third_conn);
        match msg {
            WorkerMessage::TerminateRequest(req) => {
                assert_eq!(req.lease_term, expected_lt);
                assert_eq!(req.job_id, job_id);
                assert_eq!(req.epoch, item.epoch);
                send_frame(
                    &mut third_conn,
                    &WorkerMessage::TerminateResponse(TerminateResponse {
                        job_id,
                        status: TerminateStatus::Delivered,
                    }),
                    hdr.correlation_id,
                );
            }
            other => panic!("expected TerminateRequest on rejoined worker, got {other:?}"),
        }
    });
    let resp = sched
        .terminate_job(job_id, 250, Duration::from_secs(2))
        .expect("terminate_job")
        .expect("Some TerminateResponse");
    term_responder.join().unwrap();
    assert_eq!(resp.status, TerminateStatus::Delivered);
}

#[test]
fn manifest_resume_drain_and_terminate_forwarding() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w1, w1_join) = join_worker(
        sched.local_addr(),
        "w-term-1",
        default_probe(HostArch::Arm64, false),
    );
    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0xF1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let first = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(first.mode, SpawnMode::Clone);
    assert!(matches!(first.source, SpawnSource::ColdBoot { .. }));

    let mut w1_term = w1.try_clone().expect("clone w1");
    let term_responder = thread::spawn(move || {
        let (hdr, msg) = read_frame_with_hdr(&mut w1_term);
        match msg {
            WorkerMessage::TerminateRequest(req) => {
                assert_eq!(req.job_id, job_id);
                assert_eq!(req.epoch, first.epoch);
                assert_eq!(req.grace_ms, 500);
                send_frame(
                    &mut w1_term,
                    &WorkerMessage::TerminateResponse(TerminateResponse {
                        job_id,
                        status: TerminateStatus::Delivered,
                    }),
                    hdr.correlation_id,
                );
            }
            other => panic!("expected TerminateRequest, got {other:?}"),
        }
    });

    let term_resp = sched
        .terminate_job(job_id, 500, Duration::from_secs(2))
        .expect("terminate_job")
        .expect("Some TerminateResponse");
    term_responder.join().unwrap();
    assert_eq!(term_resp.status, TerminateStatus::Delivered);

    send_frame(
        &mut w1,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w1_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Moved,
                worker_id: w1_join.worker_id,
                epoch: first.epoch,
                attempt: first.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 20,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        70,
    );
    assert_eq!(
        read_frame(&mut w1),
        WorkerMessage::ExitAck {
            job_id,
            attempt: first.attempt,
            epoch: first.epoch,
        }
    );

    let mut w1_drain = w1.try_clone().expect("clone w1");
    let drain_responder = thread::spawn(move || {
        let (hdr, msg) = read_frame_with_hdr(&mut w1_drain);
        match msg {
            WorkerMessage::DrainRequest(req) => {
                assert_eq!(req.lease_term, w1_join.lease_term);
                send_frame(
                    &mut w1_drain,
                    &WorkerMessage::DrainResponse(DrainResponse {
                        worker_id: w1_join.worker_id,
                        active_jobs: 0,
                        pending_exits: 0,
                        accepted: true,
                    }),
                    hdr.correlation_id,
                );
            }
            other => panic!("expected DrainRequest, got {other:?}"),
        }
    });
    let drain_resp = sched
        .drain_worker(w1_join.worker_id, 10_000, Duration::from_secs(2))
        .expect("drain_worker")
        .expect("Some DrainResponse");
    drain_responder.join().unwrap();
    assert!(drain_resp.accepted);

    let (mut w2, w2_join) = join_worker(
        sched.local_addr(),
        "w-term-2",
        default_probe(HostArch::Arm64, false),
    );

    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let resume_req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: tag,
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 7,
        request_id: [0xF2; 16],
        manifest_digest: [0x77; 32],
        spec_digest: [0x88; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: now + 60_000,
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    shared_log
        .append_create(None, resume_req, now)
        .expect("append resume");

    let resumed = match read_frame(&mut w2) {
        WorkerMessage::SpawnBatch(b) => {
            assert_eq!(b.lease_term, w2_join.lease_term);
            b.items[0]
        }
        other => panic!("expected resumed SpawnBatch on w2, got {other:?}"),
    };
    assert_eq!(resumed.job_id, job_id);
    assert_eq!(resumed.mode, SpawnMode::Resume);
    assert_eq!(
        resumed.source,
        SpawnSource::Manifest {
            manifest: BlobId::new(tag, [0x77; 32]),
            spec: BlobId::new(tag, [0x88; 32]),
        }
    );
    assert!(resumed.epoch > first.epoch);
    assert!(
        try_read_frame(&mut w1, Duration::from_millis(80)).is_none(),
        "draining worker w1 must not receive new placements"
    );
}

#[test]
fn refused_after_admitted_or_ready_is_ignored_no_double_placement() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut wa, wa_join) = join_worker(
        sched.local_addr(),
        "dup-refuse-a",
        default_probe(HostArch::Arm64, false),
    );
    let (mut wb, wb_join) = join_worker(
        sched.local_addr(),
        "dup-refuse-b",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(1));
    assert!(wa_join.worker_id < wb_join.worker_id);

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0x51; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on A, got {other:?}"),
    };

    // Admit, then immediately send a bogus Refused(NoCapacity) for the same attempt.
    send_frame(
        &mut wa,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        10,
    );
    send_frame(
        &mut wa,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Refused(RefusalReason::NoCapacity),
        }),
        11,
    );

    // Must NOT be re-placed onto Worker B!
    assert!(
        try_read_frame(&mut wb, Duration::from_millis(120)).is_none(),
        "Refused after Admitted MUST NOT trigger double placement"
    );
    let p = shared_log.placement(job_id).expect("placement intact");
    assert_eq!(p.worker_id, wa_join.worker_id);
    assert_eq!(p.epoch, item.epoch);

    // Also report Ready and send ANOTHER bogus Refused -> still ignored, capacity stays reserved.
    send_frame(
        &mut wa,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            epoch: item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/still-running.sock".into(),
            },
        }),
        12,
    );
    let ready = shared_log.wait_ready(job_id, 2_000);
    assert!(ready.ready);

    send_frame(
        &mut wa,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Refused(RefusalReason::Draining),
        }),
        13,
    );
    assert!(try_read_frame(&mut wb, Duration::from_millis(100)).is_none());

    let wa_summary = sched
        .workers()
        .into_iter()
        .find(|w| w.worker_id == wa_join.worker_id)
        .expect("worker A present");
    assert_eq!(wa_summary.active_jobs, 1);
    assert!(!wa_summary.draining);
}

#[test]
fn cross_worker_spoofed_exit_report_is_rejected() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut victim, victim_join) = join_worker(
        sched.local_addr(),
        "victim-worker",
        default_probe(HostArch::Arm64, false),
    );
    let (mut attacker, attacker_join) = join_worker(
        sched.local_addr(),
        "attacker-worker",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(1));
    assert!(victim_join.worker_id < attacker_join.worker_id);

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0x61; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut victim) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on victim, got {other:?}"),
    };
    send_frame(
        &mut victim,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        2,
    );
    send_frame(
        &mut victim,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            epoch: item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/victim.sock".into(),
            },
        }),
        3,
    );
    assert!(shared_log.wait_ready(job_id, 2_000).ready);

    // Attacker spoofs an ExitReport claiming victim_join.worker_id and exact (job_id, attempt, epoch).
    send_frame(
        &mut attacker,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: attacker_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: item.job_id,
                reason: ExitReason::Killed,
                worker_id: victim_join.worker_id,
                epoch: item.epoch,
                attempt: item.attempt,
                exit_code: 137,
                exited_at_unix_ms: now + 50,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        99,
    );

    // Attacker must NOT receive ExitAck, and victim's job MUST stay Running with exit_count == 0.
    assert!(
        try_read_frame(&mut attacker, Duration::from_millis(120)).is_none(),
        "spoofed cross-worker ExitReport must not be acked"
    );
    let q = shared_log.query_job(job_id);
    assert_eq!(q.state, JobState::Running);
    assert_eq!(q.exit_count, 0);
    assert_eq!(q.placement.unwrap().worker_id, victim_join.worker_id);

    // Legitimate ExitReport from victim succeeds cleanly.
    send_frame(
        &mut victim,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: victim_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: item.job_id,
                reason: ExitReason::Exited,
                worker_id: victim_join.worker_id,
                epoch: item.epoch,
                attempt: item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 100,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        100,
    );
    assert_eq!(
        read_frame(&mut victim),
        WorkerMessage::ExitAck {
            job_id: item.job_id,
            attempt: item.attempt,
            epoch: item.epoch,
        }
    );
    let q2 = shared_log.query_job(job_id);
    assert_eq!(q2.state, JobState::Exited);
    assert_eq!(q2.exit_count, 1);
}

#[test]
fn silent_pre_handshake_and_slowloris_peers_do_not_block_or_hang_shutdown() {
    let mut sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let addr = sched.local_addr();

    // Open several silent TCP peers (0 bytes) and a slowloris peer (partial header only).
    let mut silent_peers = Vec::new();
    for _ in 0..4 {
        silent_peers.push(TcpStream::connect(addr).expect("connect silent peer"));
    }
    let mut slowloris = TcpStream::connect(addr).expect("connect slowloris peer");
    slowloris.write_all(&FRAME_MAGIC).unwrap();
    slowloris.write_all(&[1, 0, 1, 0]).unwrap();

    // Legitimate worker still joins cleanly alongside silent/slowloris peers.
    let (_good_worker, _join) =
        join_worker(addr, "good-peer", default_probe(HostArch::X86_64, false));
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    // Shutdown MUST close all open sockets (including silent + slowloris) and join promptly!
    let start = Instant::now();
    sched.shutdown();
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "shutdown hung with silent/slowloris peers: {:?}",
        start.elapsed()
    );
    drop(silent_peers);
    drop(slowloris);
}

#[test]
fn concurrent_cancel_placement_calls_do_not_clobber_each_other() {
    let sched = Arc::new(
        SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
            .expect("start scheduler"),
    );
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut wa, wa_join) = join_worker(
        sched.local_addr(),
        "conc-cancel-a",
        default_probe(HostArch::Arm64, false),
    );
    let (mut wb, wb_join) = join_worker(
        sched.local_addr(),
        "conc-cancel-b",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(1));
    assert!(wa_join.worker_id < wb_join.worker_id);

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0x71; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on A, got {other:?}"),
    };

    // Worker A reads TWO concurrent CancelRequests and replies in reverse order!
    let mut wa_clone = wa.try_clone().expect("clone wa");
    let responder = thread::spawn(move || {
        let (h1, m1) = read_frame_with_hdr(&mut wa_clone);
        let (h2, m2) = read_frame_with_hdr(&mut wa_clone);
        assert_ne!(
            h1.correlation_id, h2.correlation_id,
            "concurrent CancelRequests must carry distinct correlation IDs"
        );
        let r1 = match m1 {
            WorkerMessage::CancelRequest(r) => r,
            other => panic!("expected CancelRequest 1, got {other:?}"),
        };
        let r2 = match m2 {
            WorkerMessage::CancelRequest(r) => r,
            other => panic!("expected CancelRequest 2, got {other:?}"),
        };
        assert_eq!(r1.request_id, item.request_id);
        assert_eq!(r2.request_id, item.request_id);

        // Reply to #2 first, then #1, both Reporting Running.
        send_frame(
            &mut wa_clone,
            &WorkerMessage::CancelResponse(CancelResponse {
                request_id: r2.request_id,
                attempt: r2.attempt,
                status: CancelStatus::Running,
            }),
            h2.correlation_id,
        );
        send_frame(
            &mut wa_clone,
            &WorkerMessage::CancelResponse(CancelResponse {
                request_id: r1.request_id,
                attempt: r1.attempt,
                status: CancelStatus::Running,
            }),
            h1.correlation_id,
        );
    });

    let s1 = Arc::clone(&sched);
    let s2 = Arc::clone(&sched);
    let t1 = thread::spawn(move || s1.cancel_placement(job_id, Duration::from_secs(2)).unwrap());
    let t2 = thread::spawn(move || s2.cancel_placement(job_id, Duration::from_secs(2)).unwrap());

    let o1 = t1.join().unwrap();
    let o2 = t2.join().unwrap();
    responder.join().unwrap();
    assert_eq!(o1, CancelPlacementOutcome::AlreadyRunning);
    assert_eq!(o2, CancelPlacementOutcome::AlreadyRunning);
    assert!(try_read_frame(&mut wb, Duration::from_millis(100)).is_none());
}

#[test]
fn rapid_exit_and_immediate_resume_neither_clobbers_nor_leaks_capacity() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let mut probe = default_probe(HostArch::Arm64, false);
    probe.total_cpu_millis = 2000;
    probe.total_memory_mib = 1024;
    let (mut w_stream, w_join) = join_worker(sched.local_addr(), "resume-race-worker", probe);
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let now = now_unix_ms();
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let job_id = shared_log
        .append_create(
            None,
            make_create([0x80; 16], JobTier::OnDemand, now + 120_000),
            now,
        )
        .expect("initial create")
        .job_id;

    let mut current_item = match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected initial SpawnBatch, got {other:?}"),
    };

    // Perform 8 consecutive exit -> immediate resume cycles and verify zero clobbering
    // and exact capacity conservation at every step.
    for round in 1u8..=8 {
        let prev_epoch = current_item.epoch;
        send_frame(
            &mut w_stream,
            &WorkerMessage::ExitReport(ExitReport {
                lease_term: w_join.lease_term,
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    reason: ExitReason::Moved,
                    worker_id: w_join.worker_id,
                    epoch: current_item.epoch,
                    attempt: current_item.attempt,
                    exit_code: 0,
                    exited_at_unix_ms: now + u64::from(round) * 10,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                result: BlobId::ZERO,
            }),
            u64::from(round) * 10,
        );
        assert_eq!(
            read_frame(&mut w_stream),
            WorkerMessage::ExitAck {
                job_id,
                attempt: current_item.attempt,
                epoch: current_item.epoch,
            }
        );

        let mut req_id = [0x80; 16];
        req_id[15] = round;
        let resume = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: tag,
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 7,
            request_id: req_id,
            manifest_digest: [round; 32],
            spec_digest: [0xCD; 32],
            cpu_millis: 1000,
            memory_mib: 512,
            deadline_unix_ms: now + 120_000,
            flags: CreateFlags::new(
                CreateMode::Resume,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
                false,
            ),
            policy_id: 1,
            affinity_hint: AffinityHint::default(),
            job_id,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        shared_log
            .append_create(None, resume, now)
            .expect("append resume immediately after exit");

        current_item = match read_frame(&mut w_stream) {
            WorkerMessage::SpawnBatch(b) => {
                assert_eq!(b.items.len(), 1);
                b.items[0]
            }
            other => panic!("round {round}: expected resumed SpawnBatch, got {other:?}"),
        };
        assert_eq!(current_item.job_id, job_id);
        assert!(current_item.epoch > prev_epoch);
        assert_eq!(current_item.mode, SpawnMode::Resume);
    }

    // Final exit -> worker capacity must return to 100% free with 0 active jobs!
    send_frame(
        &mut w_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: w_join.worker_id,
                epoch: current_item.epoch,
                attempt: current_item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 999,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        999,
    );
    assert_eq!(
        read_frame(&mut w_stream),
        WorkerMessage::ExitAck {
            job_id,
            attempt: current_item.attempt,
            epoch: current_item.epoch,
        }
    );

    let ws = sched.workers();
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0].active_jobs, 0);
    assert_eq!(ws[0].free_cpu_millis, 2000);
    assert_eq!(ws[0].free_memory_mib, 1024);
}

#[test]
fn spawn_batch_chunking_and_stale_leader_term_no_wal_spin() {
    // Part 1: SpawnBatch chunking (`<= MAX_SPAWN_BATCH_ITEMS` items per frame).
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let total_jobs: usize = MAX_SPAWN_BATCH_ITEMS + 100;
    let now = now_unix_ms();
    let mut expected_jobs = HashSet::with_capacity(total_jobs);
    for idx in 0..total_jobs {
        let mut req_id = [0u8; 16];
        req_id[0..8].copy_from_slice(&(idx as u64 + 1).to_le_bytes());
        let mut req = make_create(req_id, JobTier::OnDemand, now + 120_000);
        req.cpu_millis = 1;
        req.memory_mib = 1;
        let out = shared_log
            .append_create(None, req, now)
            .expect("append bulk create");
        expected_jobs.insert(out.job_id);
    }

    // Wait briefly so the poller buffers the backlog before our large worker joins,
    // exercising single-pass multi-chunk SpawnBatch emission.
    thread::sleep(Duration::from_millis(60));

    let mut big_probe = default_probe(HostArch::Arm64, false);
    big_probe.total_cpu_millis = 100_000;
    big_probe.total_memory_mib = 100_000;
    let (mut w_big, _) = join_worker(sched.local_addr(), "big-chunk-worker", big_probe);

    let mut seen_jobs = HashSet::with_capacity(total_jobs);
    let mut batch_count = 0usize;
    while seen_jobs.len() < total_jobs {
        match read_frame(&mut w_big) {
            WorkerMessage::SpawnBatch(batch) => {
                batch_count += 1;
                assert!(
                    batch.items.len() <= MAX_SPAWN_BATCH_ITEMS,
                    "SpawnBatch exceeded chunk limit: {} > {}",
                    batch.items.len(),
                    MAX_SPAWN_BATCH_ITEMS
                );
                for item in batch.items {
                    assert!(seen_jobs.insert(item.job_id), "duplicate job dispatched");
                }
            }
            other => panic!("expected SpawnBatch, got {other:?}"),
        }
    }
    assert_eq!(seen_jobs, expected_jobs);
    assert!(
        batch_count >= 2,
        "backlog of {total_jobs} jobs must be chunked across >= 2 SpawnBatch frames"
    );

    // Part 2: StaleLeaderTerm refusal when log term has NOT advanced must exclude the
    // refusing worker and re-place onto Worker B instead of spinning infinite WAL writes.
    let sched2 = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler 2");
    let log2 = sched2.shared_log().expect("embedded log 2").clone();

    let (mut wa, wa_join) = join_worker(
        sched2.local_addr(),
        "stale-term-a",
        default_probe(HostArch::Arm64, false),
    );
    let (mut wb, wb_join) = join_worker(
        sched2.local_addr(),
        "stale-term-b",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched2, 2, Duration::from_secs(1));
    assert!(wa_join.worker_id < wb_join.worker_id);

    let job_id = log2
        .append_create(
            None,
            make_create([0x99; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let first = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on A, got {other:?}"),
    };

    // Worker A refuses with StaleLeaderTerm while log2 stays at LeaderTerm(1).
    send_frame(
        &mut wa,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: first.request_id,
            job_id: first.job_id,
            attempt: first.attempt,
            decision: AdmitDecision::Refused(RefusalReason::StaleLeaderTerm),
        }),
        5,
    );

    // Worker B must receive the job after backoff, and Worker A must NOT get hammered.
    let second = match read_frame(&mut wb) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on B after A's StaleLeaderTerm, got {other:?}"),
    };
    assert_eq!(second.job_id, job_id);
    assert_eq!(second.epoch, PlacementEpoch(2));
    assert!(
        try_read_frame(&mut wa, Duration::from_millis(80)).is_none(),
        "worker refusing with unadvanceable StaleLeaderTerm must be excluded without WAL spin"
    );
    let (_, _, log_index) = log2.ping();
    assert_eq!(
        log_index, 3,
        "expected exactly 1 create + 2 placements (no WAL spin), got log_index={log_index}"
    );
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
    panic!("scheduler did not write addr file {}", path.display());
}

#[test]
fn cli_binary_standalone_log_mode_and_custom_lease_flags() {
    let tmp = TempDir::new("rvisor-sched-cli-remote");
    let shard_log = ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(1)).expect("open shard log");
    let log_server =
        LogServer::bind("127.0.0.1:0", SharedShardLog::new(shard_log)).expect("bind LogServer");
    let log_addr = log_server.local_addr();
    let addr_file = tmp.0.join("sched.addr");

    let mut sched = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--log")
            .arg(log_addr.to_string())
            .arg("--addr-file")
            .arg(&addr_file)
            .arg("--lease-duration-ms")
            .arg("15000")
            .arg("--fence-margin-ms")
            .arg("2500"),
    );

    let sched_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));

    let stdout = sched.0.as_mut().unwrap().stdout.take().unwrap();
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read listening line");
    assert_eq!(line.trim(), format!("listening={sched_addr}"));

    let (_w_stream, w_join) = join_worker(
        sched_addr,
        "cli-remote-worker",
        default_probe(HostArch::X86_64, false),
    );
    assert_eq!(w_join.lease_duration_ms, 15_000);
    assert_eq!(w_join.fence_margin_ms, 2_500);
    assert_ne!(w_join.worker_id, 0);
    assert_ne!(w_join.lease_term.0, 0);

    // Confirm invalid CLI fence_margin_ms >= lease_duration_ms exits non-zero.
    let bad = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--log")
        .arg(log_addr.to_string())
        .arg("--lease-duration-ms")
        .arg("5000")
        .arg("--fence-margin-ms")
        .arg("5000")
        .output()
        .expect("run invalid cli");
    assert!(!bad.status.success());

    // Confirm overflow lease_duration_ms exits non-zero (non-optional Instant guardrail).
    let overflow = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--log")
        .arg(log_addr.to_string())
        .arg("--lease-duration-ms")
        .arg(u64::MAX.to_string())
        .arg("--fence-margin-ms")
        .arg("5000")
        .output()
        .expect("run overflow cli");
    assert!(!overflow.status.success());
}

#[test]
fn places_image_build_with_spec_records_exit_result_and_refuses_invalid_builds() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w_stream, w_join) = join_worker(
        sched.local_addr(),
        "build-worker-1",
        default_probe(HostArch::X86_64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let now = now_unix_ms();

    // 1. Valid JobKind::ImageBuild create record -> placed with SpawnSource::ImageBuild { spec }.
    let spec_digest = [0x42; 32];
    let mut build_req = make_create([0xF1; 16], JobTier::OnDemand, now + 60_000);
    build_req.kind = JobKind::ImageBuild;
    build_req.spec_digest = spec_digest;
    build_req.manifest_digest = [0u8; 32];
    let build_job = shared_log
        .append_create(None, build_req, now)
        .expect("append ImageBuild create")
        .job_id;

    let build_item = match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.lease_term, w_join.lease_term);
            assert_eq!(batch.items.len(), 1);
            batch.items[0]
        }
        other => panic!("expected SpawnBatch for build_job, got {other:?}"),
    };
    assert_eq!(build_item.job_id, build_job);
    assert_eq!(
        build_item.source,
        SpawnSource::ImageBuild {
            spec: BlobId::new(build_req.blob_tag, spec_digest),
        }
    );
    assert_eq!(build_item.mode, SpawnMode::Clone);
    assert!(sched.refused_job_reason(build_job).is_none());

    // Admit and mark Ready -> Running.
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: build_item.request_id,
            job_id: build_item.job_id,
            attempt: build_item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        10,
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: build_item.request_id,
            job_id: build_item.job_id,
            attempt: build_item.attempt,
            epoch: build_item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/image-build.sock".into(),
            },
        }),
        11,
    );
    let ready = shared_log.wait_ready(build_job, 3_000);
    assert!(ready.ready);
    assert_eq!(ready.state, JobState::Running);

    // Worker capacity reflects the active ImageBuild job (1000m CPU, 512 MiB RAM).
    let workers = sched.workers();
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].active_jobs, 1);
    assert_eq!(workers[0].free_cpu_millis, 3000);
    assert_eq!(workers[0].free_memory_mib, 8192 - 512);

    // 2. ExitReport with non-zero receipt BlobId is persisted via append_exit_with_result
    //    and visible via query_job.
    let receipt_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x77; 32],
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: build_item.job_id,
                reason: ExitReason::Exited,
                worker_id: w_join.worker_id,
                epoch: build_item.epoch,
                attempt: build_item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 100,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: receipt_id,
        }),
        13,
    );
    assert_eq!(
        read_frame(&mut w_stream),
        WorkerMessage::ExitAck {
            job_id: build_item.job_id,
            attempt: build_item.attempt,
            epoch: build_item.epoch,
        }
    );
    let queried = shared_log.query_job(build_job);
    assert_eq!(queried.state, JobState::Exited);
    assert_eq!(queried.result, Some(receipt_id));
    assert_eq!(sched.total_reservations(), 0);
    let workers_after = sched.workers();
    assert_eq!(workers_after[0].active_jobs, 0);
    assert_eq!(workers_after[0].free_cpu_millis, 4000);
    assert_eq!(workers_after[0].free_memory_mib, 8192);

    // 3. A Moved exit for an ImageBuild job is recorded as Failed (-1, no result),
    //    acknowledged, and frees the job's capacity so a queued job that did not fit can place.
    let mut moved_build_req = build_req;
    moved_build_req.request_id = [0xF6; 16];
    moved_build_req.cpu_millis = 3500;
    moved_build_req.memory_mib = 6144;
    let moved_build_job = shared_log
        .append_create(None, moved_build_req, now)
        .expect("append moved ImageBuild create")
        .job_id;

    let moved_build_item = match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            batch.items[0]
        }
        other => panic!("expected SpawnBatch for moved_build_job, got {other:?}"),
    };
    assert_eq!(moved_build_item.job_id, moved_build_job);
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: moved_build_item.request_id,
            job_id: moved_build_item.job_id,
            attempt: moved_build_item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        14,
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: moved_build_item.request_id,
            job_id: moved_build_item.job_id,
            attempt: moved_build_item.attempt,
            epoch: moved_build_item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/image-build-moved.sock".into(),
            },
        }),
        15,
    );
    let moved_ready = shared_log.wait_ready(moved_build_job, 3_000);
    assert!(moved_ready.ready);
    assert_eq!(moved_ready.state, JobState::Running);

    // A 1000m job does not fit while moved_build_job holds 3500m of the 4000m worker.
    let waiting_job = shared_log
        .append_create(
            None,
            make_create([0xF7; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("append waiting job")
        .job_id;
    assert!(
        try_read_frame(&mut w_stream, Duration::from_millis(120)).is_none(),
        "waiting job must not fit while moved_build_job holds 3500m CPU"
    );

    send_frame(
        &mut w_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: moved_build_item.job_id,
                reason: ExitReason::Moved,
                worker_id: w_join.worker_id,
                epoch: moved_build_item.epoch,
                attempt: moved_build_item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 150,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: receipt_id,
        }),
        16,
    );

    // Expect both ExitAck for moved_build_job and SpawnBatch for waiting_job (in either order).
    let mut got_ack = false;
    let mut waiting_item = None;
    for _ in 0..2 {
        match read_frame(&mut w_stream) {
            WorkerMessage::ExitAck {
                job_id,
                attempt,
                epoch,
            } => {
                assert_eq!(job_id, moved_build_item.job_id);
                assert_eq!(attempt, moved_build_item.attempt);
                assert_eq!(epoch, moved_build_item.epoch);
                got_ack = true;
            }
            WorkerMessage::SpawnBatch(batch) => {
                assert_eq!(batch.items.len(), 1);
                assert_eq!(batch.items[0].job_id, waiting_job);
                waiting_item = Some(batch.items[0]);
            }
            other => panic!("unexpected frame after Moved ImageBuild exit: {other:?}"),
        }
    }
    assert!(got_ack, "worker must receive ExitAck for Moved ImageBuild");
    let waiting_item = waiting_item.expect("waiting job must place once capacity is freed");

    let moved_status = shared_log.query_job(moved_build_job);
    assert_eq!(moved_status.state, JobState::Exited);
    let moved_exit = moved_status.exit.expect("moved exit record present");
    assert_eq!(moved_exit.reason, ExitReason::Failed);
    assert_eq!(moved_exit.exit_code, -1);
    assert_eq!(moved_status.result, None);

    // Finish waiting_job cleanly so capacity returns to full before the remaining checks.
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: waiting_item.request_id,
            job_id: waiting_item.job_id,
            attempt: waiting_item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        17,
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: waiting_item.job_id,
                reason: ExitReason::Exited,
                worker_id: w_join.worker_id,
                epoch: waiting_item.epoch,
                attempt: waiting_item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 200,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        18,
    );
    assert_eq!(
        read_frame(&mut w_stream),
        WorkerMessage::ExitAck {
            job_id: waiting_item.job_id,
            attempt: waiting_item.attempt,
            epoch: waiting_item.epoch,
        }
    );
    assert_eq!(sched.total_reservations(), 0);

    // 4. Invalid ImageBuild records (missing spec digest, manifest digest) are refused and
    //    never placed, without blocking a subsequent Sandbox.
    let mut no_spec_req = build_req;
    no_spec_req.request_id = [0xF2; 16];
    no_spec_req.spec_digest = [0u8; 32];
    let no_spec_job = shared_log
        .append_create(None, no_spec_req, now)
        .expect("append missing-spec ImageBuild")
        .job_id;

    let mut resume_req = build_req;
    resume_req.request_id = [0xF3; 16];
    resume_req.job_id = build_job;
    resume_req.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Terminate,
        false,
    );
    // A build is never stopped, so the log itself refuses to resume one.
    assert!(matches!(
        shared_log.append_create(None, resume_req, now),
        Err(rvisor_infra_log::LogError::ResumePreconditionFailed { job_id, .. }) if job_id == build_job
    ));

    let mut manifest_req = build_req;
    manifest_req.request_id = [0xF4; 16];
    manifest_req.manifest_digest = [0x99; 32];
    let manifest_job = shared_log
        .append_create(None, manifest_req, now)
        .expect("append manifest ImageBuild")
        .job_id;

    let sandbox_job = shared_log
        .append_create(
            None,
            make_create([0xF5; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("append Sandbox")
        .job_id;

    match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            assert_eq!(
                batch.items[0].job_id, sandbox_job,
                "only the valid Sandbox must be dispatched"
            );
        }
        other => panic!("expected SpawnBatch for sandbox_job, got {other:?}"),
    }
    assert!(
        try_read_frame(&mut w_stream, Duration::from_millis(120)).is_none(),
        "invalid ImageBuild jobs must NEVER be sent in a SpawnBatch"
    );

    for (job, req, expected_err) in [
        (
            no_spec_job,
            no_spec_req,
            SpawnBuildError::ImageBuildMissingSpec,
        ),
        (
            manifest_job,
            manifest_req,
            SpawnBuildError::ImageBuildManifestNotAllowed,
        ),
    ] {
        assert!(
            shared_log.placement(job).is_none(),
            "invalid ImageBuild {job:?} must never be placed"
        );
        assert_eq!(
            sched.refused_job_reason(job),
            Some(RefusalKind::InvalidJobRequest(expected_err))
        );
        assert_eq!(
            build_spawn_item(job, &req, Attempt(1), PlacementEpoch(1)),
            Err(expected_err)
        );
    }
}

#[test]
fn refuses_workflow_job_kind_by_name_without_spawning_or_blocking_sandboxes() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();
    let (mut w_stream, _w_join) = join_worker(
        sched.local_addr(),
        "compute-guard-worker-1",
        default_probe(HostArch::X86_64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));
    let now = now_unix_ms();

    let mut refused = Vec::new();
    for (i, kind) in [JobKind::Workflow].into_iter().enumerate() {
        let mut req = make_create([0xE1 + i as u8; 16], JobTier::OnDemand, now + 60_000);
        req.kind = kind;
        let job = shared_log
            .append_create(None, req, now)
            .expect("append unsupported create")
            .job_id;
        refused.push((kind, job, req));
    }
    let sandbox_job = shared_log
        .append_create(
            None,
            make_create([0xE9; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("append Sandbox create")
        .job_id;

    match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            assert_eq!(batch.items[0].job_id, sandbox_job);
        }
        other => panic!("expected SpawnBatch for sandbox_job, got {other:?}"),
    }
    assert!(try_read_frame(&mut w_stream, Duration::from_millis(120)).is_none());
    assert_eq!(sched.unsupported_kind_refusals(), 1);
    for (kind, job, req) in refused {
        assert!(shared_log.placement(job).is_none());
        let refusal = sched.refused_job_reason(job).expect("refused by name");
        assert_eq!(refusal, RefusalKind::UnsupportedJobKind(kind));
        let name = format!("JobKind::{kind:?}");
        assert!(
            refusal.to_string().contains(&name),
            "{refusal} must name {name}"
        );
        let batch_res = sched.place_batch(&[BatchPlacementRequest::new(job, req)]);
        assert_eq!(batch_res.decisions[0].worker_id, None);
        assert_eq!(
            build_spawn_item(job, &req, Attempt(1), PlacementEpoch(1)),
            Err(SpawnBuildError::UnsupportedJobKind(
                UnsupportedJobKind::new(kind)
            ))
        );
    }
}

#[test]
fn vivid_function_is_refused_without_blocking_sandboxes() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();
    let (mut w_stream, _w_join) = join_worker(
        sched.local_addr(),
        "runtime-guard-worker-1",
        default_probe(HostArch::X86_64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));
    let now = now_unix_ms();

    let mut vivid_req = make_create([0xD1; 16], JobTier::OnDemand, now + 60_000);
    vivid_req.kind = JobKind::Function;
    vivid_req.runtime = rvisor_protocol::JobRuntime::Vivid;
    let vivid_job = shared_log
        .append_create(None, vivid_req, now)
        .expect("append vivid create")
        .job_id;
    let sandbox_job = shared_log
        .append_create(
            None,
            make_create([0xD9; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("append Sandbox create")
        .job_id;

    match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            assert_eq!(batch.items[0].job_id, sandbox_job);
        }
        other => panic!("expected SpawnBatch for sandbox_job, got {other:?}"),
    }
    assert!(try_read_frame(&mut w_stream, Duration::from_millis(120)).is_none());
    assert_eq!(sched.unsupported_kind_refusals(), 0);
    assert!(shared_log.placement(vivid_job).is_none());
    let expected = SpawnBuildError::UnsupportedRuntime(rvisor_protocol::JobRuntime::Vivid);
    let refusal = sched
        .refused_job_reason(vivid_job)
        .expect("refused by name");
    assert_eq!(refusal, RefusalKind::InvalidJobRequest(expected));
    assert!(refusal.to_string().contains("`vivid`"), "{refusal}");
    let batch_res = sched.place_batch(&[BatchPlacementRequest::new(vivid_job, vivid_req)]);
    assert_eq!(batch_res.decisions[0].worker_id, None);
    assert_eq!(
        build_spawn_item(vivid_job, &vivid_req, Attempt(1), PlacementEpoch(1)),
        Err(expected)
    );
}

#[test]
fn vivid_cold_start_checks_the_session_when_membership_advertises_more() {
    place_vivid_with_disagreeing_session(false);
}

#[test]
fn vivid_restore_checks_the_session_when_membership_advertises_more() {
    place_vivid_with_disagreeing_session(true);
}

fn place_vivid_with_disagreeing_session(restore: bool) {
    use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};
    use rvisor_infra_membership::{MembershipConfig, MembershipNode};
    use rvisor_infra_scheduler::MembershipBridgeConfig;

    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).unwrap();
    let probe = HostProbe {
        has_kvm: true,
        vivid: restore,
        ..default_probe(HostArch::X86_64, false)
    };
    let (mut direct, joined) = join_worker(sched.local_addr(), "worker", probe.clone());
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));
    let capable = HostProbe {
        vivid: true,
        vivid_partial_restore: true,
        ..probe
    };
    let bound = MembershipNode::bind_ephemeral().unwrap();
    let cfg = RaftConfig::new(
        1,
        ClusterConfig::voters_only(vec![(1, bound.addr)]),
        WalDurability::InMemory,
        None,
    );
    let node =
        Arc::new(MembershipNode::spawn(MembershipConfig::default(), cfg, Some(bound)).unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !node.is_leader() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let rec = node
        .join(JoinRequest {
            identity: "worker".into(),
            listen_addr: sched.local_addr().to_string(),
            tunnel_addr: String::new(),
            min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            probe: capable.clone(),
        })
        .unwrap()
        .record;
    assert_eq!(
        (rec.worker_id, rec.lease_term),
        (joined.worker_id, joined.lease_term)
    );
    sched
        .attach_membership_bridge(MembershipBridgeConfig::in_process(node))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while sched.membership_bridge_stats().unwrap().snapshots_synced == 0
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(sched.membership_bridge_stats().unwrap().snapshots_synced > 0);

    let now = now_unix_ms();
    let mut req = make_create([3; 16], JobTier::Spot, now + 60_000);
    req.runtime = rvisor_protocol::JobRuntime::Vivid;
    req.affinity_hint.worker_id = joined.worker_id;
    if restore {
        req.manifest_digest = [1; 32];
    }
    let log = sched.shared_log().unwrap();
    let id = log.append_create(None, req, now).unwrap().job_id;
    assert_eq!(
        sched
            .place_batch(&[BatchPlacementRequest::new(id, req)])
            .decisions[0]
            .worker_id,
        Some(joined.worker_id)
    );
    assert_eq!(
        try_read_frame(&mut direct, Duration::from_millis(200)),
        None
    );
    assert!(log.placement(id).is_none());

    let (mut other, other_join) = join_worker(sched.local_addr(), "capable", capable);
    let WorkerMessage::SpawnBatch(batch) = read_frame(&mut other) else {
        panic!("expected spawn on capable session")
    };
    let item = batch.items[0];
    assert_eq!((item.job_id, item.runtime), (id, req.runtime));
    assert_eq!(matches!(item.source, SpawnSource::Manifest { .. }), restore);
    assert_eq!(log.placement(id).unwrap().worker_id, other_join.worker_id);
}

#[test]
fn vivid_sandbox_waits_for_capable_worker_and_cannot_report_a_checkpointed_move() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).unwrap();
    let log = sched.shared_log().unwrap();
    let probe = default_probe(HostArch::X86_64, false);
    let (_plain, plain) = join_worker(sched.local_addr(), "plain", probe.clone());
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));
    let now = now_unix_ms();
    let mut req = make_create([0xd8; 16], JobTier::Spot, now + 60_000);
    req.runtime = rvisor_protocol::JobRuntime::Vivid;
    req.affinity_hint.worker_id = plain.worker_id;
    let id = log.append_create(None, req, now).unwrap().job_id;
    assert_eq!(
        sched
            .place_batch(&[BatchPlacementRequest::new(id, req)])
            .decisions[0]
            .worker_id,
        None
    );
    let (mut worker, join) = join_worker(
        sched.local_addr(),
        "vivid",
        HostProbe {
            has_kvm: true,
            vivid: true,
            vivid_partial_restore: true,
            ..probe
        },
    );
    let WorkerMessage::SpawnBatch(batch) = read_frame(&mut worker) else {
        panic!("expected spawn");
    };
    let item = batch.items[0];
    assert_eq!(item.job_id, id);
    assert_eq!(item.runtime, req.runtime);
    let manifest = BlobId::new(req.blob_tag, [42; 32]);
    send_frame(
        &mut worker,
        &WorkerMessage::ExitReport(ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: id,
                worker_id: join.worker_id,
                epoch: item.epoch,
                attempt: item.attempt,
                exit_code: 0,
                reason: ExitReason::Moved,
                exited_at_unix_ms: now + 1,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join.lease_term,
            result: manifest,
        }),
        50,
    );
    assert_eq!(
        read_frame(&mut worker),
        WorkerMessage::ExitAck {
            job_id: id,
            attempt: item.attempt,
            epoch: item.epoch
        }
    );
    let status = log.query_job(id);
    let exit = status.exit.unwrap();
    assert_eq!((exit.reason, exit.exit_code), (ExitReason::Failed, -1));
    assert_eq!(status.last_snapshot, None);
    assert!(!log.manifest_owned(req.tenant_id, &manifest.digest));
}

#[test]
fn places_function_job_as_cold_boot_with_spec_and_tenant() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();
    let (mut w_stream, w_join) = join_worker(
        sched.local_addr(),
        "function-worker-1",
        default_probe(HostArch::X86_64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));
    let now = now_unix_ms();

    let spec_digest = [0xAB; 32];
    let mut fn_req = make_create([0xEA; 16], JobTier::Spot, now + 60_000);
    fn_req.kind = JobKind::Function;
    fn_req.tenant_id = 4242;
    fn_req.spec_digest = spec_digest;
    fn_req.manifest_digest = [0u8; 32];
    let fn_job = shared_log
        .append_create(None, fn_req, now)
        .expect("append Function create")
        .job_id;

    let spawn_item = match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.lease_term, w_join.lease_term);
            assert_eq!(batch.items.len(), 1);
            batch.items[0]
        }
        other => panic!("expected SpawnBatch for function job, got {other:?}"),
    };
    assert_eq!(spawn_item.job_id, fn_job);
    assert_eq!(spawn_item.tenant_id, 4242);
    assert_eq!(
        spawn_item.source,
        rvisor_protocol::SpawnSource::ColdBoot {
            spec: rvisor_protocol::BlobId::new(fn_req.blob_tag, spec_digest),
        }
    );
    assert!(sched.refused_job_reason(fn_job).is_none());
    assert_eq!(sched.unsupported_kind_refusals(), 0);
}

/// A worker whose session drops ends its placements once that session's lease lapses, unless a
/// later session joined meanwhile, even if the later one has dropped too: that one's own lapse
/// sweeps them. Otherwise a crash-looping worker gets `Killed` written for wardens still alive.
#[test]
fn departure_sweep_waits_for_the_latest_session_of_a_flapping_worker() {
    let mut config = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    config.lease_duration_ms = 2_000;
    config.fence_margin_ms = 500;
    let sched = SchedulerServer::start(config).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut first, _) = join_worker(
        sched.local_addr(),
        "flapping-host",
        default_probe(HostArch::Arm64, false),
    );
    let first_joined = Instant::now();
    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0xD7; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut first) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    send_frame(
        &mut first,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item.request_id,
            job_id,
            attempt: item.attempt,
            epoch: item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/ready.sock".into(),
            },
        }),
        2,
    );
    let ready = shared_log.wait_ready(job_id, 5_000);
    assert!(ready.ready, "{ready:?}");

    drop(first);
    wait_for_worker_count(&sched, 0, Duration::from_secs(1));
    thread::sleep(
        (first_joined + Duration::from_millis(1_000)).saturating_duration_since(Instant::now()),
    );
    let (second, _) = join_worker(
        sched.local_addr(),
        "flapping-host",
        default_probe(HostArch::Arm64, false),
    );
    let second_joined = Instant::now();
    drop(second);
    wait_for_worker_count(&sched, 0, Duration::from_secs(1));

    let past_first_lease = first_joined + Duration::from_millis(2_300);
    thread::sleep(past_first_lease.saturating_duration_since(Instant::now()));
    let q = shared_log.query_job(job_id);
    assert!(
        Instant::now() + Duration::from_millis(200) < second_joined + Duration::from_millis(2_000),
        "the host stalled past the second lease; nothing was tested"
    );
    assert_ne!(
        q.state,
        JobState::Exited,
        "the first session's lapse must not end a placement a later session holds"
    );

    let deadline = second_joined + Duration::from_secs(10);
    loop {
        let q = shared_log.query_job(job_id);
        if q.state == JobState::Exited {
            let exit = q.exit.expect("exit record");
            assert_eq!(exit.reason, ExitReason::Killed);
            assert_eq!(q.exit_count, 1);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the latest session's lapse never ended it: {q:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn renew(
    stream: &mut TcpStream,
    worker_id: u64,
    lease_term: LeaseTerm,
    corr: u64,
) -> LeaseRenewResponse {
    send_frame(
        stream,
        &WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
            worker_id,
            current_lease_term: lease_term,
            draining: false,
            drain_until_ms: 0,
        }),
        corr,
    );
    loop {
        if let (hdr, WorkerMessage::LeaseRenewResponse(resp)) = read_frame_with_hdr(stream)
            && hdr.correlation_id == corr
        {
            return resp;
        }
    }
}

#[test]
fn lease_renewal_keeps_a_session_live_and_refuses_stale_foreign_or_lapsed_terms() {
    const LEASE_MS: u64 = 600;
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.lease_duration_ms = LEASE_MS;
    cfg.fence_margin_ms = 150;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();
    let probe = default_probe(HostArch::Arm64, false);
    let (mut w, join) = join_worker(sched.local_addr(), "renew-a", probe.clone());
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));
    let (wid, term) = (join.worker_id, join.lease_term);

    assert_eq!(
        renew(&mut w, wid, term, 100),
        LeaseRenewResponse {
            worker_id: wid,
            lease_term: term,
            lease_duration_ms: LEASE_MS,
            fence_margin_ms: 150,
            accepted: true,
        }
    );
    assert!(!renew(&mut w, wid, LeaseTerm(term.0 + 1), 101).accepted);
    assert!(!renew(&mut w, wid + 1000, term, 102).accepted);

    let mut corr = 200;
    let mut keep_renewing = |w: &mut TcpStream, periods: u64| {
        let until = Instant::now() + Duration::from_millis(periods * LEASE_MS);
        while Instant::now() < until {
            corr += 1;
            assert!(renew(w, wid, term, corr).accepted, "live session refused");
            thread::sleep(Duration::from_millis(LEASE_MS / 4));
        }
    };
    keep_renewing(&mut w, 3);

    let now = now_unix_ms();
    let job = shared_log
        .append_create(
            None,
            make_create([0xE1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create after three lease periods")
        .job_id;
    match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => assert_eq!(b.items[0].job_id, job),
        other => panic!("a renewed worker must still be placed on, got {other:?}"),
    }

    keep_renewing(&mut w, 2);
    assert_eq!(
        sched
            .cancel_placement(job, Duration::from_millis(100))
            .unwrap(),
        CancelPlacementOutcome::TimedOutLeaseLive,
        "a placement on a renewed session must not be freed on its placement-time lease"
    );

    // Once the worker stops renewing and leaves the socket open, the scheduler closes the
    // lapsed session and its departure sweep ends the unready placement (`Failed`).
    wait_for_socket_eof(&mut w, Duration::from_secs(3));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let q = shared_log.query_job(job);
        if q.state == JobState::Exited {
            assert_eq!(q.exit.expect("exit record").reason, ExitReason::Failed);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "job never exited after w lease lapse: {q:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(sched.worker_count(), 0);

    let (mut w2, join2) = join_worker(sched.local_addr(), "renew-a", probe);
    assert_eq!(join2.worker_id, wid);
    assert!(join2.lease_term > term);
    assert!(
        !renew(&mut w2, wid, term, 1000).accepted,
        "old term is void"
    );
    assert!(renew(&mut w2, wid, join2.lease_term, 1001).accepted);
}

/// A session that renewed its lease and then dropped keeps its placements until the renewed lease
/// lapses, not the one it joined with, and then they end: the sweep is armed at the last renewal.
#[test]
fn departure_sweep_waits_for_the_renewed_lease_of_a_dropped_session() {
    const LEASE_MS: u64 = 1_000;
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.lease_duration_ms = LEASE_MS;
    cfg.fence_margin_ms = 250;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();
    let (mut w, join) = join_worker(
        sched.local_addr(),
        "renew-then-drop",
        default_probe(HostArch::Arm64, false),
    );
    let joined = Instant::now();
    let (wid, term) = (join.worker_id, join.lease_term);

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0xE2; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    send_frame(
        &mut w,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item.request_id,
            job_id,
            attempt: item.attempt,
            epoch: item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/ready.sock".into(),
            },
        }),
        2,
    );
    let ready = shared_log.wait_ready(job_id, 5_000);
    assert!(ready.ready, "{ready:?}");

    // Renew past the lease the session joined with, then drop the connection.
    let mut corr = 100;
    let mut last_renewal_sent = Instant::now();
    while Instant::now() < joined + Duration::from_millis(LEASE_MS + LEASE_MS / 2) {
        corr += 1;
        last_renewal_sent = Instant::now();
        assert!(
            renew(&mut w, wid, term, corr).accepted,
            "live session refused"
        );
        thread::sleep(Duration::from_millis(LEASE_MS / 4));
    }
    drop(w);
    wait_for_worker_count(&sched, 0, Duration::from_secs(1));

    // The scheduler counted the renewed lease from no earlier than the request was sent.
    let renewed_lapse = last_renewal_sent + Duration::from_millis(LEASE_MS);
    while Instant::now() + Duration::from_millis(100) < renewed_lapse {
        assert_ne!(
            shared_log.query_job(job_id).state,
            JobState::Exited,
            "a placement must outlive the dropped session's renewed lease"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let deadline = renewed_lapse + Duration::from_secs(10);
    loop {
        let q = shared_log.query_job(job_id);
        if q.state == JobState::Exited {
            let exit = q.exit.expect("exit record");
            assert_eq!(exit.reason, ExitReason::Killed);
            assert_eq!(q.exit_count, 1);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the renewed lease's lapse never ended it: {q:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn tunnel_key_is_shared_across_workers_and_rejoins_and_distinct_across_schedulers() {
    let sched1 = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start sched1");
    let probe = default_probe(HostArch::X86_64, false);

    let (w1, join1) = join_worker(sched1.local_addr(), "tk-worker-a", probe.clone());
    let (_w2, join2) = join_worker(sched1.local_addr(), "tk-worker-b", probe.clone());
    assert_ne!(join1.tunnel_key, [0u8; 32], "tunnel key must be non-zero");
    assert_eq!(
        join1.tunnel_key, join2.tunnel_key,
        "two workers joining one scheduler must receive the same tunnel key"
    );

    drop(w1);
    let (_w1_rejoin, join1_again) = join_worker(sched1.local_addr(), "tk-worker-a", probe.clone());
    assert_eq!(join1_again.worker_id, join1.worker_id);
    assert_eq!(
        join1_again.tunnel_key, join1.tunnel_key,
        "same worker rejoining must receive the same tunnel key"
    );

    let sched2 = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start sched2");
    let (_w3, join_other) = join_worker(sched2.local_addr(), "tk-worker-c", probe);
    assert_ne!(join_other.tunnel_key, [0u8; 32]);
    assert_ne!(
        join_other.tunnel_key, join1.tunnel_key,
        "distinct schedulers without a configured key must draw different keys"
    );
}

#[test]
fn cli_binary_tunnel_key_file_issues_configured_key_and_rejects_malformed_files() {
    fn encode_hex(bytes: &[u8], upper: bool) -> String {
        let alphabet: &[u8; 16] = if upper {
            b"0123456789ABCDEF"
        } else {
            b"0123456789abcdef"
        };
        let mut out = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            out.push(alphabet[(b >> 4) as usize] as char);
            out.push(alphabet[(b & 0x0f) as usize] as char);
        }
        out
    }

    let tmp = TempDir::new("rvisor-sched-tunnel-key");
    let probe = default_probe(HostArch::X86_64, false);

    // 1. Valid 64 lowercase hex chars + single trailing newline.
    let key_with_nl: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(11).wrapping_add(3));
    let hex_with_nl = encode_hex(&key_with_nl, false);
    let key_file_nl = tmp.0.join("tunnel-nl.key");
    fs::write(&key_file_nl, format!("{hex_with_nl}\n")).expect("write key_file_nl");

    let state_nl = tmp.0.join("state-nl");
    let addr_nl = tmp.0.join("sched-nl.addr");
    let mut sched_nl = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_nl)
            .arg("--addr-file")
            .arg(&addr_nl)
            .arg("--tunnel-key-file")
            .arg(&key_file_nl),
    );
    let sched_nl_addr = wait_for_addr_file(&addr_nl, Duration::from_secs(3));
    let addr_file_text = fs::read_to_string(&addr_nl).expect("read addr file");
    assert!(!addr_file_text.contains(&hex_with_nl));

    let stdout = sched_nl.0.as_mut().unwrap().stdout.take().unwrap();
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read listening line");
    assert_eq!(line.trim(), format!("listening={sched_nl_addr}"));
    assert!(!line.contains(&hex_with_nl));

    let (w1, join1) = join_worker(sched_nl_addr, "cli-tk-1", probe.clone());
    let (_w2, join2) = join_worker(sched_nl_addr, "cli-tk-2", probe.clone());
    assert_eq!(join1.tunnel_key, key_with_nl);
    assert_eq!(join2.tunnel_key, key_with_nl);
    drop(w1);
    let (_w1_again, join1_again) = join_worker(sched_nl_addr, "cli-tk-1", probe.clone());
    assert_eq!(join1_again.tunnel_key, key_with_nl);
    drop(sched_nl);

    // 2. Valid 64 uppercase hex chars without trailing newline.
    let key_no_nl: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(13).wrapping_add(5));
    let hex_no_nl = encode_hex(&key_no_nl, true);
    let key_file_no_nl = tmp.0.join("tunnel-no-nl.key");
    fs::write(&key_file_no_nl, &hex_no_nl).expect("write key_file_no_nl");

    let state_no_nl = tmp.0.join("state-no-nl");
    let addr_no_nl = tmp.0.join("sched-no-nl.addr");
    let _sched_no_nl = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_no_nl)
            .arg("--addr-file")
            .arg(&addr_no_nl)
            .arg("--tunnel-key-file")
            .arg(&key_file_no_nl),
    );
    let sched_no_nl_addr = wait_for_addr_file(&addr_no_nl, Duration::from_secs(3));
    let (_w3, join3) = join_worker(sched_no_nl_addr, "cli-tk-3", probe);
    assert_eq!(join3.tunnel_key, key_no_nl);

    // 3. Unreadable and malformed key files must fail at startup, name the flag and path,
    //    and never echo the file contents.
    let state_bad = tmp.0.join("state-bad");
    let run_bad = |path: &Path, secret_marker: Option<&str>, label: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_bad)
            .arg("--tunnel-key-file")
            .arg(path)
            .output()
            .expect("run scheduler with bad tunnel key file");
        assert!(
            !out.status.success(),
            "{label}: expected non-zero exit, got {:?}",
            out.status
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let path_str = path.display().to_string();
        assert!(
            stderr.contains("--tunnel-key-file"),
            "{label}: stderr must name --tunnel-key-file, got: {stderr}"
        );
        assert!(
            stderr.contains(&path_str),
            "{label}: stderr must name path {path_str}, got: {stderr}"
        );
        if let Some(marker) = secret_marker {
            assert!(
                !stderr.contains(marker) && !stdout.contains(marker),
                "{label}: output must not leak key contents; stderr={stderr:?} stdout={stdout:?}"
            );
        }
    };

    let missing_path = tmp.0.join("does-not-exist.key");
    run_bad(&missing_path, None, "missing file");

    let dir_path = tmp.0.join("is-a-dir");
    fs::create_dir_all(&dir_path).expect("create dir");
    run_bad(&dir_path, None, "directory path");

    let sample_prefix = &hex_with_nl[..16];
    let bad_cases: Vec<(&str, Vec<u8>, Option<&str>)> = vec![
        ("empty", Vec::new(), None),
        (
            "too-short",
            hex_with_nl.as_bytes()[..63].to_vec(),
            Some(sample_prefix),
        ),
        (
            "too-long",
            format!("{hex_with_nl}a").into_bytes(),
            Some(sample_prefix),
        ),
        (
            "two-newlines",
            format!("{hex_with_nl}\n\n").into_bytes(),
            Some(sample_prefix),
        ),
        (
            "crlf",
            format!("{hex_with_nl}\r\n").into_bytes(),
            Some(sample_prefix),
        ),
        (
            "leading-space",
            format!(" {hex_with_nl}").into_bytes(),
            Some(sample_prefix),
        ),
        (
            "trailing-space",
            format!("{hex_with_nl} \n").into_bytes(),
            Some(sample_prefix),
        ),
        (
            "non-hex",
            format!("{}g\n", &hex_with_nl[..63]).into_bytes(),
            Some(sample_prefix),
        ),
        ("non-utf8", vec![0xffu8; 64], None),
        ("all-zeros", "0".repeat(64).into_bytes(), Some("00000000")),
        (
            "all-zeros-nl",
            format!("{}\n", "0".repeat(64)).into_bytes(),
            Some("00000000"),
        ),
    ];

    for (name, bytes, marker) in bad_cases {
        let p = tmp.0.join(format!("bad-{name}.key"));
        fs::write(&p, bytes).expect("write bad key file");
        run_bad(&p, marker, name);
    }

    // 4. --help lists the flag and documents multi-scheduler sharing.
    let help = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(help.status.success());
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(help_stdout.contains("--tunnel-key-file"), "{help_stdout}");
    assert!(
        help_stdout.contains("more than one scheduler process"),
        "{help_stdout}"
    );
}

fn make_image_build_create(req_id: RequestId, deadline_unix_ms: u64) -> JobCreateRequest {
    let mut req = make_create(req_id, JobTier::OnDemand, deadline_unix_ms);
    req.kind = JobKind::ImageBuild;
    req.spec_digest = [0x42; 32];
    req.manifest_digest = [0u8; 32];
    req
}

#[test]
fn exit_report_result_recorded_on_non_zero_and_skipped_on_zero_in_embedded_and_remote_modes() {
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let result_blob = BlobId::new(tag, [0x9A; 32]);

    // 1. Embedded log mode: non-zero result is recorded before exit + ack; zero result records nothing.
    {
        let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
            .expect("start embedded scheduler");
        let shared_log = sched.shared_log().expect("embedded log").clone();
        let (mut w, join) = join_worker(
            sched.local_addr(),
            "result-worker-embedded",
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        // Job A: non-zero result on ImageBuild.
        let job_a = shared_log
            .append_create(None, make_image_build_create([0xA1; 16], now + 60_000), now)
            .expect("create job_a")
            .job_id;
        let item_a = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch for job_a, got {other:?}"),
        };
        assert_eq!(item_a.job_id, job_a);

        let report_a = ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job_a,
                worker_id: join.worker_id,
                epoch: item_a.epoch,
                attempt: item_a.attempt,
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: now + 100,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join.lease_term,
            result: result_blob,
        };
        send_frame(&mut w, &WorkerMessage::ExitReport(report_a), 10);
        match read_frame(&mut w) {
            WorkerMessage::ExitAck {
                job_id,
                attempt,
                epoch,
            } => {
                assert_eq!(job_id, job_a);
                assert_eq!(attempt, item_a.attempt);
                assert_eq!(epoch, item_a.epoch);
            }
            other => panic!("expected ExitAck for job_a, got {other:?}"),
        }
        let qa = shared_log.query_job(job_a);
        assert_eq!(qa.state, JobState::Exited);
        assert_eq!(qa.result, Some(result_blob));
        assert!(
            shared_log
                .live_job_roots()
                .iter()
                .any(|r| r.job_id == job_a && r.result_blob == Some(result_blob))
        );

        // Idempotent retry of the same ExitReport succeeds and acks again.
        send_frame(&mut w, &WorkerMessage::ExitReport(report_a), 11);
        match read_frame(&mut w) {
            WorkerMessage::ExitAck { job_id, .. } => assert_eq!(job_id, job_a),
            other => panic!("expected ExitAck on retry for job_a, got {other:?}"),
        }

        // Job B: zero result takes existing path and leaves result as None.
        let job_b = shared_log
            .append_create(
                None,
                make_create([0xA2; 16], JobTier::OnDemand, now + 60_000),
                now,
            )
            .expect("create job_b")
            .job_id;
        let item_b = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch for job_b, got {other:?}"),
        };
        assert_eq!(item_b.job_id, job_b);

        let report_b = ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job_b,
                worker_id: join.worker_id,
                epoch: item_b.epoch,
                attempt: item_b.attempt,
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: now + 200,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join.lease_term,
            result: BlobId::ZERO,
        };
        send_frame(&mut w, &WorkerMessage::ExitReport(report_b), 12);
        match read_frame(&mut w) {
            WorkerMessage::ExitAck { job_id, .. } => assert_eq!(job_id, job_b),
            other => panic!("expected ExitAck for job_b, got {other:?}"),
        }
        let qb = shared_log.query_job(job_b);
        assert_eq!(qb.state, JobState::Exited);
        assert_eq!(qb.result, None);
    }

    // 2. Remote log mode: non-zero result flows over LogClient::append_exit_with_result.
    {
        let tmp = TempDir::new("rvisor-sched-remote-result");
        let shard_log =
            ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(3)).expect("open shard log");
        let shared_log = SharedShardLog::new(shard_log);
        let mut log_server = LogServer::bind("127.0.0.1:0", shared_log).expect("bind LogServer");
        let log_addr = log_server.local_addr();

        let sched =
            SchedulerServer::start(SchedulerConfig::remote("127.0.0.1:0", log_addr.to_string()))
                .expect("start remote scheduler");
        let (mut w, join) = join_worker(
            sched.local_addr(),
            "result-worker-remote",
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));

        let mut client = LogClient::connect(log_addr, Duration::from_secs(5)).expect("log client");
        let now = now_unix_ms();
        let job_r = client
            .append_create(
                Some(LeaderTerm(3)),
                make_image_build_create([0xA3; 16], now + 60_000),
                now,
            )
            .unwrap()
            .unwrap()
            .job_id;
        let item_r = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch for job_r, got {other:?}"),
        };
        assert_eq!(item_r.job_id, job_r);

        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: job_r,
                    worker_id: join.worker_id,
                    epoch: item_r.epoch,
                    attempt: item_r.attempt,
                    exit_code: 0,
                    reason: ExitReason::Exited,
                    exited_at_unix_ms: now + 100,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: result_blob,
            }),
            20,
        );
        match read_frame(&mut w) {
            WorkerMessage::ExitAck { job_id, .. } => assert_eq!(job_id, job_r),
            other => panic!("expected ExitAck for remote job_r, got {other:?}"),
        }
        let qr = client.query_job(job_r).expect("query remote job_r");
        assert_eq!(qr.state, JobState::Exited);
        assert_eq!(qr.result, Some(result_blob));

        drop(client);
        drop(w);
        drop(sched);
        log_server.shutdown();
    }
}

#[test]
fn stale_exit_report_with_result_does_not_poison_current_placement_result() {
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let r_stale = BlobId::new(tag, [0x91; 32]);
    let r_current = BlobId::new(tag, [0x92; 32]);

    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w_old, join_old) = join_worker(
        sched.local_addr(),
        "stale-result-worker-a",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(None, make_image_build_create([0xA5; 16], now + 60_000), now)
        .expect("create job")
        .job_id;
    let item_old = match read_frame(&mut w_old) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on worker A, got {other:?}"),
    };
    assert_eq!(item_old.job_id, job_id);

    // Worker B joins and Worker A accepts cancel_placement so the job re-places onto worker B
    // at a higher epoch while worker A still holds the stale attempt.
    let (mut w_cur, join_cur) = join_worker(
        sched.local_addr(),
        "stale-result-worker-b",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(1));
    let mut w_old_cancel = w_old.try_clone().expect("clone w_old");
    let responder = thread::spawn(move || {
        let (hdr, msg) = read_frame_with_hdr(&mut w_old_cancel);
        match msg {
            WorkerMessage::CancelRequest(req) => {
                send_frame(
                    &mut w_old_cancel,
                    &WorkerMessage::CancelResponse(CancelResponse {
                        request_id: req.request_id,
                        attempt: req.attempt,
                        status: CancelStatus::Cancelled,
                    }),
                    hdr.correlation_id,
                );
            }
            other => panic!("expected CancelRequest on worker A, got {other:?}"),
        }
    });
    let cancel_res = sched
        .cancel_placement(job_id, Duration::from_secs(2))
        .expect("cancel placement");
    responder.join().unwrap();
    assert_eq!(cancel_res, CancelPlacementOutcome::CancelledAndRequeued);
    let item_cur = match read_frame(&mut w_cur) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected re-placed SpawnBatch on worker B, got {other:?}"),
    };
    assert_eq!(item_cur.job_id, job_id);
    assert!(item_cur.epoch > item_old.epoch);

    // Worker A returns and sends its stale ExitReport carrying r_stale: acked without poisoning.
    drop(w_old);
    let (mut w_old_rejoin, join_old_rejoin) = join_worker(
        sched.local_addr(),
        "stale-result-worker-a",
        default_probe(HostArch::Arm64, false),
    );
    assert_eq!(join_old_rejoin.worker_id, join_old.worker_id);

    send_frame(
        &mut w_old_rejoin,
        &WorkerMessage::ExitReport(ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: join_old.worker_id,
                epoch: item_old.epoch,
                attempt: item_old.attempt,
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: now + 300,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join_old_rejoin.lease_term,
            result: r_stale,
        }),
        40,
    );
    assert_eq!(
        read_frame(&mut w_old_rejoin),
        WorkerMessage::ExitAck {
            job_id,
            attempt: item_old.attempt,
            epoch: item_old.epoch,
        }
    );
    let mid = shared_log.query_job(job_id);
    assert_eq!(mid.state, JobState::Placed);
    assert_eq!(mid.result, None);

    // Current placement exits with r_current: recorded with r_current and acknowledged.
    send_frame(
        &mut w_cur,
        &WorkerMessage::ExitReport(ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: join_cur.worker_id,
                epoch: item_cur.epoch,
                attempt: item_cur.attempt,
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: now + 400,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join_cur.lease_term,
            result: r_current,
        }),
        41,
    );
    assert_eq!(
        read_frame(&mut w_cur),
        WorkerMessage::ExitAck {
            job_id,
            attempt: item_cur.attempt,
            epoch: item_cur.epoch,
        }
    );
    let done = shared_log.query_job(job_id);
    assert_eq!(done.state, JobState::Exited);
    assert_eq!(done.result, Some(r_current));
}

#[test]
fn exit_report_with_failing_append_exit_neither_records_result_nor_acks_until_retry() {
    use rvisor_infra_log::rpc::{
        ControlMessage, RpcError, read_control_frame, write_control_frame,
    };
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    struct FailFirstExitProxy {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        failed: Arc<AtomicUsize>,
        accept: Option<thread::JoinHandle<()>>,
    }
    impl Drop for FailFirstExitProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.accept.take() {
                let _ = h.join();
            }
        }
    }

    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let result_blob = BlobId::new(tag, [0x9B; 32]);

    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
    let upstream = log_server.local_addr();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let proxy_addr = listener.local_addr().expect("proxy addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let failed_bg = Arc::clone(&failed);
    let accept = thread::spawn(move || {
        let mut conns = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    let _ = client.set_read_timeout(Some(Duration::from_millis(100)));
                    let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
                    let stop_c = Arc::clone(&stop_bg);
                    let failed_c = Arc::clone(&failed_bg);
                    conns.push(thread::spawn(move || {
                        let Ok(mut backend) = TcpStream::connect(upstream) else {
                            return;
                        };
                        let _ = backend.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = backend.set_write_timeout(Some(Duration::from_secs(5)));
                        while !stop_c.load(Ordering::Acquire) {
                            let (hdr, msg) = match read_control_frame(&mut client) {
                                Ok(v) => v,
                                Err(RpcError::Io(e))
                                    if matches!(
                                        e.kind(),
                                        ErrorKind::WouldBlock | ErrorKind::TimedOut
                                    ) =>
                                {
                                    continue;
                                }
                                Err(_) => break,
                            };
                            if matches!(msg, ControlMessage::AppendExit { .. })
                                && failed_c.fetch_add(1, Ordering::AcqRel) == 0
                            {
                                let err = ControlMessage::AppendExitReply {
                                    outcome: None,
                                    error: Some("simulated log failure".into()),
                                };
                                let _ = write_control_frame(&mut client, hdr.correlation_id, &err);
                                continue;
                            }
                            if write_control_frame(&mut backend, hdr.correlation_id, &msg).is_err()
                            {
                                break;
                            }
                            let Ok((rhdr, reply)) = read_control_frame(&mut backend) else {
                                break;
                            };
                            if write_control_frame(&mut client, rhdr.correlation_id, &reply)
                                .is_err()
                            {
                                break;
                            }
                        }
                    }));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        for h in conns {
            let _ = h.join();
        }
    });
    let proxy = FailFirstExitProxy {
        addr: proxy_addr,
        stop,
        failed,
        accept: Some(accept),
    };

    let sched = SchedulerServer::start(SchedulerConfig::remote(
        "127.0.0.1:0",
        proxy.addr.to_string(),
    ))
    .expect("start scheduler");

    let (mut w, join) = join_worker(
        sched.local_addr(),
        "result-fail-worker",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(None, make_image_build_create([0xA4; 16], now + 60_000), now)
        .expect("create job")
        .job_id;
    let item = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(item.job_id, job_id);

    let report = ExitReport {
        record: ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: join.worker_id,
            epoch: item.epoch,
            attempt: item.attempt,
            exit_code: 0,
            reason: ExitReason::Exited,
            exited_at_unix_ms: now + 100,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        lease_term: join.lease_term,
        result: result_blob,
    };

    // With AppendExit failing, scheduler must NOT record exit/result and must NOT send ExitAck.
    send_frame(&mut w, &WorkerMessage::ExitReport(report), 30);
    assert!(
        try_read_frame(&mut w, Duration::from_millis(150)).is_none(),
        "ExitAck must not be sent when AppendExit fails"
    );
    assert_eq!(proxy.failed.load(Ordering::Acquire), 1);
    let q_before = shared_log.query_job(job_id);
    assert_ne!(q_before.state, JobState::Exited);
    assert_eq!(q_before.exit, None);
    assert_eq!(q_before.result, None);

    // Retrying the same ExitReport succeeds, records exit+result, and receives ExitAck.
    send_frame(&mut w, &WorkerMessage::ExitReport(report), 31);
    match read_frame(&mut w) {
        WorkerMessage::ExitAck {
            job_id: ack_job,
            attempt,
            epoch,
        } => {
            assert_eq!(ack_job, job_id);
            assert_eq!(attempt, item.attempt);
            assert_eq!(epoch, item.epoch);
        }
        other => panic!("expected ExitAck on retry, got {other:?}"),
    }
    let q_after = shared_log.query_job(job_id);
    assert_eq!(q_after.state, JobState::Exited);
    assert!(q_after.exit.is_some());
    assert_eq!(q_after.result, Some(result_blob));

    drop(w);
    drop(sched);
    drop(proxy);
    log_server.shutdown();
}

#[test]
fn scheduler_sets_placed_at_unix_ms_and_forwards_environment_and_mesh_ids() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let log = sched.shared_log().expect("embedded log").clone();

    let (mut w, join) = join_worker(
        sched.local_addr(),
        "env-mesh-worker",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let mesh_ids = rvisor_protocol::canonical_mesh_ids(&[
        rvisor_protocol::MESH_ID_BIT | 99,
        rvisor_protocol::MESH_ID_BIT | 7,
        rvisor_protocol::MESH_ID_BIT | 42,
    ])
    .expect("canonical mesh ids");
    let before = now_unix_ms();
    let mut req = make_create([0xE9; 16], JobTier::OnDemand, before + 60_000);
    req.environment_id = 77;
    req.mesh_ids = mesh_ids;
    req.attribution_id = [0x5A; 16];

    let job_id = log
        .append_create(None, req, before)
        .expect("append create")
        .job_id;

    let item = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            batch.items[0]
        }
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    let after = now_unix_ms();

    assert_eq!(item.job_id, job_id);
    assert_eq!(item.environment_id, 77);
    assert_eq!(item.mesh_ids, mesh_ids);

    let queried = log.query_job(job_id);
    let placement = queried.placement.expect("placement recorded in log");
    assert_eq!(placement.worker_id, join.worker_id);
    assert!(
        placement.placed_at_unix_ms > 0,
        "placed_at_unix_ms must be non-zero"
    );
    assert!(
        placement.placed_at_unix_ms >= before && placement.placed_at_unix_ms <= after,
        "placed_at_unix_ms={} must lie in [{before}, {after}]",
        placement.placed_at_unix_ms
    );

    drop(w);
    drop(sched);
}

#[test]
fn join_tunnel_addr_is_carried_to_summaries_and_invalid_values_are_refused() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    // 1. Unparseable, unspecified-IP, and port-0 tunnel_addr values are refused cleanly
    //    without sending JoinResponse or registering the worker.
    for (idx, bad) in [
        "not-a-socket-addr",
        "worker.local:45000",
        "10.0.0.1",
        "0.0.0.0:45000",
        "[::]:45000",
        "[::ffff:0.0.0.0]:45000",
        "10.0.0.1:0",
        "[fd00::1]:0",
    ]
    .into_iter()
    .enumerate()
    {
        let mut s = TcpStream::connect(sched.local_addr()).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        send_frame(
            &mut s,
            &WorkerMessage::JoinRequest(JoinRequest {
                min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
                identity: format!("bad-tunnel-{idx}"),
                listen_addr: "127.0.0.1:41000".into(),
                tunnel_addr: bad.into(),
                probe: default_probe(HostArch::X86_64, false),
            }),
            1,
        );
        let mut byte = [0u8; 1];
        assert_eq!(
            s.read(&mut byte).unwrap_or(0),
            0,
            "invalid tunnel_addr {bad:?} must close stream without JoinResponse"
        );
        assert_eq!(
            sched.worker_count(),
            0,
            "invalid tunnel_addr {bad:?} must not register a worker"
        );
    }

    // 2. Empty, valid IPv4, and valid IPv6 tunnel_addr values join and propagate into
    //    both scheduler summaries and the log server worker directory.
    let mut conns = Vec::new();
    let expected = [
        ("tunnel-empty", ""),
        ("tunnel-v4", "10.0.0.7:45000"),
        ("tunnel-v6", "[fd00::7]:45000"),
    ];
    for (id, tunnel_addr) in expected {
        let mut s = TcpStream::connect(sched.local_addr()).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        send_frame(
            &mut s,
            &WorkerMessage::JoinRequest(JoinRequest {
                min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
                identity: id.into(),
                listen_addr: "127.0.0.1:41001".into(),
                tunnel_addr: tunnel_addr.into(),
                probe: default_probe(HostArch::X86_64, false),
            }),
            1,
        );
        match read_frame(&mut s) {
            WorkerMessage::JoinResponse(_) => {}
            other => panic!("expected JoinResponse for {id}, got {other:?}"),
        }
        conns.push(s);
    }

    wait_for_worker_count(&sched, 3, Duration::from_secs(2));
    for (id, want) in expected {
        let sched_w = sched
            .workers()
            .into_iter()
            .find(|w| w.identity == id)
            .expect("worker in scheduler summaries");
        assert_eq!(sched_w.tunnel_addr, want);

        let log_w = shared_log
            .list_workers()
            .into_iter()
            .find(|w| w.identity == id)
            .expect("worker in log directory");
        assert_eq!(log_w.tunnel_addr, want);
    }

    drop(conns);
    drop(sched);
}

#[test]
fn sandbox_moved_exit_report_with_stop_manifest_records_owner_and_last_snapshot() {
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m2 = BlobId::new(tag, [0x9C; 32]);

    // 1. Embedded log mode.
    {
        let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
            .expect("start embedded scheduler");
        let shared_log = sched.shared_log().expect("embedded log").clone();
        let (mut w, join) = join_worker(
            sched.local_addr(),
            "stop-manifest-worker-embedded",
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        let req = make_create([0xA6; 16], JobTier::OnDemand, now + 60_000);
        let tenant_id = req.tenant_id;
        let job_id = shared_log
            .append_create(None, req, now)
            .expect("create sandbox")
            .job_id;
        let item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch, got {other:?}"),
        };
        assert_eq!(item.job_id, job_id);

        let report = ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: join.worker_id,
                epoch: item.epoch,
                attempt: item.attempt,
                exit_code: 0,
                reason: ExitReason::Moved,
                exited_at_unix_ms: now + 100,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join.lease_term,
            result: m2,
        };
        send_frame(&mut w, &WorkerMessage::ExitReport(report), 50);
        assert_eq!(
            read_frame(&mut w),
            WorkerMessage::ExitAck {
                job_id,
                attempt: item.attempt,
                epoch: item.epoch,
            }
        );

        let q = shared_log.query_job(job_id);
        assert_eq!(q.state, JobState::Exited);
        assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
        assert_eq!(q.last_snapshot, Some(m2.digest));
        assert_eq!(q.last_snapshot_incarnation, 1);
        assert_eq!(q.result, None);
        assert!(shared_log.manifest_owned(tenant_id, &m2.digest));

        // Duplicate retry of the same Moved ExitReport still gets ExitAck.
        send_frame(&mut w, &WorkerMessage::ExitReport(report), 51);
        assert_eq!(
            read_frame(&mut w),
            WorkerMessage::ExitAck {
                job_id,
                attempt: item.attempt,
                epoch: item.epoch,
            }
        );
    }

    // 2. Remote log mode.
    {
        let tmp = TempDir::new("rvisor-sched-remote-stop-manifest");
        let shard_log =
            ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(3)).expect("open shard log");
        let shared_log = SharedShardLog::new(shard_log);
        let mut log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
        let log_addr = log_server.local_addr();

        let sched =
            SchedulerServer::start(SchedulerConfig::remote("127.0.0.1:0", log_addr.to_string()))
                .expect("start remote scheduler");
        let (mut w, join) = join_worker(
            sched.local_addr(),
            "stop-manifest-worker-remote",
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));

        let mut client = LogClient::connect(log_addr, Duration::from_secs(5)).expect("log client");
        let now = now_unix_ms();
        let req = make_create([0xA7; 16], JobTier::OnDemand, now + 60_000);
        let tenant_id = req.tenant_id;
        let job_id = client
            .append_create(Some(LeaderTerm(3)), req, now)
            .unwrap()
            .unwrap()
            .job_id;
        let item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch, got {other:?}"),
        };

        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item.epoch,
                    attempt: item.attempt,
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: now + 100,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: m2,
            }),
            52,
        );
        assert_eq!(
            read_frame(&mut w),
            WorkerMessage::ExitAck {
                job_id,
                attempt: item.attempt,
                epoch: item.epoch,
            }
        );

        let q = client.query_job(job_id).expect("query remote job");
        assert_eq!(q.state, JobState::Exited);
        assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
        assert_eq!(q.last_snapshot, Some(m2.digest));
        assert_eq!(q.last_snapshot_incarnation, 1);
        assert_eq!(q.result, None);
        assert!(shared_log.manifest_owned(tenant_id, &m2.digest));

        drop(client);
        drop(w);
        drop(sched);
        log_server.shutdown();
    }
}

#[test]
fn sandbox_exit_after_api_stop_and_manifest_delete_acks_without_resurrecting_manifest() {
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m2 = BlobId::new(tag, [0x9D; 32]);

    for remote in [false, true] {
        let tmp = TempDir::new("rvisor-sched-stop-del-race");
        let (sched, shared_log, mut log_server) = if remote {
            let shard_log =
                ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(3)).expect("open shard log");
            let shared_log = SharedShardLog::new(shard_log);
            let log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
            let sched = SchedulerServer::start(SchedulerConfig::remote(
                "127.0.0.1:0",
                log_server.local_addr().to_string(),
            ))
            .expect("start remote scheduler");
            (sched, shared_log, Some(log_server))
        } else {
            let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
                .expect("start embedded scheduler");
            let shared_log = sched.shared_log().expect("embedded log").clone();
            (sched, shared_log, None)
        };

        let (mut w, join) = join_worker(
            sched.local_addr(),
            if remote {
                "stop-del-remote"
            } else {
                "stop-del-embedded"
            },
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        let req = make_create([0xB1; 16], JobTier::OnDemand, now + 60_000);
        let tenant_id = req.tenant_id;
        let job_id = shared_log
            .append_create(None, req, now)
            .expect("create sandbox")
            .job_id;
        let item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch, got {other:?}"),
        };
        assert_eq!(item.job_id, job_id);
        assert_eq!(shared_log.list_workers()[0].active_jobs, 1);

        // API records M2 ownership and Moved exit (without result), then tenant deletes M2.
        shared_log
            .record_manifest_owner(job_id, m2.digest, 1)
            .expect("record M2 owner");
        let term = shared_log.ping().1;
        shared_log
            .append_exit(
                term,
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item.epoch,
                    attempt: item.attempt,
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: now + 50,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
            .expect("API append_exit Moved");
        assert!(
            shared_log
                .remove_manifest_owner(tenant_id, m2.digest)
                .expect("remove M2 owner")
        );

        // Delayed worker ExitReport(Moved, M2) arrives: must be acknowledged, must NOT resurrect
        // M2, and must release the scheduler's tracked placement state.
        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item.epoch,
                    attempt: item.attempt,
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: now + 60,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: m2,
            }),
            60,
        );
        assert_eq!(
            try_read_frame(&mut w, Duration::from_secs(2)),
            Some(WorkerMessage::ExitAck {
                job_id,
                attempt: item.attempt,
                epoch: item.epoch,
            }),
            "remote={remote}: expected ExitAck for delayed Moved report after delete"
        );

        let q = shared_log.query_job(job_id);
        assert_eq!(q.state, JobState::Exited);
        assert_eq!(q.last_snapshot, None);
        assert_eq!(q.result, None);
        assert!(!shared_log.manifest_owned(tenant_id, &m2.digest));
        assert!(
            !shared_log
                .live_job_roots()
                .iter()
                .any(|r| r.manifest_blob == Some(m2) || r.result_blob == Some(m2))
        );
        assert_eq!(
            shared_log.list_workers()[0].active_jobs,
            0,
            "remote={remote}: placement reservation must be released"
        );

        drop(w);
        drop(sched);
        if let Some(ref mut srv) = log_server {
            srv.shutdown();
        }
    }
}

#[test]
fn sandbox_exit_with_invalid_or_unexpected_result_is_recorded_without_result_and_acked() {
    let idx_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let data_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data);
    let valid_blob = BlobId::new(idx_tag, [0x9E; 32]);
    let wrong_class_blob = BlobId::new(data_tag, [0x9F; 32]);
    let bad_alg_blob = BlobId::new(BlobTag(9), [0xA0; 32]);
    let reserved_bits_blob = BlobId::new(BlobTag(0x91), [0xA1; 32]);

    for remote in [false, true] {
        let tmp = TempDir::new("rvisor-sched-bad-exit-result");
        let (sched, shared_log, mut log_server) = if remote {
            let shard_log =
                ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(3)).expect("open shard log");
            let shared_log = SharedShardLog::new(shard_log);
            let log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
            let sched = SchedulerServer::start(SchedulerConfig::remote(
                "127.0.0.1:0",
                log_server.local_addr().to_string(),
            ))
            .expect("start remote scheduler");
            (sched, shared_log, Some(log_server))
        } else {
            let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
                .expect("start embedded scheduler");
            let shared_log = sched.shared_log().expect("embedded log").clone();
            (sched, shared_log, None)
        };

        let (mut w, join) = join_worker(
            sched.local_addr(),
            if remote {
                "bad-res-remote"
            } else {
                "bad-res-embedded"
            },
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        // 1. Sandbox Killed exit carrying a non-zero valid result -> recorded without result and acked.
        // 2. Sandbox Moved exit carrying wrong-class result -> recorded without result and acked.
        // 3. Sandbox Moved exit carrying unknown-algorithm result -> recorded without result and acked.
        // 4. Sandbox Moved exit carrying reserved bits in tag (0x91) -> recorded without result and acked.
        let cases = [
            ([0xB2; 16], ExitReason::Killed, valid_blob, 70u64),
            ([0xB3; 16], ExitReason::Moved, wrong_class_blob, 71u64),
            ([0xB4; 16], ExitReason::Moved, bad_alg_blob, 72u64),
            ([0xB8; 16], ExitReason::Moved, reserved_bits_blob, 73u64),
        ];
        for (req_id, reason, result, corr) in cases {
            let req = make_create(req_id, JobTier::OnDemand, now + 60_000);
            let tenant_id = req.tenant_id;
            let job_id = shared_log
                .append_create(None, req, now)
                .expect("create sandbox")
                .job_id;
            let item = match read_frame(&mut w) {
                WorkerMessage::SpawnBatch(b) => b.items[0],
                other => panic!("expected SpawnBatch, got {other:?}"),
            };
            send_frame(
                &mut w,
                &WorkerMessage::ExitReport(ExitReport {
                    record: ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id,
                        worker_id: join.worker_id,
                        epoch: item.epoch,
                        attempt: item.attempt,
                        exit_code: if reason == ExitReason::Killed { -9 } else { 0 },
                        reason,
                        exited_at_unix_ms: now + 100,
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    },
                    lease_term: join.lease_term,
                    result,
                }),
                corr,
            );
            assert_eq!(
                try_read_frame(&mut w, Duration::from_secs(2)),
                Some(WorkerMessage::ExitAck {
                    job_id,
                    attempt: item.attempt,
                    epoch: item.epoch,
                }),
                "remote={remote} reason={reason:?}: expected ExitAck"
            );
            let q = shared_log.query_job(job_id);
            assert_eq!(q.state, JobState::Exited);
            assert_eq!(q.exit.map(|e| e.reason), Some(reason));
            assert_eq!(q.last_snapshot, None);
            assert_eq!(q.result, None);
            assert!(!shared_log.manifest_owned(tenant_id, &result.digest));
            assert_eq!(shared_log.list_workers()[0].active_jobs, 0);
        }

        // 4. ImageBuild keeps its current rules: a wrong-tag receipt is NOT stripped/acked.
        let build_job = shared_log
            .append_create(None, make_image_build_create([0xB5; 16], now + 60_000), now)
            .expect("create image build")
            .job_id;
        let build_item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch for build, got {other:?}"),
        };
        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: build_job,
                    worker_id: join.worker_id,
                    epoch: build_item.epoch,
                    attempt: build_item.attempt,
                    exit_code: 0,
                    reason: ExitReason::Exited,
                    exited_at_unix_ms: now + 110,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: wrong_class_blob,
            }),
            74,
        );
        assert_eq!(
            try_read_frame(&mut w, Duration::from_millis(200)),
            None,
            "remote={remote}: ImageBuild with invalid result tag must keep current refusal rule"
        );
        assert_eq!(shared_log.query_job(build_job).state, JobState::Placed);

        drop(w);
        drop(sched);
        if let Some(ref mut srv) = log_server {
            srv.shutdown();
        }
    }
}

#[test]
fn stale_sandbox_moved_exit_report_with_manifest_acks_without_recording_manifest() {
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m_stale = BlobId::new(tag, [0xA1; 32]);

    for remote in [false, true] {
        let tmp = TempDir::new("rvisor-sched-stale-moved-manifest");
        let (sched, shared_log, mut log_server) = if remote {
            let shard_log =
                ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(3)).expect("open shard log");
            let shared_log = SharedShardLog::new(shard_log);
            let log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
            let sched = SchedulerServer::start(SchedulerConfig::remote(
                "127.0.0.1:0",
                log_server.local_addr().to_string(),
            ))
            .expect("start remote scheduler");
            (sched, shared_log, Some(log_server))
        } else {
            let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
                .expect("start embedded scheduler");
            let shared_log = sched.shared_log().expect("embedded log").clone();
            (sched, shared_log, None)
        };

        let (mut w, join) = join_worker(
            sched.local_addr(),
            if remote {
                "stale-moved-remote"
            } else {
                "stale-moved-embedded"
            },
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        let req = make_create([0xB6; 16], JobTier::OnDemand, now + 60_000);
        let tenant_id = req.tenant_id;
        let job_id = shared_log
            .append_create(None, req, now)
            .expect("create sandbox")
            .job_id;
        let item1 = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch 1, got {other:?}"),
        };

        // Stop incarnation 1, then resume into incarnation 2 so the live placement has a newer epoch.
        let m1 = BlobId::new(tag, [0xA2; 32]);
        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item1.epoch,
                    attempt: item1.attempt,
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: now + 50,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: m1,
            }),
            80,
        );
        assert_eq!(
            read_frame(&mut w),
            WorkerMessage::ExitAck {
                job_id,
                attempt: item1.attempt,
                epoch: item1.epoch,
            }
        );

        let mut resume_req = make_create([0xB7; 16], JobTier::OnDemand, now + 60_000);
        resume_req.flags = CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        );
        resume_req.job_id = job_id;
        resume_req.manifest_digest = m1.digest;
        shared_log
            .append_create(None, resume_req, now + 60)
            .expect("resume sandbox");
        let item2 = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch 2, got {other:?}"),
        };
        assert!(item2.epoch > item1.epoch);

        // Send a stale Moved exit report for incarnation 1's older epoch carrying m_stale.
        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item1.epoch,
                    attempt: item1.attempt,
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: now + 70,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: m_stale,
            }),
            81,
        );
        assert_eq!(
            try_read_frame(&mut w, Duration::from_secs(2)),
            Some(WorkerMessage::ExitAck {
                job_id,
                attempt: item1.attempt,
                epoch: item1.epoch,
            }),
            "remote={remote}: stale Moved report must be acknowledged"
        );

        let q = shared_log.query_job(job_id);
        assert_eq!(q.state, JobState::Placed);
        assert_eq!(q.placement.map(|p| p.epoch), Some(item2.epoch));
        assert_eq!(q.last_snapshot, Some(m1.digest));
        assert_eq!(q.last_snapshot_incarnation, 1);
        assert!(!shared_log.manifest_owned(tenant_id, &m_stale.digest));
        assert_eq!(shared_log.list_workers()[0].active_jobs, 1);

        drop(w);
        drop(sched);
        if let Some(ref mut srv) = log_server {
            srv.shutdown();
        }
    }
}

#[test]
fn untracked_image_build_exit_report_preserves_receipt_after_restart_list_placed_jobs_failure() {
    restart_and_report_exit(
        make_image_build_create([0xC7; 16], now_unix_ms() + 60_000),
        ExitReason::Exited,
        RestartFault::ListJobs,
    );
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum RestartFault {
    None,
    ListJobs,
    ListJobsAndQuery,
}

fn vivid_restart_request() -> JobCreateRequest {
    JobCreateRequest {
        runtime: rvisor_protocol::JobRuntime::Vivid,
        ..make_create([48; 16], JobTier::Spot, now_unix_ms() + 60_000)
    }
}

#[test]
fn vivid_moved_after_restart_with_reloaded_placement() {
    restart_and_report_exit(
        vivid_restart_request(),
        ExitReason::Moved,
        RestartFault::None,
    );
}

#[test]
fn vivid_moved_after_restart_with_failed_listing() {
    restart_and_report_exit(
        vivid_restart_request(),
        ExitReason::Moved,
        RestartFault::ListJobs,
    );
}

#[test]
fn image_build_moved_after_restart_with_failed_listing() {
    restart_and_report_exit(
        make_image_build_create([0xC7; 16], now_unix_ms() + 60_000),
        ExitReason::Moved,
        RestartFault::ListJobs,
    );
}

#[test]
fn vivid_moved_retries_after_failed_lookup() {
    restart_and_report_exit(
        vivid_restart_request(),
        ExitReason::Moved,
        RestartFault::ListJobsAndQuery,
    );
}

fn restart_and_report_exit(request: JobCreateRequest, reason: ExitReason, fault: RestartFault) {
    use rvisor_infra_log::rpc::{
        ControlMessage, RpcError, read_control_frame, write_control_frame,
    };
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    struct FailListJobsProxy {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        failed: Arc<AtomicUsize>,
        failed_queries: Arc<AtomicUsize>,
        accept: Option<thread::JoinHandle<()>>,
    }
    impl Drop for FailListJobsProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.accept.take() {
                let _ = h.join();
            }
        }
    }

    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let receipt = BlobId::new(tag, [0xC7; 32]);

    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(3)));
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
    let upstream = log_server.local_addr();

    let probe = HostProbe {
        has_kvm: true,
        vivid: true,
        vivid_partial_restore: true,
        ..default_probe(HostArch::Arm64, false)
    };
    let sched1 =
        SchedulerServer::start(SchedulerConfig::remote("127.0.0.1:0", upstream.to_string()))
            .expect("start sched1");
    let (mut w1, join1) = join_worker(sched1.local_addr(), "restart-worker", probe.clone());
    wait_for_worker_count(&sched1, 1, Duration::from_secs(1));
    let now = now_unix_ms();

    let job_id = shared_log
        .append_create(None, request, now)
        .expect("create image build")
        .job_id;
    let item = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(item.job_id, job_id);

    // The scheduler goes first, as in a restart. A session that ends while its scheduler
    // still runs unregisters the worker from the log, and the next scheduler would then give
    // the same identity a new id, under which it could not report for the placement.
    drop(sched1);
    drop(w1);

    let fail_queries = Arc::new(AtomicBool::new(fault == RestartFault::ListJobsAndQuery));
    let fail_queries_bg = Arc::clone(&fail_queries);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let proxy_addr = listener.local_addr().expect("proxy addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let failed_bg = Arc::clone(&failed);
    let failed_queries = Arc::new(AtomicUsize::new(0));
    let failed_queries_bg = Arc::clone(&failed_queries);
    let accept = thread::spawn(move || {
        let mut conns = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    let _ = client.set_read_timeout(Some(Duration::from_millis(100)));
                    let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
                    let stop_c = Arc::clone(&stop_bg);
                    let failed_c = Arc::clone(&failed_bg);
                    let fail_queries_c = Arc::clone(&fail_queries_bg);
                    let failed_queries_c = Arc::clone(&failed_queries_bg);
                    conns.push(thread::spawn(move || {
                        let Ok(mut backend) = TcpStream::connect(upstream) else {
                            return;
                        };
                        let _ = backend.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = backend.set_write_timeout(Some(Duration::from_secs(5)));
                        while !stop_c.load(Ordering::Acquire) {
                            let (hdr, msg) = match read_control_frame(&mut client) {
                                Ok(v) => v,
                                Err(RpcError::Io(e))
                                    if matches!(
                                        e.kind(),
                                        ErrorKind::WouldBlock | ErrorKind::TimedOut
                                    ) =>
                                {
                                    continue;
                                }
                                Err(_) => break,
                            };
                            if fault != RestartFault::None
                                && matches!(msg, ControlMessage::ListJobs)
                            {
                                failed_c.fetch_add(1, Ordering::AcqRel);
                                break;
                            }
                            if fail_queries_c.load(Ordering::Acquire)
                                && matches!(msg, ControlMessage::QueryJob { .. })
                            {
                                failed_queries_c.fetch_add(1, Ordering::AcqRel);
                                break;
                            }
                            if write_control_frame(&mut backend, hdr.correlation_id, &msg).is_err()
                            {
                                break;
                            }
                            let Ok((rhdr, reply)) = read_control_frame(&mut backend) else {
                                break;
                            };
                            if write_control_frame(&mut client, rhdr.correlation_id, &reply)
                                .is_err()
                            {
                                break;
                            }
                        }
                    }));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        for h in conns {
            let _ = h.join();
        }
    });
    let proxy = FailListJobsProxy {
        addr: proxy_addr,
        stop,
        failed: Arc::clone(&failed),
        failed_queries,
        accept: Some(accept),
    };

    let sched2 = SchedulerServer::start(SchedulerConfig::remote(
        "127.0.0.1:0",
        proxy.addr.to_string(),
    ))
    .expect("start sched2");
    let list_failures = proxy.failed.load(Ordering::Acquire);
    assert_eq!(list_failures > 0, fault != RestartFault::None);

    let (mut w2, join2) = join_worker(sched2.local_addr(), "restart-worker", probe);
    assert_eq!(join2.worker_id, join1.worker_id);

    let report = WorkerMessage::ExitReport(ExitReport {
        record: ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: join2.worker_id,
            epoch: item.epoch,
            attempt: item.attempt,
            exit_code: 0,
            reason,
            exited_at_unix_ms: now + 200,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        lease_term: join2.lease_term,
        result: receipt,
    });
    if fault == RestartFault::ListJobsAndQuery {
        // The scheduler's log client tries a call again once after an I/O error, so the
        // lookup for this report has failed only when the proxy has dropped two of them.
        let before = proxy.failed_queries.load(Ordering::Acquire);
        send_frame(&mut w2, &report, 89);
        let deadline = Instant::now() + Duration::from_secs(10);
        while proxy.failed_queries.load(Ordering::Acquire) < before + 2 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for both lookups of the job to fail"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(try_read_frame(&mut w2, Duration::from_millis(250)), None);
        assert!(shared_log.query_job(job_id).exit.is_none());
        fail_queries.store(false, Ordering::Release);
    }
    send_frame(&mut w2, &report, 90);
    let (header, ack) = read_frame_with_hdr(&mut w2);
    assert_eq!(header.correlation_id, 90);
    assert_eq!(
        ack,
        WorkerMessage::ExitAck {
            job_id,
            attempt: item.attempt,
            epoch: item.epoch
        }
    );

    let q = shared_log.query_job(job_id);
    assert_eq!(q.state, JobState::Exited);
    if reason == ExitReason::Moved {
        let exit = q.exit.unwrap();
        assert_eq!((exit.reason, exit.exit_code), (ExitReason::Failed, -1));
        assert_eq!(q.result, None);
        assert_eq!(q.last_snapshot, None);
        assert!(!shared_log.manifest_owned(request.tenant_id, &receipt.digest));
    } else {
        assert_eq!(
            q.result,
            Some(receipt),
            "untracked image-build exit must preserve its receipt in the log"
        );
    }

    drop(w2);
    drop(sched2);
    drop(proxy);
    log_server.shutdown();
}

#[test]
fn repeat_exit_with_unusable_result_acks_for_image_build_and_untracked_sandbox() {
    let idx_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let data_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data);
    let wrong_class = BlobId::new(data_tag, [0xD3; 32]);
    let zero_digest = BlobId::new(idx_tag, [0u8; 32]);
    let valid_blob = BlobId::new(idx_tag, [0xD4; 32]);

    for remote in [false, true] {
        let tmp = TempDir::new("rvisor-sched-repeat-unusable");
        let (sched, shared_log, mut log_server) = if remote {
            let shard_log =
                ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(3)).expect("open shard log");
            let shared_log = SharedShardLog::new(shard_log);
            let log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
            let sched = SchedulerServer::start(SchedulerConfig::remote(
                "127.0.0.1:0",
                log_server.local_addr().to_string(),
            ))
            .expect("start remote scheduler");
            (sched, shared_log, Some(log_server))
        } else {
            let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
                .expect("start embedded scheduler");
            let shared_log = sched.shared_log().expect("embedded log").clone();
            (sched, shared_log, None)
        };

        let (mut w, join) = join_worker(
            sched.local_addr(),
            if remote {
                "repeat-unusable-remote"
            } else {
                "repeat-unusable-embedded"
            },
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        // 1. ImageBuild: exit recorded as Killed (None) in the log (e.g. departure sweep), then
        // worker repeats ExitReport carrying wrong-class (while still tracked) and zero-digest
        // (after eviction) -> both must be acknowledged and leave state unchanged.
        let build_job = shared_log
            .append_create(None, make_image_build_create([0xD5; 16], now + 60_000), now)
            .expect("create image build")
            .job_id;
        let build_item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch for build, got {other:?}"),
        };
        let (_, term, _) = shared_log.ping();
        let build_killed = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: build_job,
            worker_id: join.worker_id,
            epoch: build_item.epoch,
            attempt: build_item.attempt,
            exit_code: -9,
            reason: ExitReason::Killed,
            exited_at_unix_ms: now + 50,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        shared_log
            .append_exit(term, build_killed)
            .expect("record build killed");

        for (corr, bad_result) in [(100u64, wrong_class), (101u64, zero_digest)] {
            send_frame(
                &mut w,
                &WorkerMessage::ExitReport(ExitReport {
                    record: ExitRecord {
                        reason: ExitReason::Exited,
                        exit_code: 0,
                        exited_at_unix_ms: now + 60 + corr,
                        ..build_killed
                    },
                    lease_term: join.lease_term,
                    result: bad_result,
                }),
                corr,
            );
            assert_eq!(
                try_read_frame(&mut w, Duration::from_secs(2)),
                Some(WorkerMessage::ExitAck {
                    job_id: build_job,
                    attempt: build_item.attempt,
                    epoch: build_item.epoch,
                }),
                "remote={remote} corr={corr}: image-build repeat with unusable result must ack"
            );
        }
        let qb = shared_log.query_job(build_job);
        assert_eq!(qb.state, JobState::Exited);
        assert_eq!(qb.exit, Some(build_killed));
        assert_eq!(qb.result, None);

        // 2. Sandbox no longer tracked by the scheduler (already exited & evicted): repeats with
        // wrong-class, zero-digest, or unexpected valid blob are forwarded unchanged by Item 1
        // and must still deduplicate and ack rather than looping.
        let sb_req = make_create([0xD6; 16], JobTier::OnDemand, now + 60_000);
        let sb_tenant = sb_req.tenant_id;
        let sb_job = shared_log
            .append_create(None, sb_req, now)
            .expect("create sandbox")
            .job_id;
        let sb_item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0],
            other => panic!("expected SpawnBatch for sandbox, got {other:?}"),
        };
        let sb_killed = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: sb_job,
            worker_id: join.worker_id,
            epoch: sb_item.epoch,
            attempt: sb_item.attempt,
            exit_code: -9,
            reason: ExitReason::Killed,
            exited_at_unix_ms: now + 200,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: sb_killed,
                lease_term: join.lease_term,
                result: BlobId::ZERO,
            }),
            102,
        );
        assert_eq!(
            try_read_frame(&mut w, Duration::from_secs(2)),
            Some(WorkerMessage::ExitAck {
                job_id: sb_job,
                attempt: sb_item.attempt,
                epoch: sb_item.epoch,
            }),
            "remote={remote}: initial sandbox Killed exit must ack and evict job"
        );

        for (corr, bad_result) in [
            (103u64, wrong_class),
            (104u64, zero_digest),
            (105u64, valid_blob),
        ] {
            send_frame(
                &mut w,
                &WorkerMessage::ExitReport(ExitReport {
                    record: ExitRecord {
                        exited_at_unix_ms: now + 200 + corr,
                        ..sb_killed
                    },
                    lease_term: join.lease_term,
                    result: bad_result,
                }),
                corr,
            );
            assert_eq!(
                try_read_frame(&mut w, Duration::from_secs(2)),
                Some(WorkerMessage::ExitAck {
                    job_id: sb_job,
                    attempt: sb_item.attempt,
                    epoch: sb_item.epoch,
                }),
                "remote={remote} corr={corr}: untracked sandbox repeat with unusable result must ack"
            );
        }
        let qs = shared_log.query_job(sb_job);
        assert_eq!(qs.state, JobState::Exited);
        assert_eq!(qs.exit, Some(sb_killed));
        assert_eq!(qs.result, None);
        assert_eq!(qs.last_snapshot, None);
        assert!(!shared_log.manifest_owned(sb_tenant, &valid_blob.digest));

        drop(w);
        drop(sched);
        if let Some(ref mut srv) = log_server {
            srv.shutdown();
        }
    }
}

#[test]
fn join_negotiates_the_current_protocol_version_end_to_end_and_refuses_older_versions() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");

    // 1. Hand-crafted old-layout JoinRequest frames at versions 1..=4 (no tunnel_addr)
    //    must be closed cleanly at header decode without registering any worker.
    let mut old_payload = Vec::new();
    old_payload.extend_from_slice(&1u16.to_le_bytes());
    old_payload.extend_from_slice(&3u16.to_le_bytes());
    old_payload.extend_from_slice(&(4u16).to_le_bytes());
    old_payload.extend_from_slice(b"oldw");
    old_payload.extend_from_slice(&(11u16).to_le_bytes());
    old_payload.extend_from_slice(b"127.0.0.1:0");
    old_payload.push(HostArch::X86_64 as u8);
    old_payload.extend_from_slice(&[0x33; 32]);
    old_payload.extend_from_slice(&8192u32.to_le_bytes());
    old_payload.extend_from_slice(&4000u32.to_le_bytes());
    old_payload.push(1);
    old_payload.push(0);
    old_payload.extend_from_slice(&0u32.to_le_bytes());
    old_payload.extend_from_slice(&0u16.to_le_bytes());
    old_payload.extend_from_slice(&6u16.to_le_bytes());
    old_payload.extend_from_slice(&18u16.to_le_bytes());
    old_payload.extend_from_slice(&4096u32.to_le_bytes());
    old_payload.push(47);
    old_payload.extend_from_slice(&[0x44; 32]);

    for old_ver in 1u16..rvisor_protocol::PROTOCOL_VERSION {
        let mut payload = old_payload.clone();
        if old_ver == 4 {
            payload.extend_from_slice(&0u16.to_le_bytes());
        }
        let hdr = FrameHeader {
            version: old_ver,
            msg_type: 1,
            payload_len: payload.len() as u32,
            correlation_id: 1,
        }
        .encode();
        let mut stream = TcpStream::connect(sched.local_addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let _ = stream.write_all(&hdr);
        let _ = stream.write_all(&payload);
        let mut b = [0u8; 1];
        assert_eq!(
            stream.read(&mut b).unwrap_or(0),
            0,
            "v{old_ver} JoinRequest must be closed cleanly"
        );
    }
    assert_eq!(sched.worker_count(), 0);

    // 2. A JoinRequest at PROTOCOL_VERSION negotiates that version end to end.
    let mut stream = TcpStream::connect(sched.local_addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: "current-worker".into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe: default_probe(HostArch::X86_64, false),
    });
    let frame = join
        .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, 42)
        .expect("encode join");
    let req_hdr = FrameHeader::decode_worker(&frame).expect("decode req hdr");
    assert_eq!(req_hdr.version, rvisor_protocol::PROTOCOL_VERSION);
    stream.write_all(&frame).expect("send join");

    let mut resp_hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream
        .read_exact(&mut resp_hdr_buf)
        .expect("read JoinResponse header");
    let resp_hdr = FrameHeader::decode_worker(&resp_hdr_buf).expect("decode resp hdr");
    assert_eq!(resp_hdr.version, rvisor_protocol::PROTOCOL_VERSION);
    assert_eq!(resp_hdr.correlation_id, 42);
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + resp_hdr.payload_len as usize);
    full.extend_from_slice(&resp_hdr_buf);
    full.resize(FrameHeader::WIRE_LEN + resp_hdr.payload_len as usize, 0);
    stream
        .read_exact(&mut full[FrameHeader::WIRE_LEN..])
        .expect("read JoinResponse payload");
    match WorkerMessage::decode_frame(&full).expect("decode JoinResponse") {
        (_, WorkerMessage::JoinResponse(resp)) => {
            assert_eq!(
                resp.negotiated_protocol_version,
                rvisor_protocol::PROTOCOL_VERSION
            );
        }
        other => panic!("expected JoinResponse, got {other:?}"),
    }
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));
}

fn wait_for_socket_eof(stream: &mut TcpStream, timeout: Duration) {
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

#[test]
fn lapsed_connected_session_is_closed_and_placements_reach_terminal_state() {
    const LEASE_MS: u64 = 350;
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.lease_duration_ms = LEASE_MS;
    cfg.fence_margin_ms = 80;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w, join) = join_worker(
        sched.local_addr(),
        "lapsed-open-socket",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));
    assert!(renew(&mut w, join.worker_id, join.lease_term, 10).accepted);
    let last_renew = Instant::now();

    let now = now_unix_ms();
    let job_ready = shared_log
        .append_create(
            None,
            make_create([0xF1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create ready job")
        .job_id;
    let item_ready = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch for job_ready, got {other:?}"),
    };
    send_frame(
        &mut w,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item_ready.request_id,
            job_id: job_ready,
            attempt: item_ready.attempt,
            epoch: item_ready.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/lapsed-ready.sock".into(),
            },
        }),
        11,
    );
    assert!(shared_log.wait_ready(job_ready, 2_000).ready);

    let job_unready = shared_log
        .append_create(
            None,
            make_create([0xF2; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create unready job")
        .job_id;
    let _item_unready = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch for job_unready, got {other:?}"),
    };

    // Keep the TCP socket open without renewing. The scheduler must close the connection
    // and end both placements promptly once the lease lapses.
    wait_for_socket_eof(&mut w, Duration::from_secs(3));

    let deadline = last_renew + Duration::from_millis(LEASE_MS + 1_500);
    loop {
        let qr = shared_log.query_job(job_ready);
        let qu = shared_log.query_job(job_unready);
        if qr.state == JobState::Exited && qu.state == JobState::Exited {
            assert_eq!(qr.exit.expect("ready exit").reason, ExitReason::Killed);
            assert_eq!(qu.exit.expect("unready exit").reason, ExitReason::Failed);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "placements did not reach Exited in time: ready={qr:?} unready={qu:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(sched.worker_count(), 0);
    // Terminating an already-exited job has no live placement to dial.
    assert_eq!(
        sched
            .terminate_job(job_ready, 1_000, Duration::from_millis(200))
            .expect("terminate exited job"),
        None
    );
}

#[test]
fn late_renewal_accepted_before_lapse_keeps_session_open() {
    const LEASE_MS: u64 = 450;
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.lease_duration_ms = LEASE_MS;
    cfg.fence_margin_ms = 100;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w, join) = join_worker(
        sched.local_addr(),
        "late-renew-worker",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0xF3; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create job")
        .job_id;
    let _ = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };

    // Wait ~70% of the initial lease (late renewal, still before expiry) and renew.
    thread::sleep(Duration::from_millis((LEASE_MS * 7) / 10));
    assert!(
        renew(&mut w, join.worker_id, join.lease_term, 50).accepted,
        "late renewal before deadline must be accepted"
    );

    // Continue renewing across two more full lease periods; the session must stay open and live.
    for step in 0..6u64 {
        thread::sleep(Duration::from_millis(LEASE_MS / 3));
        assert!(
            renew(&mut w, join.worker_id, join.lease_term, 51 + step).accepted,
            "subsequent renewal {step} after late renewal must stay open and accepted"
        );
    }
    assert_eq!(sched.worker_count(), 1);
    assert_eq!(shared_log.query_job(job_id).state, JobState::Placed);
}

#[test]
fn gpu_request_placement_tracks_models_until_exit() {
    use rvisor_protocol::{GpuClass, GpuKind, GpuSlotClass, SpawnItem};

    for mixed in [false, true] {
        let sched =
            SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).unwrap();
        let log = sched.shared_log().unwrap().clone();
        let probe = |models: &[&str]| {
            let mut p = default_probe(HostArch::X86_64, false);
            p.gpu_count = models.len() as u16;
            p.gpu_classes = models
                .iter()
                .enumerate()
                .map(|(idx, model)| GpuSlotClass {
                    class: GpuClass {
                        pci_device_id: idx as u16,
                        ..Default::default()
                    },
                    model: model.to_string(),
                    count: 1,
                })
                .collect();
            p
        };
        let (mut a, ja) = join_worker(
            sched.local_addr(),
            "a",
            probe(if mixed { &["H100", "L40S"] } else { &["H100"] }),
        );
        let (mut b, jb) = join_worker(
            sched.local_addr(),
            "b",
            probe(if mixed { &["L40S"] } else { &[] }),
        );
        wait_for_worker_count(&sched, 2, Duration::from_secs(2));
        let submit = |seq, kind: &str, preferred| {
            let now = now_unix_ms();
            let mut req = make_create([seq; 16], JobTier::OnDemand, now + 60_000);
            req.cpu_millis = 125;
            req.affinity_hint.worker_id = preferred;
            if !kind.is_empty() {
                req.gpu_count = 1;
                req.gpu_kind = GpuKind::new(kind).unwrap();
            }
            log.append_create(None, req, now).unwrap().job_id
        };
        let receive = |stream: &mut TcpStream, id, kind: &str| -> SpawnItem {
            let WorkerMessage::SpawnBatch(batch) = read_frame(stream) else {
                panic!("expected spawn")
            };
            assert_eq!(batch.items.len(), 1);
            let item = batch.items[0];
            assert_eq!(item.job_id, id);
            assert_eq!(item.gpu_count, u16::from(!kind.is_empty()));
            assert_eq!(item.gpu_kind.as_str(), kind);
            item
        };

        let first = receive(&mut a, submit(1, "h100", jb.worker_id), "h100");
        let waiting = submit(2, "h100", jb.worker_id);
        submit(3, "unknown", ja.worker_id);
        if mixed {
            receive(&mut a, submit(4, "l40s", ja.worker_id), "l40s");
            receive(&mut b, submit(5, "l40s", ja.worker_id), "l40s");
        }
        receive(&mut a, submit(6, "", ja.worker_id), "");
        receive(&mut b, submit(7, "", jb.worker_id), "");
        for stream in [&mut a, &mut b] {
            assert!(try_read_frame(stream, Duration::from_millis(60)).is_none());
        }
        send_frame(
            &mut a,
            &WorkerMessage::ExitReport(ExitReport {
                lease_term: ja.lease_term,
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: first.job_id,
                    reason: ExitReason::Exited,
                    worker_id: ja.worker_id,
                    epoch: first.epoch,
                    attempt: first.attempt,
                    exit_code: 0,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                result: BlobId::ZERO,
            }),
            9,
        );
        assert!(
            matches!(read_frame(&mut a), WorkerMessage::ExitAck { job_id, .. } if job_id == first.job_id)
        );
        receive(&mut a, waiting, "h100");
    }
}
