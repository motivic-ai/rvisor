use std::fs;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, DrainRequest, ExitReason, JobId, JoinResponse, LeaderTerm, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome, SpawnBatch, TerminateRequest, TerminateStatus,
    WorkerMessage,
};

use crate::harness::{
    ChildGuard, TempDir, accept_and_join, accept_with_timeout, make_spawn_item, read_worker_frame,
    spawn_worker, wait_for_file, write_fake_warden_launcher, write_worker_msg,
};

#[test]
fn argv0_dispatch_addr_file_boot_error_and_hard_kill_fallback() {
    let tmp = TempDir::new("rvisor-n4-misc");
    let worker_bin = Path::new(env!("CARGO_BIN_EXE_rvisor-worker"));

    // 1. argv[0] symlink dispatch to real bundled daemon personalities.
    for (link_name, expected_word) in [
        ("rvisor-worker-pager", "pager"),
        ("rvisor-worker-switch", "switch"),
        ("rvisor-warden-gpuio", "gpuio"),
        ("rvisor-worker-data", "rvisor-worker-data"),
    ] {
        let link = tmp.0.join(link_name);
        symlink(worker_bin, &link).expect("create personality symlink");

        let help_out = Command::new(&link)
            .arg("--help")
            .output()
            .expect("run symlink --help");
        assert!(
            help_out.status.success(),
            "{link_name} --help failed: {}",
            String::from_utf8_lossy(&help_out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&help_out.stdout).contains(expected_word),
            "{link_name} --help missing `{expected_word}`"
        );
    }

    // Exercise real personality execution through the single static bundle:
    // - pager: starts and exits cleanly via --exit-after-ms
    let pager_cache = tmp.0.join("pager-cache");
    let pager_sock = tmp.0.join("pager.sock");
    fs::create_dir_all(&pager_cache).unwrap();
    let pager_out = Command::new(tmp.0.join("rvisor-worker-pager"))
        .arg("--cache-dir")
        .arg(&pager_cache)
        .arg("--socket")
        .arg(&pager_sock)
        .arg("--exit-after-ms")
        .arg("10")
        .output()
        .expect("run bundled pager personality");
    assert!(
        pager_out.status.success(),
        "bundled pager failed: {}",
        String::from_utf8_lossy(&pager_out.stderr)
    );

    // - switch: runs real --self-check via --personality switch
    let switch_out = Command::new(worker_bin)
        .arg("--personality")
        .arg("switch")
        .arg("--self-check")
        .output()
        .expect("run bundled switch personality");
    assert!(
        switch_out.status.success(),
        "bundled switch --self-check failed: {}",
        String::from_utf8_lossy(&switch_out.stderr)
    );

    // - data: starts and exits cleanly via --personality data --exit-after-ms
    let data_sock = tmp.0.join("data-relay.sock");
    let data_out = Command::new(worker_bin)
        .arg("--personality")
        .arg("data")
        .arg("--socket")
        .arg(&data_sock)
        .arg("--exit-after-ms")
        .arg("10")
        .output()
        .expect("run bundled data personality");
    assert!(
        data_out.status.success(),
        "bundled data relay failed: {}",
        String::from_utf8_lossy(&data_out.stderr)
    );

    // - gpuio: rejects missing required --socket cleanly with non-zero status
    let gpuio_err = Command::new(tmp.0.join("rvisor-warden-gpuio"))
        .output()
        .expect("run bundled gpuio personality without --socket");
    assert!(
        !gpuio_err.status.success(),
        "bundled gpuio without --socket should fail"
    );
    let gpuio_stderr = String::from_utf8_lossy(&gpuio_err.stderr);
    assert!(
        gpuio_stderr.contains("--socket"),
        "expected missing --socket error from real gpuio broker, got: {gpuio_stderr}"
    );

    // 2. Startup error (`RuntimeControlMessage::Error`) emits Failed and releases capacity.
    let blob_dir = tmp.0.join("blobs-err");
    let journal_dir = tmp.0.join("journal-err");
    let addr_file = tmp.0.join("worker.addr");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let err_warden = write_fake_warden_launcher(&tmp.0, "boot_error");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker(
        cp_addr,
        &blob_dir,
        &journal_dir,
        &err_warden,
        Some(&addr_file),
    );
    let (mut conn, probe) = accept_and_join(&cp, 51, 1);

    // Confirm --addr-file was written with a valid bound SocketAddr.
    wait_for_file(&addr_file, Duration::from_secs(2));
    let listen_addr: SocketAddr = fs::read_to_string(&addr_file)
        .unwrap()
        .trim()
        .parse()
        .expect("parse bound listen addr");
    assert_ne!(listen_addr.port(), 0);

    let full_item = make_spawn_item([0x81; 16], 1, 1, probe.total_cpu_millis, 64);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![full_item],
        }),
        600,
    );
    let (_, admit) = read_worker_frame(&mut conn);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, failed) = read_worker_frame(&mut conn);
    assert!(matches!(
        failed,
        WorkerMessage::SpawnReadyEvent(ev)
            if matches!(ev.outcome, ReadyOutcome::Failed { code: 77, .. })
    ));
    // The failed spawn also ends in a durable exit record.
    let (exit_hdr, exit) = read_worker_frame(&mut conn);
    let WorkerMessage::ExitReport(exit) = exit else {
        panic!("expected the failed spawn's ExitReport, got {exit:?}");
    };
    assert_eq!(
        (exit.record.reason, exit.record.exit_code),
        (ExitReason::Failed, 77)
    );
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id: exit.record.job_id,
            attempt: exit.record.attempt,
            epoch: exit.record.epoch,
        },
        exit_hdr.correlation_id,
    );

    // Capacity must have been released after startup failure.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 5_000,
        }),
        601,
    );
    let (_, drain) = read_worker_frame(&mut conn);
    assert!(matches!(
        drain,
        WorkerMessage::DrainResponse(r) if r.accepted && r.active_jobs == 0
    ));
    drop(conn);
    worker.kill_and_reap();

    // 3. Hard-kill fallback when a warden ignores Terminate past `grace_ms`,
    //    AND sending TerminateRequest via the inbound `--listen` address.
    let blob_dir2 = tmp.0.join("blobs-kill");
    let journal_dir2 = tmp.0.join("journal-kill");
    let addr_file2 = tmp.0.join("worker2.addr");
    fs::create_dir_all(&blob_dir2).unwrap();
    fs::create_dir_all(&journal_dir2).unwrap();
    let hang_warden = write_fake_warden_launcher(&tmp.0, "ignore_terminate");

    let mut worker2 = spawn_worker(
        cp_addr,
        &blob_dir2,
        &journal_dir2,
        &hang_warden,
        Some(&addr_file2),
    );
    let (mut conn2, _) = accept_and_join(&cp, 52, 1);
    wait_for_file(&addr_file2, Duration::from_secs(2));
    let listen_addr2: SocketAddr = fs::read_to_string(&addr_file2)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    write_worker_msg(
        &mut conn2,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item([0x91; 16], 1, 1, 100, 32)],
        }),
        700,
    );
    let (_, _) = read_worker_frame(&mut conn2);
    let (_, ready) = read_worker_frame(&mut conn2);
    assert!(matches!(
        ready,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // Deliver TerminateRequest directly over `--listen` with short grace_ms = 100.
    let mut peer = TcpStream::connect(listen_addr2).expect("connect to worker --listen");
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    write_worker_msg(
        &mut peer,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 100,
        }),
        701,
    );
    let (_, term_resp) = read_worker_frame(&mut peer);
    assert!(matches!(
        term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));

    // Worker must force-kill the unresponsive warden and emit ExitReport(Killed).
    let (_, exit_rep) = read_worker_frame(&mut conn2);
    match exit_rep {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, JobId::new(1, 1));
            assert_eq!(rep.record.reason, ExitReason::Killed);
        }
        other => panic!("expected ExitReport(Killed) after grace expiry, got {other:?}"),
    }
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        702,
    );

    drop(peer);
    drop(conn2);
    worker2.kill_and_reap();
}

