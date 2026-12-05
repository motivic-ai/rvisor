use std::fs;
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, CancelRequest, CancelStatus, DrainRequest, ExitReason, JobId,
    JobRuntime, LeaderTerm, LeaseTerm, PlacementEpoch, ReadyOutcome, RuntimeControlMessage,
    SpawnBatch, TerminateRequest, TerminateStatus, WorkerMessage,
};

use crate::harness::{
    TempDir, accept_and_join, make_spawn_item, read_warden_frame, read_worker_frame, spawn_worker,
    wait_for_file, write_fake_warden_launcher, write_warden_msg, write_worker_msg,
};

#[test]
fn restart_recovers_exit_journal_written_while_worker_down() {
    let tmp = TempDir::new("rvisor-n4-restart-exit");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "exit_on_trigger_while_down");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. Worker 1 spawns sandbox 1 -> Ready.
    let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn1, _) = accept_and_join(&cp, 21, 1);

    let item = make_spawn_item([0x51; 16], 1, 1, 200, 64);
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(4),
            lease_term: LeaseTerm(1),
            items: vec![item.clone()],
        }),
        300,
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

    // 2. Kill worker 1 while the fake warden is still alive.
    drop(conn1);
    worker1.kill_and_reap();

    // 3. Trigger fake warden to write its atomic exit journal (exit_code = 42) while worker is down.
    fs::write(blob_dir.join("trigger-exit"), "go").unwrap();
    wait_for_file(
        &blob_dir.join("exit-journal-written"),
        Duration::from_secs(3),
    );

    // 4. Restart worker 2 against the SAME journal_dir.
    let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn2, _) = accept_and_join(&cp, 21, 2);

    // 5. Expect immediate ExitReport recovered from the warden's exit journal.
    let (_, first_report) = read_worker_frame(&mut conn2);
    match first_report {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.lease_term, LeaseTerm(2));
            assert_eq!(rep.record.job_id, JobId::new(1, 1));
            assert_eq!(rep.record.reason, ExitReason::Exited);
            assert_eq!(rep.record.exit_code, 42);
            assert_eq!(rep.record.worker_id, 21);
        }
        other => panic!("expected recovered ExitReport on restart, got {other:?}"),
    }

    // 6. Do NOT ack the first ExitReport: verify worker retries until ExitAck arrives.
    let (_, retry_report) = read_worker_frame(&mut conn2);
    assert!(matches!(
        retry_report,
        WorkerMessage::ExitReport(rep)
            if rep.record.job_id == JobId::new(1, 1) && rep.record.exit_code == 42
    ));

    // 7. Send ExitAck and verify outbox is now empty.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        301,
    );
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(2),
            deadline_ms: 5_000,
        }),
        302,
    );
    // Drain any in-flight retry that raced with ExitAck.
    loop {
        let (_, msg) = read_worker_frame(&mut conn2);
        match msg {
            WorkerMessage::DrainResponse(r) => {
                assert!(r.accepted);
                assert_eq!(r.active_jobs, 0);
                assert_eq!(r.pending_exits, 0);
                break;
            }
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("unexpected frame waiting for DrainResponse: {other:?}"),
        }
    }

    drop(conn2);
    worker2.kill_and_reap();

    // 8. Restart worker 3 and verify acked exit is NOT re-emitted.
    let mut worker3 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn3, _) = accept_and_join(&cp, 21, 3);
    write_worker_msg(
        &mut conn3,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(3),
            deadline_ms: 5_000,
        }),
        303,
    );
    let (_, drain3) = read_worker_frame(&mut conn3);
    assert!(matches!(
        drain3,
        WorkerMessage::DrainResponse(r)
            if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
    ));

    drop(conn3);
    worker3.kill_and_reap();
}

#[test]
fn restart_reattaches_live_warden_and_terminates() {
    restart_reattaches_and_terminates(JobRuntime::Warden);
}

#[test]
fn restart_reattaches_live_vivid_without_a_monitor_configured() {
    restart_reattaches_and_terminates(JobRuntime::Vivid);
}

