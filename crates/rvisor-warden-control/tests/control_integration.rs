#![forbid(unsafe_code)]

//! Integration tests for `rvisor-warden-control` over real Unix domain sockets
//! and temporary filesystem directories.

use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, HashAlgorithm, JobId, LifecycleEvent, PROTOCOL_VERSION,
    PlacementEpoch, RECORD_VERSION,
};
use rvisor_warden_control::{
    ControlCommand, ControlError, DEFAULT_MAX_FRAME_PAYLOAD_LEN, ExitJournal, ExitReason,
    ExitRecord, FrameError, FrameHeader, LeaseFence, RuntimeControlMessage, RuntimeStartColdBoot,
    RuntimeStatus, RuntimeTerminate, WardenControlConfig, WardenControlServer, error_codes,
    read_frame, write_frame,
};

struct TempDir(tempfile::TempDir);

impl TempDir {
    fn new(prefix: &str) -> Self {
        Self(
            tempfile::Builder::new()
                .prefix(&format!("{prefix}-"))
                .tempdir()
                .expect("create temp dir"),
        )
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

fn connect_client(sock: &Path) -> UnixStream {
    let stream = UnixStream::connect(sock).expect("connect to warden control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .expect("set write timeout");
    stream
}

fn sample_start(lease_deadline_ms: u64) -> RuntimeStartColdBoot {
    RuntimeStartColdBoot {
        job_id: JobId::new(1, 7),
        worker_id: 42,
        attempt: Attempt(1),
        epoch: PlacementEpoch(3),
        spec_blob: BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0x11; 32],
        ),
        lease_deadline_ms,
    }
}

fn sample_exit(exit_code: i32, reason: ExitReason) -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(1, 7),
        reason,
        worker_id: 42,
        epoch: PlacementEpoch(3),
        attempt: Attempt(1),
        exit_code,
        exited_at_unix_ms: 1_800_000_000_123,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

fn recv_msg(stream: &mut UnixStream) -> (u64, RuntimeControlMessage) {
    let (hdr, msg) = read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
        .expect("read frame from server")
        .expect("expected frame, got EOF");
    (hdr.correlation_id, msg)
}

#[test]
fn exec_result_is_private_to_the_requesting_connection_and_correlation() {
    use rvisor_protocol::{PROTOCOL_VERSION, RuntimeExec, RuntimeExecResult};
    let tmp = TempDir::new("rvisor-exec");
    let sock = tmp.path().join("control");
    let server = WardenControlServer::bind(&sock).unwrap();
    let mut observer = connect_client(&sock);
    let start = sample_start(30_000);
    write_frame(
        &mut observer,
        1,
        &RuntimeControlMessage::StartColdBoot(start),
    )
    .unwrap();
    assert_eq!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::StartColdBoot(start))
    );
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut observer), (1, RuntimeControlMessage::Ready));

    let mut client = connect_client(&sock);
    write_frame(
        &mut client,
        70,
        &RuntimeControlMessage::Hello {
            min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    assert_eq!(
        recv_msg(&mut client),
        (
            70,
            RuntimeControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
        )
    );

    let request = RuntimeExec {
        argv: vec!["/bin/true".into()],
        env: vec![],
        workdir: None,
        timeout_ms: rvisor_protocol::DEFAULT_EXEC_TIMEOUT_MS,
    };
    client
        .write_all(
            &RuntimeControlMessage::Exec(request.clone())
                .encode_frame_with_version(PROTOCOL_VERSION, 71)
                .unwrap(),
        )
        .unwrap();
    let Some(ControlCommand::Exec {
        request: received,
        client_id,
        correlation_id,
        ..
    }) = server.recv_command_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!("expected exec command");
    };
    assert_eq!(request, received);
    assert_eq!(correlation_id, 71);
    let result = RuntimeExecResult::Exited {
        exit_code: 0,
        stdout: b"private".to_vec(),
        stderr: vec![],
    };
    server
        .handle()
        .notify_exec_result(client_id, correlation_id, result.clone())
        .unwrap();
    assert_eq!(
        recv_msg(&mut client),
        (71, RuntimeControlMessage::ExecResult(result))
    );
    write_frame(&mut observer, 72, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut observer),
        (72, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
}

fn start_running(server: &WardenControlServer) -> UnixStream {
    let mut client = connect_client(server.socket_path());
    let start = sample_start(30_000);
    write_frame(&mut client, 1, &RuntimeControlMessage::StartColdBoot(start)).unwrap();
    assert_eq!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::StartColdBoot(start))
    );
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut client), (1, RuntimeControlMessage::Ready));
    client
}

fn exec_message() -> RuntimeControlMessage {
    RuntimeControlMessage::Exec(rvisor_protocol::RuntimeExec {
        argv: vec!["/bin/true".into()],
        env: vec![],
        workdir: None,
        timeout_ms: 1000,
    })
}

fn snapshot_message() -> RuntimeControlMessage {
    RuntimeControlMessage::Snapshot(rvisor_protocol::RuntimeSnapshot {
        epoch: PlacementEpoch(3),
        mode: rvisor_protocol::SnapshotMode::Stop,
        parts: rvisor_protocol::SnapshotParts::FS_AND_MEMORY,
    })
}

fn expect_running(client: &mut UnixStream) {
    write_frame(client, 99, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(client),
        (99, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
}

fn expect_error(client: &mut UnixStream, corr_id: u64, expected: i32) {
    let (id, msg) = recv_msg(client);
    assert_eq!(id, corr_id);
    assert!(
        matches!(msg, RuntimeControlMessage::Error { code, .. } if code == expected),
        "{msg:?}"
    );
}

#[test]
fn admission_exec_timestamp_precedes_receive() {
    let tmp = TempDir::new("rvisor-exec-time");
    let server = WardenControlServer::bind(tmp.path().join("control")).unwrap();
    let mut client = start_running(&server);
    let before_send = Instant::now();
    write_frame(&mut client, 2, &exec_message()).unwrap();
    expect_running(&mut client);
    let before_receive = Instant::now();
    let Some(ControlCommand::Exec { admitted_at, .. }) = server.try_recv_command().unwrap() else {
        panic!("expected queued exec");
    };
    assert!((before_send..=before_receive).contains(&admitted_at));
}

#[test]
fn admission_close_preserves_queued_work_and_lifecycle() {
    let tmp = TempDir::new("rvisor-close-admission");
    let server = WardenControlServer::bind(tmp.path().join("control")).unwrap();
    server.close_admission();
    let mut client = start_running(&server);
    write_frame(&mut client, 2, &exec_message()).unwrap();
    expect_running(&mut client);
    server.handle().close_admission();
    server.close_admission();
    for (id, msg) in [(3, exec_message()), (4, snapshot_message())] {
        write_frame(&mut client, id, &msg).unwrap();
        expect_error(&mut client, id, error_codes::INVALID_STATE);
    }
    assert!(matches!(
        server.try_recv_command().unwrap(),
        Some(ControlCommand::Exec {
            correlation_id: 2,
            ..
        })
    ));
    assert_eq!(server.try_recv_command().unwrap(), None);
    assert_eq!(server.status(), RuntimeStatus::Running);
    assert_eq!(server.exit_record(), None);
    expect_running(&mut client);
    let term = RuntimeTerminate { grace_ms: 1 };
    write_frame(&mut client, 5, &RuntimeControlMessage::Terminate(term)).unwrap();
    assert_eq!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::Terminate(term))
    );
    let exit = sample_exit(0, ExitReason::Exited);
    server.notify_exited(exit).unwrap();
    assert_eq!(
        recv_msg(&mut client),
        (5, RuntimeControlMessage::Exited(exit))
    );
    server.close_admission();
    assert_eq!(server.exit_record(), Some(exit));
}

#[test]
fn admission_limit_is_shared_and_released_on_receive() {
    let tmp = TempDir::new("rvisor-admission-limit");
    let server = WardenControlServer::bind_with_config(
        tmp.path().join("control"),
        WardenControlConfig {
            max_pending_commands: 2,
            ..WardenControlConfig::default()
        },
    )
    .unwrap();
    let mut client = start_running(&server);
    let mut peer = connect_client(server.socket_path());
    write_frame(&mut client, 2, &exec_message()).unwrap();
    write_frame(&mut client, 3, &exec_message()).unwrap();
    expect_running(&mut client);
    write_frame(&mut peer, 4, &exec_message()).unwrap();
    expect_error(&mut peer, 4, error_codes::COMMAND_QUEUE_FULL);
    let term = RuntimeTerminate { grace_ms: 0 };
    write_frame(&mut peer, 5, &RuntimeControlMessage::Terminate(term)).unwrap();
    expect_running(&mut peer);

    assert!(matches!(
        server.recv_command().unwrap(),
        ControlCommand::Exec {
            correlation_id: 2,
            ..
        }
    ));
    write_frame(&mut client, 6, &exec_message()).unwrap();
    expect_running(&mut client);
    write_frame(&mut peer, 7, &snapshot_message()).unwrap();
    expect_error(&mut peer, 7, error_codes::COMMAND_QUEUE_FULL);

    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::Exec {
            correlation_id: 3,
            ..
        })
    ));
    assert_eq!(
        server.try_recv_command().unwrap(),
        Some(ControlCommand::Terminate(term))
    );
    write_frame(&mut peer, 8, &snapshot_message()).unwrap();
    write_frame(&mut peer, 9, &exec_message()).unwrap();
    expect_error(&mut peer, 9, error_codes::COMMAND_QUEUE_FULL);
    assert!(matches!(
        server.try_recv_command().unwrap(),
        Some(ControlCommand::Exec {
            correlation_id: 6,
            ..
        })
    ));
    assert!(matches!(
        server.try_recv_command().unwrap(),
        Some(ControlCommand::Snapshot {
            correlation_id: 8,
            ..
        })
    ));
    write_frame(&mut client, 10, &exec_message()).unwrap();
    write_frame(&mut client, 11, &exec_message()).unwrap();
    expect_running(&mut client);
    server.shutdown();
    assert!(matches!(
        server.try_recv_command().unwrap(),
        Some(ControlCommand::Exec {
            correlation_id: 10,
            ..
        })
    ));
}