#[test]
fn join_trace_emitted_and_loopback_join_fast() {
    let tmp = TempDir::new("rvisor-n4-join-bench");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut total_spawn_to_join_us = Vec::new();
    let mut trace_lines = Vec::new();

    for iter in 0..5u64 {
        let start = Instant::now();
        let child = ChildGuard::spawn(
            Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
                .arg("--control-plane")
                .arg(cp_addr.to_string())
                .arg("--listen")
                .arg("127.0.0.1:0")
                .arg("--blob-dir")
                .arg(&blob_dir)
                .arg("--journal-dir")
                .arg(&journal_dir),
        );

        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        conn.set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (hdr, msg) = read_worker_frame(&mut conn);
        assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
        write_worker_msg(
            &mut conn,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 99,
                lease_term: LeaseTerm(iter + 1),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x24; 32],
                telemetry_interval_ms: 500,
            }),
            hdr.correlation_id,
        );
        total_spawn_to_join_us.push(start.elapsed().as_micros() as u64);

        // Close control plane connection so worker exits cleanly and flushes stderr.
        drop(conn);
        let output = child.wait_with_output();
        assert!(
            output.status.success(),
            "worker should exit cleanly on CP EOF: {:?}",
            output.status
        );
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let trace_line = stderr
            .lines()
            .find(|l| l.starts_with("join_trace "))
            .unwrap_or_else(|| panic!("missing join_trace line in stderr: {stderr}"));
        assert!(trace_line.contains("probe_us="));
        assert!(trace_line.contains("connect_us="));
        assert!(trace_line.contains("join_rtt_us="));
        trace_lines.push(trace_line.to_owned());
    }

    for (i, line) in trace_lines.iter().enumerate() {
        println!(
            "iter={i} spawn_to_join_us={} {line}",
            total_spawn_to_join_us[i]
        );
    }
}

