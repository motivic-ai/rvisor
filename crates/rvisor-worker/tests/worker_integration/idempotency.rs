use std::fs;
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    AdmitDecision, Attempt, CancelRequest, CancelStatus, DrainRequest, ExitReason, JobId,
    LeaderTerm, LeaseTerm, PlacementEpoch, ReadyOutcome, RefusalReason, SpawnBatch,
    TerminateRequest, TerminateStatus, WorkerMessage,
};

use crate::harness::{
    TempDir, accept_and_join, launch_count, make_spawn_item, read_worker_frame, spawn_worker,
    write_fake_warden_launcher, write_worker_msg,
};

#[test]
fn restart_idempotency_for_exited_and_failed_requests_before_deadline() {
    let tmp = TempDir::new("rvisor-n4-restart-idemp");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // --- Part A: Exited job survives worker restart (after ExitAck) ---
    {
        let blob_dir = tmp.0.join("blobs-exited");
        let journal_dir = tmp.0.join("journal-exited");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

        let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn1, _) = accept_and_join(&cp, 61, 1);

        let req_id = [0xC1; 16];
        let item = make_spawn_item(req_id, 1, 1, 200, 64);
        write_worker_msg(
            &mut conn1,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![item.clone()],
            }),
            800,
        );
        let (_, admit) = read_worker_frame(&mut conn1);
        assert!(matches!(
            admit,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));
        let (_, ready) = read_worker_frame(&mut conn1);
        assert!(matches!(
            ready,
            WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
        ));
        assert_eq!(launch_count(&blob_dir, 1), 1);

        // Terminate and ack so the job is fully exited and removed from exit_outbox.
        write_worker_msg(
            &mut conn1,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id: JobId::new(1, 1),
                epoch: PlacementEpoch(1),
                grace_ms: 1_000,
            }),
            801,
        );
        let (_, term_resp) = read_worker_frame(&mut conn1);
        assert!(matches!(
            term_resp,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
        ));
        let (_, exit_rep) = read_worker_frame(&mut conn1);
        assert!(matches!(exit_rep, WorkerMessage::ExitReport(_)));
        write_worker_msg(
            &mut conn1,
            &WorkerMessage::ExitAck {
                job_id: JobId::new(1, 1),
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
            },
            802,
        );
        // Drain to ensure ExitAck has been processed and persisted before restart.
        write_worker_msg(
            &mut conn1,
            &WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(1),
                deadline_ms: 5_000,
            }),
            803,
        );
        loop {
            let (_, msg) = read_worker_frame(&mut conn1);
            match msg {
                WorkerMessage::DrainResponse(r) => {
                    assert_eq!(r.pending_exits, 0);
                    break;
                }
                WorkerMessage::ExitReport(_) => continue,
                other => panic!("unexpected frame waiting for DrainResponse: {other:?}"),
            }
        }
        drop(conn1);
        worker1.kill_and_reap();

        // Restart worker against the same journal_dir.
        let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn2, _) = accept_and_join(&cp, 61, 2);

        // Retried SpawnBatch for the same (request_id, attempt) must NOT launch a second warden.
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                items: vec![item.clone()],
            }),
            804,
        );
        let (_, retry_admit) = read_worker_frame(&mut conn2);
        assert!(matches!(
            retry_admit,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));

        // CancelRequest must return CancelStatus::Exited (not Cancelled).
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                request_id: req_id,
                attempt: Attempt(1),
                deadline_unix_ms: 4_000_000_000_000,
            }),
            805,
        );
        let (_, cancel_resp) = read_worker_frame(&mut conn2);
        assert!(matches!(
            cancel_resp,
            WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Exited
        ));

        // Confirm zero active jobs and still exactly 1 warden launch total.
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(2),
                deadline_ms: 5_000,
            }),
            806,
        );
        let (_, drain2) = read_worker_frame(&mut conn2);
        assert!(matches!(
            drain2,
            WorkerMessage::DrainResponse(r) if r.accepted && r.active_jobs == 0
        ));
        assert_eq!(
            launch_count(&blob_dir, 1),
            1,
            "retried SpawnBatch after restart must NOT launch a second warden"
        );

        drop(conn2);
        worker2.kill_and_reap();
    }

    // --- Part B: Startup-failed job survives worker restart ---
    {
        let blob_dir = tmp.0.join("blobs-failed");
        let journal_dir = tmp.0.join("journal-failed");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let err_warden = write_fake_warden_launcher(&tmp.0, "boot_error");

        let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &err_warden, None);
        let (mut conn1, _) = accept_and_join(&cp, 62, 1);

        let req_id = [0xC2; 16];
        let item = make_spawn_item(req_id, 2, 1, 200, 64);
        write_worker_msg(
            &mut conn1,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![item.clone()],
            }),
            810,
        );
        let (_, admit) = read_worker_frame(&mut conn1);
        assert!(matches!(
            admit,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));
        let (_, failed) = read_worker_frame(&mut conn1);
        assert!(matches!(
            failed,
            WorkerMessage::SpawnReadyEvent(ev)
                if matches!(ev.outcome, ReadyOutcome::Failed { code: 77, .. })
        ));
        assert_eq!(launch_count(&blob_dir, 2), 1);

        drop(conn1);
        worker1.kill_and_reap();

        // Restart worker against the same journal_dir.
        let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &err_warden, None);
        let (mut conn2, _) = accept_and_join(&cp, 62, 2);

        // Retried SpawnBatch replays Admitted + Failed(77) without launching a second warden.
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                items: vec![item.clone()],
            }),
            811,
        );
        // The first session never acked the failed spawn's exit: the restarted worker
        // redelivers it from its journal, in any order with the replay.
        let (mut admitted, mut replayed, mut redelivered) = (false, false, false);
        while !admitted || !replayed || !redelivered {
            let (hdr, msg) = read_worker_frame(&mut conn2);
            match msg {
                WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted => {
                    admitted = true;
                }
                WorkerMessage::SpawnReadyEvent(ev)
                    if matches!(ev.outcome, ReadyOutcome::Failed { code: 77, .. }) =>
                {
                    replayed = true;
                }
                WorkerMessage::ExitReport(rep) => {
                    assert_eq!(
                        (rep.record.reason, rep.record.exit_code),
                        (ExitReason::Failed, 77)
                    );
                    write_worker_msg(
                        &mut conn2,
                        &WorkerMessage::ExitAck {
                            job_id: rep.record.job_id,
                            attempt: rep.record.attempt,
                            epoch: rep.record.epoch,
                        },
                        hdr.correlation_id,
                    );
                    redelivered = true;
                }
                other => panic!("unexpected frame after restart: {other:?}"),
            }
        }
        assert_eq!(
            launch_count(&blob_dir, 2),
            1,
            "retried SpawnBatch for failed job after restart must NOT launch a second warden"
        );

        // CancelRequest must return CancelStatus::Exited (not Cancelled).
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                request_id: req_id,
                attempt: Attempt(1),
                deadline_unix_ms: 4_000_000_000_000,
            }),
            812,
        );
        let (_, cancel_resp) = read_worker_frame(&mut conn2);
        assert!(matches!(
            cancel_resp,
            WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Exited
        ));

        drop(conn2);
        worker2.kill_and_reap();
    }
}

