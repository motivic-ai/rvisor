#![forbid(unsafe_code)]

//! End-to-end integration tests for Package N5 (`null-worker` and `loadgen`).

use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, CancelRequest, CancelStatus, DrainRequest, FrameHeader, JobId,
    JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm, PlacementEpoch, ReadyOutcome,
    RefusalReason, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest,
    TerminateStatus, WorkerMessage,
};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-bench");
        Self(Some(child))
    }

    fn wait_exit(mut self, timeout: Duration) -> std::process::ExitStatus {
        let child = self.0.as_mut().expect("child present");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.0.take();
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "child did not exit within {timeout:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn accept_with_timeout(listener: &TcpListener, timeout: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_nodelay(true).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                return stream;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("null-worker did not connect within {timeout:?}: {e}"),
        }
    }
}

fn read_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    let msg =
        WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload).expect("decode payload");
    (hdr, msg)
}

fn make_item(req_byte: u8, seq: u64, attempt: u32, cpu_millis: u32, memory_mib: u32) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [req_byte; 16],
        job_id: JobId::new(0, seq),
        attempt: Attempt(attempt),
        epoch: PlacementEpoch(1),
        source: SpawnSource::Manifest {
            manifest: BlobId::ZERO,
            spec: BlobId::ZERO,
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis,
            memory_mib,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    }
}

#[cfg(unix)]
fn join_worker(conn: &mut TcpStream) {
    let (hdr, _) = read_frame(conn);
    let join = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        worker_id: 42,
        lease_term: LeaseTerm(5),
        lease_duration_ms: 86_400_000,
        fence_margin_ms: 500,
        tunnel_key: [0; 32],
        telemetry_interval_ms: 500,
    });
    conn.write_all(&join.encode_frame(hdr.correlation_id).unwrap())
        .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn in_process_null_worker_leaves_signals_uncaught() {
    use rvisor_bench::{NullWorkerConfig, run_null_worker};
    use signal_hook::consts::{SIGINT, SIGTERM};

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = NullWorkerConfig {
        control_plane: cp.local_addr().unwrap().to_string(),
        ..NullWorkerConfig::default()
    };
    let peer = thread::spawn(move || {
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        join_worker(&mut conn);
    });
    run_null_worker(config).unwrap();
    peer.join().unwrap();

    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let caught = status
        .lines()
        .find_map(|line| line.strip_prefix("SigCgt:"))
        .unwrap();
    let mask = u64::from_str_radix(caught.trim(), 16).unwrap();
    assert_eq!(
        mask & ((1 << (SIGTERM - 1)) | (1 << (SIGINT - 1))),
        0,
        "SigCgt:{caught}"
    );
}

#[cfg(unix)]
#[test]
fn null_worker_sigterm_prints_step_totals() {
    use rustix::process::{Pid, Signal, kill_process};

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut worker = ChildGuard::spawn(Command::new(env!("CARGO_BIN_EXE_rvisor-bench")).args([
        "null-worker",
        "--control-plane",
        &cp.local_addr().unwrap().to_string(),
    ]));
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    join_worker(&mut conn);
    let drain = WorkerMessage::DrainRequest(DrainRequest {
        lease_term: LeaseTerm(5),
        deadline_ms: 0,
    });
    conn.write_all(&drain.encode_frame(2).unwrap()).unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::DrainResponse(_)
    ));

    let child = worker.0.as_mut().unwrap();
    let mut pipe = child.stderr.take().unwrap();
    kill_process(Pid::from_child(child), Signal::TERM).unwrap();
    assert!(worker.wait_exit(Duration::from_millis(500)).success());
    let mut stderr = String::new();
    pipe.read_to_string(&mut stderr).unwrap();
    assert!(
        stderr.contains(" exit path=sigterm active_jobs=0 error=- sent_frames=1\n"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            " refusals SelfFenced=0 LeaseTerm=0 LeaseExpired=0 LeaderTerm=0 PlacementEpoch=0\n"
        ),
        "{stderr}"
    );
    assert!(stderr.contains(" diagnostics renewal_wrong_worker=0 renewal_self_fenced=0 renewal_unknown_correlation=0 renewal_refused=0 renewal_stale_term=0 renewal_invalid_window=0 dropped_lines=0\n"), "{stderr}");
    assert!(stderr.contains(" frames renewals=0 admits=0 readies=0 exits_first=0 exits_resent=0 other=1 exit_acks=0\n"), "{stderr}");
}