#[test]
fn net_tunnel_socket_is_bound_before_join_request() {
    let tmp = TempDir::new("rvisor-net-bind-before-join");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    // Reserve an ephemeral UDP address and release it so the worker can bind it explicitly.
    let probe = UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral UDP probe");
    let tunnel_addr = probe.local_addr().unwrap();
    drop(probe);

    let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    let cp_addr = cp.local_addr().unwrap();

    let child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir)
            .arg("--net")
            .arg("--net-tunnel-bind")
            .arg(tunnel_addr.to_string()),
    );

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(5));
    let (hdr, msg) = read_worker_frame(&mut conn);
    let req = match msg {
        WorkerMessage::JoinRequest(req) => req,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    assert_eq!(
        req.tunnel_addr,
        tunnel_addr.to_string(),
        "JoinRequest must carry the bound tunnel address"
    );

    // At the moment the scheduler receives JoinRequest (before JoinResponse is sent),
    // the worker's switch tunnel socket must already be bound to `tunnel_addr`.
    let bind_err = UdpSocket::bind(tunnel_addr)
        .expect_err("worker tunnel socket must already be bound when JoinRequest arrives");
    assert_eq!(
        bind_err.kind(),
        ErrorKind::AddrInUse,
        "expected AddrInUse while worker holds {tunnel_addr}, got: {bind_err}"
    );

    write_worker_msg(
        &mut conn,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 71,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x33; 32],
            telemetry_interval_ms: 500,
        }),
        hdr.correlation_id,
    );

    // Close the control-plane connection so the worker shuts down cleanly.
    drop(conn);
    let output = child.wait_with_output();
    assert!(
        output.status.success(),
        "worker should exit cleanly on CP EOF: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn net_tunnel_bind_failure_exits_before_attempting_join() {
    let tmp = TempDir::new("rvisor-net-bind-fail-no-join");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let occupied = UdpSocket::bind("127.0.0.1:0").expect("bind occupied UDP socket");
    let occupied_addr = occupied.local_addr().unwrap();

    let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    cp.set_nonblocking(true).unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir)
            .arg("--net")
            .arg("--net-tunnel-bind")
            .arg(occupied_addr.to_string()),
    );

    let output = child.wait_with_output();
    assert!(
        !output.status.success(),
        "worker must fail startup when tunnel_bind is occupied"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("switch tunnel bind {occupied_addr}: ")),
        "expected switch tunnel bind error in stderr, got: {stderr}"
    );
    assert_eq!(
        cp.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "worker must not connect or attempt join when tunnel bind fails"
    );

    drop(occupied);
}

#[test]
fn join_request_carries_ephemeral_tunnel_addr_with_real_port() {
    let tmp = TempDir::new("rvisor-net-ephemeral-tunnel-join");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    let cp_addr = cp.local_addr().unwrap();

    let child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir)
            .arg("--net")
            .arg("--net-tunnel-bind")
            .arg("127.0.0.1:0"),
    );

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(5));
    let (hdr, msg) = read_worker_frame(&mut conn);
    let req = match msg {
        WorkerMessage::JoinRequest(req) => req,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    let parsed: SocketAddr = req
        .tunnel_addr
        .parse()
        .expect("tunnel_addr must parse as a SocketAddr");
    assert_eq!(
        parsed.ip(),
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    );
    assert_ne!(
        parsed.port(),
        0,
        "JoinRequest must carry the OS-assigned tunnel port, not 0"
    );

    let bind_err = UdpSocket::bind(parsed)
        .expect_err("reported tunnel_addr must be actively bound by the worker");
    assert_eq!(bind_err.kind(), ErrorKind::AddrInUse);

    write_worker_msg(
        &mut conn,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 72,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x44; 32],
            telemetry_interval_ms: 500,
        }),
        hdr.correlation_id,
    );

    drop(conn);
    let output = child.wait_with_output();
    assert!(
        output.status.success(),
        "worker should exit cleanly on CP EOF: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn join_request_has_empty_tunnel_addr_without_net() {
    let tmp = TempDir::new("rvisor-no-net-tunnel-join");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    let cp_addr = cp.local_addr().unwrap();

    let child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir),
    );

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(5));
    let (hdr, msg) = read_worker_frame(&mut conn);
    let req = match msg {
        WorkerMessage::JoinRequest(req) => req,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    assert!(
        req.tunnel_addr.is_empty(),
        "without --net JoinRequest::tunnel_addr must be empty, got {:?}",
        req.tunnel_addr
    );

    write_worker_msg(
        &mut conn,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 73,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x55; 32],
            telemetry_interval_ms: 500,
        }),
        hdr.correlation_id,
    );

    drop(conn);
    let output = child.wait_with_output();
    assert!(
        output.status.success(),
        "worker should exit cleanly on CP EOF: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