#[test]
fn command_waker_fires_on_queued_commands_and_shutdown() {
    use std::sync::atomic::AtomicUsize;

    let tmp = TempDir::new("rvisor-cmd-waker");
    let server = WardenControlServer::bind(tmp.path().join("control")).unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let w = Arc::clone(&wakes);
    server.set_command_waker(Some(Arc::new(move || {
        w.fetch_add(1, Ordering::AcqRel);
    })));
    let mut client = start_running(&server);
    assert!(wakes.load(Ordering::Acquire) >= 1, "start must wake");

    let before = wakes.load(Ordering::Acquire);
    write_frame(&mut client, 2, &exec_message()).unwrap();
    expect_running(&mut client);
    assert!(
        wakes.load(Ordering::Acquire) > before,
        "admitted Exec must wake"
    );
    assert!(matches!(
        server.try_recv_command().unwrap(),
        Some(ControlCommand::Exec {
            correlation_id: 2,
            ..
        })
    ));

    let before_resize = wakes.load(Ordering::Acquire);
    write_frame(
        &mut client,
        3,
        &RuntimeControlMessage::ConsoleResize { rows: 24, cols: 80 },
    )
    .unwrap();
    expect_running(&mut client);
    assert!(
        wakes.load(Ordering::Acquire) > before_resize,
        "ConsoleResize must wake"
    );
    assert_eq!(
        server.try_recv_command().unwrap(),
        Some(ControlCommand::ConsoleResize { rows: 24, cols: 80 })
    );

    let before_shutdown = wakes.load(Ordering::Acquire);
    server.shutdown();
    assert!(
        wakes.load(Ordering::Acquire) > before_shutdown,
        "shutdown must wake"
    );
}

#[test]
fn terminate_requested_in_idle_starting_and_running() {
    for (start, ready) in [(false, false), (true, false), (true, true)] {
        let tmp = TempDir::new("rvisor-terminate-requested");
        let sock = tmp.path().join("control");
        let server = WardenControlServer::bind(&sock).unwrap();
        let handle = server.handle();
        let mut client = connect_client(&sock);
        if start {
            let req = sample_start(30_000);
            write_frame(&mut client, 1, &RuntimeControlMessage::StartColdBoot(req)).unwrap();
            assert_eq!(
                server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
                Some(ControlCommand::StartColdBoot(req))
            );
        }
        if ready {
            server.notify_ready().unwrap();
            assert_eq!(recv_msg(&mut client), (1, RuntimeControlMessage::Ready));
        }
        assert!(!handle.terminate_requested());
        assert!(!server.terminate_requested());
        let term = RuntimeTerminate { grace_ms: 0 };
        write_frame(&mut client, 0, &RuntimeControlMessage::Terminate(term)).unwrap();
        assert_eq!(
            server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
            Some(ControlCommand::Terminate(term))
        );
        if start && !ready {
            server.notify_start_failed(-1, "cancelled").unwrap();
        }
        assert!(handle.terminate_requested());
        assert!(server.terminate_requested());
    }
}

#[test]
fn cold_boot_handshake_status_terminate_exited_and_journal() {
    let tmp = TempDir::new("rvisor-wc-handshake");
    let sock_path = tmp.path().join("warden.sock");
    let journal_path = tmp.path().join("exit.journal");

    let server = WardenControlServer::bind(&sock_path).expect("bind control server");
    assert!(sock_path.exists());
    assert_eq!(server.socket_path(), sock_path.as_path());
    assert_eq!(server.status(), RuntimeStatus::Idle);
    assert_eq!(server.exit_record(), None);
    assert_eq!(server.lease_fence(), None);

    let mut conn = connect_client(&sock_path);

    // 1. QueryStatus before boot -> Idle.
    write_frame(&mut conn, 10, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut conn),
        (10, RuntimeControlMessage::Status(RuntimeStatus::Idle))
    );

    // 2. StartColdBoot -> Ready (preserving correlation_id = 11).
    let start = sample_start(30_000);
    write_frame(&mut conn, 11, &RuntimeControlMessage::StartColdBoot(start)).unwrap();

    let cmd = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .expect("expected StartColdBoot command");
    assert_eq!(cmd, ControlCommand::StartColdBoot(start));

    let fence = server.lease_fence().expect("lease fence recorded on start");
    assert_eq!(fence.duration(), Duration::from_secs(30));
    assert!(!fence.is_expired());
    assert!(fence.remaining() > Duration::from_secs(20));

    // Also verify standalone LeaseFence helper from StartColdBoot.
    let standalone = LeaseFence::from_start(&start);
    assert_eq!(standalone.duration(), Duration::from_secs(30));
    assert!(!standalone.is_expired());

    server.notify_ready().unwrap();
    assert_eq!(server.status(), RuntimeStatus::Running);
    assert_eq!(recv_msg(&mut conn), (11, RuntimeControlMessage::Ready));

    // 3. QueryStatus while running -> Running (preserving correlation_id = 12).
    write_frame(&mut conn, 12, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut conn),
        (12, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );

    // 4. Terminate -> Exited (preserving correlation_id = 13) + atomic exit journal.
    write_frame(
        &mut conn,
        13,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 5_000 }),
    )
    .unwrap();
    let term_cmd = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .expect("expected Terminate command");
    assert_eq!(
        term_cmd,
        ControlCommand::Terminate(RuntimeTerminate { grace_ms: 5_000 })
    );

    let exit_rec = sample_exit(0, ExitReason::Exited);
    let journal = ExitJournal::new(&journal_path);
    journal.write(&exit_rec).unwrap();
    server.notify_exited(exit_rec).unwrap();

    assert_eq!(server.status(), RuntimeStatus::Exited);
    assert_eq!(server.exit_record(), Some(exit_rec));
    assert_eq!(
        recv_msg(&mut conn),
        (13, RuntimeControlMessage::Exited(exit_rec))
    );

    // Verify atomic journal contents and zero leftover temp files.
    assert_eq!(journal.read().unwrap(), exit_rec);
    drop(conn);
    drop(server);

    assert!(!sock_path.exists(), "socket file must be removed on drop");
    let remaining: Vec<OsString> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(remaining, vec![OsString::from("exit.journal")]);
}

#[test]
fn worker_disconnect_and_reconnect_while_running_and_after_exit() {
    let tmp = TempDir::new("rvisor-wc-reconnect");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();

    // Worker 1 boots the sandbox and disconnects cleanly.
    {
        let mut conn1 = connect_client(&sock_path);
        write_frame(
            &mut conn1,
            1,
            &RuntimeControlMessage::StartColdBoot(sample_start(60_000)),
        )
        .unwrap();
        let _ = server
            .recv_command_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        server.notify_ready().unwrap();
        assert_eq!(recv_msg(&mut conn1), (1, RuntimeControlMessage::Ready));
    }

    // Worker 2 reconnects while running and queries status.
    {
        let mut conn2 = connect_client(&sock_path);
        write_frame(&mut conn2, 20, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut conn2),
            (20, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );
    }

    // Wait until disconnect is observed so notify_exited runs with 0 clients connected.
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while server.connected_clients() > 0 && Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.connected_clients(), 0);

    // Sandbox exits while worker is disconnected.
    let exit_rec = sample_exit(15, ExitReason::Signaled);
    server.notify_exited(exit_rec).unwrap();
    assert_eq!(server.status(), RuntimeStatus::Exited);
    assert_eq!(server.exit_record(), Some(exit_rec));

    // Worker 3 reconnects after exit: QueryStatus reports Exited and delivers ExitRecord.
    {
        let mut conn3 = connect_client(&sock_path);
        write_frame(&mut conn3, 30, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut conn3),
            (30, RuntimeControlMessage::Status(RuntimeStatus::Exited))
        );
        assert_eq!(
            recv_msg(&mut conn3),
            (30, RuntimeControlMessage::Exited(exit_rec))
        );

        // Subsequent QueryStatus on the same connection returns only Status(Exited).
        write_frame(&mut conn3, 31, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut conn3),
            (31, RuntimeControlMessage::Status(RuntimeStatus::Exited))
        );
    }

    // Worker 4 reconnects after exit and sends Terminate -> immediately gets Exited(record).
    {
        let mut conn4 = connect_client(&sock_path);
        write_frame(
            &mut conn4,
            40,
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 1_000 }),
        )
        .unwrap();
        assert_eq!(
            recv_msg(&mut conn4),
            (40, RuntimeControlMessage::Exited(exit_rec))
        );
    }

    // Worker 5 reconnects after exit and sends StartColdBoot -> rejected cleanly with Error.
    {
        let mut conn5 = connect_client(&sock_path);
        write_frame(
            &mut conn5,
            50,
            &RuntimeControlMessage::StartColdBoot(sample_start(10_000)),
        )
        .unwrap();
        let (corr, msg) = recv_msg(&mut conn5);
        assert_eq!(corr, 50);
        assert!(matches!(
            msg,
            RuntimeControlMessage::Error {
                code: error_codes::INVALID_STATE,
                ..
            }
        ));
    }
}

#[test]
fn worker_disconnect_during_startup_before_ready() {
    let tmp = TempDir::new("rvisor-wc-drop-boot");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();

    {
        let mut conn1 = connect_client(&sock_path);
        write_frame(
            &mut conn1,
            1,
            &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
        )
        .unwrap();
        // Receive the StartColdBoot command on the runtime side, then drop conn1 before Ready.
        let _ = server
            .recv_command_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
    }

    // Wait for server to notice conn1 disconnected.
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.connected_clients() > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }

    // notify_ready must succeed cleanly even though the originating client disconnected.
    server.notify_ready().unwrap();
    assert_eq!(server.status(), RuntimeStatus::Running);

    let mut conn2 = connect_client(&sock_path);
    write_frame(&mut conn2, 2, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut conn2),
        (2, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
}