#[test]
fn null_worker_fencing_capacity_tombstone_and_exit_retry_over_tcp() {
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let nw = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-bench"))
            .arg("null-worker")
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--identity")
            .arg("nw-spot-test")
            .arg("--capacity")
            .arg("2")
            .arg("--cpu-millis")
            .arg("1000")
            .arg("--memory-mib")
            .arg("256")
            .arg("--reclaimable")
            .arg("--reclaim-notice-ms")
            .arg("120000")
            .arg("--exit-retry-ms")
            .arg("40"),
    );

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr, msg) = read_frame(&mut conn);
    match msg {
        WorkerMessage::JoinRequest(req) => {
            assert_eq!(req.identity, "nw-spot-test");
            assert_ne!(req.listen_addr, "127.0.0.1:0");
            assert!(req.probe.reclaimable);
            assert_eq!(req.probe.reclaim_notice_ms, 120_000);
            assert_eq!(req.probe.total_cpu_millis, 1000);
            assert_eq!(req.probe.total_memory_mib, 256);
        }
        other => panic!("expected JoinRequest, got {other:?}"),
    }

    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        worker_id: 42,
        lease_term: LeaseTerm(5),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [7; 32],
        telemetry_interval_ms: 500,
    });
    conn.write_all(&join_resp.encode_frame(hdr.correlation_id).unwrap())
        .unwrap();

    // 1. Stale LeaseTerm -> StaleLeaseTerm (must NOT advance leader term).
    let stale_lease = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(100),
        lease_term: LeaseTerm(4),
        items: vec![make_item(1, 1, 1, 500, 128)],
    });
    conn.write_all(&stale_lease.encode_frame(10).unwrap())
        .unwrap();
    let (_, r) = read_frame(&mut conn);
    assert!(matches!(
        r,
        WorkerMessage::SpawnAdmitReply(x)
            if x.decision == AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
    ));

    // 2. Valid spawn at LeaderTerm(10), 600m CPU / 128 MiB.
    let ok_spawn = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(10),
        lease_term: LeaseTerm(5),
        items: vec![make_item(1, 1, 1, 600, 128)],
    });
    conn.write_all(&ok_spawn.encode_frame(11).unwrap()).unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::SpawnAdmitReply(x) if x.decision == AdmitDecision::Admitted
    ));
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::SpawnReadyEvent(x) if matches!(x.outcome, ReadyOutcome::Ready { .. })
    ));

    // 3. Stale LeaderTerm(9) -> StaleLeaderTerm.
    let stale_leader = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(9),
        lease_term: LeaseTerm(5),
        items: vec![make_item(2, 2, 1, 100, 32)],
    });
    conn.write_all(&stale_leader.encode_frame(12).unwrap())
        .unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::SpawnAdmitReply(x)
            if x.decision == AdmitDecision::Refused(RefusalReason::StaleLeaderTerm)
    ));

    // 4. Duplicate (request_id, attempt) is idempotent and does not double-count capacity.
    conn.write_all(&ok_spawn.encode_frame(13).unwrap()).unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::SpawnAdmitReply(x) if x.decision == AdmitDecision::Admitted
    ));
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::SpawnReadyEvent(x) if x.job_id == JobId::new(0, 1)
    ));

    // 5. Over CPU budget (600 + 500 > 1000) -> NoCapacity.
    let over_cpu = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(10),
        lease_term: LeaseTerm(5),
        items: vec![make_item(2, 2, 1, 500, 64)],
    });
    conn.write_all(&over_cpu.encode_frame(14).unwrap()).unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::SpawnAdmitReply(x)
            if x.decision == AdmitDecision::Refused(RefusalReason::NoCapacity)
    ));

    // 6. Cancel live sandbox -> Running; cancel unknown -> Cancelled + tombstone.
    let cancel_live = WorkerMessage::CancelRequest(CancelRequest {
        leader_term: LeaderTerm(10),
        lease_term: LeaseTerm(5),
        request_id: [1; 16],
        attempt: Attempt(1),
        deadline_unix_ms: 4_000_000_000_000,
    });
    conn.write_all(&cancel_live.encode_frame(15).unwrap())
        .unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::CancelResponse(x) if x.status == CancelStatus::Running
    ));

    let cancel_unknown = WorkerMessage::CancelRequest(CancelRequest {
        leader_term: LeaderTerm(10),
        lease_term: LeaseTerm(5),
        request_id: [9; 16],
        attempt: Attempt(1),
        deadline_unix_ms: 4_000_000_000_000,
    });
    conn.write_all(&cancel_unknown.encode_frame(16).unwrap())
        .unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::CancelResponse(x) if x.status == CancelStatus::Cancelled
    ));

    // Spawn of tombstoned (request_id, attempt) -> Tombstoned.
    let tombstoned_spawn = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(10),
        lease_term: LeaseTerm(5),
        items: vec![make_item(9, 9, 1, 100, 32)],
    });
    conn.write_all(&tombstoned_spawn.encode_frame(17).unwrap())
        .unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::SpawnAdmitReply(x)
            if x.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
    ));

    // 7. Terminate with stale PlacementEpoch -> StaleTerm.
    let stale_term_req = WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LeaderTerm(10),
        lease_term: LeaseTerm(5),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(99),
        grace_ms: 500,
    });
    conn.write_all(&stale_term_req.encode_frame(18).unwrap())
        .unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::TerminateResponse(x) if x.status == TerminateStatus::StaleTerm
    ));

    // 8. Valid Terminate -> Delivered + initial ExitReport + retry ExitReport until ExitAck!
    let term_req = WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LeaderTerm(10),
        lease_term: LeaseTerm(5),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        grace_ms: 500,
    });
    conn.write_all(&term_req.encode_frame(19).unwrap()).unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::TerminateResponse(x) if x.status == TerminateStatus::Delivered
    ));
    // Initial ExitReport.
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::ExitReport(x) if x.record.job_id == JobId::new(0, 1)
    ));
    // Retried ExitReport (fires after ~40ms without ExitAck).
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::ExitReport(x) if x.record.job_id == JobId::new(0, 1)
    ));

    // Acknowledge ExitReport -> DrainResponse must report pending_exits == 0.
    let ack = WorkerMessage::ExitAck {
        job_id: JobId::new(0, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
    };
    conn.write_all(&ack.encode_frame(20).unwrap()).unwrap();

    // Verify stale LeaseTerm DrainRequest is rejected (accepted == false).
    let stale_drain = WorkerMessage::DrainRequest(DrainRequest {
        lease_term: LeaseTerm(4),
        deadline_ms: 10_000,
    });
    conn.write_all(&stale_drain.encode_frame(21).unwrap())
        .unwrap();
    loop {
        match read_frame(&mut conn).1 {
            WorkerMessage::ExitReport(_) => {
                // One in-flight retry could race before ExitAck was processed.
                continue;
            }
            WorkerMessage::DrainResponse(r) => {
                assert!(!r.accepted);
                break;
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    // Valid DrainRequest -> accepted == true, pending_exits == 0.
    let valid_drain = WorkerMessage::DrainRequest(DrainRequest {
        lease_term: LeaseTerm(5),
        deadline_ms: 10_000,
    });
    conn.write_all(&valid_drain.encode_frame(22).unwrap())
        .unwrap();
    assert!(matches!(
        read_frame(&mut conn).1,
        WorkerMessage::DrainResponse(r)
            if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
    ));

    // Close connection -> null-worker exits cleanly with exit status 0.
    drop(conn);
    let status = nw.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "null-worker exited with {status}");
}

#[test]
fn null_worker_async_startup_delay_does_not_block_batch_admission() {
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let nw = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-bench"))
            .arg("null-worker")
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--startup-delay-ms")
            .arg("80"),
    );

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr, _) = read_frame(&mut conn);
    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        worker_id: 1,
        lease_term: LeaseTerm(1),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0; 32],
        telemetry_interval_ms: 500,
    });
    conn.write_all(&join_resp.encode_frame(hdr.correlation_id).unwrap())
        .unwrap();

    let batch = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![
            make_item(1, 1, 1, 100, 64),
            make_item(2, 2, 1, 100, 64),
            make_item(3, 3, 1, 100, 64),
        ],
    });
    let t0 = Instant::now();
    conn.write_all(&batch.encode_frame(2).unwrap()).unwrap();

    // All 3 SpawnAdmitReply frames arrive immediately before the 80ms startup delay.
    for expected_seq in 1..=3 {
        let (_, msg) = read_frame(&mut conn);
        assert!(matches!(
            msg,
            WorkerMessage::SpawnAdmitReply(r)
                if r.job_id == JobId::new(0, expected_seq)
                    && r.decision == AdmitDecision::Admitted
        ));
    }
    let admit_elapsed = t0.elapsed();
    assert!(
        admit_elapsed < Duration::from_millis(60),
        "admit replies were head-of-line blocked by startup delay: {admit_elapsed:?}"
    );

    // All 3 SpawnReadyEvent frames arrive asynchronously after ~80ms (overlapped, not 240ms!).
    let mut ready_ids = HashSet::new();
    for _ in 0..3 {
        let (_, msg) = read_frame(&mut conn);
        match msg {
            WorkerMessage::SpawnReadyEvent(r) => {
                assert!(matches!(r.outcome, ReadyOutcome::Ready { .. }));
                ready_ids.insert(r.job_id);
            }
            other => panic!("expected SpawnReadyEvent, got {other:?}"),
        }
    }
    let total_elapsed = t0.elapsed();
    assert_eq!(ready_ids.len(), 3);
    assert!(
        total_elapsed >= Duration::from_millis(70),
        "ready fired too early: {total_elapsed:?}"
    );
    assert!(
        total_elapsed < Duration::from_millis(220),
        "startup delays serialized instead of overlapping: {total_elapsed:?}"
    );

    drop(conn);
    assert!(nw.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn loadgen_cli_detects_broken_server_duplicates_and_losses() {
    // Server 1: returns two different job_ids for the same request_id (broken idempotency).
    let broken_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let broken_addr = broken_listener.local_addr().unwrap();
    let srv1 = thread::spawn(move || {
        let mut seq = 0u64;
        for stream in broken_listener.incoming().take(16) {
            let Ok(mut s) = stream else { break };
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            seq += 1;
            let body = format!("job_id=0:{seq}\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let out1 = Command::new(env!("CARGO_BIN_EXE_rvisor-bench"))
        .arg("loadgen")
        .arg("--target")
        .arg(format!("http://{broken_addr}"))
        .arg("--requests")
        .arg("8")
        .arg("--concurrency")
        .arg("2")
        .arg("--retries")
        .arg("8")
        .arg("--json")
        .output()
        .expect("run loadgen against broken server");
    let _ = srv1.join();
    assert!(out1.status.success());
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        stdout1.contains("\"duplicates\":8"),
        "expected 8 duplicates: {stdout1}"
    );
    assert!(
        stdout1.contains("\"retries_matched\":0"),
        "expected 0 matched retries: {stdout1}"
    );
    assert!(
        stdout1.contains("\"losses\":0"),
        "expected 0 losses: {stdout1}"
    );

    // Server 2: returns the SAME job_id for distinct request_ids AND 500 on every 4th request.
    let colliding_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let colliding_addr = colliding_listener.local_addr().unwrap();
    let srv2 = thread::spawn(move || {
        for (i, stream) in colliding_listener.incoming().take(8).enumerate() {
            let Ok(mut s) = stream else { break };
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let resp = if i % 4 == 3 {
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\nConnection: close\r\n\r\nerror".to_owned()
            } else {
                let body = "job_id=job-0000000000000001\n";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let out2 = Command::new(env!("CARGO_BIN_EXE_rvisor-bench"))
        .arg("loadgen")
        .arg("--target")
        .arg(format!("http://{colliding_addr}"))
        .arg("--requests")
        .arg("8")
        .arg("--concurrency")
        .arg("1")
        .arg("--json")
        .output()
        .expect("run loadgen against colliding/failing server");
    let _ = srv2.join();
    assert!(out2.status.success());
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    // 6 successes all got "0:1" -> 5 cross-request duplicates; 2 HTTP 500s -> 2 losses.
    assert!(
        stdout2.contains("\"duplicates\":5"),
        "expected 5 cross-request duplicates: {stdout2}"
    );
    assert!(
        stdout2.contains("\"losses\":2"),
        "expected 2 losses: {stdout2}"
    );
}

#[test]
fn loadgen_cli_idempotent_server_with_retries_terminate_and_spot_tier() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    #[derive(Default)]
    struct MockApiState {
        next_seq: u64,
        by_req_id: HashMap<String, String>,
        terminated: HashSet<String>,
    }

    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(MockApiState::default()));
    let saw_spot_tier = Arc::new(AtomicU64::new(0));

    let srv = {
        let stop = Arc::clone(&stop);
        let state = Arc::clone(&state);
        let saw_spot_tier = Arc::clone(&saw_spot_tier);
        thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_nodelay(true);
                        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                        let state = Arc::clone(&state);
                        let saw_spot_tier = Arc::clone(&saw_spot_tier);
                        conns.push(thread::spawn(move || {
                            let mut buf = [0u8; 4096];
                            while let Ok(n) = s.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                let text = String::from_utf8_lossy(&buf[..n]);
                                let first_line = text.lines().next().unwrap_or("");
                                let resp = if first_line.starts_with("POST /v1/sandboxes ") {
                                    if text.contains("tier=spot") {
                                        saw_spot_tier.fetch_add(1, Ordering::Relaxed);
                                    }
                                    let req_id = text
                                        .lines()
                                        .find_map(|l| l.strip_prefix("request_id="))
                                        .unwrap_or("")
                                        .trim()
                                        .to_owned();
                                    let sid = {
                                        let mut g = state.lock().unwrap();
                                        if let Some(existing) = g.by_req_id.get(&req_id) {
                                            existing.clone()
                                        } else {
                                            g.next_seq += 1;
                                            let sid = format!("0:{}", g.next_seq);
                                            g.by_req_id.insert(req_id, sid.clone());
                                            sid
                                        }
                                    };
                                    let body = format!("job_id={sid}\n");
                                    format!(
                                        "HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                                        body.len()
                                    )
                                } else if first_line.starts_with("POST /v1/sandboxes/")
                                    && first_line.contains("/terminate ")
                                {
                                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                                    let sid = path
                                        .trim_start_matches("/v1/sandboxes/")
                                        .trim_end_matches("/terminate")
                                        .to_owned();
                                    let mut g = state.lock().unwrap();
                                    g.terminated.insert(sid);
                                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: keep-alive\r\n\r\nok\n"
                                        .to_owned()
                                } else {
                                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        .to_owned()
                                };
                                if s.write_all(resp.as_bytes()).is_err() {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for h in conns {
                let _ = h.join();
            }
        })
    };

    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-bench"))
        .arg("loadgen")
        .arg("--target")
        .arg(format!("http://{addr}"))
        .arg("--requests")
        .arg("24")
        .arg("--concurrency")
        .arg("4")
        .arg("--retries")
        .arg("12")
        .arg("--terminate")
        .arg("--tier")
        .arg("spot")
        .arg("--json")
        .output()
        .expect("run loadgen with retries and terminate");

    stop.store(true, Ordering::Release);
    let _ = srv.join();

    assert!(
        output.status.success(),
        "loadgen failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"requests\":24"), "{stdout}");
    assert!(stdout.contains("\"retries_sent\":12"), "{stdout}");
    assert!(stdout.contains("\"retries_matched\":12"), "{stdout}");
    assert!(stdout.contains("\"terminates_sent\":24"), "{stdout}");
    assert!(stdout.contains("\"terminates_ok\":24"), "{stdout}");
    assert!(stdout.contains("\"terminate_errors\":0"), "{stdout}");
    assert!(stdout.contains("\"duplicates\":0"), "{stdout}");
    assert!(stdout.contains("\"losses\":0"), "{stdout}");
    assert!(stdout.contains("\"tier\":\"spot\""), "{stdout}");
    assert_eq!(saw_spot_tier.load(Ordering::Relaxed), 36);

    let g = state.lock().unwrap();
    assert_eq!(g.by_req_id.len(), 24, "24 distinct request_ids");
    assert_eq!(g.terminated.len(), 24, "24 distinct sandboxes terminated");
}

#[test]
fn list_subcommand_reports_implemented_n5_commands() {
    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-bench"))
        .arg("list")
        .output()
        .expect("run rvisor-bench list");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("null-worker"), "{stdout}");
    assert!(stdout.contains("loadgen"), "{stdout}");
    assert!(
        !stdout.contains("unimplemented"),
        "list still says unimplemented: {stdout}"
    );
}

#[test]
fn loadgen_tier_parse_is_case_insensitive_and_rejects_general() {
    use rvisor_bench::LoadgenTier;

    assert_eq!(LoadgenTier::parse("on-demand"), Ok(LoadgenTier::OnDemand));
    assert_eq!(LoadgenTier::parse("ON-DEMAND"), Ok(LoadgenTier::OnDemand));
    assert_eq!(
        LoadgenTier::parse("  On-Demand "),
        Ok(LoadgenTier::OnDemand)
    );
    assert_eq!(LoadgenTier::parse("spot"), Ok(LoadgenTier::Spot));
    assert_eq!(LoadgenTier::parse("SPOT"), Ok(LoadgenTier::Spot));
    assert_eq!(LoadgenTier::parse(" Spot "), Ok(LoadgenTier::Spot));
    assert!(LoadgenTier::parse("general").is_err());
    assert!(LoadgenTier::parse("GENERAL").is_err());
}

#[test]
fn null_worker_handles_direct_terminate_on_listen_port() {
    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    let cp_addr = cp_listener.local_addr().unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-bench"));
    cmd.args([
        "null-worker",
        "--control-plane",
        &cp_addr.to_string(),
        "--listen",
        "127.0.0.1:0",
        "--capacity",
        "8",
        "--identity",
        "direct-term-worker",
    ]);
    let guard = ChildGuard::spawn(&mut cmd);

    let mut cp_stream = accept_with_timeout(&cp_listener, Duration::from_secs(5));

    // 1. Handshake and extract advertised direct `--listen` address.
    let (hdr, msg) = read_frame(&mut cp_stream);
    let listen_addr = match msg {
        WorkerMessage::JoinRequest(req) => req.listen_addr,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        worker_id: 77,
        lease_term: LeaseTerm(1),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0x22; 32],
        telemetry_interval_ms: 1_000,
    });
    cp_stream
        .write_all(&join_resp.encode_frame(hdr.correlation_id).unwrap())
        .unwrap();

    // 2. Spawn one sandbox over the control-plane stream and wait for admit + ready.
    let job_id = JobId::new(0, 42);
    let spawn_msg = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [0x33; 16],
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::ColdBoot {
                spec: BlobId::from_bytes([0x44; 33]),
            },
            mode: SpawnMode::Resume,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 0,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
        }],
    });
    cp_stream
        .write_all(&spawn_msg.encode_frame(10).unwrap())
        .unwrap();
    let (_, admit) = read_frame(&mut cp_stream);
    assert!(matches!(admit, WorkerMessage::SpawnAdmitReply(_)));
    let (_, ready) = read_frame(&mut cp_stream);
    assert!(matches!(ready, WorkerMessage::SpawnReadyEvent(_)));

    // 3. Connect DIRECTLY to the worker's advertised `--listen` address (simulating
    //    `rvisor-infra-api` direct terminate routing) and send `TerminateRequest`.
    let mut direct = TcpStream::connect(&listen_addr).expect("connect worker --listen");
    direct.set_nodelay(true).unwrap();
    direct
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    direct
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let term_req = WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id,
        epoch: PlacementEpoch(1),
        grace_ms: 5_000,
    });
    direct
        .write_all(&term_req.encode_frame(999).unwrap())
        .unwrap();
    let (resp_hdr, resp_msg) = read_frame(&mut direct);
    assert_eq!(resp_hdr.correlation_id, 999);
    assert!(
        matches!(
            resp_msg,
            WorkerMessage::TerminateResponse(r)
                if r.job_id == job_id && r.status == TerminateStatus::Delivered
        ),
        "expected TerminateResponse::Delivered on direct socket, got {resp_msg:?}"
    );
    drop(direct);

    // 4. Verify the resulting `ExitReport` arrives on the control-plane stream.
    let (_, exit_msg) = read_frame(&mut cp_stream);
    match exit_msg {
        WorkerMessage::ExitReport(report) => {
            assert_eq!(report.record.job_id, job_id);
            let ack = WorkerMessage::ExitAck {
                job_id,
                attempt: report.record.attempt,
                epoch: report.record.epoch,
            };
            cp_stream
                .write_all(&ack.encode_frame(1000).unwrap())
                .unwrap();
        }
        other => panic!("expected ExitReport on control-plane stream, got {other:?}"),
    }

    // 5. Keep an idle direct peer open when closing control plane; verify null-worker
    //    shuts down all tracked peer threads promptly and exits 0 (no 5s timeout stall).
    let _idle_direct = TcpStream::connect(&listen_addr).expect("connect idle direct peer");
    thread::sleep(Duration::from_millis(30));
    drop(cp_stream);
    let exit_status = guard.wait_exit(Duration::from_secs(2));
    assert!(
        exit_status.success(),
        "expected clean exit 0 on cp disconnect with open direct peer, got {exit_status}"
    );
}
