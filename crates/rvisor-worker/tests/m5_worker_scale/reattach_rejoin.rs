use std::fs;
use std::net::TcpListener;
use std::time::Duration;

use rvisor_protocol::{
    AdmitDecision, JobId, JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome, RefusalReason, SpawnBatch, TerminateRequest,
    WorkerMessage,
};

use crate::harness::{
    TempDir, accept_with_timeout, make_item, read_frame_raw, spawn_worker_with_args, wait_for_file,
    wait_for_pid_exit, write_m5_warden_launcher, write_msg_ver,
};

#[test]
fn reattach_on_expired_join_fences_surviving_warden() {
    let tmp = TempDir::new("rvisor-m5-reattach-expired");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. Start Worker #1, spawn Job 1, then shut Worker #1 down cleanly so Job 1 survives.
    let mut worker1 = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
    let mut conn1 = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr1, _) = read_frame_raw(&mut conn1).unwrap();
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 821,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x85; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr1.correlation_id,
    );
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_item(0x89, 1, 1, 100, 32)],
        }),
        730,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn1).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            break;
        }
    }
    let warden_pid: u32 = fs::read_to_string(blob_dir.join("job-1-1.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    drop(conn1);
    let status1 = worker1.0.take().unwrap().wait().unwrap();
    assert!(status1.success());
    assert!(
        !wait_for_pid_exit(warden_pid, Duration::from_millis(20)),
        "warden pid {warden_pid} must survive clean Worker #1 exit so Worker #2 re-attaches it"
    );

    // 2. Restart Worker #2 on the same `--journal-dir` and grant an already-expired lease window
    //    (`lease_duration_ms <= fence_margin_ms`): Worker #2 MUST fence/stop the surviving warden!
    let mut worker2 = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
    let mut conn2 = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr2, _) = read_frame_raw(&mut conn2).unwrap();
    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 821,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 100,
            fence_margin_ms: 100,
            tunnel_key: [0x86; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr2.correlation_id,
    );

    assert!(
        wait_for_pid_exit(warden_pid, Duration::from_secs(2)),
        "re-attached surviving warden pid {warden_pid} must be fenced immediately on already-expired join"
    );

    // New spawns must also be refused with StaleLeaseTerm.
    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0x8A, 1, 2, 100, 32)],
        }),
        731,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn2).unwrap();
        if let WorkerMessage::SpawnAdmitReply(r) = m {
            assert_eq!(
                r.decision,
                AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
            );
            break;
        }
    }

    drop(conn2);
    worker2.kill_and_reap();
}

#[test]
fn reattach_renews_lease_with_surviving_warden() {
    let tmp = TempDir::new("rvisor-m5-reattach-proto");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // Real WardenControlServer survives worker restart, re-attaches, and receives RenewLease.
    {
        let blob_dir = tmp.0.join("blobs-v5");
        let journal_dir = tmp.0.join("journal-v5");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

        let mut worker1 =
            spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn1 = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr1, _) = read_frame_raw(&mut conn1).unwrap();
        write_msg_ver(
            &mut conn1,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 831,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 15_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x87; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr1.correlation_id,
        );
        write_msg_ver(
            &mut conn1,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x91, 1, 1, 100, 32)],
            }),
            740,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn1).unwrap();
            if let WorkerMessage::SpawnReadyEvent(ev) = m {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                break;
            }
        }
        drop(conn1);
        assert!(worker1.0.take().unwrap().wait().unwrap().success());

        // Restart Worker #2 with a short lease that renews to 30s -> must extend LeaseFence!
        let mut worker2 =
            spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn2 = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr2, _) = read_frame_raw(&mut conn2).unwrap();
        write_msg_ver(
            &mut conn2,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 831,
                lease_term: LeaseTerm(2),
                lease_duration_ms: 600,
                fence_margin_ms: 200,
                tunnel_key: [0x88; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr2.correlation_id,
        );
        loop {
            let (rhdr, m) = read_frame_raw(&mut conn2).unwrap();
            if matches!(m, WorkerMessage::LeaseRenewRequest(_)) {
                write_msg_ver(
                    &mut conn2,
                    PROTOCOL_VERSION,
                    &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: 831,
                        lease_term: LeaseTerm(3),
                        lease_duration_ms: 30_000,
                        fence_margin_ms: 5_000,
                        accepted: true,
                    }),
                    rhdr.correlation_id,
                );
                break;
            }
        }
        assert!(
            wait_for_file(&blob_dir.join("renewed-1-1.txt"), Duration::from_secs(2)),
            "re-attached warden must receive RenewLease"
        );

        write_msg_ver(
            &mut conn2,
            PROTOCOL_VERSION,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                job_id: JobId::new(1, 1),
                epoch: PlacementEpoch(1),
                grace_ms: 1_000,
            }),
            741,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn2).unwrap();
            if let WorkerMessage::ExitReport(rep) = m
                && rep.record.job_id == JobId::new(1, 1)
            {
                break;
            }
        }
        drop(conn2);
        worker2.kill_and_reap();
    }
}

