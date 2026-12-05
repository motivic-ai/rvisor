use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::JobState;
use rvisor_infra_scheduler::{CancelPlacementOutcome, SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, BlobClass, BlobId, BlobTag, CancelResponse, CancelStatus,
    CreateFlags, CreateMode, DrainResponse, ExitReason, ExitRecord, ExitReport, HashAlgorithm,
    HostArch, JobCreateRequest, JobKind, JobTier, PreemptionOutcome, RECORD_VERSION, ReadyOutcome,
    RefusalReason, SpawnAdmitReply, SpawnMode, SpawnReadyEvent, SpawnSource, TerminateResponse,
    TerminateStatus, WorkerMessage,
};

use crate::harness::{
    default_probe, join_worker, make_create, now_unix_ms, read_frame, read_frame_with_hdr,
    send_frame, try_read_frame, wait_for_socket_eof, wait_for_worker_count,
};

#[test]
fn safe_replacement_cancel_running_vs_cancelled_and_lease_expiry() {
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
    wait_for_worker_count(&sched, 2, Duration::from_secs(1));
    assert!(wa_join.worker_id < wb_join.worker_id);

    let now = now_unix_ms();
    let job_running = shared_log
        .append_create(
            None,
            make_create([0xD1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create job_running")
        .job_id;

    let item_running = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch on A, got {other:?}"),
    };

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

    assert!(
        try_read_frame(&mut wb, Duration::from_millis(120)).is_none(),
        "job reported Running MUST NOT be re-placed while worker lease is live"
    );
    assert_eq!(
        shared_log.placement(job_running).unwrap().worker_id,
        wa_join.worker_id
    );

    let job_cancel = shared_log
        .append_create(
            None,
            make_create([0xD2; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create job_cancel")
        .job_id;
    let item_cancel = match read_frame(&mut wb) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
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

    let replaced = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected re-placed SpawnBatch on A, got {other:?}"),
    };
    assert_eq!(replaced.job_id, job_cancel);
    assert!(replaced.epoch > item_cancel.epoch);
    assert!(replaced.attempt > item_cancel.attempt);

    // Part C: Unresponsive worker with short monotonic lease.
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
            make_create([0xD3; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create job_expire")
        .job_id;
    let first_item = match read_frame(&mut silent_a) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch on silent-a, got {other:?}"),
    };

    let live_res = short_sched
        .cancel_placement(job_expire, Duration::from_millis(40))
        .expect("cancel while lease live");
    assert_eq!(live_res, CancelPlacementOutcome::TimedOutLeaseLive);

    // Once silent_a's lease lapses without renewing, the scheduler closes its connection and
    // ends its unready placement via the departure sweep (`ExitReason::Failed`).
    wait_for_socket_eof(&mut silent_a, Duration::from_secs(2));
    let _ = first_item;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let q = short_log.query_job(job_expire);
        if q.state == JobState::Exited {
            assert_eq!(q.exit.expect("exit record").reason, ExitReason::Failed);
            assert_eq!(short_sched.worker_count(), 0);
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "job_expire never reached Exited after silent_a lease lapse: {:?}",
        short_log.query_job(job_expire)
    );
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
            make_create([0xF1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let first = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(first.mode, SpawnMode::Clone);
    assert!(matches!(first.source, SpawnSource::ColdBoot { .. }));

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

    send_frame(
        &mut w1,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w1_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Moved,
                worker_id: w1_join.worker_id,
                epoch: first.epoch,
                attempt: first.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 20,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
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
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: tag,
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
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
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    shared_log
        .append_create(None, resume_req, now)
        .expect("append resume");

    let resumed = match read_frame(&mut w2) {
        WorkerMessage::SpawnBatch(b) => {
            assert_eq!(b.lease_term, w2_join.lease_term);
            b.items[0].clone()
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

#[test]
fn refused_after_admitted_or_ready_is_ignored_no_double_placement() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut wa, wa_join) = join_worker(
        sched.local_addr(),
        "dup-refuse-a",
        default_probe(HostArch::Arm64, false),
    );
    let (mut wb, wb_join) = join_worker(
        sched.local_addr(),
        "dup-refuse-b",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(1));
    assert!(wa_join.worker_id < wb_join.worker_id);

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0x51; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch on A, got {other:?}"),
    };

    // Admit, then immediately send a bogus Refused(NoCapacity) for the same attempt.
    send_frame(
        &mut wa,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        10,
    );
    send_frame(
        &mut wa,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Refused(RefusalReason::NoCapacity),
        }),
        11,
    );

    // Must NOT be re-placed onto Worker B!
    assert!(
        try_read_frame(&mut wb, Duration::from_millis(120)).is_none(),
        "Refused after Admitted MUST NOT trigger double placement"
    );
    let p = shared_log.placement(job_id).expect("placement intact");
    assert_eq!(p.worker_id, wa_join.worker_id);
    assert_eq!(p.epoch, item.epoch);

    // Also report Ready and send ANOTHER bogus Refused -> still ignored, capacity stays reserved.
    send_frame(
        &mut wa,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            epoch: item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/still-running.sock".into(),
            },
        }),
        12,
    );
    let ready = shared_log.wait_ready(job_id, 2_000);
    assert!(ready.ready);

    send_frame(
        &mut wa,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Refused(RefusalReason::Draining),
        }),
        13,
    );
    assert!(try_read_frame(&mut wb, Duration::from_millis(100)).is_none());

    let wa_summary = sched
        .workers()
        .into_iter()
        .find(|w| w.worker_id == wa_join.worker_id)
        .expect("worker A present");
    assert_eq!(wa_summary.active_jobs, 1);
    assert!(!wa_summary.draining);
}

#[test]
fn concurrent_cancel_placement_calls_do_not_clobber_each_other() {
    let sched = Arc::new(
        SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
            .expect("start scheduler"),
    );
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut wa, wa_join) = join_worker(
        sched.local_addr(),
        "conc-cancel-a",
        default_probe(HostArch::Arm64, false),
    );
    let (mut wb, wb_join) = join_worker(
        sched.local_addr(),
        "conc-cancel-b",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(1));
    assert!(wa_join.worker_id < wb_join.worker_id);

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0x71; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut wa) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch on A, got {other:?}"),
    };

    // Worker A reads TWO concurrent CancelRequests and replies in reverse order!
    let mut wa_clone = wa.try_clone().expect("clone wa");
    let responder = thread::spawn(move || {
        let (h1, m1) = read_frame_with_hdr(&mut wa_clone);
        let (h2, m2) = read_frame_with_hdr(&mut wa_clone);
        assert_ne!(
            h1.correlation_id, h2.correlation_id,
            "concurrent CancelRequests must carry distinct correlation IDs"
        );
        let r1 = match m1 {
            WorkerMessage::CancelRequest(r) => r,
            other => panic!("expected CancelRequest 1, got {other:?}"),
        };
        let r2 = match m2 {
            WorkerMessage::CancelRequest(r) => r,
            other => panic!("expected CancelRequest 2, got {other:?}"),
        };
        assert_eq!(r1.request_id, item.request_id);
        assert_eq!(r2.request_id, item.request_id);

        // Reply to #2 first, then #1, both Reporting Running.
        send_frame(
            &mut wa_clone,
            &WorkerMessage::CancelResponse(CancelResponse {
                request_id: r2.request_id,
                attempt: r2.attempt,
                status: CancelStatus::Running,
            }),
            h2.correlation_id,
        );
        send_frame(
            &mut wa_clone,
            &WorkerMessage::CancelResponse(CancelResponse {
                request_id: r1.request_id,
                attempt: r1.attempt,
                status: CancelStatus::Running,
            }),
            h1.correlation_id,
        );
    });

    let s1 = Arc::clone(&sched);
    let s2 = Arc::clone(&sched);
    let t1 = thread::spawn(move || s1.cancel_placement(job_id, Duration::from_secs(2)).unwrap());
    let t2 = thread::spawn(move || s2.cancel_placement(job_id, Duration::from_secs(2)).unwrap());

    let o1 = t1.join().unwrap();
    let o2 = t2.join().unwrap();
    responder.join().unwrap();
    assert_eq!(o1, CancelPlacementOutcome::AlreadyRunning);
    assert_eq!(o2, CancelPlacementOutcome::AlreadyRunning);
    assert!(try_read_frame(&mut wb, Duration::from_millis(100)).is_none());
}

