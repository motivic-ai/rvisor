use std::fs;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AuthenticatedTerminateRequest, JobId, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    TerminateRequest, WorkerMessage,
};

use crate::harness::{
    EPOCH, LEADER, LEASE, PEER_KEY, TempDir, WAIT, fresh_request_id, mock_warden_launcher,
    mock_warden_launcher_with_env, now_unix_ms, read_msg, send_msg, sign_msg, start_worker,
};

#[test]
fn keyed_exec_authenticates_command_and_fences_placement_before_warden_dispatch() {
    use rvisor_protocol::{RuntimeExec, RuntimeExecResult, WorkerExecRequest};

    let tmp = TempDir::new("rv-exec");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, PEER_KEY).unwrap();
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &mock_warden_launcher(&tmp.0),
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    let job = JobId::new(0, 1);
    w.spawn(job);
    let seq = std::sync::atomic::AtomicU64::new(1);
    let make_req = || WorkerExecRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        request_id: fresh_request_id(&seq),
        issued_unix_ms: now_unix_ms(),
        auth: [0; 32],
        exec: RuntimeExec {
            argv: vec!["/bin/sh".into(), "arg".into()],
            env: vec![("X".into(), "value".into())],
            workdir: Some("/chosen".into()),
            timeout_ms: 2000,
        },
    };
    let sign = |r| sign_msg(PEER_KEY, WorkerMessage::ExecRequest(r));
    let result = |msg| match w.rpc(msg) {
        WorkerMessage::ExecResponse(r) => r.result,
        other => panic!("expected exec response, got {other:?}"),
    };
    let failure = |msg, expected| {
        assert!(matches!(result(msg), RuntimeExecResult::Failed { code, .. } if code == expected));
    };
    failure(WorkerMessage::ExecRequest(make_req()), -3);
    let mut forged = sign(make_req());
    if let WorkerMessage::ExecRequest(r) = &mut forged {
        r.exec.argv[1] = "tampered".into();
    }
    failure(forged, -3);
    failure(
        sign(WorkerExecRequest {
            lease_term: LeaseTerm(0),
            ..make_req()
        }),
        -3,
    );
    failure(
        sign(WorkerExecRequest {
            leader_term: LeaderTerm(0),
            ..make_req()
        }),
        -116,
    );
    failure(
        sign(WorkerExecRequest {
            epoch: PlacementEpoch(0),
            ..make_req()
        }),
        -116,
    );
    failure(
        sign(WorkerExecRequest {
            job_id: JobId::new(0, 2),
            ..make_req()
        }),
        -3,
    );
    assert_eq!(
        result(sign(make_req())),
        RuntimeExecResult::Exited {
            exit_code: 17,
            stdout: b"/bin/sh arg".to_vec(),
            stderr: b"/chosen".to_vec(),
        }
    );

    let exec_command = |name: &str| {
        let mut r = make_req();
        r.exec.argv = vec![name.into()];
        sign(r)
    };
    failure(exec_command("disconnect-after-dispatch"), -5);
    assert!(
        matches!(result(exec_command("dispatch-count")), RuntimeExecResult::Exited { stdout, .. } if stdout == b"1")
    );

    let terminate = WorkerMessage::AuthenticatedTerminateRequest(AuthenticatedTerminateRequest {
        req: TerminateRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id: job,
            epoch: EPOCH,
            grace_ms: 0,
        },
        auth: [0; 32],
    });
    assert!(matches!(
        w.rpc(sign_msg(PEER_KEY, terminate)),
        WorkerMessage::TerminateResponse(_)
    ));
    w.wait_exit(job);
    assert!(
        matches!(w.rpc(sign(make_req())), WorkerMessage::ExecResponse(r)
        if matches!(r.result, RuntimeExecResult::Failed {code: -3, ..}))
    );
}