#[test]
fn spontaneous_exit_broadcasts_to_multiple_connected_clients_once() {
    let tmp = TempDir::new("rvisor-wc-broadcast");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();

    let mut client_a = connect_client(&sock_path);
    write_frame(
        &mut client_a,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut client_a), (1, RuntimeControlMessage::Ready));

    let mut client_b = connect_client(&sock_path);
    write_frame(&mut client_b, 2, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut client_b),
        (2, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    assert_eq!(server.connected_clients(), 2);

    // Spontaneous exit (no Terminate sent) broadcasts with correlation_id = 0 to all clients.
    let rec1 = sample_exit(0, ExitReason::Exited);
    server.notify_exited(rec1).unwrap();

    // Second notify_exited call is an idempotent no-op preserving rec1.
    let rec2 = sample_exit(99, ExitReason::Killed);
    server.notify_exited(rec2).unwrap();
    assert_eq!(server.exit_record(), Some(rec1));

    assert_eq!(
        recv_msg(&mut client_a),
        (0, RuntimeControlMessage::Exited(rec1))
    );
    assert_eq!(
        recv_msg(&mut client_b),
        (0, RuntimeControlMessage::Exited(rec1))
    );
}

#[test]
fn exited_frame_survives_immediate_server_drop() {
    let tmp = TempDir::new("rvisor-wc-drop-after-exit");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();

    let mut conn = connect_client(&sock_path);
    write_frame(
        &mut conn,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut conn), (1, RuntimeControlMessage::Ready));

    write_frame(
        &mut conn,
        77,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 500 }),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();

    let rec = sample_exit(0, ExitReason::Exited);
    server.notify_exited(rec).unwrap();
    // Immediately drop the server before the client reads Exited.
    drop(server);
    assert!(!sock_path.exists());

    thread::sleep(Duration::from_millis(30));
    assert_eq!(
        recv_msg(&mut conn),
        (77, RuntimeControlMessage::Exited(rec))
    );
}

#[test]
fn malformed_truncated_oversized_and_stalled_frames_handled_gracefully() {
    let tmp = TempDir::new("rvisor-wc-malformed");
    let sock_path = tmp.path().join("warden.sock");
    let cfg = WardenControlConfig {
        max_payload_len: 1024,
        frame_read_timeout: Duration::from_millis(120),
        write_timeout: Duration::from_secs(2),
        max_clients: 16,
        ..WardenControlConfig::default()
    };
    let server = WardenControlServer::bind_with_config(&sock_path, cfg).unwrap();

    // 1. Invalid magic bytes.
    {
        let mut conn = connect_client(&sock_path);
        conn.write_all(&[0xFF; FrameHeader::WIRE_LEN]).unwrap();
        let (corr, msg) = recv_msg(&mut conn);
        assert_eq!(corr, 0);
        assert!(matches!(
            msg,
            RuntimeControlMessage::Error {
                code: error_codes::MALFORMED_FRAME,
                ..
            }
        ));
        assert!(
            read_frame(&mut conn, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                .unwrap()
                .is_none()
        );
    }

    // 2. Unsupported protocol version (preserves correlation_id).
    {
        let mut conn = connect_client(&sock_path);
        let hdr = FrameHeader {
            version: PROTOCOL_VERSION + 42,
            msg_type: 104,
            payload_len: 0,
            correlation_id: 501,
        };
        conn.write_all(&hdr.encode()).unwrap();
        let (corr, msg) = recv_msg(&mut conn);
        assert_eq!(corr, 501);
        assert!(matches!(
            msg,
            RuntimeControlMessage::Error {
                code: error_codes::MALFORMED_FRAME,
                ..
            }
        ));
    }

    // 3. Oversized payload (u32::MAX) rejected without allocating payload.
    {
        let mut conn = connect_client(&sock_path);
        let hdr = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: 104,
            payload_len: u32::MAX,
            correlation_id: 502,
        };
        conn.write_all(&hdr.encode()).unwrap();
        let (corr, msg) = recv_msg(&mut conn);
        assert_eq!(corr, 502);
        assert!(matches!(
            msg,
            RuntimeControlMessage::Error {
                code: error_codes::PAYLOAD_TOO_LARGE,
                ..
            }
        ));
    }

    // 4. Oversized payload just above configured max_payload_len (1025 > 1024).
    {
        let mut conn = connect_client(&sock_path);
        let hdr = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: 104,
            payload_len: 1025,
            correlation_id: 503,
        };
        conn.write_all(&hdr.encode()).unwrap();
        let (corr, msg) = recv_msg(&mut conn);
        assert_eq!(corr, 503);
        assert!(matches!(
            msg,
            RuntimeControlMessage::Error {
                code: error_codes::PAYLOAD_TOO_LARGE,
                ..
            }
        ));
    }

    // 5. Truncated header followed by half-close.
    {
        let mut conn = connect_client(&sock_path);
        conn.write_all(&[b'R', b'V', b'S', b'P', 1, 0, 0]).unwrap();
        conn.shutdown(Shutdown::Write).unwrap();
        let (corr, msg) = recv_msg(&mut conn);
        assert_eq!(corr, 0);
        assert!(matches!(
            msg,
            RuntimeControlMessage::Error {
                code: error_codes::MALFORMED_FRAME,
                ..
            }
        ));
    }

    // 6. Truncated payload followed by half-close (preserves correlation_id).
    {
        let mut conn = connect_client(&sock_path);
        let hdr = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: 103, // Terminate expects 4 bytes
            payload_len: 4,
            correlation_id: 504,
        };
        conn.write_all(&hdr.encode()).unwrap();
        conn.write_all(&[1, 2]).unwrap();
        conn.shutdown(Shutdown::Write).unwrap();
        let (corr, msg) = recv_msg(&mut conn);
        assert_eq!(corr, 504);
        assert!(matches!(
            msg,
            RuntimeControlMessage::Error {
                code: error_codes::MALFORMED_FRAME,
                ..
            }
        ));
    }

    // 7. Stalled partial header times out cleanly without hanging the server.
    {
        let mut conn = connect_client(&sock_path);
        conn.write_all(&[b'R', b'V', b'S', b'P', 1]).unwrap();
        let (corr, msg) = recv_msg(&mut conn);
        assert_eq!(corr, 0);
        assert!(matches!(
            msg,
            RuntimeControlMessage::Error {
                code: error_codes::READ_TIMEOUT,
                ..
            }
        ));
    }

    // 8. Valid frame boundary with unknown msg_type keeps connection synchronized.
    {
        let mut conn = connect_client(&sock_path);
        let bad_hdr = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: 999,
            payload_len: 3,
            correlation_id: 505,
        };
        conn.write_all(&bad_hdr.encode()).unwrap();
        conn.write_all(&[1, 2, 3]).unwrap();
        write_frame(&mut conn, 506, &RuntimeControlMessage::QueryStatus).unwrap();

        let (c1, m1) = recv_msg(&mut conn);
        assert_eq!(c1, 505);
        assert!(matches!(
            m1,
            RuntimeControlMessage::Error {
                code: error_codes::MALFORMED_FRAME,
                ..
            }
        ));
        assert_eq!(
            recv_msg(&mut conn),
            (506, RuntimeControlMessage::Status(RuntimeStatus::Idle))
        );
    }

    // 9. Unexpected server-only message from client returns UNEXPECTED_MESSAGE and stays open.
    {
        let mut conn = connect_client(&sock_path);
        write_frame(&mut conn, 507, &RuntimeControlMessage::Ready).unwrap();
        write_frame(&mut conn, 508, &RuntimeControlMessage::QueryStatus).unwrap();

        let (c1, m1) = recv_msg(&mut conn);
        assert_eq!(c1, 507);
        assert!(matches!(
            m1,
            RuntimeControlMessage::Error {
                code: error_codes::UNEXPECTED_MESSAGE,
                ..
            }
        ));
        assert_eq!(
            recv_msg(&mut conn),
            (508, RuntimeControlMessage::Status(RuntimeStatus::Idle))
        );
    }

    // 10. Server is still completely healthy for a normal cold-boot cycle.
    let mut good = connect_client(&sock_path);
    write_frame(
        &mut good,
        600,
        &RuntimeControlMessage::StartColdBoot(sample_start(10_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut good), (600, RuntimeControlMessage::Ready));
}

