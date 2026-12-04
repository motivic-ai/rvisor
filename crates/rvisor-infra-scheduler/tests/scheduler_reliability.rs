#![forbid(unsafe_code)]

//! Deterministic integration tests for scheduler reliability issues:
//! - Issue #523: Retry scheduler-written exits when the log transiently refuses them.
//! - Issue #521: Expiring worker exclusions, early capacity-telemetry clearing, and
//!   bounded all-workers-excluded failure timeout.
//! - Issue #520: Restarted scheduler reloads `Placed` jobs from the log; worker rejoin
//!   with a lost journal reconciles stale placements cleanly.
//! - Issue #522: `RefusalReason::Tombstoned` ends placement permanently (`ExitReason::Killed`
//!   when unexpired, `ExitReason::Failed` when expired) without re-placing on another worker.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::rpc::{ControlMessage, read_control_frame, write_control_frame};
use rvisor_infra_log::{JobState, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{
    LogMode, SchedulerConfig, SchedulerServer, TelemetryReconcileOutcome, WorkerTelemetryBatch,
};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason,
    FrameHeader, HashAlgorithm, HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobRuntime,
    JobTier, JoinRequest, JoinResponse, LeaderTerm, MIN_SUPPORTED_PROTOCOL_VERSION,
    PROTOCOL_VERSION, PreemptionOutcome, RECORD_VERSION, ReadyOutcome, RefusalReason,
    SpawnAdmitReply, SpawnReadyEvent, TelemetryBatch, TerminateResponse, TerminateStatus,
    WorkerMessage,
};

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64
}

fn default_probe(cpu_millis: u32, mem_mib: u32) -> HostProbe {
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
        gpu_classes: Vec::new(),
    }
}