#[test]
fn exec_replay_guard_rejects_duplicate_out_of_window_and_preserves_id_on_bad_mac() {
    use rvisor_protocol::{
        EXEC_REQUEST_WINDOW_MS, RuntimeExec, RuntimeExecResult, WorkerExecRequest,
    };

    let tmp = TempDir::new("rv-exec-replay");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, PEER_KEY).unwrap();
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &mock_warden_launcher(&tmp.0),
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    let job = JobId::new(0, 1);
    w.spawn(job);

    let seq = std::sync::atomic::AtomicU64::new(100);
    let make_req = |cmd: &str, id: [u8; 16], issued: u64| WorkerExecRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        request_id: id,
        issued_unix_ms: issued,
        auth: [0; 32],
        exec: RuntimeExec {
            argv: vec![cmd.into()],
            env: vec![],
            workdir: None,
            timeout_ms: 2000,
        },
    };
    let sign = |r| sign_msg(PEER_KEY, WorkerMessage::ExecRequest(r));
    let exec_result = |msg| match w.rpc(msg) {
        WorkerMessage::ExecResponse(r) => r.result,
        other => panic!("expected exec response, got {other:?}"),
    };

    // 1. Capture an authenticated exec frame and send it twice byte-for-byte:
    // (a) a second write on the same connection gets no second execution (worker closes after 1 reply),
    // (b) reconnecting and resending the identical bytes is refused with -74 and runs once total.
    let id1 = fresh_request_id(&seq);
    let signed = sign(make_req("bump", id1, now_unix_ms()));
    let wire_bytes = signed
        .encode_frame_with_version(PROTOCOL_VERSION, 77)
        .unwrap();

    let mut conn = TcpStream::connect(w.listen).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    conn.write_all(&wire_bytes).unwrap();
    let (_, first_reply) = read_msg(&mut conn).expect("first exec reply");
    assert!(matches!(
        first_reply,
        WorkerMessage::ExecResponse(r)
            if matches!(r.result, RuntimeExecResult::Exited { ref stdout, .. } if stdout == b"1")
    ));
    // (a) Same connection: resending the exact frame must not run a second time.
    let _ = conn.write_all(&wire_bytes);
    assert!(read_msg(&mut conn).is_none());

    // (b) New connection: replaying the exact captured frame bytes is rejected with -74.
    let mut conn2 = TcpStream::connect(w.listen).unwrap();
    conn2
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    conn2.write_all(&wire_bytes).unwrap();
    let (_, replay_reply) = read_msg(&mut conn2).expect("replay reply");
    assert!(matches!(
        replay_reply,
        WorkerMessage::ExecResponse(r)
            if matches!(
                r.result,
                RuntimeExecResult::Failed { code: -74, ref message }
                    if message == "duplicate exec request"
            )
    ));

    // Confirm side effect happened strictly once.
    let count = exec_result(sign(make_req(
        "bump-count",
        fresh_request_id(&seq),
        now_unix_ms(),
    )));
    assert!(matches!(count, RuntimeExecResult::Exited { ref stdout, .. } if stdout == b"1"));

    // 2. Out-of-window issued_unix_ms (both too old and too far in the future) is refused (-74).
    let now = now_unix_ms();
    for bad_ts in [
        now.saturating_sub(EXEC_REQUEST_WINDOW_MS + 5_000),
        now + EXEC_REQUEST_WINDOW_MS + 5_000,
    ] {
        let res = exec_result(sign(make_req("bump", fresh_request_id(&seq), bad_ts)));
        assert!(matches!(
            res,
            RuntimeExecResult::Failed { code: -74, ref message }
                if message == "exec request outside the accepted time window"
        ));
    }

    // 3. A bad MAC with id X must NOT consume X: the same id with a good MAC runs.
    let id_reuse = fresh_request_id(&seq);
    let ts = now_unix_ms();
    let bad_mac_req = WorkerMessage::ExecRequest(WorkerExecRequest {
        auth: [0xEE; 32],
        ..make_req("bump", id_reuse, ts)
    });
    assert!(matches!(
        exec_result(bad_mac_req),
        RuntimeExecResult::Failed { code: -3, .. }
    ));
    let good_mac_res = exec_result(sign(make_req("bump", id_reuse, ts)));
    assert!(
        matches!(good_mac_res, RuntimeExecResult::Exited { ref stdout, .. } if stdout == b"2"),
        "bad MAC must not consume request_id; got {good_mac_res:?}"
    );
}

