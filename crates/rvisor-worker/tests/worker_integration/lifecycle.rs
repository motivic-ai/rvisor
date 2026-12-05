use std::fs;
#[cfg(not(target_os = "linux"))]
use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, CancelRequest, CancelStatus, DrainRequest, ExitReason, JobId,
    LeaderTerm, LeaseTerm, PlacementEpoch, ReadyOutcome, RefusalReason, SpawnBatch,
    TerminateRequest, TerminateStatus, WorkerMessage,
};
#[cfg(not(target_os = "linux"))]
use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm, PROTOCOL_VERSION, SpawnSource};

#[cfg(not(target_os = "linux"))]
use crate::harness::launch_count;
use crate::harness::{
    TempDir, accept_and_join, make_spawn_item, read_worker_frame, spawn_worker,
    write_fake_warden_launcher, write_worker_msg,
};

#[test]
fn spawn_ready_terminate_exit_ack_and_capacity_release() {
    let tmp = TempDir::new("rvisor-n4-lifecycle");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, probe) = accept_and_join(&cp, 11, 5);

    // 1. Admit a sandbox consuming all host CPU so capacity accounting is directly verified.
    let req_id = [0x11; 16];
    let item1 = make_spawn_item(req_id, 1, 1, probe.total_cpu_millis, 64);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![item1.clone()],
        }),
        100,
    );

    let (_, admit) = read_worker_frame(&mut conn);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r)
            if r.job_id == JobId::new(1, 1) && r.decision == AdmitDecision::Admitted
    ));

    let (_, ready) = read_worker_frame(&mut conn);
    match ready {
        WorkerMessage::SpawnReadyEvent(ev) => {
            assert_eq!(ev.job_id, JobId::new(1, 1));
            match ev.outcome {
                ReadyOutcome::Ready { control_endpoint } => {
                    assert!(Path::new(&control_endpoint).exists());
                }
                other => panic!("expected Ready, got {other:?}"),
            }
        }
        other => panic!("expected SpawnReadyEvent, got {other:?}"),
    }

    // Verify the warden received a fenced lease deadline (<= lease_duration - fence_margin = 25_000).
    let lease_ms: u64 = fs::read_to_string(blob_dir.join("lease-ms-1.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        lease_ms > 0 && lease_ms <= 25_000,
        "expected fenced lease deadline in (0, 25000], got {lease_ms}"
    );

    // 2. A second sandbox must now be refused with NoCapacity.
    let item_overflow = make_spawn_item([0x22; 16], 2, 1, 1, 1);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![item_overflow],
        }),
        101,
    );
    let (_, overflow_reply) = read_worker_frame(&mut conn);
    assert!(matches!(
        overflow_reply,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity)
    ));

    // 3. Duplicate SpawnBatch for the same (request_id, attempt) is idempotent.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![item1.clone()],
        }),
        102,
    );
    let (_, dup_admit) = read_worker_frame(&mut conn);
    assert!(matches!(
        dup_admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, dup_ready) = read_worker_frame(&mut conn);
    assert!(matches!(
        dup_ready,
        WorkerMessage::SpawnReadyEvent(ev)
            if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // 4. CancelRequest on a running sandbox reports Running (not Cancelled).
    write_worker_msg(
        &mut conn,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            request_id: req_id,
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        103,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Running
    ));

    // 5. TerminateRequest with wrong PlacementEpoch is rejected with StaleTerm.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(99),
            grace_ms: 2_000,
        }),
        104,
    );
    let (_, stale_term_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        stale_term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::StaleTerm
    ));

    // 6. Valid TerminateRequest reaches fake warden -> ExitReport -> ExitAck.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 2_500,
        }),
        105,
    );
    let mut saw_term_delivered = false;
    let mut saw_exit_report = false;
    while !saw_term_delivered || !saw_exit_report {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered => {
                saw_term_delivered = true;
            }
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.lease_term, LeaseTerm(5));
                assert_eq!(rep.record.job_id, JobId::new(1, 1));
                assert_eq!(rep.record.reason, ExitReason::Exited);
                assert_eq!(rep.record.exit_code, 0);
                assert_eq!(rep.record.worker_id, 11);
                saw_exit_report = true;
            }
            other => panic!("expected TerminateResponse(Delivered) or ExitReport, got {other:?}"),
        }
    }
    assert_eq!(
        fs::read_to_string(blob_dir.join("terminated-1.txt"))
            .unwrap()
            .trim(),
        "2500"
    );

    // Send ExitAck and confirm outbox is cleared and capacity is released.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        106,
    );

    // Cancel on already-exited returns Exited, Terminate returns AlreadyExited.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            request_id: req_id,
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        107,
    );
    // Drain any in-flight ExitReport retry for job (1, 1) that raced with ExitAck.
    let cancel_exited = loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 1) => continue,
            other => break other,
        }
    };
    assert!(
        matches!(
            cancel_exited,
            WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Exited
        ),
        "expected CancelResponse(Exited), got {cancel_exited:?}"
    );

    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        108,
    );
    let term_exited = loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 1) => continue,
            other => break other,
        }
    };
    assert!(
        matches!(
            term_exited,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::AlreadyExited
        ),
        "expected TerminateResponse(AlreadyExited), got {term_exited:?}"
    );

    // Capacity was released: a fresh full-CPU sandbox now admits and starts cleanly.
    let item2 = make_spawn_item([0x33; 16], 3, 1, probe.total_cpu_millis, 64);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![item2],
        }),
        109,
    );
    let (_, admit2) = read_worker_frame(&mut conn);
    assert!(
        matches!(
            admit2,
            WorkerMessage::SpawnAdmitReply(r)
                if r.job_id == JobId::new(1, 3) && r.decision == AdmitDecision::Admitted
        ),
        "expected SpawnAdmitReply(Admitted) for job (1, 3), got {admit2:?}"
    );
    let (_, ready2) = read_worker_frame(&mut conn);
    assert!(
        matches!(
            ready2,
            WorkerMessage::SpawnReadyEvent(ref ev)
                if ev.job_id == JobId::new(1, 3)
                    && matches!(ev.outcome, ReadyOutcome::Ready { .. })
        ),
        "expected SpawnReadyEvent(Ready) for job (1, 3), got {ready2:?}"
    );

    // Cleanly terminate sandbox 3 and ack before shutting down.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id: JobId::new(1, 3),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        110,
    );
    let mut saw_term3 = false;
    let mut saw_exit3 = false;
    while !saw_term3 || !saw_exit3 {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered => {
                saw_term3 = true;
            }
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 3) => {
                saw_exit3 = true;
            }
            other => {
                panic!(
                    "expected TerminateResponse(Delivered) or ExitReport for (1, 3), got {other:?}"
                )
            }
        }
    }
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 3),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        111,
    );

    // Drain reports 0 active and 0 pending exits. Because the exit-outbox thread resends
    // unacknowledged ExitReports every 250 ms asynchronously, drain any in-flight retry for
    // job (1, 3) that raced with ExitAck (#2196).
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(5),
            deadline_ms: 10_000,
        }),
        112,
    );
    let drain_resp = loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 3) => continue,
            other => break other,
        }
    };
    assert!(
        matches!(
            drain_resp,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected DrainResponse(accepted, 0 active, 0 pending), got {drain_resp:?}"
    );

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn multi_item_spawn_batch_fast_item_not_blocked_by_slow_item() {
    let tmp = TempDir::new("rvisor-n4-batch");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "slow_first");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join(&cp, 12, 1);

    // Item 1 (seq 1) sleeps 450ms before Ready; Item 2 (seq 2) responds Ready immediately.
    let slow_item = make_spawn_item([0xA1; 16], 1, 1, 100, 32);
    let fast_item = make_spawn_item([0xA2; 16], 2, 1, 100, 32);

    let batch_start = Instant::now();
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![slow_item, fast_item],
        }),
        200,
    );

    let mut admits = Vec::new();
    let mut ready_order = Vec::new();
    let mut fast_ready_elapsed = None;

    while admits.len() < 2 || ready_order.len() < 2 {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(r.decision, AdmitDecision::Admitted);
                assert!(
                    batch_start.elapsed() < Duration::from_millis(300),
                    "SpawnAdmitReply for {:?} waited on slow startup ({:?})",
                    r.job_id,
                    batch_start.elapsed()
                );
                admits.push(r.job_id);
            }
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                if ev.job_id == JobId::new(1, 2) {
                    fast_ready_elapsed = Some(batch_start.elapsed());
                }
                ready_order.push(ev.job_id);
            }
            other => panic!("unexpected frame during batch spawn: {other:?}"),
        }
    }

    assert_eq!(admits, vec![JobId::new(1, 1), JobId::new(1, 2)]);
    assert_eq!(
        ready_order,
        vec![JobId::new(1, 2), JobId::new(1, 1)],
        "fast item (seq 2) must become ready before slow item (seq 1)"
    );
    assert!(
        fast_ready_elapsed.unwrap() < Duration::from_millis(350),
        "fast item ready was delayed: {:?}",
        fast_ready_elapsed
    );

    // Cleanly terminate both sandboxes so no fake wardens remain.
    for seq in [1, 2] {
        write_worker_msg(
            &mut conn,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id: JobId::new(1, seq),
                epoch: PlacementEpoch(1),
                grace_ms: 1_000,
            }),
            200 + seq,
        );
    }
    let mut exits = 0;
    while exits < 2 {
        let (_, msg) = read_worker_frame(&mut conn);
        if let WorkerMessage::ExitReport(rep) = msg {
            write_worker_msg(
                &mut conn,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                210 + exits,
            );
            exits += 1;
        }
    }

    drop(conn);
    worker.kill_and_reap();
}