#[test]
fn duplicate_start_and_start_failed_recovery() {
    let tmp = TempDir::new("rvisor-wc-start-fail");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();

    let mut conn = connect_client(&sock_path);
    write_frame(
        &mut conn,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_start(15_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();

    // Duplicate StartColdBoot while Starting is rejected.
    write_frame(
        &mut conn,
        2,
        &RuntimeControlMessage::StartColdBoot(sample_start(15_000)),
    )
    .unwrap();
    let (corr2, msg2) = recv_msg(&mut conn);
    assert_eq!(corr2, 2);
    assert!(matches!(
        msg2,
        RuntimeControlMessage::Error {
            code: error_codes::INVALID_STATE,
            ..
        }
    ));

    // Runtime reports startup failure -> Error reply with corr=1, state returns to Idle.
    server.notify_start_failed(-42, "missing ELF blob").unwrap();
    assert_eq!(
        recv_msg(&mut conn),
        (
            1,
            RuntimeControlMessage::Error {
                code: -42,
                message: "missing ELF blob".into(),
            }
        )
    );
    assert_eq!(server.status(), RuntimeStatus::Idle);
    assert_eq!(server.lease_fence(), None);

    // Retry StartColdBoot succeeds cleanly.
    write_frame(
        &mut conn,
        3,
        &RuntimeControlMessage::StartColdBoot(sample_start(20_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut conn), (3, RuntimeControlMessage::Ready));

    // Duplicate notify_ready while Running fails with InvalidState.
    assert!(matches!(
        server.notify_ready(),
        Err(ControlError::InvalidState {
            actual: RuntimeStatus::Running,
            ..
        })
    ));

    // Duplicate StartColdBoot while Running returns INVALID_STATE error.
    write_frame(
        &mut conn,
        4,
        &RuntimeControlMessage::StartColdBoot(sample_start(20_000)),
    )
    .unwrap();
    let (corr4, msg4) = recv_msg(&mut conn);
    assert_eq!(corr4, 4);
    assert!(matches!(
        msg4,
        RuntimeControlMessage::Error {
            code: error_codes::INVALID_STATE,
            ..
        }
    ));
}

#[test]
fn socket_cleanup_on_drop_and_duplicate_bind_preserves_live_socket() {
    let tmp = TempDir::new("rvisor-wc-cleanup");
    let sock_path = tmp.path().join("warden.sock");

    let server1 = WardenControlServer::bind(&sock_path).unwrap();
    assert!(sock_path.exists());

    // Binding the same path while server1 is live fails without deleting server1's socket.
    assert!(WardenControlServer::bind(&sock_path).is_err());
    assert!(sock_path.exists());

    let mut conn = connect_client(&sock_path);
    write_frame(&mut conn, 1, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut conn),
        (1, RuntimeControlMessage::Status(RuntimeStatus::Idle))
    );
    drop(conn);

    // Drop removes the socket path cleanly.
    drop(server1);
    assert!(!sock_path.exists());

    // Rebinding works immediately; explicit shutdown removes socket and drop is idempotent.
    let server2 = WardenControlServer::bind(&sock_path).unwrap();
    assert!(sock_path.exists());
    server2.shutdown();
    assert!(!sock_path.exists());
    drop(server2);
    assert!(!sock_path.exists());
}

#[test]
fn atomic_exit_journal_concurrent_readers_never_observe_truncation() {
    let tmp = TempDir::new("rvisor-wc-atomic-journal");
    let journal_path = tmp.path().join("exit.journal");
    let done = Arc::new(AtomicBool::new(false));

    let reader_path = journal_path.clone();
    let reader_done = Arc::clone(&done);
    let reader = thread::spawn(move || {
        let mut observed_valid = 0usize;
        while !reader_done.load(Ordering::Acquire) {
            match ExitJournal::try_read_file(&reader_path) {
                Ok(None) => {}
                Ok(Some(rec)) => {
                    assert_eq!(rec.record_version, RECORD_VERSION);
                    assert_eq!(rec.job_id, JobId::new(1, 7));
                    observed_valid += 1;
                }
                Err(err) => panic!("concurrent reader observed invalid/truncated journal: {err}"),
            }
        }
        observed_valid
    });

    for code in 0..64 {
        let rec = sample_exit(code, ExitReason::Exited);
        ExitJournal::write_atomic(&journal_path, &rec).unwrap();
    }
    done.store(true, Ordering::Release);
    let _ = reader.join().expect("reader thread panicked");

    let final_rec = ExitJournal::read_file(&journal_path).unwrap();
    assert_eq!(final_rec.exit_code, 63);

    // Zero leftover temporary files in the directory.
    let entries: Vec<OsString> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![OsString::from("exit.journal")]);
}

#[test]
fn max_clients_limit_rejects_excess_connections_cleanly() {
    let tmp = TempDir::new("rvisor-wc-max-clients");
    let sock_path = tmp.path().join("warden.sock");
    let cfg = WardenControlConfig {
        max_clients: 2,
        ..WardenControlConfig::default()
    };
    let server = WardenControlServer::bind_with_config(&sock_path, cfg).unwrap();

    let mut c1 = connect_client(&sock_path);
    write_frame(&mut c1, 1, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut c1),
        (1, RuntimeControlMessage::Status(RuntimeStatus::Idle))
    );

    let mut c2 = connect_client(&sock_path);
    write_frame(&mut c2, 2, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut c2),
        (2, RuntimeControlMessage::Status(RuntimeStatus::Idle))
    );

    // Third concurrent client is rejected with TOO_MANY_CLIENTS.
    let mut c3 = connect_client(&sock_path);
    let (corr3, msg3) = recv_msg(&mut c3);
    assert_eq!(corr3, 0);
    assert!(matches!(
        msg3,
        RuntimeControlMessage::Error {
            code: error_codes::TOO_MANY_CLIENTS,
            ..
        }
    ));
    drop(c3);

    // Once c1 disconnects, a new client can connect and query status.
    drop(c1);
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.connected_clients() >= 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }

    let mut c4 = connect_client(&sock_path);
    write_frame(&mut c4, 4, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut c4),
        (4, RuntimeControlMessage::Status(RuntimeStatus::Idle))
    );
}

#[test]
fn shutdown_unblocks_recv_command_and_handle_works_across_threads() {
    let tmp = TempDir::new("rvisor-wc-shutdown-recv");
    let sock_path = tmp.path().join("warden.sock");
    let server = Arc::new(WardenControlServer::bind(&sock_path).unwrap());

    assert_eq!(server.try_recv_command().unwrap(), None);
    assert_eq!(
        server
            .recv_command_timeout(Duration::from_millis(15))
            .unwrap(),
        None
    );

    // Verify ControlHandle works from a background runtime thread.
    let handle = server.handle();
    let mut conn = connect_client(&sock_path);
    write_frame(
        &mut conn,
        9,
        &RuntimeControlMessage::StartColdBoot(sample_start(10_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();

    let notifier = thread::spawn(move || {
        handle.notify_ready().unwrap();
        assert_eq!(handle.status(), RuntimeStatus::Running);
    });
    notifier.join().unwrap();
    assert_eq!(recv_msg(&mut conn), (9, RuntimeControlMessage::Ready));
    drop(conn);

    // Verify shutdown unblocks a thread blocked in recv_command().
    let recv_server = Arc::clone(&server);
    let waiter = thread::spawn(move || recv_server.recv_command());
    thread::sleep(Duration::from_millis(20));
    server.shutdown();

    assert!(matches!(
        waiter.join().unwrap(),
        Err(ControlError::Shutdown)
    ));
    assert!(matches!(
        server.try_recv_command(),
        Err(ControlError::Shutdown)
    ));
}

#[test]
fn renew_lease_extends_monotonic_fence_without_shortening_and_rejects_idle() {
    let tmp = TempDir::new("rvisor-wc-renew-lease");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();
    let handle = server.handle();

    let mut conn = connect_client(&sock_path);

    // RenewLease while Idle is rejected cleanly.
    write_frame(
        &mut conn,
        1,
        &RuntimeControlMessage::RenewLease {
            lease_deadline_ms: 30_000,
        },
    )
    .unwrap();
    let (corr, msg) = recv_msg(&mut conn);
    assert_eq!(corr, 1);
    assert!(matches!(
        msg,
        RuntimeControlMessage::Error {
            code: error_codes::INVALID_STATE,
            ..
        }
    ));

    // Start with a 10s lease, mark Ready, then extend to 60s.
    write_frame(
        &mut conn,
        2,
        &RuntimeControlMessage::StartColdBoot(sample_start(10_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut conn), (2, RuntimeControlMessage::Ready));

    let initial_fence = handle.lease_fence().expect("lease fence present");

    write_frame(
        &mut conn,
        3,
        &RuntimeControlMessage::RenewLease {
            lease_deadline_ms: 60_000,
        },
    )
    .unwrap();
    assert_eq!(
        recv_msg(&mut conn),
        (3, RuntimeControlMessage::RenewLeaseAck)
    );
    let extended_fence = handle.lease_fence().expect("extended lease fence");
    assert!(
        extended_fence.deadline() > initial_fence.deadline(),
        "expected deadline to advance"
    );

    // Delayed shorter renewal (5s) must never shorten the existing 60s fence.
    write_frame(
        &mut conn,
        4,
        &RuntimeControlMessage::RenewLease {
            lease_deadline_ms: 5_000,
        },
    )
    .unwrap();
    assert_eq!(
        recv_msg(&mut conn),
        (4, RuntimeControlMessage::RenewLeaseAck)
    );
    let after_shorter = handle.lease_fence().expect("monotonic lease fence");
    assert_eq!(after_shorter.deadline(), extended_fence.deadline());
}

#[test]
fn console_resize_delivered_while_starting_and_running_and_ignored_while_idle() {
    let tmp = TempDir::new("rvisor-wc-console-resize");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();

    let mut conn = connect_client(&sock_path);

    let send_v3_resize = |conn: &mut UnixStream, corr_id: u64, rows: u16, cols: u16| {
        let frame = RuntimeControlMessage::ConsoleResize { rows, cols }
            .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, corr_id)
            .unwrap();
        conn.write_all(&frame).unwrap();
    };

    // ConsoleResize while Idle is a silent no-op and keeps the connection open.
    send_v3_resize(&mut conn, 1, 24, 80);
    write_frame(&mut conn, 2, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut conn),
        (2, RuntimeControlMessage::Status(RuntimeStatus::Idle))
    );
    assert_eq!(
        server
            .recv_command_timeout(Duration::from_millis(50))
            .unwrap(),
        None
    );

    // Start the sandbox, then send ConsoleResize while Starting.
    write_frame(
        &mut conn,
        3,
        &RuntimeControlMessage::StartColdBoot(sample_start(15_000)),
    )
    .unwrap();
    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::StartColdBoot(_))
    ));
    send_v3_resize(&mut conn, 4, 40, 120);
    assert_eq!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::ConsoleResize {
            rows: 40,
            cols: 120,
        })
    );

    // Transition to Running and send another ConsoleResize.
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut conn), (3, RuntimeControlMessage::Ready));

    send_v3_resize(&mut conn, 5, 55, 200);
    assert_eq!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::ConsoleResize {
            rows: 55,
            cols: 200,
        })
    );

    // Connection remains synchronized for subsequent requests.
    write_frame(&mut conn, 6, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut conn),
        (6, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
}

