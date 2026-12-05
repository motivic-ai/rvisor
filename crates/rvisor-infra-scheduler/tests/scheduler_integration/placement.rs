use std::collections::HashSet;
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::{JobState, LogClient, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{MAX_SPAWN_BATCH_ITEMS, SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AdmitDecision, BlobId, ExitReason, ExitRecord, ExitReport, HostArch, JobTier, LeaderTerm,
    PlacementEpoch, RECORD_VERSION, ReadyOutcome, RefusalReason, SpawnAdmitReply, SpawnReadyEvent,
    WorkerMessage,
};

use crate::harness::{
    TempDir, default_probe, join_worker, make_create, now_unix_ms, read_frame, send_frame,
    try_read_frame, wait_for_worker_count,
};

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
            batch.items[0].clone()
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
    let item1 = items
        .iter()
        .find(|i| i.job_id == job1)
        .expect("job1 item")
        .clone();
    let item2 = items
        .iter()
        .find(|i| i.job_id == job2)
        .expect("job2 item")
        .clone();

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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
            batch.items[0].clone()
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
            let item = batch.items[0].clone();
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