#[test]
fn exec_replay_cache_full_refuses_busy_without_evicting_and_admits_after_expiry() {
    use rvisor_protocol::EXEC_REQUEST_WINDOW_MS;
    use rvisor_worker::worker::{ExecReplayCache, ExecReplayError};

    let mut cache = ExecReplayCache::with_capacity_and_window(2, EXEC_REQUEST_WINDOW_MS);
    let job = JobId::new(0, 1);
    let t0 = 1_700_000_000_000u64;
    let id1 = [1u8; 16];
    let id2 = [2u8; 16];
    let id3 = [3u8; 16];

    assert_eq!(cache.check_and_insert(job, EPOCH, id1, t0, t0), Ok(()));
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id2, t0 + 10, t0 + 10),
        Ok(())
    );
    assert_eq!(cache.len(), 2);

    // Full of live entries -> Busy without evicting id1 or id2.
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id3, t0 + 20, t0 + 20),
        Err(ExecReplayError::Busy)
    );
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id1, t0, t0 + 20),
        Err(ExecReplayError::Duplicate)
    );
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id2, t0 + 10, t0 + 20),
        Err(ExecReplayError::Duplicate)
    );

    // At exact expiry of id1 (t0 + window), id1 is still in window and must remain cached.
    let at_id1_edge = t0 + EXEC_REQUEST_WINDOW_MS;
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id1, t0, at_id1_edge),
        Err(ExecReplayError::Duplicate)
    );
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id3, at_id1_edge, at_id1_edge),
        Err(ExecReplayError::Busy)
    );

    // 1 ms past id1's expiry, id1 ages out and id3 is admitted while id2 stays live.
    let after_id1 = at_id1_edge + 1;
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id3, after_id1, after_id1),
        Ok(())
    );
    assert_eq!(cache.len(), 2);
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id2, t0 + 10, after_id1),
        Err(ExecReplayError::Duplicate)
    );
}

#[test]
fn exec_refuses_older_warden_at_hello_v2_without_sending_exec_payload() {
    use rvisor_protocol::{RuntimeExec, RuntimeExecResult, WorkerExecRequest};

    let tmp = TempDir::new("rv-exec-v2-warden");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, PEER_KEY).unwrap();
    let probe_file = tmp.0.join("after_hello.txt");
    let warden = mock_warden_launcher_with_env(
        &tmp.0,
        &[
            ("RVISOR_PA419_MOCK_EXEC_VERSION", "2"),
            (
                "RVISOR_PA419_EXTRA_BYTES_FILE",
                probe_file.to_str().unwrap(),
            ),
        ],
    );
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &warden,
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    let job = JobId::new(0, 1);
    w.spawn(job);

    let req = WorkerExecRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        request_id: [0x5A; 16],
        issued_unix_ms: now_unix_ms(),
        auth: [0; 32],
        exec: RuntimeExec {
            argv: vec!["/bin/true".into()],
            env: vec![],
            workdir: None,
            timeout_ms: 2000,
        },
    };
    let reply = w.rpc(sign_msg(PEER_KEY, WorkerMessage::ExecRequest(req)));
    assert!(
        matches!(
            reply,
            WorkerMessage::ExecResponse(ref r)
                if matches!(r.result, RuntimeExecResult::Failed { code: -95, .. })
        ),
        "expected -95 for v2 warden, got {reply:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !probe_file.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let observed = fs::read_to_string(&probe_file).expect("mock warden wrote post-hello status");
    assert_eq!(
        observed, "clean-eof",
        "worker must close without sending Msg::Exec after HelloAck(2)"
    );
}