#[test]
fn self_fence_on_unanswered_renewal_rejoins_replays_exits_and_takes_new_spawn() {
    let tmp = TempDir::new("rvisor-2228-unanswered-rejoin");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "ignore_terminate");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);

    // Session 1: short lease (700ms, margin 200ms -> fences at ~500ms if renewals go unanswered).
    let mut conn1 = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr1, msg1) = read_frame_raw(&mut conn1).unwrap();
    let WorkerMessage::JoinRequest(join1) = msg1 else {
        panic!("expected JoinRequest on session 1, got {msg1:?}");
    };
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 901,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 700,
            fence_margin_ms: 200,
            tunnel_key: [0xA1; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr1.correlation_id,
    );

    // Spawn Job 1 and wait until Ready.
    let job1 = JobId::new(1, 1);
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_item(0xA1, 1, 1, 100, 32)],
        }),
        101,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn1).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert_eq!(ev.job_id, job1);
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            break;
        }
    }
    let warden1_pid: u32 = fs::read_to_string(blob_dir.join("job-1-1.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // Do NOT answer LeaseRenewRequest and do NOT ack any ExitReport on session 1:
    // the worker must fence, kill Job 1, close session 1, and open session 2 to rejoin.
    assert!(
        wait_for_pid_exit(warden1_pid, Duration::from_secs(3)),
        "worker must self-fence and kill Job 1 warden pid {warden1_pid}"
    );

    // Wait for the worker to open session 2 with the exact same identity and listen_addr.
    let mut conn2 = accept_with_timeout(&cp, Duration::from_secs(5));
    drop(conn1);
    let (hdr2, msg2) = read_frame_raw(&mut conn2).unwrap();
    let WorkerMessage::JoinRequest(join2) = msg2 else {
        panic!("expected JoinRequest on session 2, got {msg2:?}");
    };
    assert_eq!(join2.identity, join1.identity);
    assert_eq!(join2.listen_addr, join1.listen_addr);

    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 901,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0xA2; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr2.correlation_id,
    );

    // Unacknowledged exit of Job 1 must be replayed on session 2 with the new lease term.
    let mut job1_exits = 0usize;
    loop {
        let (_, m) = read_frame_raw(&mut conn2).unwrap();
        if let WorkerMessage::ExitReport(rep) = m {
            assert_eq!(rep.record.job_id, job1);
            assert_eq!(rep.lease_term, LeaseTerm(2));
            job1_exits += 1;
            write_msg_ver(
                &mut conn2,
                PROTOCOL_VERSION,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                201,
            );
            break;
        }
    }
    assert_eq!(job1_exits, 1);

    // Rejoined worker must accept and run a fresh Job 2 on LeaseTerm(2), without
    // re-reporting Job 1 after ExitAck.
    let job2 = JobId::new(1, 2);
    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0xA2, 1, 2, 100, 32)],
        }),
        202,
    );
    let mut job2_admitted = false;
    let mut job2_ready = false;
    while !job2_ready {
        let (_, m) = read_frame_raw(&mut conn2).unwrap();
        match m {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job1 => {
                panic!("Job 1 exit was re-reported after ExitAck: {rep:?}");
            }
            WorkerMessage::SpawnAdmitReply(r) if r.job_id == job2 => {
                assert_eq!(r.decision, AdmitDecision::Admitted);
                job2_admitted = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == job2 => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                job2_ready = true;
            }
            _ => {}
        }
    }
    assert!(job2_admitted && job2_ready);

    drop(conn2);
    worker.kill_and_reap();
}

