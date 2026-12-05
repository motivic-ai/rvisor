use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_scheduler::{
    BatchDecisionTrace, BatchPlacementRequest, BuiltinPolicy, DEFAULT_FUEL_BUDGET, FallbackReason,
    FilterReject, PluginHost, PluginHostConfig, RecordedBatch, ReservationTracker, SchedulerConfig,
    SchedulerServer, WorkerHostMeta, WorkerTable, build_hostile_bypass_wasm,
    build_infinite_loop_wasm, build_oom_plugin_wasm, build_pack_plugin_wasm,
    build_spread_plugin_wasm, builtin_pack_plugin, builtin_spread_plugin, compare_replay,
    place_batch_native, replay_batch_with_plugin,
};
use rvisor_protocol::{HostArch, JobId, JobTier, WorkerMessage};

use crate::harness::{
    join_mock_worker, make_request, make_worker_row, now_unix_ms, read_frame, wait_for_workers,
};

#[test]
fn c4_live_atomic_swap_pack_spread_on_server_and_concurrent_threads() {
    // Part A: Live SchedulerServer swap (`spread` -> `pack` -> `spread`) with zero downtime.
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w1, w1_join) = join_mock_worker(sched.local_addr(), "swap-w1", false, 4000, 8192);
    let (mut w2, w2_join) = join_mock_worker(sched.local_addr(), "swap-w2", false, 4000, 8192);
    wait_for_workers(&sched, 2);
    assert!(w1_join.worker_id < w2_join.worker_id);

    let now = now_unix_ms();
    // Default plugin is `spread`. Job 1 lands on W1 (lowest worker_id tie-break).
    let mut req1 = make_request(1, JobTier::OnDemand, 1000, 1024, 1);
    req1.request_id = [0xA1; 16];
    let j1 = shared_log.append_create(None, req1, now).unwrap().job_id;
    let item1 = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected job 1 on W1, got {other:?}"),
    };
    assert_eq!(item1.job_id, j1);

    // Swap live to `pack`: Job 2 must pack onto partially loaded W1 (3000/4000 free) instead of empty W2!
    let v_pack = sched.swap_builtin_pack().expect("swap to pack");
    assert_eq!(sched.active_plugin_info(), Some(("pack".into(), v_pack)));

    let mut req2 = make_request(2, JobTier::OnDemand, 1000, 1024, 1);
    req2.request_id = [0xA2; 16];
    let j2 = shared_log.append_create(None, req2, now).unwrap().job_id;
    let item2 = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("under pack policy, job 2 must pack onto W1, got {other:?}"),
    };
    assert_eq!(item2.job_id, j2);

    // Swap live back to `spread`: Job 3 must spread onto emptiest W2 (4000/4000 free)!
    let v_spread = sched.swap_builtin_spread().expect("swap back to spread");
    assert!(v_spread > v_pack);
    assert_eq!(
        sched.active_plugin_info(),
        Some(("spread".into(), v_spread))
    );

    let mut req3 = make_request(3, JobTier::OnDemand, 1000, 1024, 1);
    req3.request_id = [0xA3; 16];
    let j3 = shared_log.append_create(None, req3, now).unwrap().job_id;
    let item3 = match read_frame(&mut w2) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("under spread policy, job 3 must spread onto W2, got {other:?}"),
    };
    assert_eq!(item3.job_id, j3);

    // Part B: Concurrent multi-threaded placement + rapid atomic swaps with zero dropped requests.
    let host = Arc::new(PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap());
    let now_inst = Instant::now();
    let exp = now_inst + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);
    let mut table = WorkerTable::with_capacity(4);
    table.upsert(make_worker_row(1, 1, 1, 1, 1, false, 2000, 4096), meta);
    table.upsert(make_worker_row(2, 1, 1, 1, 1, false, 4000, 8192), meta);
    table.sync_soa_bytes();
    let table = Arc::new(table);
    let reservations = Arc::new(ReservationTracker::new(0));
    let barrier = Arc::new(Barrier::new(5));

    let mut threads = Vec::new();
    for tid in 0..4u64 {
        let h = Arc::clone(&host);
        let t = Arc::clone(&table);
        let r = Arc::clone(&reservations);
        let b = Arc::clone(&barrier);
        threads.push(thread::spawn(move || {
            let reqs = vec![BatchPlacementRequest::new(
                JobId::new(0, tid + 1),
                make_request(tid + 1, JobTier::OnDemand, 500, 512, 1),
            )];
            b.wait();
            for _ in 0..50 {
                let out = h.place_batch(&t, &r, &reqs, 0, now_inst);
                assert!(
                    matches!(out.decisions[0].worker_id, Some(1 | 2)),
                    "zero dropped requests during concurrent live swap"
                );
                assert_eq!(out.trace.fallback_count, 0);
            }
        }));
    }

    let swapper_host = Arc::clone(&host);
    let swapper_barrier = Arc::clone(&barrier);
    let swapper = thread::spawn(move || {
        swapper_barrier.wait();
        for i in 0..20 {
            if i % 2 == 0 {
                swapper_host.swap_builtin_pack().unwrap();
            } else {
                swapper_host.swap_builtin_spread().unwrap();
            }
        }
    });

    for t in threads {
        t.join().unwrap();
    }
    swapper.join().unwrap();
    assert!(host.swap_count() >= 21);
}