fn make_create(request_id: [u8; 16], cpu_millis: u32, memory_mib: u32) -> JobCreateRequest {
    let now = now_unix_ms();
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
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

fn send_frame(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let bytes = msg.encode_frame(corr).expect("encode");
    stream.write_all(&bytes).expect("write frame");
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
    WorkerMessage::decode_frame(&full).expect("decode payload")
}

fn read_frame(stream: &mut TcpStream) -> WorkerMessage {
    read_frame_with_hdr(stream).1
}

fn join_worker(addr: SocketAddr, identity: &str, probe: HostProbe) -> (TcpStream, JoinResponse) {
    let mut stream = TcpStream::connect(addr).expect("connect worker");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    let join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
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

fn wait_for_worker_count(sched: &SchedulerServer, expected: usize, timeout: Duration) {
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

fn wait_for_exited(shared_log: &SharedShardLog, job_id: JobId, timeout: Duration) -> ExitReason {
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

fn wait_for_zero_reservations(sched: &SchedulerServer, timeout: Duration) {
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

/// Deterministic TCP control-RPC proxy that fails the first `fail_exit_count`
/// `AppendExit` frames with a simulated transient I/O error before forwarding normally.
struct FaultyExitLogProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    exit_attempts: Arc<AtomicUsize>,
    accept_thread: Option<JoinHandle<()>>,
}

impl FaultyExitLogProxy {
    fn start(upstream: SocketAddr, fail_exit_count: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
        let addr = listener.local_addr().expect("proxy addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let exit_attempts = Arc::new(AtomicUsize::new(0));

        let stop_bg = Arc::clone(&stop);
        let attempts_bg = Arc::clone(&exit_attempts);
        let accept_thread = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut client, _)) => {
                        let _ = client.set_nonblocking(false);
                        let _ = client.set_read_timeout(Some(Duration::from_millis(100)));
                        let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
                        let stop_c = Arc::clone(&stop_bg);
                        let attempts_c = Arc::clone(&attempts_bg);
                        conns.push(thread::spawn(move || {
                            let Ok(mut backend) = TcpStream::connect(upstream) else {
                                return;
                            };
                            let _ = backend.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = backend.set_write_timeout(Some(Duration::from_secs(5)));
                            while !stop_c.load(Ordering::Acquire) {
                                let (hdr, msg) = match read_control_frame(&mut client) {
                                    Ok(v) => v,
                                    Err(rvisor_infra_log::rpc::RpcError::Io(e))
                                        if matches!(
                                            e.kind(),
                                            ErrorKind::WouldBlock | ErrorKind::TimedOut
                                        ) =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                };
                                if matches!(msg, ControlMessage::AppendExit { .. }) {
                                    let attempt = attempts_c.fetch_add(1, Ordering::AcqRel) + 1;
                                    if attempt <= fail_exit_count {
                                        let err_reply = ControlMessage::AppendExitReply {
                                            outcome: None,
                                            error: Some(format!(
                                                "simulated transient log error #{attempt}"
                                            )),
                                        };
                                        let _ = write_control_frame(
                                            &mut client,
                                            hdr.correlation_id,
                                            &err_reply,
                                        );
                                        continue;
                                    }
                                }
                                if write_control_frame(&mut backend, hdr.correlation_id, &msg)
                                    .is_err()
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

        Self {
            addr,
            stop,
            exit_attempts,
            accept_thread: Some(accept_thread),
        }
    }
}

impl Drop for FaultyExitLogProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn issue_523_transiently_failing_append_exit_is_retried_and_cleans_up_state() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("log server");
    let proxy = FaultyExitLogProxy::start(log_server.local_addr(), 2);

    let cfg = SchedulerConfig::remote("127.0.0.1:0", proxy.addr.to_string());
    let mut sched = SchedulerServer::start(cfg).expect("start scheduler");

    let (mut worker, _) = join_worker(
        sched.local_addr(),
        "retry-exit-worker",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));

    let job_id = shared_log
        .append_create(None, make_create([0xA1; 16], 500, 256), now_unix_ms())
        .expect("create")
        .job_id;

    let item = match read_frame(&mut worker) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    // Single live worker refusing with InvalidSpec triggers scheduler-written `fail_placement`.
    send_frame(
        &mut worker,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Refused(RefusalReason::InvalidSpec),
        }),
        2,
    );

    let reason = wait_for_exited(&shared_log, job_id, Duration::from_secs(5));
    assert_eq!(reason, ExitReason::Failed);
    assert!(
        proxy.exit_attempts.load(Ordering::Acquire) >= 3,
        "expected >= 3 append_exit attempts (2 failures + 1 success), got {}",
        proxy.exit_attempts.load(Ordering::Acquire)
    );
    // Wait for the scheduler to finish processing the remote AppendExitReply and free its state.
    wait_for_zero_reservations(&sched, Duration::from_secs(2));
    assert!(
        sched
            .terminate_job(job_id, 100, Duration::from_millis(200))
            .expect("terminate_job")
            .is_none(),
        "tracked job state must be evicted once exit is recorded"
    );

    sched.shutdown();
    log_server.shutdown();
}

#[test]
fn issue_523_stale_leader_term_on_departed_worker_exit_retries_after_term_refresh() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.log_mode = LogMode::EmbeddedShared(shared_log.clone());
    cfg.lease_duration_ms = 500;
    cfg.fence_margin_ms = 100;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");

    let (mut worker, _) = join_worker(
        sched.local_addr(),
        "term-bump-worker",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));

    let job_id = shared_log
        .append_create(None, make_create([0xA2; 16], 500, 256), now_unix_ms())
        .expect("create")
        .job_id;
    let item = match read_frame(&mut worker) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    send_frame(
        &mut worker,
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
    assert!(shared_log.wait_ready(job_id, 2_000).ready);

    // Advance the log's leader term behind the scheduler's back so the departure sweep's
    // first `append_exit` fails with `StaleLeaderTerm` and must retry via the #523 queue.
    shared_log
        .advance_leader_term(LeaderTerm(2))
        .expect("advance leader term");

    drop(worker);
    let reason = wait_for_exited(&shared_log, job_id, Duration::from_secs(5));
    assert_eq!(reason, ExitReason::Killed);
    wait_for_zero_reservations(&sched, Duration::from_secs(2));
}

#[test]
fn issue_521_single_worker_nocapacity_clears_on_telemetry_and_places() {
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    // Deliberately long exclusion backoff (10s) so only fresh capacity telemetry can
    // clear the NoCapacity exclusion quickly.
    cfg.exclusion_initial_backoff_ms = 10_000;
    cfg.exclusion_max_backoff_ms = 20_000;
    cfg.all_excluded_timeout_ms = 30_000;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut worker, join) = join_worker(
        sched.local_addr(),
        "single-cap-worker",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));

    let job_id = shared_log
        .append_create(None, make_create([0xB1; 16], 500, 256), now_unix_ms())
        .expect("create")
        .job_id;
    let first = match read_frame(&mut worker) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected first SpawnBatch, got {other:?}"),
    };
    send_frame(
        &mut worker,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: first.request_id,
            job_id,
            attempt: first.attempt,
            decision: AdmitDecision::Refused(RefusalReason::NoCapacity),
        }),
        2,
    );

    // Give the scheduler a moment to process the refusal and confirm it does not
    // immediately re-dispatch while excluded.
    worker
        .set_read_timeout(Some(Duration::from_millis(120)))
        .expect("short read timeout");
    let mut probe_buf = [0u8; 1];
    assert!(
        worker.read(&mut probe_buf).is_err(),
        "worker must remain excluded before capacity telemetry arrives"
    );
    worker
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("restore read timeout");

    // Report fresh capacity telemetry showing ample free resources; this must clear
    // the NoCapacity exclusion immediately (well before the 10s backoff).
    let before_telem = Instant::now();
    let outcome = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: join.worker_id,
        lease_term: join.lease_term,
        telemetry_seq: 1,
        observed_at_ms: now_unix_ms(),
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: Vec::new(),
    });
    assert!(matches!(outcome, TelemetryReconcileOutcome::Applied { .. }));

    let second = match read_frame(&mut worker) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected re-placed SpawnBatch, got {other:?}"),
    };
    assert_eq!(second.job_id, job_id);
    assert!(second.attempt.0 > first.attempt.0);
    assert!(second.epoch.0 > first.epoch.0);
    assert!(
        before_telem.elapsed() < Duration::from_secs(3),
        "telemetry must clear NoCapacity exclusion well before 10s backoff"
    );

    send_frame(
        &mut worker,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: second.request_id,
            job_id,
            attempt: second.attempt,
            decision: AdmitDecision::Admitted,
        }),
        3,
    );
    send_frame(
        &mut worker,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: second.request_id,
            job_id,
            attempt: second.attempt,
            epoch: second.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/ready.sock".into(),
            },
        }),
        4,
    );
    assert!(shared_log.wait_ready(job_id, 2_000).ready);
}

