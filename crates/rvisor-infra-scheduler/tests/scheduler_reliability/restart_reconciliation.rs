use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::{JobState, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{LogMode, SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    ExitReason, LeaderTerm, ReadyOutcome, SpawnReadyEvent, TelemetryBatch, TerminateResponse,
    TerminateStatus, WorkerMessage,
};

use crate::harness::{
    TempDir, default_probe, join_worker, make_create, now_unix_ms, read_frame, read_frame_with_hdr,
    send_frame, wait_for_exited, wait_for_worker_count,
};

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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
            job_activity: Vec::new(),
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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
