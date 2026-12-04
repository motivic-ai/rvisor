use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_scheduler::{
    BatchPlacementRequest, PluginHost, PluginHostConfig, ReservationTracker, SchedulerConfig,
    SchedulerServer, ShardWatermark, TelemetryReconcileOutcome, WorkerHostMeta, WorkerLocality,
    WorkerTable, WorkerTelemetryBatch,
};
use rvisor_protocol::{
    AdmitDecision, HostArch, JobId, JobTier, LeaseTerm, SpawnAdmitReply, WorkerMessage,
};

use crate::harness::{
    join_mock_worker, make_request, make_worker_row, now_unix_ms, read_frame, send_frame,
    wait_for_workers,
};

#[test]
fn c3_out_of_order_telemetry_watermarks_end_to_end() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    // Join one worker with 4000 mCPU, 8192 MiB.
    let (mut w_stream, w_join) =
        join_mock_worker(sched.local_addr(), "wm-worker", false, 4000, 8192);
    wait_for_workers(&sched, 1);

    let now = now_unix_ms();
    // Place Job 1 (1500 mCPU) and Job 2 (1500 mCPU) -> 3000 reserved, 1000 effective free.
    let mut r1 = make_request(1, JobTier::OnDemand, 1500, 2048, 1);
    r1.request_id = [0x11; 16];
    let mut r2 = make_request(2, JobTier::OnDemand, 1500, 2048, 1);
    r2.request_id = [0x22; 16];
    shared_log.append_create(None, r1, now).expect("create 1");
    shared_log.append_create(None, r2, now).expect("create 2");

    let mut spawned = 0usize;
    while spawned < 2 {
        match read_frame(&mut w_stream) {
            WorkerMessage::SpawnBatch(b) => {
                for item in b.items {
                    send_frame(
                        &mut w_stream,
                        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                            request_id: item.request_id,
                            job_id: item.job_id,
                            attempt: item.attempt,
                            decision: AdmitDecision::Admitted,
                        }),
                        10 + spawned as u64,
                    );
                    spawned += 1;
                }
            }
            other => panic!("expected SpawnBatch, got {other:?}"),
        }
    }
    assert_eq!(sched.workers()[0].free_cpu_millis, 1000);
    assert_eq!(sched.workers()[0].active_jobs, 2);

    // Exercise live metadata update on SchedulerServer's columnar WorkerTable.
    assert!(sched.set_worker_metadata(
        w_join.worker_id,
        1,
        WorkerLocality {
            region_id: 1,
            az_id: 10,
            vpc_id: 100,
        },
    ));
    let rows = sched.worker_table_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].vpc_id, 100);
    assert_eq!(rows[0].az_id, 10);
    assert_eq!(rows[0].region_id, 1);

    // Submit Job 3 requesting 1500 mCPU -> must stay pending (only 1000 effective free).
    let mut r3 = make_request(3, JobTier::OnDemand, 1500, 2048, 1);
    r3.request_id = [0x33; 16];
    let j3 = shared_log
        .append_create(None, r3, now)
        .expect("create 3")
        .job_id;
    thread::sleep(Duration::from_millis(60));
    assert!(
        shared_log.placement(j3).is_none(),
        "Job 3 must not over-place"
    );

    // 1. Stale telemetry sampled BEFORE Job 1 & Job 2 (watermark = 0, free_cpu = 4000):
    //    MUST NOT drop reservations! Effective free remains 4000 - 3000 = 1000 mCPU.
    let out0 = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: w_join.worker_id,
        lease_term: w_join.lease_term,
        telemetry_seq: 1,
        observed_at_ms: 1000,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 0,
        }],
    });
    assert_eq!(
        out0,
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 0,
            remaining_reservations: 2,
            effective_watermark: 0,
        }
    );
    assert_eq!(sched.workers()[0].free_cpu_millis, 1000);
    assert!(shared_log.placement(j3).is_none());

    // 2. Telemetry batch #3 reflects Job 1 only (watermark = 1, free_cpu = 2500):
    //    Drops Job 1 reservation, KEEPS Job 2 reservation -> effective free = 2500 - 1500 = 1000!
    let out1 = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: w_join.worker_id,
        lease_term: w_join.lease_term,
        telemetry_seq: 3,
        observed_at_ms: 2000,
        free_cpu_millis: 2500,
        free_memory_mib: 6144,
        active_jobs: 1,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 1,
        }],
    });
    assert_eq!(
        out1,
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 1,
            remaining_reservations: 1,
            effective_watermark: 1,
        }
    );
    assert_eq!(sched.workers()[0].free_cpu_millis, 1000);
    assert!(shared_log.placement(j3).is_none());

    // 3. Out-of-order delayed telemetry #2 arrives late -> IGNORED (no regression!).
    let out_stale_seq = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: w_join.worker_id,
        lease_term: w_join.lease_term,
        telemetry_seq: 2,
        observed_at_ms: 1500,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 0,
        }],
    });
    assert_eq!(
        out_stale_seq,
        TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq
    );
    assert_eq!(sched.workers()[0].free_cpu_millis, 1000);

    // 4. Stale lease term batch -> IGNORED.
    let out_stale_lease = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: w_join.worker_id,
        lease_term: LeaseTerm(w_join.lease_term.0.saturating_sub(1)),
        telemetry_seq: 99,
        observed_at_ms: 9999,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 99,
        }],
    });
    assert_eq!(
        out_stale_lease,
        TelemetryReconcileOutcome::IgnoredStaleLease
    );

    // 5. Fresh telemetry #4 reflects seq <= 2 AND Job 1 freed capacity (free_cpu = 2500):
    //    Drops Job 2 reservation -> effective free = 2500 mCPU -> Job 3 places immediately!
    let out2 = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: w_join.worker_id,
        lease_term: w_join.lease_term,
        telemetry_seq: 4,
        observed_at_ms: 3000,
        free_cpu_millis: 2500,
        free_memory_mib: 6144,
        active_jobs: 1,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 2,
        }],
    });
    assert_eq!(
        out2,
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 1,
            remaining_reservations: 0,
            effective_watermark: 2,
        }
    );

    match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(b) => {
            assert_eq!(b.items.len(), 1);
            assert_eq!(b.items[0].job_id, j3);
        }
        other => panic!("expected Job 3 SpawnBatch after watermark freed headroom, got {other:?}"),
    }
}

