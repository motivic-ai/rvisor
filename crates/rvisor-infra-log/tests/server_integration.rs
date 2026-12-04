#![forbid(unsafe_code)]

//! End-to-end TCP integration tests for `LogServer`, `LogClient`, Condvar
//! long-poll / readiness wakeups, and the standalone `rvisor-infra-log` binary.

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{
    ExitOutcome, JobState, LiveJobRoot, LogClient, LogServer, ReadyReport, ShardLog, SharedShardLog,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, ExitReason,
    ExitRecord, HashAlgorithm, HostArch, JobCreateRequest, JobId, JobKind, JobTier, LeaderTerm,
    LeaseTerm, PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION, RequestId,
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

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn make_create(
    req_id: RequestId,
    manifest: [u8; 32],
    spec: [u8; 32],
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
        tenant_id: 77,
        request_id: req_id,
        manifest_digest: manifest,
        spec_digest: spec,
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 5,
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

fn make_resume(
    req_id: RequestId,
    job_id: JobId,
    manifest: [u8; 32],
    spec: [u8; 32],
    deadline_unix_ms: u64,
) -> JobCreateRequest {
    JobCreateRequest {
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        job_id,
        ..make_create(req_id, manifest, spec, deadline_unix_ms)
    }
}

#[test]
fn tcp_log_server_and_client_full_lifecycle_with_condvar_wakeups() {
    let tmp = TempDir::new("rvisor-log-tcp-e2e");
    let shard_id = 4;
    let term = LeaderTerm(1);
    let log = ShardLog::open(&tmp.0, shard_id, term).unwrap();
    let shared = SharedShardLog::new(log);
    let server = LogServer::bind("127.0.0.1:0", shared).unwrap();
    let addr = server.local_addr();
    let timeout = Duration::from_secs(2);

    let mut api = LogClient::connect(addr, timeout).unwrap();
    let mut sched = LogClient::connect(addr, timeout).unwrap();
    let mut registry = LogClient::connect(addr, timeout).unwrap();

    // 1. Ping.
    assert_eq!(api.ping().unwrap(), (shard_id, term, 0));

    // 2. Worker directory: RegisterWorker -> ListWorkers -> UnregisterWorker -> ListWorkers.
    let worker1 = WorkerSummary {
        worker_id: 101,
        identity: "worker-1".into(),
        listen_addr: "127.0.0.1:45001".into(),
        tunnel_addr: "10.0.0.1:45001".into(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(3),
        total_cpu_millis: 8000,
        free_cpu_millis: 6000,
        total_memory_mib: 16384,
        free_memory_mib: 12288,
        reclaimable: false,
        draining: false,
        active_jobs: 1,
    };
    let worker2 = WorkerSummary {
        worker_id: 102,
        identity: "worker-2".into(),
        listen_addr: "127.0.0.1:45002".into(),
        tunnel_addr: String::new(),
        arch: HostArch::Arm64,
        lease_term: LeaseTerm(4),
        total_cpu_millis: 4000,
        free_cpu_millis: 4000,
        total_memory_mib: 8192,
        free_memory_mib: 8192,
        reclaimable: true,
        draining: false,
        active_jobs: 0,
    };
    sched.register_worker(worker1.clone()).unwrap();
    sched.register_worker(worker2.clone()).unwrap();
    assert_eq!(
        api.list_workers().unwrap(),
        vec![worker1.clone(), worker2.clone()]
    );
    sched.unregister_worker(worker2.worker_id).unwrap();
    assert_eq!(api.list_workers().unwrap(), vec![worker1.clone()]);

    // 3. Condvar long-poll wakeup on PollPendingCreates:
    //    Scheduler starts waiting BEFORE API appends the create request.
    let req1 = make_create([0xA1; 16], [0x11; 32], [0x22; 32], 50_000);
    let poll_handle = thread::spawn(move || {
        let t0 = Instant::now();
        let batch = sched.poll_pending_creates(0, 5_000).unwrap();
        (sched, batch, t0.elapsed())
    });

    thread::sleep(Duration::from_millis(40));
    let created = api
        .append_create(None, req1, 1_000)
        .unwrap()
        .expect("create succeeds");
    assert!(!created.deduplicated);
    assert_eq!(created.job_id, JobId::new(shard_id, 1));
    assert_eq!(created.log_index, 1);

    let (mut sched, batch, poll_elapsed) = poll_handle.join().unwrap();
    assert!(
        poll_elapsed < Duration::from_secs(2),
        "PollPendingCreates should wake via Condvar immediately, took {poll_elapsed:?}"
    );
    assert_eq!(batch.log_index, 1);
    assert_eq!(batch.leader_term, term);
    assert_eq!(batch.items.len(), 1);
    assert_eq!(batch.items[0].job_id, created.job_id);
    assert_eq!(batch.items[0].log_index, 1);
    assert_eq!(batch.items[0].request, req1);
    assert_eq!(batch.items[0].next_epoch, PlacementEpoch(1));

    // Idempotent retry deduplicates cleanly; stale explicit LeaderTerm is fenced.
    let retry = api
        .append_create(None, req1, 1_500)
        .unwrap()
        .expect("idempotent retry succeeds");
    assert!(retry.deduplicated);
    assert_eq!(retry.job_id, created.job_id);

    let stale_err = api
        .append_create(
            Some(LeaderTerm(0)),
            make_create([0xA2; 16], [0; 32], [0x33; 32], 50_000),
            1_500,
        )
        .unwrap()
        .unwrap_err();
    assert!(
        stale_err.contains("stale leader term"),
        "unexpected error: {stale_err}"
    );

    // 4. Registry LiveJobRoots includes the pending live job.
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    assert_eq!(
        registry.live_job_roots().unwrap(),
        vec![LiveJobRoot {
            job_id: created.job_id,
            manifest_blob: Some(BlobId::new(tag, [0x11; 32])),
            spec_blob: Some(BlobId::new(tag, [0x22; 32])),
            result_blob: None,
        }]
    );

    // 5. Condvar wakeup on WaitReady:
    //    API blocks on wait_ready BEFORE scheduler appends placement + reports ready.
    let job_id = created.job_id;
    let wait_handle = thread::spawn(move || {
        let mut waiter = LogClient::connect(addr, timeout).unwrap();
        let t0 = Instant::now();
        let st = waiter.wait_ready(job_id, 5_000).unwrap();
        (st, t0.elapsed())
    });

    thread::sleep(Duration::from_millis(40));
    let placement = PlacementRecord::assigned(
        job_id,
        worker1.worker_id,
        Attempt(1),
        PlacementEpoch(1),
        0x100,
        0x200,
        1_000,
    );
    let placed = sched
        .append_placement(term, placement)
        .unwrap()
        .expect("placement succeeds");
    assert_eq!(placed.record, placement);
    assert_eq!(placed.next_epoch, PlacementEpoch(2));

    // Stale ReportReady for wrong epoch must NOT satisfy WaitReady.
    sched
        .report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(99),
            ready: true,
            control_endpoint: "127.0.0.1:9999".into(),
            error_code: 0,
            error_message: String::new(),
        })
        .unwrap();

    // Real ReportReady wakes WaitReady immediately.
    sched
        .report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            ready: true,
            control_endpoint: "127.0.0.1:41234".into(),
            error_code: 0,
            error_message: String::new(),
        })
        .unwrap();

    let (ready_status, wait_elapsed) = wait_handle.join().unwrap();
    assert!(
        wait_elapsed < Duration::from_secs(2),
        "WaitReady should wake via Condvar immediately, took {wait_elapsed:?}"
    );
    assert!(ready_status.found);
    assert!(ready_status.ready);
    assert_eq!(ready_status.state, JobState::Running);
    assert_eq!(ready_status.placement, Some(placement));
    assert_eq!(ready_status.control_endpoint, "127.0.0.1:41234");
    assert_eq!(ready_status.exit, None);
    assert_eq!(ready_status.exit_count, 0);

    // 6. QueryJob and ListJobs reflect running state + create_request + endpoint.
    let queried = api.query_job(job_id).unwrap();
    assert!(queried.found);
    assert_eq!(queried.state, JobState::Running);
    assert_eq!(queried.create_request, Some(req1));
    assert_eq!(queried.placement, Some(placement));
    assert!(queried.ready);
    assert_eq!(queried.control_endpoint, "127.0.0.1:41234");

    let jobs = api.list_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].job_id, job_id);
    assert_eq!(jobs[0].state, JobState::Running);
    assert_eq!(jobs[0].worker_id, worker1.worker_id);
    assert_eq!(jobs[0].control_endpoint, "127.0.0.1:41234");

    // 7. AppendExit -> QueryJob shows terminal exit, LiveJobRoots becomes empty.
    let exit_rec = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Moved,
        worker_id: worker1.worker_id,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_500,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let exit_out = sched
        .append_exit(term, exit_rec)
        .unwrap()
        .expect("exit succeeds");
    assert!(matches!(
        exit_out,
        ExitOutcome::Recorded {
            record,
            exit_count: 1,
            ..
        } if record == exit_rec
    ));

    let after_exit = api.query_job(job_id).unwrap();
    assert_eq!(after_exit.state, JobState::Exited);
    assert!(!after_exit.ready);
    assert_eq!(after_exit.placement, None);
    assert_eq!(after_exit.exit, Some(exit_rec));
    assert_eq!(after_exit.exit_count, 1);
    assert!(registry.live_job_roots().unwrap().is_empty());

    // 8. WaitReady wakes immediately on spawn failure (ready=false) AND on terminal exit.
    let req2 = make_create([0xA3; 16], [0; 32], [0x44; 32], 50_000);
    let j2 = api
        .append_create(None, req2, 3_000)
        .unwrap()
        .unwrap()
        .job_id;
    sched
        .append_placement(
            term,
            PlacementRecord::assigned(
                j2,
                worker1.worker_id,
                Attempt(1),
                PlacementEpoch(1),
                0x100,
                0x201,
                1_000,
            ),
        )
        .unwrap()
        .expect("j2 placement succeeds");
    let fail_wait = thread::spawn(move || {
        let mut w = LogClient::connect(addr, timeout).unwrap();
        let t0 = Instant::now();
        let st = w.wait_ready(j2, 5_000).unwrap();
        (st, t0.elapsed())
    });
    thread::sleep(Duration::from_millis(30));
    sched
        .report_ready(ReadyReport {
            job_id: j2,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            ready: false,
            control_endpoint: String::new(),
            error_code: -22,
            error_message: "bad image".into(),
        })
        .unwrap();
    let (fail_st, fail_elapsed) = fail_wait.join().unwrap();
    assert!(fail_elapsed < Duration::from_secs(2));
    assert!(fail_st.found);
    assert!(!fail_st.ready);
    assert_eq!(fail_st.failed_code, -22);
    assert_eq!(fail_st.failed_message, "bad image");

    // Job 3 exits terminally without ever reporting ready -> WaitReady wakes immediately.
    let req3 = make_create([0xA5; 16], [0; 32], [0x45; 32], 50_000);
    let j3 = api
        .append_create(None, req3, 3_100)
        .unwrap()
        .unwrap()
        .job_id;
    sched
        .append_placement(
            term,
            PlacementRecord::assigned(
                j3,
                worker1.worker_id,
                Attempt(1),
                PlacementEpoch(1),
                0x100,
                0x202,
                1_000,
            ),
        )
        .unwrap()
        .expect("j3 placement succeeds");
    let exit_wait = thread::spawn(move || {
        let mut w = LogClient::connect(addr, timeout).unwrap();
        let t0 = Instant::now();
        let st = w.wait_ready(j3, 5_000).unwrap();
        (st, t0.elapsed())
    });
    thread::sleep(Duration::from_millis(30));
    let j3_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: j3,
        reason: ExitReason::Failed,
        worker_id: worker1.worker_id,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: -1,
        exited_at_unix_ms: 3_200,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    sched
        .append_exit(term, j3_exit)
        .unwrap()
        .expect("j3 exit succeeds");
    let (exit_st, exit_elapsed) = exit_wait.join().unwrap();
    assert!(exit_elapsed < Duration::from_secs(2));
    assert!(exit_st.found);
    assert!(!exit_st.ready);
    assert_eq!(exit_st.state, JobState::Exited);
    assert_eq!(exit_st.exit, Some(j3_exit));
    assert_eq!(exit_st.exit_count, 1);

    // 9. Resume exited job 1 -> scheduler PollPendingCreates observes resumed job with next_epoch=2.
    let (_, _, cur_idx) = api.ping().unwrap();
    let resume_req = make_resume([0xA4; 16], job_id, [0x55; 32], [0x66; 32], 60_000);
    let resumed = api
        .append_create(None, resume_req, 4_000)
        .unwrap()
        .expect("resume succeeds");
    assert_eq!(resumed.job_id, job_id);
    let resumed_batch = sched.poll_pending_creates(cur_idx, 1_000).unwrap();
    assert_eq!(resumed_batch.items.len(), 1);
    assert_eq!(resumed_batch.items[0].job_id, job_id);
    assert_eq!(resumed_batch.items[0].next_epoch, PlacementEpoch(2));

    // Clean shutdown on drop with open persistent clients completes promptly.
    let drop_start = Instant::now();
    drop(server);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "LogServer drop took too long: {:?}",
        drop_start.elapsed()
    );
}