#[test]
fn worker_reattach_survives_disconnect_extends_lease_and_recovers_exited() {
    let tmp = TempDir::new("rvisor-wc-reattach");
    let job_dir = rvisor_warden_control::WardenJobDir::for_job(tmp.path(), JobId::new(3, 99));
    job_dir.ensure_dirs().unwrap();
    let sock_path = job_dir.control_socket_path();

    let server = WardenControlServer::bind(&sock_path).unwrap();

    // Worker A connects, negotiates protocol, starts the sandbox, gets Ready, and disconnects.
    let mut worker_a = connect_client(&sock_path);
    write_frame(
        &mut worker_a,
        1,
        &RuntimeControlMessage::Hello {
            min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    assert_eq!(
        recv_msg(&mut worker_a),
        (
            1,
            RuntimeControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
        )
    );

    write_frame(
        &mut worker_a,
        2,
        &RuntimeControlMessage::StartColdBoot(sample_start(1_000)),
    )
    .unwrap();
    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::StartColdBoot(_))
    ));
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut worker_a), (2, RuntimeControlMessage::Ready));
    let initial_fence = server.lease_fence().expect("initial lease fence");

    // Simulate Worker A crash/upgrade disconnect.
    drop(worker_a);
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while server.connected_clients() > 0 && std::time::Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.connected_clients(), 0);
    assert_eq!(server.status(), RuntimeStatus::Running);

    // Worker B connects fresh to the deterministic socket path.
    let mut worker_b = connect_client(&sock_path);
    write_frame(
        &mut worker_b,
        10,
        &RuntimeControlMessage::Hello {
            min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    assert_eq!(
        recv_msg(&mut worker_b),
        (
            10,
            RuntimeControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
        )
    );

    write_frame(&mut worker_b, 11, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut worker_b),
        (11, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );

    // RenewLease extends the monotonic lease fence across the worker handoff.
    let renew = RuntimeControlMessage::RenewLease {
        lease_deadline_ms: 60_000,
    }
    .encode_frame_with_version(PROTOCOL_VERSION, 12)
    .unwrap();
    worker_b.write_all(&renew).unwrap();
    assert_eq!(
        recv_msg(&mut worker_b),
        (12, RuntimeControlMessage::RenewLeaseAck)
    );
    let renewed_fence = server.lease_fence().expect("renewed lease fence");
    assert!(
        renewed_fence.deadline() > initial_fence.deadline(),
        "RenewLease from Worker B must extend live lease fence"
    );

    // Worker B disconnects before exit; guest exits while zero clients are connected.
    drop(worker_b);
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while server.connected_clients() > 0 && std::time::Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.connected_clients(), 0);

    let rec = sample_exit(0, ExitReason::Exited);
    server.notify_exited(rec).unwrap();
    assert_eq!(server.status(), RuntimeStatus::Exited);

    // Worker C reconnects before server shutdown and recovers Status(Exited) + Exited(rec).
    let mut worker_c = connect_client(&sock_path);
    write_frame(&mut worker_c, 20, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut worker_c),
        (20, RuntimeControlMessage::Status(RuntimeStatus::Exited))
    );
    assert_eq!(
        recv_msg(&mut worker_c),
        (20, RuntimeControlMessage::Exited(rec))
    );
}

#[test]
fn stale_unix_socket_is_unlinked_on_bind_while_regular_file_is_refused() {
    let tmp = TempDir::new("rvisor-wc-stale-sock");
    let sock_path = tmp.path().join("warden.sock");

    // Create a stale socket file by binding a raw UnixListener and dropping it without unlinking.
    {
        let _raw = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
    }
    assert!(sock_path.exists());

    // WardenControlServer::bind recovers from the stale socket cleanly.
    let server = WardenControlServer::bind(&sock_path).expect("bind over stale socket");
    let mut conn = connect_client(&sock_path);
    write_frame(&mut conn, 1, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut conn),
        (1, RuntimeControlMessage::Status(RuntimeStatus::Idle))
    );
    drop(conn);
    drop(server);

    // A regular file at the socket path must NOT be deleted on bind.
    let regular_path = tmp.path().join("not-a-socket");
    fs::write(&regular_path, b"keep-me").unwrap();
    assert!(WardenControlServer::bind(&regular_path).is_err());
    assert_eq!(fs::read(&regular_path).unwrap(), b"keep-me");
}