#[test]
fn issue_521_all_workers_persistently_excluded_fails_within_bounded_timeout() {
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.exclusion_initial_backoff_ms = 40;
    cfg.exclusion_max_backoff_ms = 80;
    cfg.all_excluded_timeout_ms = 250;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut worker, _) = join_worker(
        sched.local_addr(),
        "always-full-worker",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));

    let job_id = shared_log
        .append_create(None, make_create([0xB2; 16], 500, 256), now_unix_ms())
        .expect("create")
        .job_id;

    let stop_worker = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_worker);
    let refusal_count = Arc::new(AtomicUsize::new(0));
    let refusals_bg = Arc::clone(&refusal_count);
    worker
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("read timeout");

    let responder = thread::spawn(move || {
        let mut corr = 10u64;
        while !stop_bg.load(Ordering::Acquire) {
            let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
            match worker.read_exact(&mut hdr_buf) {
                Ok(()) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(_) => break,
            }
            let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
            let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
            full.extend_from_slice(&hdr_buf);
            let mut payload = vec![0u8; hdr.payload_len as usize];
            if worker.read_exact(&mut payload).is_err() {
                break;
            }
            full.extend_from_slice(&payload);
            if let Ok((_, WorkerMessage::SpawnBatch(batch))) = WorkerMessage::decode_frame(&full) {
                for item in batch.items {
                    refusals_bg.fetch_add(1, Ordering::AcqRel);
                    corr += 1;
                    send_frame(
                        &mut worker,
                        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                            request_id: item.request_id,
                            job_id: item.job_id,
                            attempt: item.attempt,
                            decision: AdmitDecision::Refused(RefusalReason::NoCapacity),
                        }),
                        corr,
                    );
                }
            }
        }
    });

    let reason = wait_for_exited(&shared_log, job_id, Duration::from_secs(5));
    stop_worker.store(true, Ordering::Release);
    responder.join().unwrap();

    assert_eq!(reason, ExitReason::Failed);
    assert!(
        refusal_count.load(Ordering::Acquire) >= 2,
        "expected backoff expiry to retry at least once before timeout, got {} refusals",
        refusal_count.load(Ordering::Acquire)
    );
    wait_for_zero_reservations(&sched, Duration::from_secs(2));
}

