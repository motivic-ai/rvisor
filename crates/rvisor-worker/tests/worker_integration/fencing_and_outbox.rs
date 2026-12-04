use std::fs;
use std::net::TcpListener;

use rvisor_protocol::{
    AdmitDecision, Attempt, CancelRequest, CancelStatus, DrainRequest, JobId, LeaderTerm,
    LeaseTerm, PlacementEpoch, ReadyOutcome, RefusalReason, SpawnBatch, TerminateRequest,
    TerminateStatus, WorkerMessage,
};

use crate::harness::{
    TempDir, accept_and_join, accept_and_join_with_lease, make_spawn_item,
    make_spawn_item_with_epoch, read_worker_frame, spawn_worker, write_fake_warden_launcher,
    write_worker_msg,
};

#[test]
fn leader_term_fencing_survives_restart() {
    let tmp = TempDir::new("rvisor-n4-leader-fence");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. Worker 1 advances highest_leader_term to 10 via CancelRequest.
    let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn1, _) = accept_and_join(&cp, 41, 1);

    write_worker_msg(
        &mut conn1,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(10),
            lease_term: LeaseTerm(1),
            request_id: [0x71; 16],
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        500,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn1);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
    ));

    // A stale LeaderTerm(9) batch on worker 1 is refused.
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(9),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item([0x72; 16], 1, 1, 100, 32)],
        }),
        501,
    );
    let (_, stale1) = read_worker_frame(&mut conn1);
    assert!(matches!(
        stale1,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaderTerm)
    ));

    // 2. Restart worker 2 on the SAME journal_dir with a fresh LeaseTerm(2).
    drop(conn1);
    worker1.kill_and_reap();

    let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn2, _) = accept_and_join(&cp, 41, 2);

    // Stale LeaderTerm(9) must STILL be refused after restart!
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(9),
            lease_term: LeaseTerm(2),
            items: vec![make_spawn_item([0x73; 16], 2, 1, 100, 32)],
        }),
        502,
    );
    let (_, stale2) = read_worker_frame(&mut conn2);
    assert!(matches!(
        stale2,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaderTerm)
    ));

    // Current LeaderTerm(10) is accepted.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(10),
            lease_term: LeaseTerm(2),
            items: vec![make_spawn_item([0x74; 16], 3, 1, 100, 32)],
        }),
        503,
    );
    let (_, ok_admit) = read_worker_frame(&mut conn2);
    assert!(matches!(
        ok_admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, ok_ready) = read_worker_frame(&mut conn2);
    assert!(matches!(
        ok_ready,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // Cleanly terminate sandbox 3.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(10),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 3),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        504,
    );
    let (_, _) = read_worker_frame(&mut conn2);
    let (_, _) = read_worker_frame(&mut conn2);
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 3),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        505,
    );

    drop(conn2);
    worker2.kill_and_reap();
}

