#![forbid(unsafe_code)]

//! End-to-end integration test for live heartbeat-driven billing and quota preemption
//! (`#2903`) backed by a real in-process `rvisor-infra-data` server (`Opcode::DictDebit`).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::LocalDirStore;
use rvisor_infra_data::{
    BoundAddress, CreateOrOpenReq, DataClient, DataServer, DataService, DataServiceConfig,
    DictDebitStatus, DurabilityMode, ListenEndpoint, LocalWalDataLog, ObjectKind, SystemClock,
};
use rvisor_infra_log::{LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::wire::read_worker_frame_after_magic;
use rvisor_infra_scheduler::{
    ActiveBilledJob, BillingRateCard, DataClientQuotaBackend, PreemptionAction,
    QUOTA_EXHAUSTED_REASON, QuotaAdmissionDenied, QuotaBillingConfig, QuotaBillingEnforcer,
    QuotaDebitBackend,
};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, FRAME_MAGIC,
    HashAlgorithm, HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier,
    JoinRequest, LeaderTerm, PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome, RECORD_VERSION,
    ReadyOutcome, RuntimeMaintenanceKind, SpawnAdmitReply, SpawnReadyEvent, TelemetryBatch,
    WorkerMessage,
};

#[test]
fn live_dict_debit_heartbeats_preempt_on_zero_and_recover_on_top_up() {
    let tmp = tempfile::TempDir::new().expect("create temp dir");
    let wal_dir = tmp.path().join("wal");
    let blob_dir = tmp.path().join("blobs");
    std::fs::create_dir_all(&wal_dir).expect("mkdir wal");
    std::fs::create_dir_all(&blob_dir).expect("mkdir blobs");

    let log = Arc::new(
        LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).expect("open wal"),
    );
    let blobs = Arc::new(LocalDirStore::open(&blob_dir).expect("open blob store"));
    let clock = Arc::new(SystemClock::new());
    let svc = Arc::new(
        DataService::open(DataServiceConfig::default(), log, blobs, clock)
            .expect("open data service"),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind data server")
        .spawn();
    let addr = server.bound_addr().clone();

    let mut client = DataClient::connect(&addr).expect("connect data client");
    let mut create = CreateOrOpenReq::named(ObjectKind::Dict, "rvisor.billing", "quotas");
    create.durable_default = true;
    let object_id = client
        .create_or_open(&create)
        .expect("create quotas dict")
        .object_id;

    let backend = Arc::new(DataClientQuotaBackend::new(client, object_id, true));
    let config = QuotaBillingConfig {
        rate_card: BillingRateCard {
            micro_credits_per_vcpu_sec: 1_000,
            micro_credits_per_gib_sec: 250,
            micro_credits_per_gpu_sec: 0,
            min_debit_micro_credits: 1,
        },
        grace_ms: 5_000,
        fail_closed_on_missing_account: true,
    };
    let enforcer = QuotaBillingEnforcer::new(Arc::clone(&backend) as _, config);

    let tenant_id = 77u64;
    // Missing account fails closed when configured.
    assert_eq!(
        enforcer.check_admission(tenant_id),
        Err(QuotaAdmissionDenied {
            tenant_id,
            balance: None,
        })
    );

    // Seed tenant with 3_000 micro-credits (1 vCPU + 1 GiB = 1_250 micro-credits/sec).
    let seed = enforcer
        .top_up_tenant(tenant_id, 3_000, 1)
        .expect("top up tenant");
    assert_eq!(seed.status, DictDebitStatus::Applied);
    assert_eq!(seed.new_balance, 3_000);
    assert!(enforcer.check_admission(tenant_id).is_ok());

    let job = ActiveBilledJob {
        job_id: JobId::new(1, 501),
        tenant_id,
        worker_id: 9,
        attempt: Attempt(1),
        epoch: PlacementEpoch(3),
        cpu_millis: 1_000,
        memory_mib: 1_024,
        gpu_count: 0,
    };
    enforcer.record_job_started(job, 10_000);

    let t0 = Instant::now();
    // Heartbeat 1: +1s -> debits 1_250, balance = 1_750.
    let rep1 = enforcer
        .process_worker_heartbeat(9, 11_000, &[job], t0)
        .expect("heartbeat 1");
    assert_eq!(rep1.debited_jobs, 1);
    assert_eq!(rep1.deduplicated_items, 0);
    assert!(rep1.actions.is_empty());
    let acct1 = backend
        .query_balance(tenant_id)
        .expect("query balance 1")
        .expect("account exists");
    assert_eq!(acct1.balance, 1_750);
    assert_eq!(acct1.total_debited, 1_250);

    // Replay the exact same [10_000, 11_000] heartbeat window through a second enforcer
    // (simulating scheduler restart) -> deduplicated exact-once in rvisor-infra-data!
    let replay_client = DataClient::connect(&addr).expect("connect replay client");
    let replay_backend = Arc::new(DataClientQuotaBackend::new(replay_client, object_id, true));
    let replay_enforcer = QuotaBillingEnforcer::new(replay_backend, config);
    replay_enforcer.record_job_started(job, 10_000);
    let rep_dup = replay_enforcer
        .process_worker_heartbeat(9, 11_000, &[job], t0)
        .expect("replayed heartbeat");
    assert_eq!(rep_dup.debited_jobs, 1);
    assert_eq!(rep_dup.deduplicated_items, 1);
    let acct_after_dup = backend
        .query_balance(tenant_id)
        .expect("query balance after dup")
        .expect("account exists");
    assert_eq!(acct_after_dup.balance, 1_750);
    assert_eq!(acct_after_dup.total_debited, 1_250);

    // Heartbeat 2: +2s -> 2_500 requested, saturates to 0 and triggers NotifyMaintenance!
    let t_exhaust = t0 + Duration::from_secs(2);
    let rep2 = enforcer
        .process_worker_heartbeat(9, 13_000, &[job], t_exhaust)
        .expect("heartbeat 2");
    assert_eq!(rep2.debited_jobs, 1);
    assert_eq!(rep2.exhausted_tenants, vec![tenant_id]);
    assert_eq!(rep2.actions.len(), 1);

    let maintenance_req = match &rep2.actions[0] {
        PreemptionAction::NotifyMaintenance { worker_id, request } => {
            assert_eq!(*worker_id, 9);
            assert_eq!(request.job_id, job.job_id);
            assert_eq!(request.attempt, job.attempt);
            assert_eq!(request.epoch, job.epoch);
            assert_eq!(request.notice.kind, RuntimeMaintenanceKind::Terminate);
            assert_eq!(request.notice.grace_ms, 5_000);
            assert_eq!(
                request.notice.reason.as_deref(),
                Some(QUOTA_EXHAUSTED_REASON)
            );
            request.clone()
        }
        other => panic!("expected NotifyMaintenance, got {other:?}"),
    };

    // Verify wire roundtrip of WorkerMessage::MaintenanceNoticeRequest.
    let wire_msg = WorkerMessage::MaintenanceNoticeRequest(maintenance_req);
    let frame = wire_msg.encode_frame(42).expect("encode maintenance frame");
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode maintenance frame");
    assert_eq!(hdr.correlation_id, 42);
    assert_eq!(decoded, wire_msg);

    // Verify balance is clamped to 0 in rvisor-infra-data and admission fails closed.
    let acct2 = backend
        .query_balance(tenant_id)
        .expect("query balance 2")
        .expect("account exists");
    assert_eq!(acct2.balance, 0);
    assert_eq!(acct2.total_debited, 3_000);
    assert_eq!(
        enforcer.check_admission(tenant_id),
        Err(QuotaAdmissionDenied {
            tenant_id,
            balance: Some(0),
        })
    );

    // Before grace window expires: no TerminateRequest.
    assert!(
        enforcer
            .poll_due_terminations(t_exhaust + Duration::from_millis(4_999))
            .is_empty()
    );

    // After grace window expires: hard TerminateRequest(grace_ms=0) emitted.
    let terms = enforcer.poll_due_terminations(t_exhaust + Duration::from_millis(5_000));
    assert_eq!(terms.len(), 1);
    match &terms[0] {
        PreemptionAction::Terminate { worker_id, request } => {
            assert_eq!(*worker_id, 9);
            assert_eq!(request.job_id, job.job_id);
            assert_eq!(request.epoch, job.epoch);
            assert_eq!(request.grace_ms, 0);
        }
        other => panic!("expected Terminate, got {other:?}"),
    }

    // Top-up re-enables admission!
    let top_up2 = enforcer
        .top_up_tenant(tenant_id, 10_000, 2)
        .expect("top up recovery");
    assert_eq!(top_up2.status, DictDebitStatus::Applied);
    assert_eq!(top_up2.new_balance, 10_000);
    assert!(enforcer.check_admission(tenant_id).is_ok());

    server.shutdown();
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_millis() as u64
}

fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path) {
            let trimmed = text.trim();
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                return addr;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for scheduler addr file {}",
        path.display()
    );
}

fn write_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let bytes = msg.encode_frame(corr).expect("encode worker frame");
    stream.write_all(&bytes).expect("write worker frame");
    stream.flush().expect("flush worker frame");
}

fn read_worker_msg(stream: &mut TcpStream) -> WorkerMessage {
    let mut magic = [0u8; 4];
    stream.read_exact(&mut magic).expect("read frame magic");
    assert_eq!(magic, FRAME_MAGIC);
    let (_hdr, msg) = read_worker_frame_after_magic(stream, magic).expect("decode worker frame");
    msg
}

#[test]
fn cli_data_addr_live_heartbeat_debit_and_quota_exhausted_preemption() {
    let tmp = tempfile::TempDir::new().expect("create temp dir");
    let wal_dir = tmp.path().join("wal");
    let blob_dir = tmp.path().join("blobs");
    std::fs::create_dir_all(&wal_dir).expect("mkdir wal");
    std::fs::create_dir_all(&blob_dir).expect("mkdir blobs");

    // 1. Start a live in-process rvisor-infra-data server and seed tenant 77's quota balance
    //    in the canonical control-plane billing dict (`rvisor.control` / `rvisor.billing.quotas`).
    let log = Arc::new(
        LocalWalDataLog::open(&wal_dir, DurabilityMode::WalFdatasyncGroupCommit).expect("open wal"),
    );
    let blobs = Arc::new(LocalDirStore::open(&blob_dir).expect("open blob store"));
    let clock = Arc::new(SystemClock::new());
    let svc = Arc::new(
        DataService::open(DataServiceConfig::default(), log, blobs, clock)
            .expect("open data service"),
    );
    let data_server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind data server")
        .spawn();
    let data_addr_str = match data_server.bound_addr() {
        BoundAddress::Tcp(sa) => sa.to_string(),
        other => panic!("expected TCP data server addr, got {other:?}"),
    };

    let seed_client = DataClient::connect(data_server.bound_addr()).expect("connect data client");
    let billing_observer =
        DataClientQuotaBackend::open_or_create_default(seed_client).expect("open billing dict");
    let tenant_id = 77u64;
    // 4 vCPU + 4 GiB under default BillingRateCard = 5_000 micro-credits/sec (~500 per 100 ms).
    let initial_credits = 1_500i64;
    let seed = billing_observer
        .credit_tenant(tenant_id, initial_credits, 1)
        .expect("seed tenant credits");
    assert_eq!(seed.status, DictDebitStatus::Applied);
    assert_eq!(seed.new_balance, initial_credits);

    // 2. Start an in-process remote LogServer so we can submit a job to the scheduler binary.
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut log_server =
        LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind in-process log server");
    let log_addr = log_server.local_addr();

    // 3. Launch the real `rvisor-infra-scheduler` binary wired with `--data-addr`.
    let addr_file = tmp.path().join("scheduler.addr");
    let _sched_child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .args([
                "--listen",
                "127.0.0.1:0",
                "--log",
                &log_addr.to_string(),
                "--data-addr",
                &data_addr_str,
                "--addr-file",
            ])
            .arg(&addr_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn rvisor-infra-scheduler"),
    );
    let sched_addr = wait_for_addr_file(&addr_file, Duration::from_secs(10));

    // 4. Connect a mock worker and join the scheduler.
    let mut worker = TcpStream::connect(sched_addr).expect("connect mock worker");
    worker
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    worker
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    write_worker_msg(
        &mut worker,
        &WorkerMessage::JoinRequest(JoinRequest {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            identity: "billing-test-worker".into(),
            listen_addr: "127.0.0.1:42010".into(),
            tunnel_addr: String::new(),
            probe: HostProbe {
                arch: HostArch::Arm64,
                cpu_feature_fingerprint: [0x11; 32],
                total_memory_mib: 16_384,
                total_cpu_millis: 8_000,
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
                gpu_classes: Vec::new(),
                gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
                warden_build_digest: [0; 32],
                vivid_machine_view_digest: [0; 32],
                vivid_cpu_tags: Vec::new(),
            },
        }),
        1,
    );
    let join_resp = match read_worker_msg(&mut worker) {
        WorkerMessage::JoinResponse(resp) => resp,
        other => panic!("expected JoinResponse, got {other:?}"),
    };

    // 5. Append a job for tenant 77 and admit/ready it on the mock worker.
    let create_req = JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        shape_class: 1,
        tenant_id,
        request_id: [0xAB; 16],
        manifest_digest: [0x11; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 4_000,
        memory_mib: 4_096,
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        deadline_unix_ms: now_unix_ms() + 60_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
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
    };
    let job_id = shared_log
        .append_create(None, create_req, now_unix_ms())
        .expect("append job create")
        .job_id;

    let spawn_item = match read_worker_msg(&mut worker) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            batch.items[0].clone()
        }
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(spawn_item.job_id, job_id);

    write_worker_msg(
        &mut worker,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: spawn_item.request_id,
            job_id,
            attempt: spawn_item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        2,
    );
    write_worker_msg(
        &mut worker,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: spawn_item.request_id,
            job_id,
            attempt: spawn_item.attempt,
            epoch: spawn_item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/billing-test.sock".into(),
            },
        }),
        3,
    );
    assert!(shared_log.wait_ready(job_id, 5_000).ready);

    // 6. Send periodic TelemetryBatch heartbeats until the live `--data-addr` DictDebit
    //    drains tenant 77's balance to 0 and triggers MaintenanceNoticeRequest(quota_exhausted).
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seq = 10u64;
    let mut saw_partial_or_zero_debit = false;
    loop {
        thread::sleep(Duration::from_millis(120));
        write_worker_msg(
            &mut worker,
            &WorkerMessage::TelemetryBatch(TelemetryBatch {
                worker_id: join_resp.worker_id,
                lease_term: join_resp.lease_term,
                region_id: 0,
                az_id: 0,
                vpc_id: 0,
                free_cpu_millis: 4_000,
                free_memory_mib: 12_288,
                active_jobs: 1,
                pending_exits: 0,
                draining: false,
                drain_deadline_ms: 0,
                reclaim_notice_received: false,
                reclaim_deadline_ms: 0,
                exposure_bytes: 0,
                drain_rate_bps: 0,
                watermarks: Vec::new(),
                job_activity: Vec::new(),
            }),
            seq,
        );
        seq += 1;

        let acct = billing_observer
            .query_balance(tenant_id)
            .expect("query live balance")
            .expect("tenant account exists");
        if acct.balance < initial_credits {
            saw_partial_or_zero_debit = true;
        }
        if acct.balance == 0 {
            assert_eq!(acct.total_debited, initial_credits as u64);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for --data-addr heartbeat debit to exhaust balance (remaining={})",
            acct.balance
        );
    }
    assert!(saw_partial_or_zero_debit);

    // 7. Confirm the scheduler dispatched MaintenanceNoticeRequest(reason="quota_exhausted").
    let notice_req = loop {
        match read_worker_msg(&mut worker) {
            WorkerMessage::MaintenanceNoticeRequest(req) => break req,
            WorkerMessage::SpawnBatch(_) => continue,
            other => panic!("expected MaintenanceNoticeRequest, got {other:?}"),
        }
    };
    assert_eq!(notice_req.job_id, job_id);
    assert_eq!(notice_req.attempt, spawn_item.attempt);
    assert_eq!(notice_req.epoch, spawn_item.epoch);
    assert_eq!(notice_req.notice.kind, RuntimeMaintenanceKind::Terminate);
    assert_eq!(
        notice_req.notice.reason.as_deref(),
        Some(QUOTA_EXHAUSTED_REASON)
    );

    log_server.shutdown();
    data_server.shutdown();
}