#[test]
fn issue_521_invalid_spec_is_not_cleared_by_capacity_telemetry() {
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.exclusion_initial_backoff_ms = 50;
    cfg.exclusion_max_backoff_ms = 100;
    cfg.all_excluded_timeout_ms = 5_000;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w1, join1) = join_worker(
        sched.local_addr(),
        "spec-refuse-w1",
        default_probe(4000, 8192),
    );
    let (mut w2, _join2) = join_worker(
        sched.local_addr(),
        "spec-refuse-w2",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(2));

    let job_id = shared_log
        .append_create(None, make_create([0xB3; 16], 500, 256), now_unix_ms())
        .expect("create")
        .job_id;

    // Deterministic spread picks worker 1 first; worker 1 refuses with InvalidSpec.
    let first = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected first SpawnBatch on w1, got {other:?}"),
    };
    send_frame(
        &mut w1,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: first.request_id,
            job_id,
            attempt: first.attempt,
            decision: AdmitDecision::Refused(RefusalReason::InvalidSpec),
        }),
        2,
    );

    // Job moves to worker 2; before worker 2 replies, worker 1 reports ample free capacity.
    // Capacity telemetry must NEVER clear worker 1's InvalidSpec exclusion.
    let second = match read_frame(&mut w2) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected second SpawnBatch on w2, got {other:?}"),
    };
    let outcome = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: join1.worker_id,
        lease_term: join1.lease_term,
        telemetry_seq: 1,
        observed_at_ms: now_unix_ms(),
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: Vec::new(),
    });
    assert!(matches!(outcome, TelemetryReconcileOutcome::Applied { .. }));

    // Worker 2 also refuses with InvalidSpec -> every live worker has refused with InvalidSpec,
    // so the job must fail terminally instead of bouncing back to worker 1.
    send_frame(
        &mut w2,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: second.request_id,
            job_id,
            attempt: second.attempt,
            decision: AdmitDecision::Refused(RefusalReason::InvalidSpec),
        }),
        3,
    );

    let reason = wait_for_exited(&shared_log, job_id, Duration::from_secs(3));
    assert_eq!(reason, ExitReason::Failed);
    wait_for_zero_reservations(&sched, Duration::from_secs(2));
}