#[test]
fn stale_lease_term_with_higher_leader_term_does_not_advance_leader_fence() {
    let tmp = TempDir::new("rvisor-n4-stale-lease-leader");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join(&cp, 71, 5);

    // Advance highest_leader_term to 3 via a valid CancelRequest at LeaseTerm(5).
    write_worker_msg(
        &mut conn,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            request_id: [0xD1; 16],
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        900,
    );
    let (_, cancel_ok) = read_worker_frame(&mut conn);
    assert!(matches!(
        cancel_ok,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
    ));

    // Send a SpawnBatch with a STALE LeaseTerm(4) carrying a MUCH HIGHER LeaderTerm(99).
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(99),
            lease_term: LeaseTerm(4),
            items: vec![make_spawn_item([0xD2; 16], 1, 1, 100, 32)],
        }),
        901,
    );
    let (_, stale_reply) = read_worker_frame(&mut conn);
    assert!(matches!(
        stale_reply,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
    ));

    // Also send a stale-lease CancelRequest with LeaderTerm(100); must not mutate highest_leader_term.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(100),
            lease_term: LeaseTerm(4),
            request_id: [0xD3; 16],
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        902,
    );
    let (_, stale_cancel) = read_worker_frame(&mut conn);
    assert!(matches!(
        stale_cancel,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Running
    ));

    // A valid SpawnBatch at LeaseTerm(5) and LeaderTerm(3) MUST still be admitted,
    // proving that the stale LeaseTerm(4) frames did NOT advance highest_leader_term.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![make_spawn_item([0xD4; 16], 2, 1, 100, 32)],
        }),
        903,
    );
    let (_, admit) = read_worker_frame(&mut conn);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, ready) = read_worker_frame(&mut conn);
    assert!(matches!(
        ready,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // Cleanly terminate sandbox 2.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id: JobId::new(1, 2),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        904,
    );
    let (_, _) = read_worker_frame(&mut conn);
    let (_, _) = read_worker_frame(&mut conn);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 2),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        905,
    );

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn lease_fence_immediately_expired_and_u64_max_durations_do_not_panic() {
    let tmp = TempDir::new("rvisor-n4-lease-edges");
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. lease_duration_ms == fence_margin_ms and lease_duration_ms < fence_margin_ms
    //    must both be treated as immediately expired (refusing spawns with StaleLeaseTerm).
    for (idx, (lease_ms, margin_ms)) in [(5_000u64, 5_000u64), (3_000, 5_000)]
        .into_iter()
        .enumerate()
    {
        let blob_dir = tmp.0.join(format!("blobs-exp-{idx}"));
        let journal_dir = tmp.0.join(format!("journal-exp-{idx}"));
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();

        let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn, _) =
            accept_and_join_with_lease(&cp, 91 + idx as u64, 1, lease_ms, margin_ms);

        write_worker_msg(
            &mut conn,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_spawn_item([0xF1; 16], 1, 1, 100, 32)],
            }),
            930 + idx as u64,
        );
        let (_, reply) = read_worker_frame(&mut conn);
        assert!(matches!(
            reply,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
        ));

        drop(conn);
        worker.kill_and_reap();
    }

    // 2. Large wire durations (u64::MAX in JoinResponse.lease_duration_ms and
    //    DrainRequest.deadline_ms) must not panic.
    let blob_dir = tmp.0.join("blobs-max");
    let journal_dir = tmp.0.join("journal-max");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join_with_lease(&cp, 95, 1, u64::MAX, 5_000);

    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: u64::MAX,
        }),
        935,
    );
    let (_, drain_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        drain_resp,
        WorkerMessage::DrainResponse(r) if r.accepted && r.active_jobs == 0
    ));

    drop(conn);
    let output = worker.wait_with_output();
    assert!(
        output.status.success(),
        "worker must exit cleanly without panicking on u64::MAX wire durations: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn delayed_stale_exit_ack_does_not_clear_newer_incarnation_outbox() {
    let tmp = TempDir::new("rvisor-n4-stale-exit-ack");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join(&cp, 96, 1);

    let job_id = JobId::new(1, 1);

    // 1. Run incarnation (attempt=1, epoch=1), terminate it, and ack it.
    let item_v1 = make_spawn_item_with_epoch([0xFA; 16], 1, 1, 1, 100, 32);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item_v1],
        }),
        940,
    );
    let (_, _) = read_worker_frame(&mut conn);
    let (_, ready1) = read_worker_frame(&mut conn);
    assert!(matches!(
        ready1,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        941,
    );
    let (_, _) = read_worker_frame(&mut conn);
    let (_, exit1) = read_worker_frame(&mut conn);
    assert!(matches!(
        exit1,
        WorkerMessage::ExitReport(rep)
            if rep.record.job_id == job_id
                && rep.record.attempt == Attempt(1)
                && rep.record.epoch == PlacementEpoch(1)
    ));
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        942,
    );

    // 2. Run a newer incarnation of the SAME job_id at (attempt=2, epoch=2) and terminate it.
    let item_v2 = make_spawn_item_with_epoch([0xFB; 16], 1, 2, 2, 100, 32);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item_v2],
        }),
        943,
    );
    let mut got_admit2 = false;
    let mut got_ready2 = false;
    while !got_admit2 || !got_ready2 {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(r.decision, AdmitDecision::Admitted);
                got_admit2 = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                got_ready2 = true;
            }
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("unexpected frame spawning incarnation 2: {other:?}"),
        }
    }

    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch: PlacementEpoch(2),
            grace_ms: 1_000,
        }),
        944,
    );
    let mut got_term2 = false;
    let mut got_exit2 = false;
    while !got_term2 || !got_exit2 {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::TerminateResponse(r) => {
                assert_eq!(r.status, TerminateStatus::Delivered);
                got_term2 = true;
            }
            WorkerMessage::ExitReport(rep)
                if rep.record.job_id == job_id
                    && rep.record.attempt == Attempt(2)
                    && rep.record.epoch == PlacementEpoch(2) =>
            {
                got_exit2 = true;
            }
            WorkerMessage::ExitReport(rep)
                if rep.record.job_id == job_id
                    && rep.record.attempt == Attempt(1)
                    && rep.record.epoch == PlacementEpoch(1) =>
            {
                // In-flight retry from incarnation 1 before ExitAck(1, 1) was processed.
                continue;
            }
            other => panic!("unexpected frame terminating incarnation 2: {other:?}"),
        }
    }

    // 3. Send delayed/mismatched ExitAcks carrying stale (attempt, epoch) combinations.
    for (corr, stale_attempt, stale_epoch) in [(945, 1, 1), (946, 2, 1), (947, 1, 2)] {
        write_worker_msg(
            &mut conn,
            &WorkerMessage::ExitAck {
                job_id,
                attempt: Attempt(stale_attempt),
                epoch: PlacementEpoch(stale_epoch),
            },
            corr,
        );
    }

    // DrainRequest must STILL show pending_exits == 1 (stale ExitAcks did NOT clear it).
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 5_000,
        }),
        948,
    );
    let mut saw_retry_v2 = false;
    loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::DrainResponse(r) => {
                assert!(r.accepted);
                assert_eq!(
                    r.pending_exits, 1,
                    "stale ExitAck must NOT clear newer incarnation's outbox entry"
                );
                break;
            }
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.record.attempt, Attempt(2));
                assert_eq!(rep.record.epoch, PlacementEpoch(2));
                saw_retry_v2 = true;
            }
            other => panic!("unexpected frame waiting for DrainResponse: {other:?}"),
        }
    }

    // Confirm the unacked (attempt=2, epoch=2) entry is still retried by the outbox flusher.
    if !saw_retry_v2 {
        let (_, retry) = read_worker_frame(&mut conn);
        assert!(matches!(
            retry,
            WorkerMessage::ExitReport(rep)
                if rep.record.job_id == job_id
                    && rep.record.attempt == Attempt(2)
                    && rep.record.epoch == PlacementEpoch(2)
        ));
    }

    // 4. Now send the matching ExitAck(attempt=2, epoch=2) and verify outbox clears.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id,
            attempt: Attempt(2),
            epoch: PlacementEpoch(2),
        },
        949,
    );
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 5_000,
        }),
        950,
    );
    loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::DrainResponse(r) => {
                assert!(r.accepted);
                assert_eq!(r.pending_exits, 0);
                break;
            }
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("unexpected frame waiting for final DrainResponse: {other:?}"),
        }
    }

    drop(conn);
    worker.kill_and_reap();
}