#[test]
fn guest_ready_rejected_before_ready_and_broadcast_once_idempotently() {
    let tmp = TempDir::new("rvisor-wc-guest-ready-order");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();

    // Calling notify_guest_ready while Idle is rejected without recording readiness.
    assert!(matches!(
        server.notify_guest_ready(),
        Err(ControlError::InvalidState {
            expected: "Running",
            actual: RuntimeStatus::Idle,
        })
    ));

    let mut client_a = connect_client(&sock_path);
    write_frame(
        &mut client_a,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();

    // Calling notify_guest_ready while Starting is also rejected without recording readiness.
    assert!(matches!(
        server.notify_guest_ready(),
        Err(ControlError::InvalidState {
            expected: "Running",
            actual: RuntimeStatus::Idle,
        })
    ));

    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut client_a), (1, RuntimeControlMessage::Ready));

    // A second client connecting before notify_guest_ready sees Running and no bogus replay.
    let mut client_b = connect_client(&sock_path);
    write_frame(&mut client_b, 2, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut client_b),
        (2, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );

    // Client sending server-only GuestReady gets UNEXPECTED_MESSAGE and stays open.
    write_frame(&mut client_b, 3, &RuntimeControlMessage::GuestReady).unwrap();
    let (corr3, msg3) = recv_msg(&mut client_b);
    assert_eq!(corr3, 3);
    assert!(matches!(
        msg3,
        RuntimeControlMessage::Error {
            code: error_codes::UNEXPECTED_MESSAGE,
            ..
        }
    ));

    // A warden has no guest agent: each of the agent's messages is refused the same way.
    let agent_messages = [
        RuntimeControlMessage::AgentInfo {
            agent_version: "0.1.0".to_owned(),
            guest_os: "linux".to_owned(),
            guest_arch: "x86_64".to_owned(),
        },
        RuntimeControlMessage::Quiesce {
            operation_id: 1,
            timeout_ms: 1_000,
        },
        RuntimeControlMessage::Quiesced,
        RuntimeControlMessage::Lifecycle {
            event: LifecycleEvent::Continued,
            operation_id: 1,
            wall_time_unix_ns: 1,
        },
        RuntimeControlMessage::LifecycleAck,
    ];
    for (i, msg) in agent_messages.iter().enumerate() {
        let corr = 40 + i as u64;
        write_frame(&mut client_b, corr, msg).unwrap();
        let (got, reply) = recv_msg(&mut client_b);
        assert_eq!(got, corr, "{msg:?}");
        assert!(
            matches!(
                reply,
                RuntimeControlMessage::Error {
                    code: error_codes::UNEXPECTED_MESSAGE,
                    ..
                }
            ),
            "{msg:?}: {reply:?}"
        );
    }

    // notify_guest_ready broadcasts (0, GuestReady) once to every connected client.
    server.notify_guest_ready().unwrap();
    // Second call is an idempotent no-op.
    server.notify_guest_ready().unwrap();

    assert_eq!(
        recv_msg(&mut client_a),
        (0, RuntimeControlMessage::GuestReady)
    );
    assert_eq!(
        recv_msg(&mut client_b),
        (0, RuntimeControlMessage::GuestReady)
    );

    // FIFO QueryStatus on both clients confirms no duplicate GuestReady was queued,
    // and a second QueryStatus catches any missing `guest_ready_sent` replay after the first Status.
    write_frame(&mut client_a, 4, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut client_a),
        (4, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    write_frame(&mut client_a, 6, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut client_a),
        (6, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    write_frame(&mut client_b, 5, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut client_b),
        (5, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    write_frame(&mut client_b, 7, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut client_b),
        (7, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
}

#[test]
fn guest_ready_replayed_once_to_late_clients() {
    let tmp = TempDir::new("rvisor-wc-guest-ready-replay");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();

    let mut starter = connect_client(&sock_path);
    write_frame(
        &mut starter,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut starter), (1, RuntimeControlMessage::Ready));

    server.notify_guest_ready().unwrap();
    assert_eq!(
        recv_msg(&mut starter),
        (0, RuntimeControlMessage::GuestReady)
    );

    // Late client with Hello gets GuestReady replayed once right after HelloAck.
    let mut late_hello = connect_client(&sock_path);
    write_frame(
        &mut late_hello,
        10,
        &RuntimeControlMessage::Hello {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    assert_eq!(
        recv_msg(&mut late_hello),
        (
            10,
            RuntimeControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
        )
    );
    assert_eq!(
        recv_msg(&mut late_hello),
        (0, RuntimeControlMessage::GuestReady)
    );
    write_frame(&mut late_hello, 11, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut late_hello),
        (11, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    write_frame(
        &mut late_hello,
        12,
        &RuntimeControlMessage::Hello {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    assert_eq!(
        recv_msg(&mut late_hello),
        (
            12,
            RuntimeControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
        )
    );

    // Late client without Hello gets GuestReady replayed once right after Status(Running).
    let mut late_query = connect_client(&sock_path);
    write_frame(&mut late_query, 20, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut late_query),
        (20, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    assert_eq!(
        recv_msg(&mut late_query),
        (0, RuntimeControlMessage::GuestReady)
    );
    write_frame(&mut late_query, 21, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut late_query),
        (21, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
}

#[test]
fn guest_ready_never_sent_after_exited() {
    let tmp = TempDir::new("rvisor-wc-guest-ready-exited");

    // Case 1: notify_guest_ready called AFTER notify_exited must be a no-op.
    {
        let sock_path = tmp.path().join("after-exit.sock");
        let server = WardenControlServer::bind(&sock_path).unwrap();
        let mut conn = connect_client(&sock_path);
        write_frame(
            &mut conn,
            1,
            &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
        )
        .unwrap();
        let _ = server
            .recv_command_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        server.notify_ready().unwrap();
        assert_eq!(recv_msg(&mut conn), (1, RuntimeControlMessage::Ready));

        let rec = sample_exit(0, ExitReason::Exited);
        server.notify_exited(rec).unwrap();
        server.notify_guest_ready().unwrap();

        assert_eq!(recv_msg(&mut conn), (0, RuntimeControlMessage::Exited(rec)));
        write_frame(&mut conn, 2, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut conn),
            (2, RuntimeControlMessage::Status(RuntimeStatus::Exited))
        );

        let mut late = connect_client(&sock_path);
        write_frame(
            &mut late,
            10,
            &RuntimeControlMessage::Hello {
                min_protocol_version: 1,
                max_protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(
            recv_msg(&mut late),
            (
                10,
                RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                }
            )
        );
        write_frame(&mut late, 11, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut late),
            (11, RuntimeControlMessage::Status(RuntimeStatus::Exited))
        );
        assert_eq!(
            recv_msg(&mut late),
            (11, RuntimeControlMessage::Exited(rec))
        );
    }

    // Case 2: notify_guest_ready called BEFORE notify_exited; late clients after exit get Exited only.
    {
        let sock_path = tmp.path().join("ready-then-exit.sock");
        let server = WardenControlServer::bind(&sock_path).unwrap();
        let mut conn = connect_client(&sock_path);
        write_frame(
            &mut conn,
            1,
            &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
        )
        .unwrap();
        let _ = server
            .recv_command_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        server.notify_ready().unwrap();
        assert_eq!(recv_msg(&mut conn), (1, RuntimeControlMessage::Ready));
        server.notify_guest_ready().unwrap();
        assert_eq!(recv_msg(&mut conn), (0, RuntimeControlMessage::GuestReady));

        let rec = sample_exit(0, ExitReason::Exited);
        server.notify_exited(rec).unwrap();
        assert_eq!(recv_msg(&mut conn), (0, RuntimeControlMessage::Exited(rec)));

        let mut late_hello = connect_client(&sock_path);
        write_frame(
            &mut late_hello,
            20,
            &RuntimeControlMessage::Hello {
                min_protocol_version: 1,
                max_protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(
            recv_msg(&mut late_hello),
            (
                20,
                RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                }
            )
        );
        write_frame(&mut late_hello, 21, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut late_hello),
            (21, RuntimeControlMessage::Status(RuntimeStatus::Exited))
        );
        assert_eq!(
            recv_msg(&mut late_hello),
            (21, RuntimeControlMessage::Exited(rec))
        );

        let mut late_query = connect_client(&sock_path);
        write_frame(&mut late_query, 30, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut late_query),
            (30, RuntimeControlMessage::Status(RuntimeStatus::Exited))
        );
        assert_eq!(
            recv_msg(&mut late_query),
            (30, RuntimeControlMessage::Exited(rec))
        );
    }
}

fn fill_server_send_buffer(stalled: &mut UnixStream) {
    // Each 20-byte server-only Ready triggers a 74-byte Error reply; once the server->client
    // buffer fills, the connection thread blocks in write_all and client writes time out.
    stalled
        .set_write_timeout(Some(Duration::from_millis(100)))
        .expect("set stalled write timeout");
    let req_frame = RuntimeControlMessage::Ready.encode_frame(999).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut written = 0usize;
    loop {
        match stalled.write_all(&req_frame) {
            Ok(()) => {
                written += 1;
                assert!(
                    Instant::now() < deadline,
                    "socket buffer did not fill within 5s after {written} frames"
                );
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                assert!(
                    written > 0,
                    "stalled socket timed out before writing any frame"
                );
                return;
            }
            Err(e) => panic!("unexpected write error while filling socket buffer: {e}"),
        }
    }
}

#[test]
fn guest_ready_stalled_client_does_not_block_state_queries_or_healthy_clients() {
    let tmp = TempDir::new("rvisor-wc-guest-ready-stalled");
    let sock_path = tmp.path().join("warden.sock");
    let cfg = WardenControlConfig {
        write_timeout: Duration::from_secs(2),
        ..WardenControlConfig::default()
    };
    let server = WardenControlServer::bind_with_config(&sock_path, cfg).unwrap();

    let mut healthy = connect_client(&sock_path);
    write_frame(
        &mut healthy,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut healthy), (1, RuntimeControlMessage::Ready));

    let mut stalled = connect_client(&sock_path);
    write_frame(&mut stalled, 10, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut stalled),
        (10, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    fill_server_send_buffer(&mut stalled);
    assert_eq!(server.connected_clients(), 2);

    let t0 = Instant::now();
    server.notify_guest_ready().unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "notify_guest_ready blocked behind stalled client ({:?})",
        t0.elapsed()
    );

    let mut prober = connect_client(&sock_path);
    write_frame(&mut prober, 77, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut prober),
        (77, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    assert_eq!(
        recv_msg(&mut prober),
        (0, RuntimeControlMessage::GuestReady)
    );
    assert_eq!(
        recv_msg(&mut healthy),
        (0, RuntimeControlMessage::GuestReady)
    );
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "healthy client or replay delayed behind stalled client ({:?})",
        t0.elapsed()
    );

    drop(stalled);
    drop(prober);
    drop(healthy);
}

#[test]
fn guest_ready_and_exited_concurrent_broadcast_preserves_ordering() {
    use std::sync::Barrier;

    let tmp = TempDir::new("rvisor-wc-guest-ready-race");
    let rec = sample_exit(0, ExitReason::Exited);

    for iter in 0..200u64 {
        let sock_path = tmp.path().join(format!("warden-{iter}.sock"));
        let server = WardenControlServer::bind(&sock_path).unwrap();

        let mut clients = [connect_client(&sock_path), connect_client(&sock_path)];
        write_frame(
            &mut clients[0],
            1,
            &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
        )
        .unwrap();
        let _ = server
            .recv_command_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        server.notify_ready().unwrap();
        assert_eq!(recv_msg(&mut clients[0]), (1, RuntimeControlMessage::Ready));

        write_frame(&mut clients[1], 2, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut clients[1]),
            (2, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );

        if iter % 2 == 0 {
            let barrier = Arc::new(Barrier::new(2));
            let h1 = server.handle();
            let b1 = Arc::clone(&barrier);
            let t_ready = thread::spawn(move || {
                b1.wait();
                h1.notify_guest_ready().unwrap();
            });
            let h2 = server.handle();
            let b2 = Arc::clone(&barrier);
            let t_exit = thread::spawn(move || {
                b2.wait();
                h2.notify_exited(rec).unwrap();
            });
            t_ready.join().unwrap();
            t_exit.join().unwrap();
        } else {
            // Exercise `warden-ctrl-gr` racing an immediate `notify_exited` under `write_lock`.
            server.notify_guest_ready().unwrap();
            server.notify_exited(rec).unwrap();
        }

        let mut saw_guest_ready = [0usize; 2];
        for (idx, client) in clients.iter_mut().enumerate() {
            loop {
                match recv_msg(client) {
                    (0, RuntimeControlMessage::GuestReady) => {
                        saw_guest_ready[idx] += 1;
                        assert_eq!(
                            saw_guest_ready[idx], 1,
                            "iter {iter} client {idx}: duplicate GuestReady"
                        );
                    }
                    (0, RuntimeControlMessage::Exited(got)) => {
                        assert_eq!(got, rec, "iter {iter} client {idx}");
                        break;
                    }
                    other => panic!("iter {iter} client {idx}: unexpected frame {other:?}"),
                }
            }

            // Round-trip QueryStatus before shutdown so any racing writer runs while socket is open.
            for q in 0..2u64 {
                let corr = 100 + q;
                write_frame(client, corr, &RuntimeControlMessage::QueryStatus).unwrap();
                let got = recv_msg(client);
                assert_eq!(
                    got,
                    (corr, RuntimeControlMessage::Status(RuntimeStatus::Exited)),
                    "iter {iter} client {idx}: frame after Exited"
                );
            }
        }

        server.shutdown();
        for (idx, client) in clients.iter_mut().enumerate() {
            let trailing = read_frame(client, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                .unwrap_or_else(|e| panic!("iter {iter} client {idx}: torn trailing frame: {e}"));
            assert_eq!(
                trailing, None,
                "iter {iter} client {idx}: unexpected trailing frame after Exited"
            );
        }
    }
}

fn wait_connected_clients(server: &WardenControlServer, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.connected_clients() != expected && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        server.connected_clients(),
        expected,
        "expected {expected} connected clients"
    );
}

#[test]
fn guest_ready_idle_client_gets_hello_ack_before_single_replay_after_hello() {
    let tmp = TempDir::new("rvisor-wc-guest-ready-idle-hello");
    for iter in 0..10u64 {
        let sock_path = tmp.path().join(format!("warden-{iter}.sock"));
        let server = WardenControlServer::bind(&sock_path).unwrap();

        let mut starter = connect_client(&sock_path);
        write_frame(
            &mut starter,
            1,
            &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
        )
        .unwrap();
        let _ = server
            .recv_command_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        server.notify_ready().unwrap();
        assert_eq!(recv_msg(&mut starter), (1, RuntimeControlMessage::Ready));

        let mut idle = connect_client(&sock_path);
        wait_connected_clients(&server, 2);

        server.notify_guest_ready().unwrap();
        assert_eq!(
            recv_msg(&mut starter),
            (0, RuntimeControlMessage::GuestReady)
        );
        write_frame(&mut starter, 2, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut starter),
            (2, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );

        write_frame(
            &mut idle,
            10,
            &RuntimeControlMessage::Hello {
                min_protocol_version: PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(
            recv_msg(&mut idle),
            (
                10,
                RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                }
            ),
            "iter {iter}"
        );
        assert_eq!(
            recv_msg(&mut idle),
            (0, RuntimeControlMessage::GuestReady),
            "iter {iter}"
        );

        write_frame(&mut idle, 11, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut idle),
            (11, RuntimeControlMessage::Status(RuntimeStatus::Running)),
            "iter {iter}"
        );
        write_frame(&mut idle, 12, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut idle),
            (12, RuntimeControlMessage::Status(RuntimeStatus::Running)),
            "iter {iter}"
        );
    }
}

/// A client that has sent a frame is in the broadcast. One that has sent nothing gets
/// `GuestReady` once, after the answer to its first frame.
#[test]
fn guest_ready_reaches_a_client_only_after_its_first_frame() {
    let tmp = TempDir::new("rvisor-wc-guest-ready-first-frame");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();

    let mut starter = connect_client(&sock_path);
    write_frame(
        &mut starter,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut starter), (1, RuntimeControlMessage::Ready));

    let mut early = connect_client(&sock_path);
    write_frame(&mut early, 30, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut early),
        (30, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    let mut idle = connect_client(&sock_path);
    wait_connected_clients(&server, 3);

    server.notify_guest_ready().unwrap();
    assert_eq!(
        recv_msg(&mut starter),
        (0, RuntimeControlMessage::GuestReady)
    );
    assert_eq!(recv_msg(&mut early), (0, RuntimeControlMessage::GuestReady));
    write_frame(&mut early, 31, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut early),
        (31, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );

    write_frame(&mut idle, 60, &RuntimeControlMessage::QueryStatus).unwrap();
    assert_eq!(
        recv_msg(&mut idle),
        (60, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    assert_eq!(recv_msg(&mut idle), (0, RuntimeControlMessage::GuestReady));
    for corr in [61, 62] {
        write_frame(&mut idle, corr, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv_msg(&mut idle),
            (corr, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );
    }
}

/// Any first frame makes a client eligible, whatever the answer: a lease renewal and a refused
/// start are in the broadcast when they came first, and get `GuestReady` once after their
/// answer when the guest was ready first. An exec whose result is still to come is in the
/// broadcast too.
#[test]
fn guest_ready_follows_the_answer_to_any_first_frame() {
    let tmp = TempDir::new("rvisor-wc-guest-ready-any-frame");
    let sock_path = tmp.path().join("warden.sock");
    let server = WardenControlServer::bind(&sock_path).unwrap();

    let mut starter = connect_client(&sock_path);
    write_frame(
        &mut starter,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut starter), (1, RuntimeControlMessage::Ready));

    let renew = RuntimeControlMessage::RenewLease {
        lease_deadline_ms: 30_000,
    };
    let second_start = RuntimeControlMessage::StartColdBoot(sample_start(30_000));
    let renewed = |sock: &mut UnixStream, corr: u64| {
        write_frame(sock, corr, &renew).unwrap();
        assert_eq!(recv_msg(sock), (corr, RuntimeControlMessage::RenewLeaseAck));
    };
    let refused = |sock: &mut UnixStream, corr: u64| {
        write_frame(sock, corr, &second_start).unwrap();
        let (c, reply) = recv_msg(sock);
        assert!(
            c == corr
                && matches!(reply, RuntimeControlMessage::Error { code, .. } if code == error_codes::INVALID_STATE),
            "{c} {reply:?}"
        );
    };

    let mut early_renew = connect_client(&sock_path);
    renewed(&mut early_renew, 40);
    let mut early_refused = connect_client(&sock_path);
    refused(&mut early_refused, 41);
    let mut early_exec = connect_client(&sock_path);
    let exec = rvisor_protocol::RuntimeExec {
        argv: vec!["/bin/true".into()],
        env: vec![],
        workdir: None,
        timeout_ms: rvisor_protocol::DEFAULT_EXEC_TIMEOUT_MS,
    };
    write_frame(&mut early_exec, 42, &RuntimeControlMessage::Exec(exec)).unwrap();
    let Some(ControlCommand::Exec { client_id, .. }) =
        server.recv_command_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!("expected the exec command");
    };

    server.notify_guest_ready().unwrap();
    for (who, sock) in [
        ("starter", &mut starter),
        ("renewal", &mut early_renew),
        ("refused start", &mut early_refused),
        ("exec", &mut early_exec),
    ] {
        assert_eq!(
            recv_msg(sock),
            (0, RuntimeControlMessage::GuestReady),
            "{who}"
        );
    }
    let result = rvisor_protocol::RuntimeExecResult::Exited {
        exit_code: 0,
        stdout: vec![],
        stderr: vec![],
    };
    server
        .handle()
        .notify_exec_result(client_id, 42, result.clone())
        .unwrap();
    assert_eq!(
        recv_msg(&mut early_exec),
        (42, RuntimeControlMessage::ExecResult(result))
    );

    let mut late_renew = connect_client(&sock_path);
    renewed(&mut late_renew, 50);
    assert_eq!(
        recv_msg(&mut late_renew),
        (0, RuntimeControlMessage::GuestReady)
    );
    let mut late_refused = connect_client(&sock_path);
    refused(&mut late_refused, 51);
    assert_eq!(
        recv_msg(&mut late_refused),
        (0, RuntimeControlMessage::GuestReady)
    );

    for sock in [
        &mut starter,
        &mut early_renew,
        &mut early_refused,
        &mut early_exec,
        &mut late_renew,
        &mut late_refused,
    ] {
        for corr in [70, 71] {
            write_frame(sock, corr, &RuntimeControlMessage::QueryStatus).unwrap();
            assert_eq!(
                recv_msg(sock),
                (corr, RuntimeControlMessage::Status(RuntimeStatus::Running))
            );
        }
    }
}

#[test]
fn write_timeout_closes_stalled_client_and_blocks_later_frames() {
    use rvisor_protocol::{RuntimeExec, RuntimeExecResult};

    let tmp = TempDir::new("rvisor-wc-write-timeout-close");
    let sock_path = tmp.path().join("warden.sock");
    let cfg = WardenControlConfig {
        write_timeout: Duration::from_millis(60),
        ..WardenControlConfig::default()
    };
    let server = WardenControlServer::bind_with_config(&sock_path, cfg).unwrap();

    let mut healthy = connect_client(&sock_path);
    write_frame(
        &mut healthy,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut healthy), (1, RuntimeControlMessage::Ready));

    let mut stalled = connect_client(&sock_path);
    write_frame(
        &mut stalled,
        10,
        &RuntimeControlMessage::Hello {
            min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    assert_eq!(
        recv_msg(&mut stalled),
        (
            10,
            RuntimeControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
        )
    );

    let exec_req = RuntimeExec {
        argv: vec!["/bin/true".into()],
        env: vec![],
        workdir: None,
        timeout_ms: rvisor_protocol::DEFAULT_EXEC_TIMEOUT_MS,
    };
    stalled
        .write_all(
            &RuntimeControlMessage::Exec(exec_req)
                .encode_frame_with_version(PROTOCOL_VERSION, 11)
                .unwrap(),
        )
        .unwrap();
    let Some(ControlCommand::Exec { client_id, .. }) =
        server.recv_command_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!("expected Exec command from stalled client");
    };
    assert_eq!(server.connected_clients(), 2);

    // Stop reading on `stalled` and push ExecResult frames until a write times out.
    let payload = RuntimeExecResult::Exited {
        exit_code: 0,
        stdout: vec![b'x'; 16 * 1024],
        stderr: vec![],
    };
    let fill_deadline = Instant::now() + Duration::from_secs(2);
    let mut slow_writes = 0usize;
    for seq in 0..2048u64 {
        if server.connected_clients() < 2 {
            break;
        }
        assert!(
            Instant::now() < fill_deadline,
            "stalled client did not disconnect after {seq} writes ({slow_writes} slow)"
        );
        let t = Instant::now();
        server
            .handle()
            .notify_exec_result(client_id, 100 + seq, payload.clone())
            .unwrap();
        if t.elapsed() >= Duration::from_millis(45) {
            slow_writes += 1;
        }
        if slow_writes > 0 {
            thread::sleep(Duration::from_millis(2));
        }
    }
    wait_connected_clients(&server, 1);

    let rec = sample_exit(0, ExitReason::Exited);
    server.notify_exited(rec).unwrap();
    assert_eq!(
        recv_msg(&mut healthy),
        (0, RuntimeControlMessage::Exited(rec))
    );

    let mut complete_frames = 0usize;
    let mut saw_truncated = false;
    loop {
        match read_frame(&mut stalled, DEFAULT_MAX_FRAME_PAYLOAD_LEN) {
            Ok(None) => break,
            Ok(Some((_, RuntimeControlMessage::ExecResult(_)))) => {
                complete_frames += 1;
            }
            Ok(Some((_, RuntimeControlMessage::Exited(_)))) => {
                panic!("Exited must not appear on stalled client after write failure");
            }
            Ok(Some(other)) => {
                panic!("unexpected frame while draining stalled client: {other:?}");
            }
            Err(FrameError::Truncated { .. }) => {
                saw_truncated = true;
                break;
            }
            Err(err) => panic!("corrupted frame while draining stalled client: {err}"),
        }
    }
    assert!(
        complete_frames > 0,
        "expected at least one complete frame before write timeout (saw_truncated={saw_truncated})"
    );
    let mut tail = [0u8; 1];
    assert_eq!(
        stalled.read(&mut tail).unwrap(),
        0,
        "bytes followed EOF or truncated frame on stalled client"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn send_buffer_size_stalls_unread_payload_independently_of_host_default() {
    use rvisor_protocol::{RuntimeExec, RuntimeExecResult};

    let tmp = TempDir::new("rvisor-wc-sndbuf-stall");
    let sock_path = tmp.path().join("warden.sock");
    let write_timeout = Duration::from_millis(80);
    let cfg = WardenControlConfig {
        write_timeout,
        send_buffer_size: Some(16 * 1024),
        ..WardenControlConfig::default()
    };
    let server = WardenControlServer::bind_with_config(&sock_path, cfg).unwrap();

    let mut client = connect_client(&sock_path);
    write_frame(
        &mut client,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_start(30_000)),
    )
    .unwrap();
    let _ = server
        .recv_command_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    server.notify_ready().unwrap();
    assert_eq!(recv_msg(&mut client), (1, RuntimeControlMessage::Ready));

    let exec_req = RuntimeExec {
        argv: vec!["/bin/true".into()],
        env: vec![],
        workdir: None,
        timeout_ms: rvisor_protocol::DEFAULT_EXEC_TIMEOUT_MS,
    };
    client
        .write_all(
            &RuntimeControlMessage::Exec(exec_req)
                .encode_frame_with_version(PROTOCOL_VERSION, 2)
                .unwrap(),
        )
        .unwrap();
    let Some(ControlCommand::Exec { client_id, .. }) =
        server.recv_command_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!("expected Exec command");
    };

    // With SO_SNDBUF requested at 16 KiB (doubled to 32 KiB on Linux), a single 256 KiB
    // unread ExecResult must stall and hit write_timeout even on hosts with a multi-MiB
    // net.core.wmem_default.
    let payload = RuntimeExecResult::Exited {
        exit_code: 0,
        stdout: vec![b'z'; 256 * 1024],
        stderr: vec![],
    };
    let start = Instant::now();
    server
        .handle()
        .notify_exec_result(client_id, 2, payload)
        .unwrap();
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(40),
        "expected single 256 KiB write to stall against 16 KiB send_buffer_size, finished in {elapsed:?}"
    );
    wait_connected_clients(&server, 0);
}

#[test]
fn wave2b_maintenance_admitted_when_admission_closed_and_acked() {
    use rvisor_protocol::{
        RuntimeExec, RuntimeExecStart, RuntimeFsRequest, RuntimeMaintenanceKind,
        RuntimeMaintenanceNotice,
    };

    let tmp = TempDir::new("rvisor-w2b-maint");
    let server = WardenControlServer::bind(tmp.path().join("control")).unwrap();
    let mut client = start_running(&server);

    server.close_admission();

    // ExecStart and FsRequest are refused once admission is closed.
    let exec_start = RuntimeExecStart {
        exec: RuntimeExec {
            argv: vec!["/bin/true".into()],
            env: vec![],
            workdir: None,
            timeout_ms: 1_000,
        },
        detached: false,
        stream: true,
        max_output_buffer_bytes: 0,
        stdin: None,
    };
    write_frame(
        &mut client,
        10,
        &RuntimeControlMessage::ExecStart(exec_start),
    )
    .unwrap();
    expect_error(&mut client, 10, error_codes::INVALID_STATE);

    write_frame(
        &mut client,
        11,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Ls {
            path: "/".into(),
            as_root: false,
        }),
    )
    .unwrap();
    expect_error(&mut client, 11, error_codes::INVALID_STATE);

    // NotifyMaintenance is still admitted while Running even when admission is closed.
    let notice = RuntimeMaintenanceNotice {
        id: "maint-drain-1".into(),
        kind: RuntimeMaintenanceKind::Terminate,
        grace_ms: 5_000,
        reason: Some("quota_exhausted".into()),
    };
    write_frame(
        &mut client,
        12,
        &RuntimeControlMessage::NotifyMaintenance(notice.clone()),
    )
    .unwrap();
    let Some(ControlCommand::NotifyMaintenance {
        notice: got,
        client_id,
        correlation_id,
    }) = server.recv_command_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!("expected NotifyMaintenance command");
    };
    assert_eq!(got, notice);
    assert_eq!(correlation_id, 12);

    assert!(
        server
            .notify_maintenance_ack(client_id, correlation_id)
            .unwrap()
    );
    assert_eq!(
        recv_msg(&mut client),
        (12, RuntimeControlMessage::NotifyMaintenanceAck)
    );
}

#[test]
fn wave2b_exec_handle_and_fs_dispatch_and_streaming_disconnect() {
    use rvisor_protocol::{
        RuntimeExec, RuntimeExecStart, RuntimeExecState, RuntimeExecStreamEvent,
        RuntimeExecStreamKind, RuntimeFsRequest, RuntimeFsResponse, RuntimeFsWatchEvent,
        RuntimeFsWatchEventKind,
    };

    let tmp = TempDir::new("rvisor-w2b-stream");
    let server = WardenControlServer::bind(tmp.path().join("control")).unwrap();
    let mut client = start_running(&server);

    let req = RuntimeExecStart {
        exec: RuntimeExec {
            argv: vec!["/bin/sh".into(), "-c".into(), "echo hi".into()],
            env: vec![],
            workdir: None,
            timeout_ms: 5_000,
        },
        detached: true,
        stream: true,
        max_output_buffer_bytes: 65_536,
        stdin: None,
    };
    write_frame(
        &mut client,
        20,
        &RuntimeControlMessage::ExecStart(req.clone()),
    )
    .unwrap();
    write_frame(
        &mut client,
        21,
        &RuntimeControlMessage::ExecPoll { exec_id: 1 },
    )
    .unwrap();
    write_frame(
        &mut client,
        22,
        &RuntimeControlMessage::ExecOutput {
            exec_id: 1,
            stdout_offset: 0,
            stderr_offset: 0,
            max_bytes: 4096,
        },
    )
    .unwrap();
    write_frame(
        &mut client,
        23,
        &RuntimeControlMessage::ExecKill {
            exec_id: 1,
            signo: 15,
        },
    )
    .unwrap();
    write_frame(
        &mut client,
        24,
        &RuntimeControlMessage::ExecSubscribe {
            exec_id: 1,
            stdout_offset: 0,
            stderr_offset: 0,
        },
    )
    .unwrap();
    write_frame(
        &mut client,
        25,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Read {
            path: "/etc/hosts".into(),
            offset: 0,
            max_bytes: 0,
            as_root: false,
        }),
    )
    .unwrap();
    write_frame(
        &mut client,
        26,
        &RuntimeControlMessage::FsWriteChunk {
            stream_id: 3,
            data: b"abc".to_vec(),
            finish: true,
        },
    )
    .unwrap();
    write_frame(
        &mut client,
        27,
        &RuntimeControlMessage::FsWriteAbort { stream_id: 3 },
    )
    .unwrap();
    write_frame(
        &mut client,
        28,
        &RuntimeControlMessage::FsWatchClose { watch_id: 9 },
    )
    .unwrap();

    let Some(ControlCommand::ExecStart {
        request: got_req,
        client_id,
        correlation_id: 20,
        ..
    }) = server.recv_command_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!("expected ExecStart");
    };
    assert_eq!(got_req, req);
    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::ExecPoll {
            exec_id: 1,
            correlation_id: 21,
            ..
        })
    ));
    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::ExecOutput {
            exec_id: 1,
            max_bytes: 4096,
            correlation_id: 22,
            ..
        })
    ));
    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::ExecKill {
            exec_id: 1,
            signo: 15,
            correlation_id: 23,
            ..
        })
    ));
    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::ExecSubscribe {
            exec_id: 1,
            correlation_id: 24,
            ..
        })
    ));
    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::FsRequest {
            request: RuntimeFsRequest::Read { .. },
            correlation_id: 25,
            ..
        })
    ));
    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::FsWriteChunk {
            stream_id: 3,
            finish: true,
            correlation_id: 26,
            ..
        })
    ));
    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::FsWriteAbort {
            stream_id: 3,
            correlation_id: 27,
            ..
        })
    ));
    assert!(matches!(
        server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
        Some(ControlCommand::FsWatchClose {
            watch_id: 9,
            correlation_id: 28,
            ..
        })
    ));

    // Stream replies back via send_client_message.
    let replies = [
        (
            20,
            RuntimeControlMessage::ExecStarted {
                exec_id: 1,
                pid: 55,
            },
        ),
        (
            24,
            RuntimeControlMessage::ExecStreamEvent(RuntimeExecStreamEvent::Chunk {
                exec_id: 1,
                stream: RuntimeExecStreamKind::Stdout,
                offset: 0,
                data: b"hi\n".to_vec(),
            }),
        ),
        (
            24,
            RuntimeControlMessage::ExecStreamEvent(RuntimeExecStreamEvent::Done {
                exec_id: 1,
                state: RuntimeExecState::Exited {
                    exit_code: 0,
                    signal: None,
                },
            }),
        ),
        (
            25,
            RuntimeControlMessage::FsResponse(RuntimeFsResponse::StreamOpened { stream_id: 3 }),
        ),
        (
            25,
            RuntimeControlMessage::FsDataChunk {
                stream_id: 3,
                data: b"127.0.0.1 localhost\n".to_vec(),
                eof: true,
            },
        ),
        (
            0,
            RuntimeControlMessage::FsWatchEvent(RuntimeFsWatchEvent {
                watch_id: 9,
                seq: 1,
                kind: RuntimeFsWatchEventKind::Modified,
                path: "/etc/hosts".into(),
                old_path: None,
                is_dir: false,
            }),
        ),
    ];
    for (corr, msg) in &replies {
        assert!(server.send_client_message(client_id, *corr, msg).unwrap());
    }
    for (corr, msg) in replies {
        assert_eq!(recv_msg(&mut client), (corr, msg));
    }

    // Disconnecting the client causes send_client_message to return Ok(false).
    drop(client);
    wait_connected_clients(&server, 0);
    assert!(
        !server
            .send_client_message(client_id, 0, &RuntimeControlMessage::ExecKillAck)
            .unwrap()
    );
}