#[test]
fn issue_520_restarted_scheduler_reloads_placed_job_and_sweeps_on_worker_departure() {
    // Part A: Restarted scheduler against shared log reloads a Placed/Running job,
    // keeps tracking it when the worker reconnects, and sweeps it when the worker departs.
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut cfg1 = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg1.log_mode = LogMode::EmbeddedShared(shared_log.clone());
    cfg1.lease_duration_ms = 600;
    cfg1.fence_margin_ms = 150;
    let mut sched1 = SchedulerServer::start(cfg1).expect("start sched1");

    let (mut w1, join1) = join_worker(
        sched1.local_addr(),
        "restart-reattach-host",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched1, 1, Duration::from_secs(2));

    let job_id = shared_log
        .append_create(None, make_create([0xC1; 16], 500, 256), now_unix_ms())
        .expect("create")
        .job_id;
    let item = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    send_frame(
        &mut w1,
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
    assert!(shared_log.wait_ready(job_id, 2_000).ready);

    // Shut down Scheduler 1 and drop old worker TCP connection.
    sched1.shutdown();
    drop(w1);

    // Start Scheduler 2 against the same log; it must reload the Placed/Running job.
    let mut cfg2 = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg2.log_mode = LogMode::EmbeddedShared(shared_log.clone());
    cfg2.lease_duration_ms = 600;
    cfg2.fence_margin_ms = 150;
    let mut sched2 = SchedulerServer::start(cfg2).expect("start sched2");

    // Worker reconnects with the same identity -> gets same worker_id and new LeaseTerm.
    let (w2, join2) = join_worker(
        sched2.local_addr(),
        "restart-reattach-host",
        default_probe(4000, 8192),
    );
    assert_eq!(join2.worker_id, join1.worker_id);
    wait_for_worker_count(&sched2, 1, Duration::from_secs(2));

    // Drop the reconnected worker; Scheduler 2 must sweep the reloaded job to Exited.
    drop(w2);
    let reason = wait_for_exited(&shared_log, job_id, Duration::from_secs(5));
    assert_eq!(reason, ExitReason::Killed);
    sched2.shutdown();

    // Part B: Persistent on-disk Embedded log restart where the worker NEVER reconnects.
    let tmp = TempDir::new("rvisor-sched-520-disk");
    let mut disk_cfg1 = SchedulerConfig::embedded("127.0.0.1:0", &tmp.path);
    disk_cfg1.lease_duration_ms = 500;
    disk_cfg1.fence_margin_ms = 100;
    let mut disk_sched1 = SchedulerServer::start(disk_cfg1).expect("start disk sched1");
    let log1 = disk_sched1.shared_log().expect("embedded log").clone();

    let (mut dw, _) = join_worker(
        disk_sched1.local_addr(),
        "disk-gone-host",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&disk_sched1, 1, Duration::from_secs(2));
    let disk_job_id = log1
        .append_create(None, make_create([0xC2; 16], 500, 256), now_unix_ms())
        .expect("create disk job")
        .job_id;
    let ditem = match read_frame(&mut dw) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    send_frame(
        &mut dw,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: ditem.request_id,
            job_id: disk_job_id,
            attempt: ditem.attempt,
            epoch: ditem.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/disk.sock".into(),
            },
        }),
        2,
    );
    assert!(log1.wait_ready(disk_job_id, 2_000).ready);
    disk_sched1.shutdown();
    drop(dw);

    let mut disk_cfg2 = SchedulerConfig::embedded("127.0.0.1:0", &tmp.path);
    disk_cfg2.lease_duration_ms = 500;
    disk_cfg2.fence_margin_ms = 100;
    let mut disk_sched2 = SchedulerServer::start(disk_cfg2).expect("start disk sched2");
    let log2 = disk_sched2.shared_log().expect("embedded log").clone();

    // No worker reconnects; startup departure sweep must end the stranded placement.
    let disk_reason = wait_for_exited(&log2, disk_job_id, Duration::from_secs(5));
    assert_eq!(disk_reason, ExitReason::Failed);
    disk_sched2.shutdown();
}

