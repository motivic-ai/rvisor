use std::io::{ErrorKind, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_scheduler::{
    SchedulerConfig, SchedulerServer, TelemetryReconcileOutcome, WorkerTelemetryBatch,
};
use rvisor_protocol::{
    AdmitDecision, ExitReason, FrameHeader, ReadyOutcome, RefusalReason, SpawnAdmitReply,
    SpawnReadyEvent, WorkerMessage,
};

use crate::harness::{
    default_probe, join_worker, make_create, now_unix_ms, read_frame, send_frame, wait_for_exited,
    wait_for_worker_count, wait_for_zero_reservations,
};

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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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