fn restart_reattaches_and_terminates(runtime: JobRuntime) {
    let tmp = TempDir::new("rvisor-n4-reattach-live");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    /// The fake warden outlives the worker that started it. If the test unwinds before a
    /// later worker has ended it, end it through its own socket.
    struct EndFakeWarden(PathBuf);
    impl Drop for EndFakeWarden {
        fn drop(&mut self) {
            if let Ok(mut s) = UnixStream::connect(&self.0) {
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                write_warden_msg(
                    &mut s,
                    &RuntimeControlMessage::Terminate(rvisor_protocol::RuntimeTerminate {
                        grace_ms: 0,
                    }),
                    0,
                );
                let _ = read_warden_frame(&mut s);
            }
        }
    }
    // Declared before the workers, so it drops after them.
    let mut _end_fake_warden = None;

    // 1. Worker 1 spawns sandbox 1 -> Ready.
    let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn1, _) = accept_and_join(&cp, 31, 1);

    let req_id = [0x61; 16];
    let item = make_spawn_item(req_id, 1, 1, 200, 64);
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(1),
            items: vec![item.clone()],
        }),
        400,
    );
    let (_, _) = read_worker_frame(&mut conn1);
    let (_, ready) = read_worker_frame(&mut conn1);
    let WorkerMessage::SpawnReadyEvent(ev) = ready else {
        panic!("expected a ready event, got {ready:?}")
    };
    let ReadyOutcome::Ready { control_endpoint } = ev.outcome else {
        panic!("expected Ready, got {:?}", ev.outcome)
    };
    _end_fake_warden = Some(EndFakeWarden(control_endpoint.into()));

    // 2. Kill worker 1 while the fake warden stays alive.
    drop(conn1);
    worker1.kill_and_reap();

    let store = rvisor_worker::journal::JournalStore::open(journal_dir.clone()).unwrap();
    let mut data = store.load().unwrap();
    let [active] = data.active_jobs.as_mut_slice() else {
        panic!("expected one active job")
    };
    let vivid_paths = if runtime == JobRuntime::Vivid {
        active.runtime = JobRuntime::Vivid;
        let socket = active.control_socket_path.clone();
        let journal = active.exit_journal_path.clone();
        let dir = journal.with_extension("d");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(journal_dir.join("s-1-1-0-1.d")).unwrap();
        fs::write(dir.join("disk"), b"job data").unwrap();
        store.save(&data).unwrap();
        Some((socket, journal, dir))
    } else {
        None
    };
    drop(store);

    let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn2, probe) = accept_and_join(&cp, 31, 2);

    if runtime == JobRuntime::Vivid {
        use rvisor_protocol::{SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotStatus};
        assert!(!probe.vivid);
        for mode in [SnapshotMode::Stop, SnapshotMode::Move] {
            write_worker_msg(
                &mut conn2,
                &WorkerMessage::SnapshotRequest(SnapshotRequest {
                    leader_term: LeaderTerm(2),
                    lease_term: LeaseTerm(2),
                    job_id: item.job_id,
                    epoch: item.epoch,
                    mode,
                    parts: SnapshotParts::FS_AND_MEMORY,
                }),
                400,
            );
            let (_, resp) = read_worker_frame(&mut conn2);
            assert!(
                matches!(&resp, WorkerMessage::SnapshotResponse(r)
                if r.status == SnapshotStatus::Failed && r.message.contains("NotCheckpointable")),
                "{resp:?}"
            );
        }
    }

    // Verify CancelRequest sees the re-attached sandbox as Running.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(2),
            request_id: req_id,
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        401,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn2);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Running
    ));

    if let Some((_, _, dir)) = &vivid_paths {
        assert_eq!(fs::read(dir.join("disk")).unwrap(), b"job data");
        assert!(!journal_dir.join("s-1-1-0-1.d").exists());
    }

    // Terminate the re-attached sandbox through worker 2 -> ExitReport -> ExitAck.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_500,
        }),
        402,
    );
    let (_, term_resp) = read_worker_frame(&mut conn2);
    assert!(matches!(
        term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));
    let (_, exit_rep) = read_worker_frame(&mut conn2);
    assert!(matches!(
        exit_rep,
        WorkerMessage::ExitReport(rep)
            if rep.record.job_id == JobId::new(1, 1)
                && rep.record.reason == ExitReason::Exited
                && rep.record.exit_code == 0
    ));
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        403,
    );

    if let Some((socket, journal, dir)) = vivid_paths {
        assert_eq!(
            fs::read_to_string(blob_dir.join("terminated-1.txt")).unwrap(),
            "1500"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while socket.exists() || journal.exists() || dir.exists() {
            assert!(Instant::now() < deadline, "Vivid job files survived exit");
            thread::sleep(Duration::from_millis(5));
        }
    }

    drop(conn2);
    worker2.kill_and_reap();
}

