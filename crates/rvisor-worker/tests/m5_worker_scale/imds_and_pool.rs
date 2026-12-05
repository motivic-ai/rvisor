use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, JobId, JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    ReadyOutcome, RefusalReason, SpawnBatch, TerminateRequest, WorkerMessage,
};
use rvisor_worker::{WardenPool, WardenPoolConfig};

use crate::harness::{
    TempDir, accept_with_timeout, make_item, read_frame_raw, spawn_worker_with_args,
    wait_for_pid_exit, write_m5_warden_launcher, write_msg_ver,
};

#[derive(Default)]
struct MockImdsState {
    rebalance_active: bool,
    reclaim_active: bool,
    force_401_once: bool,
}

#[test]
fn imds_rebalance_cordons_and_reclaim_pushes_immediate_telemetry() {
    let tmp = TempDir::new("rvisor-m5-imds");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let imds_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let imds_addr = imds_listener.local_addr().unwrap();
    let imds_state = Arc::new(Mutex::new(MockImdsState::default()));
    let imds_tokens = Arc::new(AtomicUsize::new(0));
    let imds_stop = Arc::new(AtomicBool::new(false));

    let srv_state = Arc::clone(&imds_state);
    let srv_tokens = Arc::clone(&imds_tokens);
    let srv_stop = Arc::clone(&imds_stop);
    let imds_thread = thread::spawn(move || {
        imds_listener.set_nonblocking(true).unwrap();
        let mut active_token = String::new();
        while !srv_stop.load(Ordering::Acquire) {
            let (mut stream, _) = match imds_listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("PUT /latest/api/token ") {
                let c = srv_tokens.fetch_add(1, Ordering::AcqRel) + 1;
                active_token = format!("imds-tok-{c}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    active_token.len(),
                    active_token
                );
                let _ = stream.write_all(resp.as_bytes());
                continue;
            }
            let sent = req
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("x-aws-ec2-metadata-token")
                        .then(|| v.trim())
                })
                .unwrap_or("");
            let (reb, rec, reject_401) = {
                let mut g = srv_state.lock().unwrap();
                let f = g.force_401_once;
                g.force_401_once = false;
                (g.rebalance_active, g.reclaim_active, f)
            };
            if reject_401 || active_token.is_empty() || sent != active_token {
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
            if first.starts_with("GET /latest/meta-data/events/recommendations/rebalance ") && reb {
                let body = r#"{"noticeTime":"2026-11-29T08:48:00Z"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else if first.starts_with("GET /latest/meta-data/spot/instance-action ") && rec {
                let body = r#"{"action":"terminate","time":"2099-01-01T00:00:00Z"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let extra = vec![
        "--reclaimable".into(),
        "--reclaim-notice-ms".into(),
        "120000".into(),
        "--imds-endpoint".into(),
        format!("http://{imds_addr}"),
        "--imds-poll-interval-ms".into(),
        "25".into(),
    ];
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &extra);
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));

    let (hdr, _) = read_frame_raw(&mut conn).unwrap();
    // Long 60s periodic telemetry interval so ONLY immediate out-of-band push can arrive in < 1s!
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 606,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x66; 32],
            telemetry_interval_ms: 60_000,
        }),
        hdr.correlation_id,
    );

    // 1. Spawn Job 1 (kept running) and Job 10 (terminated without ExitAck so
    //    `exit_outbox` holds 1 pending exit when reclaim arrives).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![
                make_item(0x61, 1, 1, 100, 64),
                make_item(0x69, 1, 10, 100, 64),
            ],
        }),
        400,
    );
    let mut ready_count = 0;
    while ready_count < 2 {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            ready_count += 1;
        }
    }
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 10),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        4001,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m
            && rep.record.job_id == JobId::new(1, 10)
        {
            // Intentionally do NOT send ExitAck yet so pending_exits == 1.
            break;
        }
    }

    // 2. Arm rebalance recommendation -> immediate cordon + telemetry, Job 1 stays running!
    {
        let mut g = imds_state.lock().unwrap();
        g.rebalance_active = true;
    }
    let reb_tb = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::TelemetryBatch(tb) => break tb,
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("expected immediate TelemetryBatch on rebalance, got {other:?}"),
        }
    };
    assert!(reb_tb.draining, "rebalance must cordon worker");
    assert!(!reb_tb.reclaim_notice_received);
    assert_eq!(
        reb_tb.active_jobs, 1,
        "rebalance must NOT kill running jobs"
    );

    // New spawn must now be refused with Draining.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_item(0x62, 1, 2, 100, 64)],
        }),
        401,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::ExitReport(_) => continue,
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(r.decision, AdmitDecision::Refused(RefusalReason::Draining));
                break;
            }
            other => panic!("expected Draining refusal, got {other:?}"),
        }
    }

    // 3. Arm reclaim notice + trigger a 401 token refresh -> immediate TelemetryBatch + exit flush!
    let reclaim_armed_at = Instant::now();
    {
        let mut g = imds_state.lock().unwrap();
        g.force_401_once = true;
        g.reclaim_active = true;
    }
    let mut saw_reclaim_tel = None;
    let mut saw_exit_flush = false;
    while saw_reclaim_tel.is_none() || !saw_exit_flush {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::TelemetryBatch(tb) if tb.reclaim_notice_received => {
                saw_reclaim_tel = Some(tb);
            }
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 10) => {
                saw_exit_flush = true;
            }
            _ => {}
        }
    }
    assert!(
        reclaim_armed_at.elapsed() < Duration::from_secs(2),
        "reclaim TelemetryBatch + exit flush must arrive immediately without waiting for 60s tick"
    );
    let tb = saw_reclaim_tel.unwrap();
    assert!(tb.draining);
    assert!(tb.reclaim_notice_received);
    assert_eq!(tb.pending_exits, 1);
    assert!(
        tb.reclaim_deadline_ms > 0 && tb.reclaim_deadline_ms <= 120_000,
        "unexpected reclaim_deadline_ms: {}",
        tb.reclaim_deadline_ms
    );
    assert_eq!(tb.active_jobs, 1);
    assert!(
        imds_tokens.load(Ordering::Acquire) >= 2,
        "401 Unauthorized must trigger IMDSv2 token refresh"
    );

    // Cleanly terminate Job 1 (proving Job 1 survived rebalance & reclaim notice until stopped).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        402,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m
            && rep.record.job_id == JobId::new(1, 1)
        {
            break;
        }
    }

    drop(conn);
    worker.kill_and_reap();
    imds_stop.store(true, Ordering::Release);
    imds_thread.join().unwrap();
}