#[test]
fn standalone_binary_serves_ephemeral_port_writes_addr_file_and_persists() {
    let tmp = TempDir::new("rvisor-log-bin-e2e");
    let state_dir = tmp.0.join("state");
    let addr_file = tmp.0.join("log.addr");

    let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-log"))
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("--addr-file")
        .arg(&addr_file)
        .arg("--shard-id")
        .arg("3")
        .arg("--sync-mode")
        .arg("always")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-infra-log binary");

    let stdout = child.stdout.take().expect("capture stdout");
    let _guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let addr_str = line
        .trim()
        .strip_prefix("listening=")
        .unwrap_or_else(|| panic!("expected listening=<addr>, got: {line:?}"));
    let addr: SocketAddr = addr_str.parse().expect("parse bound SocketAddr");

    // Verify --addr-file was atomically written with the identical bound address.
    let file_addr = fs::read_to_string(&addr_file).expect("read addr file");
    assert_eq!(file_addr.trim(), addr.to_string());

    // Drive the standalone binary via LogClient.
    let mut client = LogClient::connect(addr, Duration::from_secs(2)).unwrap();
    assert_eq!(client.ping().unwrap(), (3, LeaderTerm(1), 0));

    let req = make_create([0xBB; 16], [0x77; 32], [0x88; 32], 100_000);
    let out = client.append_create(None, req, 1_000).unwrap().unwrap();
    assert_eq!(out.job_id, JobId::new(3, 1));
    assert_eq!(out.log_index, 1);

    let queried = client.query_job(out.job_id).unwrap();
    assert!(queried.found);
    assert_eq!(queried.state, JobState::Pending);
    assert_eq!(queried.create_request, Some(req));

    // Terminate the child cleanly and verify WAL durability on reopen.
    drop(client);
    drop(_guard);

    let reopened = ShardLog::open(&state_dir, 3, LeaderTerm(1)).unwrap();
    assert_eq!(reopened.job_count(), 1);
    assert_eq!(reopened.job(out.job_id).unwrap().create_request, req);
}