#[test]
fn exec_per_job_cap_limits_one_sandbox_without_starving_another() {
    use rvisor_protocol::{RuntimeExec, RuntimeExecResult, WorkerExecRequest};

    let tmp = TempDir::new("rv-exec-per-job");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, PEER_KEY).unwrap();
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &mock_warden_launcher(&tmp.0),
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    let job1 = JobId::new(0, 1);
    let job2 = JobId::new(0, 2);
    w.spawn(job1);
    w.spawn(job2);

    let seq = std::sync::atomic::AtomicU64::new(700);
    let listen = w.listen;
    let send_exec = |job_id: JobId, argv: Vec<String>, timeout_ms: u64| {
        let req = WorkerExecRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id,
            epoch: EPOCH,
            request_id: fresh_request_id(&seq),
            issued_unix_ms: now_unix_ms(),
            auth: [0; 32],
            exec: RuntimeExec {
                argv,
                env: vec![],
                workdir: None,
                timeout_ms,
            },
        };
        let msg = sign_msg(PEER_KEY, WorkerMessage::ExecRequest(req));
        let mut s = TcpStream::connect(listen).unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        send_msg(&mut s, &msg, 77);
        match read_msg(&mut s).expect("exec reply").1 {
            WorkerMessage::ExecResponse(r) => r.result,
            other => panic!("expected exec response, got {other:?}"),
        }
    };

    let release_file = tmp.0.join("release");
    let mut ready_files = Vec::new();
    let mut holders = Vec::new();
    for i in 0..4 {
        let ready = tmp.0.join(format!("ready-{i}"));
        let release = release_file.clone();
        ready_files.push(ready.clone());
        let id = fresh_request_id(&seq);
        let req = WorkerExecRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id: job1,
            epoch: EPOCH,
            request_id: id,
            issued_unix_ms: now_unix_ms(),
            auth: [0; 32],
            exec: RuntimeExec {
                argv: vec![
                    "hold-exec".into(),
                    ready.to_str().unwrap().into(),
                    release.to_str().unwrap().into(),
                ],
                env: vec![],
                workdir: None,
                timeout_ms: 10_000,
            },
        };
        let msg = sign_msg(PEER_KEY, WorkerMessage::ExecRequest(req));
        holders.push(thread::spawn(move || {
            let mut s = TcpStream::connect(listen).unwrap();
            s.set_read_timeout(Some(WAIT)).unwrap();
            send_msg(&mut s, &msg, 77);
            match read_msg(&mut s).expect("held exec reply").1 {
                WorkerMessage::ExecResponse(r) => r.result,
                other => panic!("expected exec response, got {other:?}"),
            }
        }));
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    for ready in &ready_files {
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "holder did not reach mock warden"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    // 5th exec on job1 is refused with -16 (per-job cap = 4).
    let fifth = send_exec(job1, vec!["bump".into()], 2000);
    assert!(
        matches!(fifth, RuntimeExecResult::Failed { code: -16, .. }),
        "expected -16 on 5th concurrent exec for job1, got {fifth:?}"
    );

    // Another job on the same worker still gets a slot.
    let other = send_exec(job2, vec!["bump".into()], 2000);
    assert!(
        matches!(other, RuntimeExecResult::Exited { exit_code: 17, ref stdout, .. } if stdout == b"1"),
        "expected job2 exec to succeed while job1 holds 4 slots, got {other:?}"
    );

    // Release the 4 held execs and verify job1's slots are freed.
    fs::write(&release_file, "go").unwrap();
    for h in holders {
        let res = h.join().unwrap();
        assert!(
            matches!(res, RuntimeExecResult::Exited { exit_code: 0, .. }),
            "expected held exec to complete, got {res:?}"
        );
    }
    let after = send_exec(job1, vec!["bump".into()], 2000);
    assert!(
        matches!(after, RuntimeExecResult::Exited { exit_code: 17, .. }),
        "expected job1 slot to be reusable after release, got {after:?}"
    );
}

#[test]
fn exec_timeout_releases_worker_slots_and_mid_exec_exit_maps_to_esrch() {
    use rvisor_protocol::{RuntimeExec, RuntimeExecResult, WorkerExecRequest};

    let tmp = TempDir::new("rv-exec-slots");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, PEER_KEY).unwrap();
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &mock_warden_launcher(&tmp.0),
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    let job = JobId::new(0, 1);
    w.spawn(job);

    let seq = std::sync::atomic::AtomicU64::new(500);
    let run_cmd = |cmd: &str, timeout_ms: u64| {
        let req = WorkerExecRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id: job,
            epoch: EPOCH,
            request_id: fresh_request_id(&seq),
            issued_unix_ms: now_unix_ms(),
            auth: [0; 32],
            exec: RuntimeExec {
                argv: vec![cmd.into()],
                env: vec![],
                workdir: None,
                timeout_ms,
            },
        };
        match w.rpc(sign_msg(PEER_KEY, WorkerMessage::ExecRequest(req))) {
            WorkerMessage::ExecResponse(r) => r.result,
            other => panic!("expected exec response, got {other:?}"),
        }
    };

    // Run 10 (> MAX_CONCURRENT_EXECS = 8) timed-out execs in sequence, plus one transport-level hang timeout.
    for _ in 0..10 {
        assert!(matches!(
            run_cmd("timeout-now", 200),
            RuntimeExecResult::Failed { code: -110, .. }
        ));
    }
    assert!(matches!(
        run_cmd("hang-exec", 50),
        RuntimeExecResult::Failed { code: -110, .. }
    ));
    // All slots must be released: a normal exec still succeeds.
    assert!(matches!(
        run_cmd("bump", 2000),
        RuntimeExecResult::Exited { exit_code: 17, .. }
    ));

    // When the warden exits in the middle of an exec, worker maps disconnect to -3 (not -5).
    let mid_exit = run_cmd("exit-mid-exec", 2000);
    assert!(
        matches!(mid_exit, RuntimeExecResult::Failed { code: -3, .. }),
        "expected -3 when sandbox exits mid-exec, got {mid_exit:?}"
    );
}