#[test]
fn wave2b_server_only_messages_rejected_from_client() {
    use rvisor_protocol::{
        RuntimeExecOutputSlice, RuntimeExecState, RuntimeExecStatus, RuntimeExecStreamEvent,
        RuntimeFsResponse, RuntimeFsWatchEvent, RuntimeFsWatchEventKind,
    };

    let tmp = TempDir::new("rvisor-w2b-server-only");
    let server = WardenControlServer::bind(tmp.path().join("control")).unwrap();
    let mut client = start_running(&server);

    let forbidden = [
        RuntimeControlMessage::NotifyMaintenanceAck,
        RuntimeControlMessage::ExecStarted { exec_id: 1, pid: 2 },
        RuntimeControlMessage::ExecStatus(RuntimeExecStatus {
            exec_id: 1,
            state: RuntimeExecState::Running { pid: 2 },
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_dropped_bytes: 0,
            stderr_dropped_bytes: 0,
        }),
        RuntimeControlMessage::ExecOutputSlice(RuntimeExecOutputSlice {
            exec_id: 1,
            stdout: vec![],
            stdout_offset: 0,
            stdout_next_offset: 0,
            stderr: vec![],
            stderr_offset: 0,
            stderr_next_offset: 0,
            done: false,
        }),
        RuntimeControlMessage::ExecKillAck,
        RuntimeControlMessage::ExecStreamEvent(RuntimeExecStreamEvent::Done {
            exec_id: 1,
            state: RuntimeExecState::Exited {
                exit_code: 0,
                signal: None,
            },
        }),
        RuntimeControlMessage::FsResponse(RuntimeFsResponse::Ok),
        RuntimeControlMessage::FsDataChunk {
            stream_id: 1,
            data: vec![],
            eof: true,
        },
        RuntimeControlMessage::FsWatchEvent(RuntimeFsWatchEvent {
            watch_id: 1,
            seq: 1,
            kind: RuntimeFsWatchEventKind::Overflow,
            path: "/".into(),
            old_path: None,
            is_dir: true,
        }),
    ];

    for (idx, msg) in forbidden.iter().enumerate() {
        let corr = 100 + idx as u64;
        write_frame(&mut client, corr, msg).unwrap();
        expect_error(&mut client, corr, error_codes::UNEXPECTED_MESSAGE);
    }
}