#[test]
fn rapid_exit_and_immediate_resume_neither_clobbers_nor_leaks_capacity() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let mut probe = default_probe(HostArch::Arm64, false);
    probe.total_cpu_millis = 2000;
    probe.total_memory_mib = 1024;
    let (mut w_stream, w_join) = join_worker(sched.local_addr(), "resume-race-worker", probe);
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let now = now_unix_ms();
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let job_id = shared_log
        .append_create(
            None,
            make_create([0x80; 16], JobTier::OnDemand, now + 120_000),
            now,
        )
        .expect("initial create")
        .job_id;

    let mut current_item = match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected initial SpawnBatch, got {other:?}"),
    };

    // Perform 8 consecutive exit -> immediate resume cycles and verify zero clobbering
    // and exact capacity conservation at every step.
    for round in 1u8..=8 {
        let prev_epoch = current_item.epoch;
        send_frame(
            &mut w_stream,
            &WorkerMessage::ExitReport(ExitReport {
                lease_term: w_join.lease_term,
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    reason: ExitReason::Moved,
                    worker_id: w_join.worker_id,
                    epoch: current_item.epoch,
                    attempt: current_item.attempt,
                    exit_code: 0,
                    exited_at_unix_ms: now + u64::from(round) * 10,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                result: BlobId::ZERO,
            }),
            u64::from(round) * 10,
        );
        assert_eq!(
            read_frame(&mut w_stream),
            WorkerMessage::ExitAck {
                job_id,
                attempt: current_item.attempt,
                epoch: current_item.epoch,
            }
        );

        let mut req_id = [0x80; 16];
        req_id[15] = round;
        let resume = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: tag,
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 7,
            request_id: req_id,
            manifest_digest: [round; 32],
            spec_digest: [0xCD; 32],
            cpu_millis: 1000,
            memory_mib: 512,
            deadline_unix_ms: now + 120_000,
            flags: CreateFlags::new(
                CreateMode::Resume,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
                false,
            ),
            policy_id: 1,
            affinity_hint: AffinityHint::default(),
            job_id,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        shared_log
            .append_create(None, resume, now)
            .expect("append resume immediately after exit");

        current_item = match read_frame(&mut w_stream) {
            WorkerMessage::SpawnBatch(b) => {
                assert_eq!(b.items.len(), 1);
                b.items[0].clone()
            }
            other => panic!("round {round}: expected resumed SpawnBatch, got {other:?}"),
        };
        assert_eq!(current_item.job_id, job_id);
        assert!(current_item.epoch > prev_epoch);
        assert_eq!(current_item.mode, SpawnMode::Resume);
    }

    // Final exit -> worker capacity must return to 100% free with 0 active jobs!
    send_frame(
        &mut w_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: w_join.worker_id,
                epoch: current_item.epoch,
                attempt: current_item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 999,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        999,
    );
    assert_eq!(
        read_frame(&mut w_stream),
        WorkerMessage::ExitAck {
            job_id,
            attempt: current_item.attempt,
            epoch: current_item.epoch,
        }
    );

    let ws = sched.workers();
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0].active_jobs, 0);
    assert_eq!(ws[0].free_cpu_millis, 2000);
    assert_eq!(ws[0].free_memory_mib, 1024);
}