#[test]
fn c4_shadow_mode_records_diffs_and_isolates_hostile_shadow_plugin() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(2);
    // W1 partially loaded (2000 free), W2 completely empty (4000 free)
    let mut w1 = make_worker_row(1, 1, 1, 10, 100, false, 2000, 4096);
    w1.active_jobs = 2;
    let w2 = make_worker_row(2, 1, 1, 10, 100, false, 4000, 8192);
    table.upsert(w1, meta);
    table.upsert(w2, meta);
    table.sync_soa_bytes();

    let reservations = ReservationTracker::new(0);
    let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap();
    host.set_shadow_plugin_bytes("pack-candidate", &build_pack_plugin_wasm())
        .unwrap();

    let reqs = vec![BatchPlacementRequest::new(
        JobId::new(0, 1),
        make_request(1, JobTier::OnDemand, 500, 512, 1),
    )];
    let live_res = host.place_batch(&table, &reservations, &reqs, 0, now);
    // Live is `spread` -> picks empty W2!
    assert_eq!(live_res.decisions[0].worker_id, Some(2));

    host.flush_shadow();
    let metrics = host.shadow_metrics();
    assert_eq!(metrics.batches_evaluated, 1);
    assert_eq!(metrics.total_requests, 1);
    assert_eq!(metrics.disagreed_requests, 1);
    assert_eq!(metrics.shadow_fallbacks, 0);

    let reports = host.take_shadow_reports();
    assert_eq!(reports.len(), 1);
    let rep = &reports[0];
    assert_eq!(rep.live_plugin_name, "spread");
    assert_eq!(rep.shadow_plugin_name, "pack-candidate");
    assert_eq!(rep.diffs.len(), 1);
    assert_eq!(rep.diffs[0].live_worker_id, Some(2));
    assert_eq!(rep.diffs[0].shadow_worker_id, Some(1));
    assert!(rep.shadow_fuel_consumed > 0);
    assert_eq!(rep.agreement_rate(), 0.0);

    // Hostile infinite-loop shadow plugin must trap cleanly without affecting live placements!
    host.set_fuel_budget(100_000);
    host.set_shadow_plugin_bytes("hostile-shadow", &build_infinite_loop_wasm())
        .unwrap();
    let live_res2 = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(live_res2.decisions[0].worker_id, Some(2));
    assert_eq!(live_res2.trace.fallback_count, 0);

    host.flush_shadow();
    let metrics2 = host.shadow_metrics();
    assert_eq!(metrics2.batches_evaluated, 2);
    assert_eq!(metrics2.shadow_fallbacks, 1);
    let reports2 = host.take_shadow_reports();
    assert_eq!(
        reports2[0].shadow_trace.batch_fallback_reason,
        FallbackReason::OutOfFuel
    );
}