#[test]
fn self_fence_on_refused_renewal_rejoins_without_duplicate_exit_and_takes_new_spawn() {
    let tmp = TempDir::new("rvisor-2228-refused-rejoin");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);

    // Session 1: lease 1200ms, margin 200ms -> renew fires at ~500ms.
    let mut conn1 = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr1, msg1) = read_frame_raw(&mut conn1).unwrap();
    let WorkerMessage::JoinRequest(join1) = msg1 else {
        panic!("expected JoinRequest on session 1, got {msg1:?}");
    };
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 902,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 1_200,
            fence_margin_ms: 200,
            tunnel_key: [0xB1; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr1.correlation_id,
    );

    // Spawn Job 0, terminate it, and ACK its exit BEFORE the fence so we prove an
    // already-acknowledged exit is never reported a second time after rejoin.
    let job0 = JobId::new(1, 10);
    let job1 = JobId::new(1, 11);
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![
                make_item(0xB0, 1, 10, 100, 32),
                make_item(0xB1, 1, 11, 100, 32),
            ],
        }),
        301,
    );
    let mut ready_jobs = 0usize;
    while ready_jobs < 2 {
        let (_, m) = read_frame_raw(&mut conn1).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            ready_jobs += 1;
        }
    }
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: job0,
            epoch: PlacementEpoch(1),
            grace_ms: 500,
        }),
        302,
    );
    let mut job0_acked = false;
    let mut refused_renew = false;
    while !refused_renew {
        let (rhdr, m) = read_frame_raw(&mut conn1).unwrap();
        match m {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job0 && !job0_acked => {
                write_msg_ver(
                    &mut conn1,
                    PROTOCOL_VERSION,
                    &WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    },
                    303,
                );
                job0_acked = true;
            }
            WorkerMessage::LeaseRenewRequest(_) if job0_acked => {
                // Refuse the renewal (superseded term): worker must fence, kill Job 1,
                // and rejoin on a fresh connection.
                write_msg_ver(
                    &mut conn1,
                    PROTOCOL_VERSION,
                    &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: 902,
                        lease_term: LeaseTerm(1),
                        lease_duration_ms: 0,
                        fence_margin_ms: 0,
                        accepted: false,
                    }),
                    rhdr.correlation_id,
                );
                refused_renew = true;
            }
            _ => {}
        }
    }
    assert!(job0_acked && refused_renew);

    // Wait for Job 1 warden to exit and worker to open session 2 (do not ACK Job 1 on
    // the superseded session 1 so we observe its exact replay on session 2).
    let warden1_pid: u32 = fs::read_to_string(blob_dir.join("job-1-11.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_for_pid_exit(warden1_pid, Duration::from_secs(3)),
        "refused renewal must fence and kill Job 1 warden pid {warden1_pid}"
    );

    let mut conn2 = accept_with_timeout(&cp, Duration::from_secs(5));
    drop(conn1);
    let (hdr2, msg2) = read_frame_raw(&mut conn2).unwrap();
    let WorkerMessage::JoinRequest(join2) = msg2 else {
        panic!("expected JoinRequest on session 2, got {msg2:?}");
    };
    assert_eq!(join2.identity, join1.identity);
    assert_eq!(join2.listen_addr, join1.listen_addr);

    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 902,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0xB2; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr2.correlation_id,
    );

    // Job 1 must be reported and ACKed on session 2; Job 0 (ACKed before fence) must NEVER reappear.
    let mut job1_acked = false;
    while !job1_acked {
        let (_, m) = read_frame_raw(&mut conn2).unwrap();
        match m {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job0 => {
                panic!("already-acknowledged Job 0 was reported twice after rejoin: {rep:?}");
            }
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job1 => {
                assert_eq!(rep.lease_term, LeaseTerm(2));
                write_msg_ver(
                    &mut conn2,
                    PROTOCOL_VERSION,
                    &WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    },
                    401,
                );
                job1_acked = true;
            }
            _ => {}
        }
    }

    // Rejoined worker accepts a fresh Job 2 on LeaseTerm(2).
    let job2 = JobId::new(1, 12);
    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0xB2, 1, 12, 100, 32)],
        }),
        402,
    );
    let mut job2_ready = false;
    while !job2_ready {
        let (_, m) = read_frame_raw(&mut conn2).unwrap();
        match m {
            WorkerMessage::ExitReport(rep)
                if rep.record.job_id == job0 || rep.record.job_id == job1 =>
            {
                panic!("duplicate ExitReport after ACK: {rep:?}");
            }
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == job2 => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                job2_ready = true;
            }
            _ => {}
        }
    }

    drop(conn2);
    worker.kill_and_reap();
}