#[cfg(not(target_os = "linux"))]
#[test]
fn image_build_spawn_is_refused_with_unsupported_build_and_starts_nothing() {
    let tmp = TempDir::new("rvisor-worker-img-build");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "normal");

    let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    let cp_addr = cp.local_addr().unwrap();
    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join(&cp, 52, 1);

    let mut item = make_spawn_item([0xE1; 16], 1, 1, 200, 64);
    item.source = SpawnSource::ImageBuild {
        spec: BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0xBB; 32],
        ),
    };
    let batch = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![item.clone()],
    });
    conn.write_all(
        &batch
            .encode_frame_with_version(PROTOCOL_VERSION, 970)
            .unwrap(),
    )
    .expect("write SpawnBatch");

    let (_, reply) = read_worker_frame(&mut conn);
    assert!(
        matches!(
            reply,
            WorkerMessage::SpawnAdmitReply(r)
                if r.request_id == item.request_id
                    && r.job_id == item.job_id
                    && r.attempt == item.attempt
                    && r.decision == AdmitDecision::Refused(RefusalReason::UnsupportedBuild)
        ),
        "expected Refused(UnsupportedBuild), got: {reply:?}"
    );

    // Drain acts as a barrier and confirms no job was tracked or started.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 5_000,
        }),
        971,
    );
    let (_, drain) = read_worker_frame(&mut conn);
    assert!(
        matches!(
            drain,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected empty DrainResponse, got: {drain:?}"
    );
    assert_eq!(launch_count(&blob_dir, 1), 0);

    drop(conn);
    worker.kill_and_reap();
}