#[test]
fn c4_deterministic_batch_recording_replay_and_trace_schema() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(6);
    for wid in 1..=6u64 {
        let mut row = make_worker_row(
            wid,
            1,
            1,
            10 + (wid % 2) as u32,
            100 + (wid % 3) as u32,
            wid % 3 == 0,
            4000 - (wid as u32 * 400),
            8192 - (wid as u32 * 512),
        );
        row.active_jobs = wid as u32;
        table.upsert(row, meta);
    }
    table.sync_soa_bytes();

    let mut reservations = ReservationTracker::new(2);
    reservations.record(1, JobId::new(2, 50), 500, 512);

    let cfg = PluginHostConfig {
        recording_enabled: true,
        trace_enabled: true,
        ..Default::default()
    };
    let host = PluginHost::with_builtin_spread(cfg).unwrap();
    let reqs = vec![
        BatchPlacementRequest::new(
            JobId::new(2, 1),
            make_request(1, JobTier::OnDemand, 500, 512, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(2, 2),
            make_request(2, JobTier::Spot, 500, 512, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(2, 3),
            make_request(3, JobTier::OnDemand, 500, 512, 1),
        )
        .with_excluded(vec![1]),
    ];

    let live = host.place_batch(&table, &reservations, &reqs, 0x1234_5678, now);
    let recorded_list = host.take_recorded_batches();
    assert_eq!(recorded_list.len(), 1);

    // Binary serialize + deserialize RecordedBatch losslessly.
    let encoded = recorded_list[0].encode();
    let decoded = RecordedBatch::decode(&encoded).expect("decode RecordedBatch");
    assert_eq!(decoded, recorded_list[0]);

    // Replay offline with spread -> bit-for-bit identical to live!
    let replay_spread = replay_batch_with_plugin(
        &decoded,
        builtin_spread_plugin(),
        PluginHostConfig::default(),
    )
    .expect("replay spread");
    assert_eq!(replay_spread.decisions, live.decisions);

    // Compare spread vs pack offline on the exact same recorded batch!
    let cmp = compare_replay(
        &decoded,
        builtin_spread_plugin(),
        builtin_pack_plugin(),
        PluginHostConfig::default(),
    )
    .expect("compare replay");
    assert_eq!(cmp.total_requests, 3);
    assert!(
        cmp.disagreed_count >= 1,
        "pack and spread must differ on unevenly loaded fleet"
    );

    // Verify decision-trace binary + JSON schema serialization.
    let tr_bytes = live.trace.encode();
    let tr_decoded = BatchDecisionTrace::decode(&tr_bytes).expect("decode trace");
    assert_eq!(tr_decoded, live.trace);
    let json = live.trace.to_json();
    assert!(json.contains("\"schema_version\":2"));
    assert!(json.contains("\"plugin_name\":\"spread\""));
    assert!(json.contains("\"fuel_consumed\":"));
    assert!(json.contains("\"copy_latency_ns\":"));
    assert!(json.contains("\"plugin_latency_ns\":"));
    assert!(json.contains("\"validate_latency_ns\":"));
    assert!(json.contains("\"fallback_reason\":\"none\""));
}

#[test]
fn c4_hostile_plugins_cannot_overcommit_capacity_or_bypass_any_stage() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(3);
    // W1 (idx 0): capacity for ONLY 1 job (1000 mCPU, 1024 MiB)
    table.upsert(make_worker_row(10, 1, 1, 1, 1, false, 1000, 1024), meta);
    // W2 (idx 1): capacity for 2 jobs (2000 mCPU, 2048 MiB)
    table.upsert(make_worker_row(20, 1, 1, 1, 1, false, 2000, 2048), meta);
    // W3 (idx 2): draining worker
    let mut w3 = make_worker_row(30, 1, 1, 1, 1, false, 4000, 8192);
    w3.draining = 1;
    table.upsert(w3, meta);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();

    let reservations = ReservationTracker::new(0);
    let host = PluginHost::with_builtin_spread(PluginHostConfig {
        fuel_budget: DEFAULT_FUEL_BUDGET,
        ..Default::default()
    })
    .unwrap();

    // 1. Hostile plugin tries to cram ALL 4 requests onto W1 (idx 0, worker_id 10),
    //    which only has capacity for 1! Host MUST accept req 0 on W1, reject reqs 1..3
    //    with InsufficientCapacity, re-place reqs 1 & 2 onto W2, and leave req 3 Unplaced!
    host.swap_plugin_bytes("evil_overcommit", &build_hostile_bypass_wasm(0, 10))
        .unwrap();
    let reqs: Vec<BatchPlacementRequest> = (1..=4)
        .map(|i| {
            BatchPlacementRequest::new(
                JobId::new(0, i),
                make_request(i, JobTier::OnDemand, 1000, 1024, 1),
            )
        })
        .collect();
    let res = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(res.decisions[0].worker_id, Some(10));
    assert_eq!(res.decisions[0].fallback_reason, FallbackReason::None);
    assert_eq!(res.decisions[1].worker_id, Some(20));
    assert_eq!(
        res.decisions[1].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::InsufficientCapacity)
    );
    assert_eq!(res.decisions[2].worker_id, Some(20));
    assert_eq!(
        res.decisions[2].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::InsufficientCapacity)
    );
    assert_eq!(
        res.decisions[3].worker_id, None,
        "must never invent capacity"
    );
    assert_eq!(
        res.decisions[3].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::InsufficientCapacity)
    );
    assert_eq!(res.trace.fallback_count, 3);

    // 2. Hostile plugin tries to place onto draining W3 (idx 2, worker_id 30) -> rejected!
    host.swap_plugin_bytes("evil_drain", &build_hostile_bypass_wasm(2, 30))
        .unwrap();
    let single = vec![BatchPlacementRequest::new(
        JobId::new(0, 99),
        make_request(99, JobTier::OnDemand, 500, 512, 1),
    )];
    let res_drain = host.place_batch(&table, &reservations, &single, 0, now);
    assert_eq!(
        res_drain.decisions[0].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::Draining)
    );
    assert!(matches!(res_drain.decisions[0].worker_id, Some(10 | 20)));

    // 3. Hostile plugin returning bogus out-of-range worker_idx -> InvalidPluginOutput + fallback!
    host.swap_plugin_bytes("evil_oob", &build_hostile_bypass_wasm(999, 999))
        .unwrap();
    let res_oob = host.place_batch(&table, &reservations, &single, 0, now);
    assert_eq!(
        res_oob.decisions[0].fallback_reason,
        FallbackReason::InvalidPluginOutput
    );
    assert!(matches!(res_oob.decisions[0].worker_id, Some(10 | 20)));

    // 4. Infinite loop + OOM trap recovery: after trapping, swapping back to spread works cleanly!
    host.set_fuel_budget(200_000);
    host.swap_plugin_bytes("evil_loop", &build_infinite_loop_wasm())
        .unwrap();
    let res_loop = host.place_batch(&table, &reservations, &single, 0, now);
    assert_eq!(
        res_loop.decisions[0].fallback_reason,
        FallbackReason::OutOfFuel
    );
    assert!(res_loop.decisions[0].worker_id.is_some());

    host.swap_plugin_bytes("evil_oom", &build_oom_plugin_wasm())
        .unwrap();
    let res_oom = host.place_batch(&table, &reservations, &single, 0, now);
    assert_eq!(
        res_oom.decisions[0].fallback_reason,
        FallbackReason::MemoryLimitExceeded
    );
    assert!(res_oom.decisions[0].worker_id.is_some());

    host.set_fuel_budget(DEFAULT_FUEL_BUDGET);
    host.swap_plugin_bytes("spread-clean", &build_spread_plugin_wasm())
        .unwrap();
    let res_ok = host.place_batch(&table, &reservations, &single, 0, now);
    let native_ref = place_batch_native(
        &table,
        &reservations,
        &single,
        0,
        1,
        now,
        BuiltinPolicy::Spread,
        0,
        true,
        FallbackReason::None,
    );
    assert_eq!(
        res_ok.decisions[0].worker_id,
        native_ref.decisions[0].worker_id
    );
    assert_eq!(res_ok.decisions[0].fallback_reason, FallbackReason::None);
}