#[test]
fn c3_worker_rejoin_resets_telemetry_seq_and_eligibility_dirty_uncordon() {
    // Part A: Live SchedulerServer worker rejoin resets `telemetry_seq` under higher LeaseTerm.
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");

    let (w_stream1, join1) =
        join_mock_worker(sched.local_addr(), "rejoin-telem-worker", false, 4000, 8192);
    wait_for_workers(&sched, 1);
    assert_eq!(join1.lease_term, LeaseTerm(1));

    // Telemetry seq=50 accepted under LeaseTerm(1).
    let b1 = WorkerTelemetryBatch {
        worker_id: join1.worker_id,
        lease_term: join1.lease_term,
        telemetry_seq: 50,
        observed_at_ms: 1000,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: Vec::new(),
    };
    assert!(matches!(
        sched.apply_telemetry(b1.clone()),
        TelemetryReconcileOutcome::Applied { .. }
    ));
    // Duplicate seq=50 rejected.
    assert_eq!(
        sched.apply_telemetry(b1.clone()),
        TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq
    );
    // Mismatched future lease_term=2 rejected while active lease is 1.
    assert_eq!(
        sched.apply_telemetry(WorkerTelemetryBatch {
            lease_term: LeaseTerm(2),
            telemetry_seq: 1,
            ..b1.clone()
        }),
        TelemetryReconcileOutcome::IgnoredStaleLease
    );

    // Worker rejoins with same identity -> strictly newer LeaseTerm(2).
    let (_w_stream2, join2) =
        join_mock_worker(sched.local_addr(), "rejoin-telem-worker", false, 4000, 8192);
    assert_eq!(join2.worker_id, join1.worker_id);
    assert!(join2.lease_term > join1.lease_term);
    // Wait until the server commits the superseding JoinRequest into WorkerTable.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if sched
            .worker_table_rows()
            .iter()
            .any(|r| r.worker_id == join2.worker_id && r.lease_term == join2.lease_term.0)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    drop(w_stream1);

    // Fresh worker process restarts telemetry_seq at 1 under LeaseTerm(2) -> MUST NOT be blackholed!
    let b2 = WorkerTelemetryBatch {
        worker_id: join2.worker_id,
        lease_term: join2.lease_term,
        telemetry_seq: 1,
        observed_at_ms: 2000,
        free_cpu_millis: 3500,
        free_memory_mib: 7168,
        active_jobs: 1,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: Vec::new(),
    };
    assert!(matches!(
        sched.apply_telemetry(b2),
        TelemetryReconcileOutcome::Applied { .. }
    ));
    assert_eq!(sched.workers()[0].free_cpu_millis, 3500);

    // Part B: `eligibility_dirty` ensures uncordon / lease renewal / telemetry uncordon followed
    // by `sync_soa_bytes()` (WITHOUT `refresh_host_eligibility`) never leaves Wasm blind!
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);
    let mut table = WorkerTable::with_capacity(1);
    table.upsert(make_worker_row(1, 1, 1, 10, 100, false, 4000, 8192), meta);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();

    let host = PluginHost::with_builtin_pack(PluginHostConfig::default()).expect("host");
    let reservations = ReservationTracker::new(0);
    let reqs = vec![BatchPlacementRequest::new(
        JobId::new(0, 1),
        make_request(1, JobTier::OnDemand, 500, 512, 1),
    )];

    // 1. Drain -> refresh -> sync -> unplaceable; uncordon -> sync ONLY -> immediately placeable!
    table.set_draining(1, true);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        None
    );
    table.set_draining(1, false);
    table.sync_soa_bytes(); // Intentionally skip refresh_host_eligibility!
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        Some(1)
    );

    // 2. Expire lease -> refresh -> sync -> unplaceable; renew lease -> sync ONLY -> immediately placeable!
    table.set_lease_expires_at(1, now);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        None
    );
    table.set_lease_expires_at(1, now + Duration::from_secs(60));
    table.sync_soa_bytes();
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        Some(1)
    );

    // 3. Telemetry drain -> refresh -> sync -> unplaceable; telemetry uncordon -> sync ONLY -> placeable!
    table.apply_telemetry_snapshot(1, 100, 4000, 8192, 0, true, 0);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        None
    );
    table.apply_telemetry_snapshot(1, 200, 4000, 8192, 0, false, 0);
    table.sync_soa_bytes();
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        Some(1)
    );
}