#[test]
fn reattach_recovers_status_exited_followup_and_cleans_up_idle_warden() {
    let tmp = TempDir::new("rvisor-n4-reattach-status");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // --- Part A: Status(Exited) followed by Exited(ExitRecord) recovers real exit_code (42) ---
    {
        let blob_dir = tmp.0.join("blobs-exited-followup");
        let journal_dir = tmp.0.join("journal-exited-followup");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let fake_warden = write_fake_warden_launcher(&tmp.0, "status_exited_followup_on_reattach");

        let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn1, _) = accept_and_join(&cp, 81, 1);

        write_worker_msg(
            &mut conn1,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_spawn_item([0xE1; 16], 1, 1, 100, 32)],
            }),
            910,
        );
        let (_, _) = read_worker_frame(&mut conn1);
        let (_, ready) = read_worker_frame(&mut conn1);
        assert!(matches!(
            ready,
            WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
        ));

        drop(conn1);
        worker1.kill_and_reap();

        // Worker 2 restarts and queries the still-listening warden, which answers
        // Status(Exited) + Exited(exit_code=42) without writing an exit journal file.
        let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn2, _) = accept_and_join(&cp, 81, 2);

        let (_, exit_rep) = read_worker_frame(&mut conn2);
        match exit_rep {
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.record.job_id, JobId::new(1, 1));
                assert_eq!(rep.record.reason, ExitReason::Exited);
                assert_eq!(
                    rep.record.exit_code, 42,
                    "must recover real exit code 42 from follow-up Exited frame"
                );
            }
            other => panic!("expected ExitReport(42), got {other:?}"),
        }
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::ExitAck {
                job_id: JobId::new(1, 1),
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
            },
            911,
        );

        drop(conn2);
        worker2.kill_and_reap();
    }

    // --- Part B: Status(Idle) is terminated/cleaned up instead of marked Running ---
    {
        let blob_dir = tmp.0.join("blobs-idle");
        let journal_dir = tmp.0.join("journal-idle");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let fake_warden = write_fake_warden_launcher(&tmp.0, "status_idle_on_reattach");

        let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn1, _) = accept_and_join(&cp, 82, 1);

        write_worker_msg(
            &mut conn1,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_spawn_item([0xE2; 16], 2, 1, 100, 32)],
            }),
            920,
        );
        let (_, _) = read_worker_frame(&mut conn1);
        let (_, ready) = read_worker_frame(&mut conn1);
        assert!(matches!(
            ready,
            WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
        ));

        drop(conn1);
        worker1.kill_and_reap();

        // Worker 2 restarts; fake warden replies Status(Idle) to QueryStatus.
        let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn2, _) = accept_and_join(&cp, 82, 2);

        let (_, exit_rep) = read_worker_frame(&mut conn2);
        match exit_rep {
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.record.job_id, JobId::new(1, 2));
                assert_eq!(rep.record.reason, ExitReason::Failed);
            }
            other => panic!("expected ExitReport(Failed) for Idle warden cleanup, got {other:?}"),
        }
        assert_eq!(
            fs::read_to_string(blob_dir.join("terminated-2.txt"))
                .unwrap()
                .trim(),
            "0",
            "worker must send Terminate(grace_ms=0) to clean up Idle warden"
        );
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::ExitAck {
                job_id: JobId::new(1, 2),
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
            },
            921,
        );
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(2),
                deadline_ms: 5_000,
            }),
            922,
        );
        loop {
            let (_, msg) = read_worker_frame(&mut conn2);
            match msg {
                WorkerMessage::DrainResponse(r) => {
                    assert!(r.accepted);
                    assert_eq!(r.active_jobs, 0, "Idle warden must NOT be marked Running");
                    assert_eq!(r.pending_exits, 0);
                    break;
                }
                WorkerMessage::ExitReport(_) => continue,
                other => panic!("unexpected frame waiting for DrainResponse: {other:?}"),
            }
        }

        drop(conn2);
        worker2.kill_and_reap();
    }
}
