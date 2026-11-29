#![forbid(unsafe_code)]

//! Integration tests for Package N3 (`rvisor-infra-scheduler`):
//! - Standalone `--log` remote log server mode
//! - Host capability filter guardrails (#18: 4 KiB pages, arm64 >= 48-bit VA, x86-64 >= 47-bit VA)
//! - Zero head-of-line blocking across concurrent admitted spawns
//! - Safe re-placement via `CancelRequest` (`Cancelled` vs `Running` vs monotonic lease expiry)
//! - Protocol negotiation rejection, same-identity re-join superseding, and stale `ExitReport` ack
//! - Manifest resume (`SpawnSource::Manifest`, `SpawnMode::Resume`), drain, and terminate forwarding

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::{JobState, LogClient, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{CancelPlacementOutcome, SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, Attempt, BlobClass, BlobId, BlobTag, CancelResponse, CancelStatus,
    CreateFlags, CreateMode, DrainResponse, ExitReason, ExitRecord, ExitReport, FrameHeader,
    HashAlgorithm, HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobTier, JoinRequest,
    JoinResponse, LeaderTerm, PlacementEpoch, PreemptionOutcome, RECORD_VERSION, ReadyOutcome,
    RequestId, SpawnAdmitReply, SpawnMode, SpawnReadyEvent, SpawnSource, TerminateResponse,
    TerminateStatus, WorkerMessage,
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

fn default_probe(arch: HostArch, reclaimable: bool) -> HostProbe {
    HostProbe {
        arch,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: 8192,
        total_cpu_millis: 4000,
        has_kvm: false,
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
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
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
    assert_eq!(sched.worker_count(), 1);
    let workers = log_client.list_workers().expect("list_workers");
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].worker_id, w_join.worker_id);

    let now = now_unix_ms();
    let create = log_client
        .append_create(
            None,
            make_create([0xA1; 16], JobTier::General, now + 60_000),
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
            },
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

    assert_eq!(sched.worker_count(), 3);

    let now = now_unix_ms();
    let create = shared_log
        .append_create(
            None,
            make_create([0xB1; 16], JobTier::General, now + 60_000),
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

    let now = now_unix_ms();
    let job1 = shared_log
        .append_create(
            None,
            make_create([0xC1; 16], JobTier::General, now + 60_000),
            now,
        )
        .expect("create job1")
        .job_id;
    let job2 = shared_log
        .append_create(
            None,
            make_create([0xC2; 16], JobTier::General, now + 60_000),
            now,
        )
        .expect("create job2")
        .job_id;

    // Collect both SpawnItems (they may arrive in one batch or two consecutive batches).
    let mut items = Vec::new();
    while items.len() < 2 {
        match read_frame(&mut w_stream) {
            WorkerMessage::SpawnBatch(batch) => items.extend(batch.items),
            other => panic!("expected SpawnBatch, got {other:?}"),
        }
    }
    let item1 = *items.iter().find(|i| i.job_id == job1).expect("job1 item");
    let item2 = *items.iter().find(|i| i.job_id == job2).expect("job2 item");

    // Admit BOTH jobs, keep job1 slow (no SpawnReadyEvent yet), report job2 Ready immediately.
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

    // Job 1 is still starting (not ready yet).
    let st1_pending = shared_log.query_job(job1);
    assert!(!st1_pending.ready);
    assert_eq!(st1_pending.state, JobState::Placed);

    // Now report job1 Failed and verify capacity is released and failure surfaces.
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

    // Capacity for job1 must have been released so worker only has 1 active job (job2).
    let workers = sched.workers();
    assert_eq!(workers[0].active_jobs, 1);
    assert_eq!(workers[0].free_cpu_millis, 3000);
    assert_eq!(workers[0].free_memory_mib, 8192 - 512);
}

#[test]
fn safe_replacement_cancel_running_vs_cancelled_and_lease_expiry() {
    // Part A & B: Long lease — Running forbids re-placement; Cancelled allows immediate re-placement.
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
    assert!(wa_join.worker_id < wb_join.worker_id);

    let now = now_unix_ms();
    let job_running = shared_log
        .append_create(
            None,
            make_create([0xD1; 16], JobTier::General, now + 60_000),
            now,
        )
        .expect("create job_running")
        .job_id;

    let item_running = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on A, got {other:?}"),
    };

    // Respond to CancelRequest with CancelStatus::Running in a background thread.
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

    // MUST NOT have been re-placed onto Worker B while lease is live!
    assert!(
        try_read_frame(&mut wb, Duration::from_millis(120)).is_none(),
        "job reported Running MUST NOT be re-placed while worker lease is live"
    );
    assert_eq!(
        shared_log.placement(job_running).unwrap().worker_id,
        wa_join.worker_id
    );

    // Part B: CancelStatus::Cancelled MUST re-place immediately onto the other worker!
    // Create a second job (places onto Worker B because Worker B has 0 active jobs vs Worker A's 1).
    let job_cancel = shared_log
        .append_create(
            None,
            make_create([0xD2; 16], JobTier::General, now + 60_000),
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

    // Worker A must immediately receive re-placement with strictly higher epoch & attempt!
    let replaced = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected re-placed SpawnBatch on A, got {other:?}"),
    };
    assert_eq!(replaced.job_id, job_cancel);
    assert!(replaced.epoch > item_cancel.epoch);
    assert!(replaced.attempt > item_cancel.attempt);

    // Part C: Unresponsive worker with short monotonic lease:
    // MUST NOT re-place before lease expiry, MUST re-place once lease expires.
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
            make_create([0xD3; 16], JobTier::General, now + 60_000),
            now,
        )
        .expect("create job_expire")
        .job_id;
    let first_item = match read_frame(&mut silent_a) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch on silent-a, got {other:?}"),
    };

    // Call cancel while silent-a's 220ms lease is STILL live (with 40ms timeout) -> refused!
    let live_res = short_sched
        .cancel_placement(job_expire, Duration::from_millis(40))
        .expect("cancel while lease live");
    assert_eq!(live_res, CancelPlacementOutcome::TimedOutLeaseLive);

    // Wait past silent-a's 220ms monotonic lease, THEN join fresh Worker B with a fresh lease.
    thread::sleep(Duration::from_millis(240));
    let (mut fresh_b, fresh_b_join) = join_worker(
        short_sched.local_addr(),
        "fresh-b",
        default_probe(HostArch::Arm64, false),
    );

    let expired_res = short_sched
        .cancel_placement(job_expire, Duration::from_millis(100))
        .expect("cancel after lease expiry");
    assert_eq!(expired_res, CancelPlacementOutcome::LeaseExpiredAndRequeued);

    let moved_item = match read_frame(&mut fresh_b) {
        WorkerMessage::SpawnBatch(b) => {
            assert_eq!(b.lease_term, fresh_b_join.lease_term);
            b.items[0]
        }
        other => panic!("expected SpawnBatch on fresh-b after lease expiry, got {other:?}"),
    };
    assert_eq!(moved_item.job_id, job_expire);
    assert!(moved_item.epoch > first_item.epoch);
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
    // Old socket should reach EOF / reset cleanly without dropping the new worker.
    old_conn
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut scratch = [0u8; 16];
    let _ = old_conn.read(&mut scratch);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(sched.worker_count(), 1);

    // 3. Stale ExitReport receives ExitAck without disturbing the live placement.
    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0xE1; 16], JobTier::General, now + 60_000),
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

    // Send an ExitReport carrying an obsolete epoch (999) and wrong worker_id (777).
    let stale_exit = WorkerMessage::ExitReport(ExitReport {
        lease_term: new_join.lease_term,
        record: ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Killed,
            worker_id: 777,
            epoch: PlacementEpoch(999),
            attempt: Attempt(99),
            exit_code: 137,
            exited_at_unix_ms: now + 10,
        },
    });
    send_frame(&mut new_conn, &stale_exit, 88);
    assert_eq!(
        read_frame(&mut new_conn),
        WorkerMessage::ExitAck {
            job_id,
            attempt: Attempt(99),
            epoch: PlacementEpoch(999),
        },
        "stale ExitReport must still receive ExitAck to retire obsolete outbox entries"
    );

    // Live placement MUST remain intact and live!
    let live = shared_log.query_job(job_id);
    assert_eq!(live.state, JobState::Placed);
    assert_eq!(live.exit_count, 0);
    assert_eq!(live.placement.unwrap().worker_id, new_join.worker_id);
    assert_eq!(live.placement.unwrap().epoch, item.epoch);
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
            make_create([0xF1; 16], JobTier::General, now + 60_000),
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

    // Forward TerminateRequest via SchedulerServer::terminate_job.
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

    // Exit the job so we can resume it with a manifest digest.
    send_frame(
        &mut w1,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w1_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: w1_join.worker_id,
                epoch: first.epoch,
                attempt: first.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 20,
            },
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

    // Drain w1 and join w2; resumed job MUST skip draining w1 and land on w2 with SpawnSource::Manifest!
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
        record_version: RECORD_VERSION,
        blob_tag: tag,
        kind: JobKind::Sandbox,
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
            JobTier::General,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id,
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

    // Verify `listening=<addr>` printed and flushed to stdout.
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
}