#[test]
fn poll_pending_creates_paginates_large_backlog_without_frame_overflow() {
    let shared = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let total = rvisor_infra_log::MAX_POLL_PENDING_BATCH + 404;
    for i in 0..total {
        let mut req_id = [0u8; 16];
        req_id[0..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
        let req = make_create(req_id, [0x11; 32], [0x22; 32], 100_000);
        shared.append_create(None, req, 1_000).unwrap();
    }

    let mut server = LogServer::bind("127.0.0.1:0", shared).expect("bind LogServer");
    let mut client =
        LogClient::connect(server.local_addr(), Duration::from_secs(5)).expect("connect");

    let page1 = client.poll_pending_creates(0, 0).expect("page 1 over TCP");
    assert_eq!(page1.items.len(), rvisor_infra_log::MAX_POLL_PENDING_BATCH);
    assert_eq!(
        page1.log_index,
        page1.items.last().unwrap().log_index,
        "truncated page must return last item's log_index as pagination cursor"
    );

    let page2 = client
        .poll_pending_creates(page1.log_index, 0)
        .expect("page 2 over TCP");
    assert_eq!(page2.items.len(), 404);
    assert!(
        page2.items.first().unwrap().log_index > page1.log_index,
        "page 2 must resume strictly after page 1 cursor"
    );

    let page3 = client
        .poll_pending_creates(page2.log_index, 0)
        .expect("page 3 empty");
    assert!(page3.items.is_empty());

    // Verify every single sequence 1..=total appeared exactly once in order.
    let mut seen_seqs: Vec<u64> = page1
        .items
        .iter()
        .chain(page2.items.iter())
        .map(|item| item.job_id.sequence)
        .collect();
    seen_seqs.sort_unstable();
    let expected: Vec<u64> = (1..=(total as u64)).collect();
    assert_eq!(seen_seqs, expected);

    server.shutdown();
}

#[test]
fn truncated_max_frame_header_fails_with_eof_without_oom() {
    use rvisor_infra_log::rpc::{
        CONTROL_PROTOCOL_VERSION, ControlFrameHeader, MAX_CONTROL_FRAME_PAYLOAD, RpcError,
        read_control_frame,
    };

    let hdr = ControlFrameHeader {
        version: CONTROL_PROTOCOL_VERSION,
        msg_type: 1,
        payload_len: MAX_CONTROL_FRAME_PAYLOAD,
        correlation_id: 42,
    };
    let mut raw = Vec::from(hdr.encode());
    raw.extend_from_slice(&[0xAB; 12]); // far short of 16 MiB
    let mut cursor = std::io::Cursor::new(raw);
    let err = read_control_frame(&mut cursor).expect_err("truncated 16 MiB frame must fail");
    match err {
        RpcError::Io(io_err) => assert_eq!(io_err.kind(), std::io::ErrorKind::UnexpectedEof),
        other => panic!("expected UnexpectedEof, got {other:?}"),
    }
}

#[test]
fn u64_max_wait_ms_blocks_and_wakes_instead_of_returning_immediately() {
    let shared = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut server = LogServer::bind("127.0.0.1:0", shared.clone()).expect("bind LogServer");
    let addr = server.local_addr();

    let poller = thread::spawn(move || {
        let mut client = LogClient::connect(addr, Duration::from_secs(5)).unwrap();
        let t0 = Instant::now();
        let batch = client.poll_pending_creates(0, u64::MAX).unwrap();
        (batch, t0.elapsed())
    });

    thread::sleep(Duration::from_millis(60));
    let req = make_create([0xEE; 16], [0x11; 32], [0x22; 32], 100_000);
    let created = shared.append_create(None, req, 1_000).unwrap();

    let (batch, elapsed) = poller.join().unwrap();
    assert_eq!(
        batch.items.len(),
        1,
        "u64::MAX wait_ms must clamp and wait for Condvar wakeup instead of returning empty"
    );
    assert_eq!(batch.items[0].job_id, created.job_id);
    assert!(
        elapsed >= Duration::from_millis(40) && elapsed < Duration::from_secs(3),
        "expected wakeup after ~60ms, got {elapsed:?}"
    );

    server.shutdown();
}

#[test]
fn tcp_roundtrip_query_job_last_snapshot_live_roots_and_remove_manifest_owner() {
    let shard = 1u16;
    let term = LeaderTerm(1);
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let shared = SharedShardLog::new(ShardLog::in_memory(shard, term));
    let mut server = LogServer::bind("127.0.0.1:0", shared).expect("bind LogServer");
    let addr = server.local_addr();

    let mut client = LogClient::connect(addr, Duration::from_secs(5)).expect("connect");

    // 1. Create a job, place it, record a snapshot, and stop it (ExitReason::Moved).
    let req1 = make_create([0xF1; 16], [0x10; 32], [0x00; 32], 100_000);
    let job1 = client
        .append_create(None, req1, 1_000)
        .unwrap()
        .unwrap()
        .job_id;
    client
        .append_placement(
            term,
            PlacementRecord::assigned(job1, 1, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )
        .unwrap()
        .unwrap();
    let q_init = client.query_job(job1).unwrap();
    assert_eq!(q_init.last_snapshot, None);
    assert_eq!(q_init.last_snapshot_incarnation, 0);
    assert_eq!(q_init.incarnation, 1);

    let m_stop = [0xAA; 32];
    client
        .record_manifest_owner(job1, m_stop, 1)
        .unwrap()
        .expect("record_manifest_owner");
    let q_snap1 = client.query_job(job1).unwrap();
    assert_eq!(q_snap1.last_snapshot, Some(m_stop));
    assert_eq!(q_snap1.last_snapshot_incarnation, 1);
    assert_eq!(q_snap1.incarnation, 1);
    assert!(client.manifest_owned(77, m_stop).unwrap());

    client
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job1,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                reason: ExitReason::Moved,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap()
        .unwrap();

    // 2. Create a second job, record a fork-template snapshot, and exit it normally.
    let req2 = make_create([0xF2; 16], [0x20; 32], [0x00; 32], 100_000);
    let job2 = client
        .append_create(None, req2, 1_000)
        .unwrap()
        .unwrap()
        .job_id;
    client
        .append_placement(
            term,
            PlacementRecord::assigned(job2, 2, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )
        .unwrap()
        .unwrap();
    let m_fork = [0xBB; 32];
    client
        .record_manifest_owner(job2, m_fork, 1)
        .unwrap()
        .expect("record_manifest_owner fork");
    client
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job2,
                worker_id: 2,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: 2_500,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap()
        .unwrap();

    // Both stopped job's last_snapshot and exited job's fork template appear in live_job_roots().
    let roots = client.live_job_roots().unwrap();
    assert_eq!(
        roots,
        vec![
            LiveJobRoot {
                job_id: JobId::new(shard, 0),
                manifest_blob: Some(BlobId::new(tag, m_fork)),
                spec_blob: None,
                result_blob: None,
            },
            LiveJobRoot {
                job_id: job1,
                manifest_blob: Some(BlobId::new(tag, m_stop)),
                spec_blob: None,
                result_blob: None,
            },
        ]
    );

    // 3. Remove m_stop ownership over TCP: clears last_snapshot, drops root, and is idempotent.
    assert!(client.remove_manifest_owner(77, m_stop).unwrap().unwrap());
    assert!(!client.remove_manifest_owner(77, m_stop).unwrap().unwrap());
    let q_cleared = client.query_job(job1).unwrap();
    assert_eq!(q_cleared.last_snapshot, None);
    assert_eq!(q_cleared.last_snapshot_incarnation, 0);
    assert!(!client.manifest_owned(77, m_stop).unwrap());

    let roots_after = client.live_job_roots().unwrap();
    assert_eq!(
        roots_after,
        vec![LiveJobRoot {
            job_id: JobId::new(shard, 0),
            manifest_blob: Some(BlobId::new(tag, m_fork)),
            spec_blob: None,
            result_blob: None,
        }]
    );

    // 4. Owner record on already-exited job1 records ownership without setting last_snapshot.
    let m_late = [0xC0; 32];
    client
        .record_manifest_owner(job1, m_late, 1)
        .unwrap()
        .unwrap();
    assert!(client.manifest_owned(77, m_late).unwrap());
    let q_late = client.query_job(job1).unwrap();
    assert_eq!(q_late.last_snapshot, None);
    assert_eq!(q_late.last_snapshot_incarnation, 0);

    // 5. Snapshot -> stop -> resume -> second snapshot over TCP RPC: tag tracks incarnation across resume.
    let req3 = make_create([0xF4; 16], [0x30; 32], [0x00; 32], 100_000);
    let job3 = client
        .append_create(None, req3, 2_600)
        .unwrap()
        .unwrap()
        .job_id;
    client
        .append_placement(
            term,
            PlacementRecord::assigned(job3, 3, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
        )
        .unwrap()
        .unwrap();
    let m_inc1 = [0xCC; 32];
    client
        .record_manifest_owner(job3, m_inc1, 1)
        .unwrap()
        .unwrap();
    let q_pre_resume = client.query_job(job3).unwrap();
    assert_eq!(q_pre_resume.last_snapshot, Some(m_inc1));
    assert_eq!(q_pre_resume.last_snapshot_incarnation, 1);
    assert_eq!(q_pre_resume.incarnation, 1);
    client
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job3,
                worker_id: 3,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                reason: ExitReason::Moved,
                exited_at_unix_ms: 2_800,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap()
        .unwrap();

    let mut resume_req = make_create([0xF3; 16], m_inc1, [0x00; 32], 100_000);
    resume_req.flags = rvisor_protocol::CreateFlags::new(
        rvisor_protocol::CreateMode::Resume,
        rvisor_protocol::JobTier::OnDemand,
        rvisor_protocol::PreemptionOutcome::Move,
        false,
    );
    resume_req.job_id = job3;
    client
        .append_create(None, resume_req, 3_000)
        .unwrap()
        .unwrap();
    let q_resumed = client.query_job(job3).unwrap();
    assert_eq!(q_resumed.last_snapshot, Some(m_inc1));
    assert_eq!(q_resumed.last_snapshot_incarnation, 1);
    assert_eq!(q_resumed.incarnation, 2);

    let m_inc2 = [0xDD; 32];
    client
        .record_manifest_owner(job3, m_inc2, 2)
        .unwrap()
        .unwrap();
    let q_snap2 = client.query_job(job3).unwrap();
    assert_eq!(q_snap2.last_snapshot, Some(m_inc2));
    assert_eq!(q_snap2.last_snapshot_incarnation, 2);
    assert_eq!(q_snap2.incarnation, 2);

    server.shutdown();
}

#[test]
fn query_job_location_returns_shard_placement_and_single_worker() {
    let shard_id = 7u16;
    let term = LeaderTerm(1);
    let shared = SharedShardLog::new(ShardLog::in_memory(shard_id, term));
    let mut server = LogServer::bind("127.0.0.1:0", shared).unwrap();
    let mut client = LogClient::connect(server.local_addr(), Duration::from_secs(5)).unwrap();

    // Absent job.
    let absent = JobId::new(shard_id, 999);
    let loc_absent = client.query_job_location(absent).unwrap();
    assert_eq!(loc_absent.shard_id, shard_id);
    assert!(!loc_absent.found);
    assert_eq!(loc_absent.job_id, absent);
    assert!(loc_absent.create_request.is_none());
    assert!(loc_absent.placement.is_none());
    assert!(loc_absent.worker.is_none());

    // Pending (unplaced) job.
    let req = make_create([0xC1; 16], [0; 32], [0x44; 32], 50_000);
    let job_id = client
        .append_create(None, req, 1_000)
        .unwrap()
        .unwrap()
        .job_id;
    let loc_pending = client.query_job_location(job_id).unwrap();
    assert_eq!(loc_pending.shard_id, shard_id);
    assert!(loc_pending.found);
    assert_eq!(loc_pending.create_request, Some(req));
    assert!(loc_pending.placement.is_none());
    assert!(loc_pending.worker.is_none());

    // Placed job whose worker is registered among many other workers.
    let target_worker = WorkerSummary {
        worker_id: 500,
        identity: "worker-500".into(),
        listen_addr: "10.0.1.50:9000".into(),
        tunnel_addr: "10.0.1.50:7000".into(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(5),
        total_cpu_millis: 16_000,
        free_cpu_millis: 14_000,
        total_memory_mib: 32_768,
        free_memory_mib: 30_720,
        reclaimable: false,
        draining: false,
        active_jobs: 1,
    };
    client.register_worker(target_worker.clone()).unwrap();
    let placement = PlacementRecord::assigned(
        job_id,
        target_worker.worker_id,
        Attempt(1),
        PlacementEpoch(2),
        job_id.private_network_id().unwrap(),
        0,
        2_000,
    );
    client.append_placement(term, placement).unwrap().unwrap();
    let loc_placed = client.query_job_location(job_id).unwrap();
    assert_eq!(loc_placed.shard_id, shard_id);
    assert!(loc_placed.found);
    assert_eq!(loc_placed.create_request, Some(req));
    assert_eq!(loc_placed.placement, Some(placement));
    assert_eq!(loc_placed.worker, Some(target_worker.clone()));

    // Unregistering the worker clears worker while keeping placement.
    client.unregister_worker(target_worker.worker_id).unwrap();
    let loc_missing_worker = client.query_job_location(job_id).unwrap();
    assert_eq!(loc_missing_worker.placement, Some(placement));
    assert!(loc_missing_worker.worker.is_none());

    server.shutdown();
}