#[test]
fn issue_520_worker_rejoin_with_lost_journal_reconciles_stranded_placement() {
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    // Long lease (15s) to prove reconciliation happens immediately on rejoin, not via lease expiry.
    cfg.lease_duration_ms = 15_000;
    cfg.fence_margin_ms = 1_000;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w1, join1) = join_worker(
        sched.local_addr(),
        "lost-journal-host",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));

    let job_lost = shared_log
        .append_create(None, make_create([0xD1; 16], 500, 256), now_unix_ms())
        .expect("create job_lost")
        .job_id;
    let item1 = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    send_frame(
        &mut w1,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item1.request_id,
            job_id: job_lost,
            attempt: item1.attempt,
            epoch: item1.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/lost.sock".into(),
            },
        }),
        2,
    );
    assert!(shared_log.wait_ready(job_lost, 2_000).ready);

    // Worker crashes, loses its journal, and rejoins with the same identity (new LeaseTerm).
    drop(w1);
    wait_for_worker_count(&sched, 0, Duration::from_secs(2));
    let (mut w2, join2) = join_worker(
        sched.local_addr(),
        "lost-journal-host",
        default_probe(4000, 8192),
    );
    assert_eq!(join2.worker_id, join1.worker_id);
    assert!(join2.lease_term > join1.lease_term);
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));

    // Rejoined worker sends TelemetryBatch reporting 0 active jobs and 0 pending exits.
    let before_reconcile = Instant::now();
    send_frame(
        &mut w2,
        &WorkerMessage::TelemetryBatch(TelemetryBatch {
            worker_id: join2.worker_id,
            lease_term: join2.lease_term,
            region_id: 0,
            az_id: 0,
            vpc_id: 0,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
            pending_exits: 0,
            draining: false,
            drain_deadline_ms: 0,
            reclaim_notice_received: false,
            reclaim_deadline_ms: 0,
            exposure_bytes: 0,
            drain_rate_bps: 0,
            watermarks: Vec::new(),
        }),
        3,
    );

    let reason = wait_for_exited(&shared_log, job_lost, Duration::from_secs(3));
    assert_eq!(reason, ExitReason::Killed);
    assert!(
        before_reconcile.elapsed() < Duration::from_secs(5),
        "lost-journal reconciliation must happen promptly, not wait for 15s lease expiry"
    );

    // Also verify partial reconciliation via `reconcile_worker_jobs`: keep a reported live job
    // (so `terminate_job` works) while ending a missing prior-term job.
    let job_keep = shared_log
        .append_create(None, make_create([0xD2; 16], 500, 256), now_unix_ms())
        .expect("create job_keep")
        .job_id;
    let item_keep = match read_frame(&mut w2) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch for job_keep, got {other:?}"),
    };
    send_frame(
        &mut w2,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item_keep.request_id,
            job_id: job_keep,
            attempt: item_keep.attempt,
            epoch: item_keep.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/keep.sock".into(),
            },
        }),
        4,
    );
    assert!(shared_log.wait_ready(job_keep, 2_000).ready);

    let job_missing = shared_log
        .append_create(None, make_create([0xD3; 16], 500, 256), now_unix_ms())
        .expect("create job_missing")
        .job_id;
    let item_missing = match read_frame(&mut w2) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected SpawnBatch for job_missing, got {other:?}"),
    };
    send_frame(
        &mut w2,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item_missing.request_id,
            job_id: job_missing,
            attempt: item_missing.attempt,
            epoch: item_missing.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/missing.sock".into(),
            },
        }),
        5,
    );
    assert!(shared_log.wait_ready(job_missing, 2_000).ready);

    // Rejoin under LeaseTerm(3) and report ONLY `job_keep` as active.
    let (mut w3, join3) = join_worker(
        sched.local_addr(),
        "lost-journal-host",
        default_probe(4000, 8192),
    );
    assert!(join3.lease_term > join2.lease_term);
    let dl = Instant::now() + Duration::from_secs(2);
    while Instant::now() < dl {
        if sched
            .workers()
            .first()
            .is_some_and(|w| w.lease_term == join3.lease_term)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    drop(w2);

    let reconciled = sched.reconcile_worker_jobs(
        join3.worker_id,
        join3.lease_term,
        &[(job_keep, item_keep.epoch)],
    );
    assert_eq!(reconciled, 1);
    assert_eq!(
        wait_for_exited(&shared_log, job_missing, Duration::from_secs(3)),
        ExitReason::Killed
    );
    assert_ne!(shared_log.query_job(job_keep).state, JobState::Exited);

    // `terminate_job` must still reach the kept job on `w3`.
    let term_thread = thread::spawn(move || {
        let (hdr, msg) = read_frame_with_hdr(&mut w3);
        match msg {
            WorkerMessage::TerminateRequest(req) => {
                assert_eq!(req.job_id, job_keep);
                assert_eq!(req.lease_term, join3.lease_term);
                send_frame(
                    &mut w3,
                    &WorkerMessage::TerminateResponse(TerminateResponse {
                        job_id: job_keep,
                        status: TerminateStatus::Delivered,
                    }),
                    hdr.correlation_id,
                );
            }
            other => panic!("expected TerminateRequest, got {other:?}"),
        }
    });
    let resp = sched
        .terminate_job(job_keep, 100, Duration::from_secs(2))
        .expect("terminate_job")
        .expect("TerminateResponse");
    term_thread.join().unwrap();
    assert_eq!(resp.status, TerminateStatus::Delivered);
}

fn try_read_frame(stream: &mut TcpStream, timeout: Duration) -> Option<WorkerMessage> {
    stream.set_read_timeout(Some(timeout)).unwrap();
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    match stream.read_exact(&mut hdr_buf) {
        Ok(()) => {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
            let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
            full.extend_from_slice(&hdr_buf);
            let mut payload = vec![0u8; hdr.payload_len as usize];
            stream.read_exact(&mut payload).expect("read payload");
            full.extend_from_slice(&payload);
            let (_, msg) = WorkerMessage::decode_frame(&full).expect("decode msg");
            Some(msg)
        }
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => None,
        Err(e) => panic!("unexpected read error: {e}"),
    }
}

