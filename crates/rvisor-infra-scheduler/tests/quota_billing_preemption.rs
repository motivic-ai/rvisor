#![forbid(unsafe_code)]

//! End-to-end integration test for live heartbeat-driven billing and quota preemption
//! (`#2903`) backed by a real in-process `rvisor-infra-data` server (`Opcode::DictDebit`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_blob::LocalDirStore;
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataService, DataServiceConfig, DictDebitStatus,
    DurabilityMode, ListenEndpoint, LocalWalDataLog, ObjectKind, SystemClock,
};
use rvisor_infra_scheduler::{
    ActiveBilledJob, BillingRateCard, DataClientQuotaBackend, PreemptionAction,
    QUOTA_EXHAUSTED_REASON, QuotaAdmissionDenied, QuotaBillingConfig, QuotaBillingEnforcer,
    QuotaDebitBackend,
};
use rvisor_protocol::{Attempt, JobId, PlacementEpoch, WardenMaintenanceKind, WorkerMessage};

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
            assert_eq!(request.notice.kind, WardenMaintenanceKind::Terminate);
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