#[test]
fn expired_deadline_spawn_is_refused_after_cancel_and_after_completion() {
    let tmp = TempDir::new("rvisor-n4-expired-deadline");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();
    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join(&cp, 77, 1);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    // Case 1: CancelRequest with an already-expired deadline returns Cancelled without
    // storing a tombstone; a delayed SpawnBatch with that expired deadline MUST be
    // refused (Tombstoned) and never launch a warden.
    let cancel_req_id = [0xD1; 16];
    let expired_deadline = now_ms.saturating_sub(1_000);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            request_id: cancel_req_id,
            attempt: Attempt(1),
            deadline_unix_ms: expired_deadline,
        }),
        960,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
    ));

    let mut delayed_cancelled_item = make_spawn_item(cancel_req_id, 1, 1, 200, 64);
    delayed_cancelled_item.deadline_unix_ms = expired_deadline;
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![delayed_cancelled_item],
        }),
        961,
    );
    let (_, admit_cancelled) = read_worker_frame(&mut conn);
    assert!(
        matches!(
            admit_cancelled,
            WorkerMessage::SpawnAdmitReply(r)
                if r.request_id == cancel_req_id
                    && r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
        ),
        "expected Refused(Tombstoned) for delayed spawn after expired cancel, got: {admit_cancelled:?}"
    );
    assert_eq!(launch_count(&blob_dir, 1), 0);

    // Case 2: A request completes before a short deadline, then its completed_requests
    // entry expires and is pruned; a delayed SpawnBatch with that same expired deadline
    // MUST be refused (Tombstoned) rather than re-launching the warden.
    let short_req_id = [0xD2; 16];
    let short_deadline = now_ms + 800;
    let mut short_item = make_spawn_item(short_req_id, 2, 1, 200, 64);
    short_item.deadline_unix_ms = short_deadline;
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![short_item.clone()],
        }),
        962,
    );
    let (_, admit_short) = read_worker_frame(&mut conn);
    assert!(matches!(
        admit_short,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, ready_short) = read_worker_frame(&mut conn);
    assert!(matches!(
        ready_short,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));
    assert_eq!(launch_count(&blob_dir, 2), 1);

    // Terminate and ack exit before the deadline passes.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 2),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        963,
    );
    let (_, term_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));
    let (_, exit_rep) = read_worker_frame(&mut conn);
    assert!(matches!(exit_rep, WorkerMessage::ExitReport(_)));
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 2),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        964,
    );

    // Wait until wall clock is strictly past short_deadline so prune_expired_entries
    // evicts the completed_requests entry.
    loop {
        let cur_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        if cur_ms > short_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![short_item.clone()],
        }),
        965,
    );
    loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::ExitReport(_) => continue,
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(r.request_id, short_req_id);
                assert_eq!(
                    r.decision,
                    AdmitDecision::Refused(RefusalReason::Tombstoned),
                    "delayed spawn past completed-request deadline must be refused"
                );
                break;
            }
            other => panic!("unexpected frame waiting for expired SpawnAdmitReply: {other:?}"),
        }
    }
    assert_eq!(
        launch_count(&blob_dir, 2),
        1,
        "expired delayed spawn must never re-launch an already-exited job"
    );

    drop(conn);
    worker.kill_and_reap();
}