fn recv_spawn_from_either(
    w1: &mut TcpStream,
    w2: &mut TcpStream,
    timeout: Duration,
) -> (usize, rvisor_protocol::SpawnItem) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(msg) = try_read_frame(w1, Duration::from_millis(10)) {
            match msg {
                WorkerMessage::SpawnBatch(b) if !b.items.is_empty() => return (0, b.items[0]),
                other => panic!("expected SpawnBatch on w1, got {other:?}"),
            }
        }
        if let Some(msg) = try_read_frame(w2, Duration::from_millis(10)) {
            match msg {
                WorkerMessage::SpawnBatch(b) if !b.items.is_empty() => return (1, b.items[0]),
                other => panic!("expected SpawnBatch on w2, got {other:?}"),
            }
        }
    }
    panic!("neither worker received SpawnBatch within {timeout:?}");
}

/// Issue #522: In a 2-worker cluster, when a worker refuses a spawn with
/// `RefusalReason::Tombstoned` for an unexpired job (e.g. a pre-spawn terminate
/// tombstoned `(job_id, epoch)`), the scheduler must end the job with
/// `ExitReason::Killed`, release capacity, and NOT re-place it on the other worker.
/// When the job's deadline has already expired, `Tombstoned` ends it with `ExitReason::Failed`.
#[test]
fn issue_522_tombstoned_spawn_ends_without_replacing_on_other_worker() {
    let cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w1, _join1) = join_worker(
        sched.local_addr(),
        "tombstone-worker-1",
        default_probe(4000, 8192),
    );
    let (mut w2, _join2) = join_worker(
        sched.local_addr(),
        "tombstone-worker-2",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(2));

    // 1. Unexpired job (deadline 60s in the future): pre-spawn terminate tombstone.
    let live_job = shared_log
        .append_create(None, make_create([0xE1; 16], 500, 256), now_unix_ms())
        .expect("create live_job")
        .job_id;
    let (chosen, item) = recv_spawn_from_either(&mut w1, &mut w2, Duration::from_secs(3));
    assert_eq!(item.job_id, live_job);

    let (chosen_stream, other_stream) = if chosen == 0 {
        (&mut w1, &mut w2)
    } else {
        (&mut w2, &mut w1)
    };
    send_frame(
        chosen_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
        }),
        10,
    );

    let reason = wait_for_exited(&shared_log, live_job, Duration::from_secs(3));
    assert_eq!(
        reason,
        ExitReason::Killed,
        "unexpired tombstoned spawn must end as ExitReason::Killed"
    );
    wait_for_zero_reservations(&sched, Duration::from_secs(3));

    // The second worker must NOT receive a re-placement spawn.
    assert!(
        try_read_frame(other_stream, Duration::from_millis(300)).is_none(),
        "scheduler must not re-place a tombstoned job onto another worker"
    );

    // 2. Expired job (deadline elapses before Tombstoned reply): ends as ExitReason::Failed.
    let mut expired_req = make_create([0xE2; 16], 500, 256);
    expired_req.deadline_unix_ms = now_unix_ms() + 150;
    let expired_deadline = expired_req.deadline_unix_ms;
    let expired_job = shared_log
        .append_create(None, expired_req, now_unix_ms())
        .expect("create expired_job")
        .job_id;
    let (chosen2, item2) = recv_spawn_from_either(&mut w1, &mut w2, Duration::from_secs(3));
    assert_eq!(item2.job_id, expired_job);
    while now_unix_ms() <= expired_deadline {
        thread::sleep(Duration::from_millis(10));
    }

    let (chosen_stream2, other_stream2) = if chosen2 == 0 {
        (&mut w1, &mut w2)
    } else {
        (&mut w2, &mut w1)
    };
    send_frame(
        chosen_stream2,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item2.request_id,
            job_id: item2.job_id,
            attempt: item2.attempt,
            decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
        }),
        11,
    );

    let reason2 = wait_for_exited(&shared_log, expired_job, Duration::from_secs(3));
    assert_eq!(
        reason2,
        ExitReason::Failed,
        "expired tombstoned spawn must end as ExitReason::Failed"
    );
    wait_for_zero_reservations(&sched, Duration::from_secs(3));
    assert!(
        try_read_frame(other_stream2, Duration::from_millis(300)).is_none(),
        "scheduler must not re-place an expired tombstoned job onto another worker"
    );
}