#[test]
fn warden_pool_replenishes_serves_spawns_and_reaps_zero_leaks() {
    let tmp = TempDir::new("rvisor-m5-pool");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    // --- Part A: Direct WardenPool lifecycle, async replenishment, and zero-leak drop ---
    {
        let pool_blobs = tmp.0.join("pool-direct-blobs");
        let pool_socks = tmp.0.join("pool-direct-socks");
        fs::create_dir_all(&pool_blobs).unwrap();
        fs::create_dir_all(&pool_socks).unwrap();

        let pool = WardenPool::start(WardenPoolConfig {
            target_size: 3,
            warden_bin: warden_bin.clone(),
            blob_dir: pool_blobs.clone(),
            socket_dir: pool_socks.clone(),
            inherit_stdout: false,
            nic_socket: false,
            pager_sock: None,
        })
        .unwrap();

        assert!(
            pool.wait_until_ready(3, Duration::from_secs(5)),
            "pool should pre-start 3 idle wardens"
        );
        assert_eq!(pool.ready_count(), 3);

        // Acquire 2 pre-started wardens, verify hits, and wait for async replenishment back to 3.
        let w1 = pool.try_acquire().expect("pool hit 1");
        let w2 = pool.try_acquire().expect("pool hit 2");
        assert_eq!(pool.stats().0, 2);
        drop(w1);
        drop(w2);

        assert!(
            pool.wait_until_ready(3, Duration::from_secs(5)),
            "pool must replenish back to 3 asynchronously"
        );
        assert!(pool.stats().2 >= 5, "at least 5 idle wardens spawned total");

        // Record every PID that ever started in this pool directory.
        let pids: Vec<u32> = fs::read_dir(&pool_blobs)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| fs::read_to_string(e.path()).ok())
            .filter_map(|s| s.trim().parse::<u32>().ok())
            .collect();
        assert!(pids.len() >= 5);

        // Drop pool and verify ZERO leaked child processes and ZERO leftover socket files!
        drop(pool);
        for pid in pids {
            assert!(
                wait_for_pid_exit(pid, Duration::from_secs(2)),
                "pooled warden pid {pid} leaked after WardenPool drop"
            );
        }
        let leftover_socks: Vec<_> = fs::read_dir(&pool_socks)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("sock"))
            .collect();
        assert!(
            leftover_socks.is_empty(),
            "leftover pooled sockets after shutdown: {leftover_socks:?}"
        );
    }

    // --- Part B: Full rvisor-worker --warden-pool-size 2 end-to-end ---
    {
        let cp = TcpListener::bind("127.0.0.1:0").unwrap();
        let cp_addr = cp.local_addr().unwrap();

        let extra = vec!["--warden-pool-size".into(), "2".into()];
        let mut worker =
            spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &extra);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 707,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x77; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr.correlation_id,
        );

        // Give the background pool a moment to pre-warm 2 idle wardens off the join path.
        let warm_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < warm_deadline {
            let sock_count = fs::read_dir(&journal_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name().to_string_lossy().starts_with("p-")
                        && e.file_name().to_string_lossy().ends_with(".sock")
                })
                .count();
            if sock_count >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        // Spawn 2 sandboxes and confirm both serve from pre-started `p-*.sock` sockets.
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![
                    make_item(0x71, 1, 1, 100, 32),
                    make_item(0x72, 1, 2, 100, 32),
                ],
            }),
            500,
        );
        let mut pooled_endpoints = 0usize;
        let mut ready = 0usize;
        while ready < 2 {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::SpawnReadyEvent(ev) = m {
                match ev.outcome {
                    ReadyOutcome::Ready { control_endpoint } => {
                        if Path::new(&control_endpoint)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|name| name.starts_with("p-"))
                        {
                            pooled_endpoints += 1;
                        }
                        ready += 1;
                    }
                    other => panic!("expected Ready, got {other:?}"),
                }
            }
        }
        assert_eq!(
            pooled_endpoints, 2,
            "both sandboxes should acquire pre-started pooled wardens"
        );

        // Cleanly terminate both sandboxes.
        for seq in [1, 2] {
            write_msg_ver(
                &mut conn,
                PROTOCOL_VERSION,
                &WorkerMessage::TerminateRequest(TerminateRequest {
                    leader_term: LeaderTerm(1),
                    lease_term: LeaseTerm(1),
                    job_id: JobId::new(1, seq),
                    epoch: PlacementEpoch(1),
                    grace_ms: 1_000,
                }),
                500 + seq,
            );
        }
        let mut exits = 0;
        while exits < 2 {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::ExitReport(rep) = m {
                write_msg_ver(
                    &mut conn,
                    PROTOCOL_VERSION,
                    &WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    },
                    510 + exits,
                );
                exits += 1;
            }
        }

        // Close CP connection so worker exits cleanly and reaps all idle pooled wardens.
        drop(conn);
        let child_out = worker
            .0
            .take()
            .unwrap()
            .wait_with_output()
            .expect("wait for clean worker exit");
        assert!(child_out.status.success());

        // Confirm zero leftover pooled `p-*.sock` files remain after clean exit.
        let remaining_pooled: Vec<_> = fs::read_dir(&journal_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("p-"))
            .collect();
        assert!(
            remaining_pooled.is_empty(),
            "worker shutdown must reap all idle pooled wardens and sockets: {remaining_pooled:?}"
        );
    }
}
