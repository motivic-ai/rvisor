use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    PROTOCOL_VERSION, RuntimeControlMessage as Msg, RuntimeExec, RuntimeExecOutputSlice,
    RuntimeExecResult, RuntimeExecStart, RuntimeExecState, RuntimeExecStatus,
    RuntimeExecStreamEvent, RuntimeExecStreamKind, RuntimeFsFileKind, RuntimeFsRequest,
    RuntimeFsResponse, RuntimeFsStat, RuntimeFsWatchEvent, RuntimeFsWatchEventKind,
    RuntimeMaintenanceKind, RuntimeMaintenanceNotice,
};
use rvisor_warden_control::{
    DEFAULT_MAX_FRAME_PAYLOAD_LEN, WardenControlServer, read_frame, write_frame,
};

use crate::output::ConsoleOutput;

use super::super::agent::{Agent, PollOutcome};
use super::super::answers::{Answers, Destination};
use super::super::outbound::{OutboundFrame, Priority, outbound_channel};
use super::super::tests::test_dir;
use super::*;

const LIVENESS: Duration = Duration::from_secs(30);

fn connect_control_client(socket: &std::path::Path) -> UnixStream {
    let mut client = UnixStream::connect(socket).unwrap();
    client.set_read_timeout(Some(LIVENESS)).unwrap();
    write_frame(&mut client, 1, &Msg::QueryStatus).unwrap();
    assert!(matches!(
        read_frame(&mut client, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap(),
        Some((_, Msg::Status(_)))
    ));
    client
}

fn read_control_frame(stream: &mut UnixStream) -> (u64, Msg) {
    let (hdr, msg) = read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
        .unwrap()
        .expect("expected control frame");
    (hdr.correlation_id, msg)
}

fn mock_agent_handshake(agent_sock: &mut UnixStream) {
    agent_sock.set_read_timeout(Some(LIVENESS)).unwrap();
    let (hdr, msg) = read_frame(agent_sock, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
        .unwrap()
        .expect("expected Hello from monitor");
    assert_eq!(hdr.correlation_id, 1);
    assert!(matches!(msg, Msg::Hello { .. }));
    write_frame(
        agent_sock,
        1,
        &Msg::HelloAck {
            negotiated_protocol_version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
}

fn start_agent_with_mock<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    answers: &Answers<'scope, '_>,
) -> (Agent, UnixStream) {
    let (host_sock, mut agent_sock) = UnixStream::pair().unwrap();
    let console = ConsoleOutput::new(1024);
    console.push(b"serving on /dev/hvc1\n");
    let deadline = Instant::now() + LIVENESS;
    let mut agent = Agent::start(scope, host_sock, console, deadline).unwrap();
    mock_agent_handshake(&mut agent_sock);
    let wait_deadline = Instant::now() + LIVENESS;
    loop {
        match agent.poll(answers).unwrap() {
            PollOutcome::Hello => break,
            PollOutcome::Idle | PollOutcome::Busy => {
                assert!(
                    Instant::now() < wait_deadline,
                    "timed out waiting for Hello"
                );
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
    (agent, agent_sock)
}

fn poll_and_recv(
    agent: &mut Agent,
    answers: &Answers<'_, '_>,
    stream: &mut UnixStream,
) -> (u64, Msg) {
    stream
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let deadline = Instant::now() + LIVENESS;
    let out = loop {
        assert!(Instant::now() < deadline, "timed out waiting for frame");
        let _ = agent.poll(answers).unwrap();
        match read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN) {
            Ok(Some((hdr, msg))) => break (hdr.correlation_id, msg),
            Ok(None) => panic!("unexpected EOF on control stream"),
            Err(_) => thread::sleep(Duration::from_millis(2)),
        }
    };
    stream.set_read_timeout(Some(LIVENESS)).unwrap();
    out
}

fn sample_stat() -> RuntimeFsStat {
    RuntimeFsStat {
        kind: RuntimeFsFileKind::Regular,
        size: 42,
        mode: 0o644,
        uid: 0,
        gid: 0,
        nlink: 1,
        ino: 7,
        atime_ns: 0,
        mtime_ns: 0,
        ctime_ns: 0,
        symlink_target: None,
    }
}

fn sample_notice(id: &str) -> RuntimeMaintenanceNotice {
    RuntimeMaintenanceNotice {
        id: id.into(),
        kind: RuntimeMaintenanceKind::Migrate,
        grace_ms: 5_000,
        reason: Some("host_drain".into()),
    }
}

#[test]
fn an_exec_expired_before_enqueue_times_out_without_writing_to_the_agent() {
    let dir = test_dir("expired-at-admission");
    let socket = dir.path().join("control.sock");
    let server = WardenControlServer::bind(&socket).unwrap();
    let mut client = connect_control_client(&socket);

    let (outbound_tx, outbound_rx) = outbound_channel();
    let mut mux = GuestMux::new(outbound_tx);
    let expired = Instant::now() - (RESULT_MARGIN + Duration::from_millis(200));
    mux.enqueue_exec(
        Destination {
            client_id: 1,
            correlation_id: 7,
        },
        RuntimeExec {
            argv: vec!["/bin/true".into()],
            env: vec![],
            workdir: None,
            timeout_ms: 100,
        },
        expired,
    );

    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        mux.tick_execs(Instant::now(), &answers);
        answers.flush(LIVENESS);
    });

    assert!(mux.active_exec.is_none());
    assert!(mux.exec_queue.is_empty());
    drop(mux);
    assert!(outbound_rx.recv().is_none());

    let (corr_id, msg) = read_control_frame(&mut client);
    assert_eq!(corr_id, 7);
    assert_eq!(
        msg,
        Msg::ExecResult(RuntimeExecResult::Failed {
            code: -110,
            message: "guest agent exec result timed out".into(),
        })
    );
    server.shutdown();
}

#[test]
fn multi_client_correlation_id_remapping_concurrent() {
    let dir = test_dir("mux-multi-client");
    let socket = dir.path().join("control.sock");
    let server = WardenControlServer::bind(&socket).unwrap();
    let mut client1 = connect_control_client(&socket);
    let mut client2 = connect_control_client(&socket);

    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        let (mut agent, mut mock) = start_agent_with_mock(scope, &answers);

        // Both clients use identical correlation_id = 7 concurrently.
        agent.forward(
            Destination {
                client_id: 1,
                correlation_id: 7,
            },
            GuestCommand::FsRequest(RuntimeFsRequest::Stat {
                path: "/one".into(),
                follow_symlinks: true,
                as_root: false,
            }),
            &answers,
        );
        agent.forward(
            Destination {
                client_id: 2,
                correlation_id: 7,
            },
            GuestCommand::NotifyMaintenance(sample_notice("maint-2")),
            &answers,
        );

        let (id_a, msg_a) = read_control_frame(&mut mock);
        let (id_b, msg_b) = read_control_frame(&mut mock);
        assert!(id_a >= 2 && id_b >= 2 && id_a != id_b);

        // Reply out-of-order (second received frame first) and verify each client gets its own reply.
        let reply_for = |msg: &Msg| match msg {
            Msg::FsRequest(_) => Msg::FsResponse(RuntimeFsResponse::Stat(sample_stat())),
            Msg::NotifyMaintenance(_) => Msg::NotifyMaintenanceAck,
            other => panic!("unexpected agent msg: {other:?}"),
        };
        write_frame(&mut mock, id_b, &reply_for(&msg_b)).unwrap();
        write_frame(&mut mock, id_a, &reply_for(&msg_a)).unwrap();

        let (c1_id, c1_msg) = poll_and_recv(&mut agent, &answers, &mut client1);
        assert_eq!(c1_id, 7);
        assert_eq!(
            c1_msg,
            Msg::FsResponse(RuntimeFsResponse::Stat(sample_stat()))
        );
        let (c2_id, c2_msg) = poll_and_recv(&mut agent, &answers, &mut client2);
        assert_eq!(c2_id, 7);
        assert_eq!(c2_msg, Msg::NotifyMaintenanceAck);
        answers.flush(LIVENESS);
    });
    server.shutdown();
}

#[test]
fn priority_lane_preempts_queued_bulk_write_chunks() {
    // 1. Direct deterministic queue test: urgent frames always overtake queued FsWriteChunk burst.
    let (tx, rx) = outbound_channel();
    for i in 0..16u64 {
        tx.push(
            Priority::Normal,
            OutboundFrame {
                id: 10 + i,
                deadline: None,
                msg: Msg::FsWriteChunk {
                    stream_id: 1,
                    data: vec![b'a'; 64],
                    finish: false,
                },
            },
        )
        .unwrap();
    }
    tx.push(
        Priority::High,
        OutboundFrame {
            id: 100,
            deadline: None,
            msg: Msg::NotifyMaintenance(sample_notice("urgent-1")),
        },
    )
    .unwrap();
    tx.push(
        Priority::High,
        OutboundFrame {
            id: 101,
            deadline: None,
            msg: Msg::ExecKill {
                exec_id: 5,
                signo: 9,
            },
        },
    )
    .unwrap();
    tx.push(
        Priority::High,
        OutboundFrame {
            id: 102,
            deadline: None,
            msg: Msg::FsWriteAbort { stream_id: 1 },
        },
    )
    .unwrap();
    tx.push(
        Priority::High,
        OutboundFrame {
            id: 103,
            deadline: None,
            msg: Msg::FsWatchClose { watch_id: 9 },
        },
    )
    .unwrap();

    // First 4 popped frames MUST be the 4 high-priority frames in FIFO order.
    let first = rx.recv().unwrap();
    assert_eq!(first.id, 100);
    assert!(matches!(first.msg, Msg::NotifyMaintenance(_)));
    let second = rx.recv().unwrap();
    assert_eq!(second.id, 101);
    assert!(matches!(second.msg, Msg::ExecKill { .. }));
    let third = rx.recv().unwrap();
    assert_eq!(third.id, 102);
    assert!(matches!(third.msg, Msg::FsWriteAbort { .. }));
    let fourth = rx.recv().unwrap();
    assert_eq!(fourth.id, 103);
    assert!(matches!(fourth.msg, Msg::FsWatchClose { .. }));

    // Followed by the queued bulk write chunks.
    for i in 0..16u64 {
        let bulk = rx.recv().unwrap();
        assert_eq!(bulk.id, 10 + i);
        assert!(matches!(bulk.msg, Msg::FsWriteChunk { .. }));
    }

    // 2. Verify GuestMux assigns Priority::High to NotifyMaintenance / ExecKill / FsWriteAbort / FsWatchClose.
    let dir = test_dir("mux-priority");
    let socket = dir.path().join("control.sock");
    let server = WardenControlServer::bind(&socket).unwrap();
    let (tx2, rx2) = outbound_channel();
    let mut mux = GuestMux::new(tx2);
    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        let dest = Destination {
            client_id: 1,
            correlation_id: 1,
        };
        for _ in 0..8 {
            mux.forward(
                dest,
                GuestCommand::FsWriteChunk {
                    stream_id: 3,
                    data: vec![b'x'; 32],
                    finish: false,
                },
                &answers,
            );
        }
        mux.forward(
            dest,
            GuestCommand::NotifyMaintenance(sample_notice("preempt")),
            &answers,
        );
        mux.forward(
            dest,
            GuestCommand::ExecKill {
                exec_id: 1,
                signo: 15,
            },
            &answers,
        );
    });
    assert!(matches!(rx2.recv().unwrap().msg, Msg::NotifyMaintenance(_)));
    assert!(matches!(rx2.recv().unwrap().msg, Msg::ExecKill { .. }));
    assert!(matches!(rx2.recv().unwrap().msg, Msg::FsWriteChunk { .. }));
    server.shutdown();
}

#[test]
fn fs_read_streaming_and_route_cleanup() {
    let dir = test_dir("mux-fs-read");
    let socket = dir.path().join("control.sock");
    let server = WardenControlServer::bind(&socket).unwrap();
    let mut client = connect_control_client(&socket);

    let (tx, rx) = outbound_channel();
    let mut mux = GuestMux::new(tx);

    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        let dest = Destination {
            client_id: 1,
            correlation_id: 41,
        };
        mux.forward(
            dest,
            GuestCommand::FsRequest(RuntimeFsRequest::Read {
                path: "/data.bin".into(),
                offset: 0,
                max_bytes: 0,
                as_root: false,
            }),
            &answers,
        );
        let frame = rx.recv().unwrap();
        let agent_id = frame.id;
        assert_eq!(mux.active_route_count(), 1);

        let now = Instant::now();
        mux.handle_agent_frame(
            agent_id,
            Msg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id: 9 }),
            now,
            &answers,
        );
        assert_eq!(mux.active_route_count(), 1);

        mux.handle_agent_frame(
            agent_id,
            Msg::FsDataChunk {
                stream_id: 9,
                data: b"hello ".to_vec(),
                eof: false,
            },
            now,
            &answers,
        );
        assert_eq!(mux.active_route_count(), 1);

        mux.handle_agent_frame(
            agent_id,
            Msg::FsDataChunk {
                stream_id: 9,
                data: b"world".to_vec(),
                eof: true,
            },
            now,
            &answers,
        );
        assert_eq!(mux.active_route_count(), 0);
        answers.flush(LIVENESS);
    });

    assert_eq!(
        read_control_frame(&mut client),
        (
            41,
            Msg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id: 9 })
        )
    );
    assert_eq!(
        read_control_frame(&mut client),
        (
            41,
            Msg::FsDataChunk {
                stream_id: 9,
                data: b"hello ".to_vec(),
                eof: false,
            }
        )
    );
    assert_eq!(
        read_control_frame(&mut client),
        (
            41,
            Msg::FsDataChunk {
                stream_id: 9,
                data: b"world".to_vec(),
                eof: true,
            }
        )
    );
    server.shutdown();
}

#[test]
fn fs_write_stream_bounded_tracking_error_routing_and_abort_cleanup() {
    let dir = test_dir("mux-fs-write");
    let socket = dir.path().join("control.sock");
    let server = WardenControlServer::bind(&socket).unwrap();
    let mut client = connect_control_client(&socket);

    let (tx, rx) = outbound_channel();
    let mut mux = GuestMux::new(tx);

    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        let now = Instant::now();

        // Stream 10: WriteOpen -> 100 non-final chunks (bounded to 64) -> finish=true -> cleanup.
        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 1,
            },
            GuestCommand::FsRequest(RuntimeFsRequest::WriteOpen {
                path: "/out.bin".into(),
                atomic: true,
                mode: 0o644,
                create_parents: false,
                as_root: false,
            }),
            &answers,
        );
        let open_id = rx.recv().unwrap().id;
        mux.handle_agent_frame(
            open_id,
            Msg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id: 10 }),
            now,
            &answers,
        );

        for i in 0..100u64 {
            mux.forward(
                Destination {
                    client_id: 1,
                    correlation_id: 100 + i,
                },
                GuestCommand::FsWriteChunk {
                    stream_id: 10,
                    data: vec![b'a'; 8],
                    finish: false,
                },
                &answers,
            );
            let _ = rx.recv().unwrap();
        }
        assert_eq!(
            mux.tracked_write_chunk_count(10),
            MAX_TRACKED_WRITE_CHUNKS_PER_STREAM
        );
        assert_eq!(
            mux.active_route_count(),
            MAX_TRACKED_WRITE_CHUNKS_PER_STREAM
        );

        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 300,
            },
            GuestCommand::FsWriteChunk {
                stream_id: 10,
                data: vec![b'z'],
                finish: true,
            },
            &answers,
        );
        let fin_id = rx.recv().unwrap().id;
        mux.handle_agent_frame(
            fin_id,
            Msg::FsResponse(RuntimeFsResponse::Ok),
            now,
            &answers,
        );
        assert_eq!(mux.tracked_write_chunk_count(10), 0);
        assert_eq!(mux.active_route_count(), 0);

        // Stream 11: non-final chunk error routes back to client and cleans up stream 11.
        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 401,
            },
            GuestCommand::FsWriteChunk {
                stream_id: 11,
                data: vec![1, 2, 3],
                finish: false,
            },
            &answers,
        );
        let chunk_err_id = rx.recv().unwrap().id;
        mux.handle_agent_frame(
            chunk_err_id,
            Msg::Error {
                code: -28,
                message: "no space left".into(),
            },
            now,
            &answers,
        );
        assert_eq!(mux.tracked_write_chunk_count(11), 0);
        assert_eq!(mux.active_route_count(), 0);

        // Stream 12: non-final chunks followed by FsWriteAbort cleans up all tracked chunks.
        for i in 0..5u64 {
            mux.forward(
                Destination {
                    client_id: 1,
                    correlation_id: 500 + i,
                },
                GuestCommand::FsWriteChunk {
                    stream_id: 12,
                    data: vec![0; 4],
                    finish: false,
                },
                &answers,
            );
            let _ = rx.recv().unwrap();
        }
        assert_eq!(mux.tracked_write_chunk_count(12), 5);
        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 599,
            },
            GuestCommand::FsWriteAbort { stream_id: 12 },
            &answers,
        );
        let abort_id = rx.recv().unwrap().id;
        mux.handle_agent_frame(
            abort_id,
            Msg::FsResponse(RuntimeFsResponse::Ok),
            now,
            &answers,
        );
        assert_eq!(mux.tracked_write_chunk_count(12), 0);
        assert_eq!(mux.active_route_count(), 0);

        answers.flush(LIVENESS);
    });

    assert_eq!(
        read_control_frame(&mut client),
        (
            1,
            Msg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id: 10 })
        )
    );
    assert_eq!(
        read_control_frame(&mut client),
        (300, Msg::FsResponse(RuntimeFsResponse::Ok))
    );
    assert_eq!(
        read_control_frame(&mut client),
        (
            401,
            Msg::Error {
                code: -28,
                message: "no space left".into(),
            }
        )
    );
    assert_eq!(
        read_control_frame(&mut client),
        (599, Msg::FsResponse(RuntimeFsResponse::Ok))
    );
    server.shutdown();
}

#[test]
fn fs_watch_streaming_close_and_disconnect_auto_close() {
    let dir = test_dir("mux-fs-watch");
    let socket = dir.path().join("control.sock");
    let server = WardenControlServer::bind(&socket).unwrap();
    let mut client1 = connect_control_client(&socket);
    let client2 = connect_control_client(&socket);

    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        let (mut agent, mut mock) = start_agent_with_mock(scope, &answers);

        // Client 1 opens watch 42, receives an event, and explicitly closes it.
        agent.forward(
            Destination {
                client_id: 1,
                correlation_id: 11,
            },
            GuestCommand::FsRequest(RuntimeFsRequest::WatchOpen {
                path: "/watched".into(),
                recursive: false,
                as_root: false,
            }),
            &answers,
        );
        let (open1_id, _) = read_control_frame(&mut mock);
        write_frame(
            &mut mock,
            open1_id,
            &Msg::FsResponse(RuntimeFsResponse::WatchOpened { watch_id: 42 }),
        )
        .unwrap();
        let watch_ev = RuntimeFsWatchEvent {
            watch_id: 42,
            seq: 1,
            kind: RuntimeFsWatchEventKind::Created,
            path: "/watched/a.txt".into(),
            old_path: None,
            is_dir: false,
        };
        write_frame(&mut mock, 0, &Msg::FsWatchEvent(watch_ev.clone())).unwrap();

        assert_eq!(
            poll_and_recv(&mut agent, &answers, &mut client1),
            (
                11,
                Msg::FsResponse(RuntimeFsResponse::WatchOpened { watch_id: 42 })
            )
        );
        assert_eq!(
            poll_and_recv(&mut agent, &answers, &mut client1),
            (0, Msg::FsWatchEvent(watch_ev))
        );

        agent.forward(
            Destination {
                client_id: 1,
                correlation_id: 12,
            },
            GuestCommand::FsWatchClose { watch_id: 42 },
            &answers,
        );
        let (close1_id, close1_msg) = read_control_frame(&mut mock);
        assert_eq!(close1_msg, Msg::FsWatchClose { watch_id: 42 });
        write_frame(
            &mut mock,
            close1_id,
            &Msg::FsResponse(RuntimeFsResponse::Ok),
        )
        .unwrap();
        assert_eq!(
            poll_and_recv(&mut agent, &answers, &mut client1),
            (12, Msg::FsResponse(RuntimeFsResponse::Ok))
        );

        // Client 2 opens watch 43, then disconnects; next watch event triggers auto FsWatchClose!
        agent.forward(
            Destination {
                client_id: 2,
                correlation_id: 21,
            },
            GuestCommand::FsRequest(RuntimeFsRequest::WatchOpen {
                path: "/other".into(),
                recursive: true,
                as_root: false,
            }),
            &answers,
        );
        let (open2_id, _) = read_control_frame(&mut mock);
        write_frame(
            &mut mock,
            open2_id,
            &Msg::FsResponse(RuntimeFsResponse::WatchOpened { watch_id: 43 }),
        )
        .unwrap();
        // Disconnect client 2 before polling so WatchOpened / FsWatchEvent write returns Ok(false).
        drop(client2);
        let wait_drop = Instant::now() + LIVENESS;
        while server.connected_clients() > 1 && Instant::now() < wait_drop {
            thread::sleep(Duration::from_millis(5));
        }

        let watch_ev2 = RuntimeFsWatchEvent {
            watch_id: 43,
            seq: 1,
            kind: RuntimeFsWatchEventKind::Modified,
            path: "/other/f".into(),
            old_path: None,
            is_dir: false,
        };
        write_frame(&mut mock, 0, &Msg::FsWatchEvent(watch_ev2)).unwrap();

        // Poll until the monitor automatically sends FsWatchClose { watch_id: 43 } to the agent.
        let (auto_close_id, auto_close_msg) = {
            let mut got = None;
            let dl = Instant::now() + LIVENESS;
            mock.set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            while Instant::now() < dl {
                let _ = agent.poll(&answers).unwrap();
                if let Ok(Some((hdr, msg))) = read_frame(&mut mock, DEFAULT_MAX_FRAME_PAYLOAD_LEN) {
                    got = Some((hdr.correlation_id, msg));
                    break;
                }
            }
            got.expect("expected automatic FsWatchClose on client disconnect")
        };
        assert!(auto_close_id >= 2);
        assert_eq!(auto_close_msg, Msg::FsWatchClose { watch_id: 43 });
        answers.flush(LIVENESS);
    });
    server.shutdown();
}

#[test]
fn exec_handle_streaming_subscribe_poll_output_and_kill() {
    let dir = test_dir("mux-exec-handle");
    let socket = dir.path().join("control.sock");
    let server = WardenControlServer::bind(&socket).unwrap();
    let mut client = connect_control_client(&socket);

    let (tx, rx) = outbound_channel();
    let mut mux = GuestMux::new(tx);

    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        let now = Instant::now();

        // 1. ExecStart(stream=true): route stays open after ExecStarted until Done.
        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 10,
            },
            GuestCommand::ExecStart(RuntimeExecStart {
                exec: RuntimeExec {
                    argv: vec!["/bin/echo".into(), "hi".into()],
                    env: vec![],
                    workdir: None,
                    timeout_ms: 5_000,
                },
                detached: false,
                stream: true,
                max_output_buffer_bytes: 0,
                stdin: None,
            }),
            &answers,
        );
        let start_id = rx.recv().unwrap().id;
        mux.handle_agent_frame(
            start_id,
            Msg::ExecStarted {
                exec_id: 1,
                pid: 42,
            },
            now,
            &answers,
        );
        assert_eq!(mux.active_route_count(), 1);
        mux.handle_agent_frame(
            start_id,
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Chunk {
                exec_id: 1,
                stream: RuntimeExecStreamKind::Stdout,
                offset: 0,
                data: b"hi\n".to_vec(),
            }),
            now,
            &answers,
        );
        assert_eq!(mux.active_route_count(), 1);
        mux.handle_agent_frame(
            start_id,
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Done {
                exec_id: 1,
                state: RuntimeExecState::Exited {
                    exit_code: 0,
                    signal: None,
                },
            }),
            now,
            &answers,
        );
        assert_eq!(mux.active_route_count(), 0);

        // 2. ExecSubscribe: multi-frame ExecStreamEvent until Done.
        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 11,
            },
            GuestCommand::ExecSubscribe {
                exec_id: 1,
                stdout_offset: 0,
                stderr_offset: 0,
            },
            &answers,
        );
        let sub_id = rx.recv().unwrap().id;
        mux.handle_agent_frame(
            sub_id,
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Truncated {
                exec_id: 1,
                stream: RuntimeExecStreamKind::Stdout,
                dropped_until: 4,
            }),
            now,
            &answers,
        );
        assert_eq!(mux.active_route_count(), 1);
        mux.handle_agent_frame(
            sub_id,
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Done {
                exec_id: 1,
                state: RuntimeExecState::Exited {
                    exit_code: 0,
                    signal: None,
                },
            }),
            now,
            &answers,
        );
        assert_eq!(mux.active_route_count(), 0);

        // 3. ExecPoll, ExecOutput, ExecKill single replies.
        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 12,
            },
            GuestCommand::ExecPoll { exec_id: 1 },
            &answers,
        );
        let poll_id = rx.recv().unwrap().id;
        mux.handle_agent_frame(
            poll_id,
            Msg::ExecStatus(RuntimeExecStatus {
                exec_id: 1,
                state: RuntimeExecState::Running { pid: 42 },
                stdout_bytes: 3,
                stderr_bytes: 0,
                stdout_dropped_bytes: 0,
                stderr_dropped_bytes: 0,
            }),
            now,
            &answers,
        );

        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 13,
            },
            GuestCommand::ExecOutput {
                exec_id: 1,
                stdout_offset: 0,
                stderr_offset: 0,
                max_bytes: 1024,
            },
            &answers,
        );
        let out_id = rx.recv().unwrap().id;
        mux.handle_agent_frame(
            out_id,
            Msg::ExecOutputSlice(RuntimeExecOutputSlice {
                exec_id: 1,
                stdout: b"hi\n".to_vec(),
                stdout_offset: 0,
                stdout_next_offset: 3,
                stderr: vec![],
                stderr_offset: 0,
                stderr_next_offset: 0,
                done: true,
            }),
            now,
            &answers,
        );

        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 14,
            },
            GuestCommand::ExecKill {
                exec_id: 1,
                signo: 15,
            },
            &answers,
        );
        let kill_id = rx.recv().unwrap().id;
        mux.handle_agent_frame(kill_id, Msg::ExecKillAck, now, &answers);
        assert_eq!(mux.active_route_count(), 0);

        answers.flush(LIVENESS);
    });

    assert_eq!(
        read_control_frame(&mut client),
        (
            10,
            Msg::ExecStarted {
                exec_id: 1,
                pid: 42
            }
        )
    );
    assert!(matches!(
        read_control_frame(&mut client),
        (
            10,
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Chunk { .. })
        )
    ));
    assert!(matches!(
        read_control_frame(&mut client),
        (
            10,
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Done { .. })
        )
    ));
    assert!(matches!(
        read_control_frame(&mut client),
        (
            11,
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Truncated { .. })
        )
    ));
    assert!(matches!(
        read_control_frame(&mut client),
        (
            11,
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Done { .. })
        )
    ));
    assert!(matches!(
        read_control_frame(&mut client),
        (12, Msg::ExecStatus(_))
    ));
    assert!(matches!(
        read_control_frame(&mut client),
        (13, Msg::ExecOutputSlice(_))
    ));
    assert_eq!(read_control_frame(&mut client), (14, Msg::ExecKillAck));
    server.shutdown();
}

#[test]
fn agent_disconnect_fails_all_pending_routes_cleanly() {
    let dir = test_dir("mux-disconnect");
    let socket = dir.path().join("control.sock");
    let server = WardenControlServer::bind(&socket).unwrap();
    let mut client = connect_control_client(&socket);

    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        let (mut agent, mock) = start_agent_with_mock(scope, &answers);

        agent.enqueue_exec(
            Destination {
                client_id: 1,
                correlation_id: 1,
            },
            RuntimeExec {
                argv: vec!["/bin/sleep".into(), "60".into()],
                env: vec![],
                workdir: None,
                timeout_ms: 60_000,
            },
            Instant::now(),
        );
        agent.forward(
            Destination {
                client_id: 1,
                correlation_id: 2,
            },
            GuestCommand::NotifyMaintenance(sample_notice("drain")),
            &answers,
        );
        agent.forward(
            Destination {
                client_id: 1,
                correlation_id: 3,
            },
            GuestCommand::FsWriteChunk {
                stream_id: 7,
                data: vec![1, 2, 3],
                finish: false,
            },
            &answers,
        );
        agent.forward(
            Destination {
                client_id: 1,
                correlation_id: 4,
            },
            GuestCommand::FsWriteChunk {
                stream_id: 7,
                data: vec![4],
                finish: true,
            },
            &answers,
        );
        let _ = agent.poll(&answers).unwrap();

        // Simulate abrupt guest-agent channel disconnect.
        drop(mock);
        let deadline = Instant::now() + LIVENESS;
        loop {
            match agent.poll(&answers) {
                Err(_) => {
                    agent.fail_pending(&answers, "guest agent disconnected");
                    break;
                }
                Ok(_) => {
                    assert!(Instant::now() < deadline, "expected agent disconnect");
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
        answers.flush(LIVENESS);
    });

    // Expect 3 failures (corr 1 Exec, corr 2 NotifyMaintenance, corr 4 FsWriteChunk finish=true).
    // Non-final FsWriteChunk (corr 3) must NOT emit a spurious error.
    let mut received = std::collections::HashMap::new();
    for _ in 0..3 {
        let (id, msg) = read_control_frame(&mut client);
        received.insert(id, msg);
    }
    assert_eq!(
        received.get(&1),
        Some(&Msg::ExecResult(RuntimeExecResult::Failed {
            code: -5,
            message: "guest agent disconnected".into(),
        }))
    );
    assert_eq!(
        received.get(&2),
        Some(&Msg::Error {
            code: -5,
            message: "guest agent disconnected".into(),
        })
    );
    assert_eq!(
        received.get(&4),
        Some(&Msg::Error {
            code: -5,
            message: "guest agent disconnected".into(),
        })
    );
    assert!(!received.contains_key(&3));
    server.shutdown();
}

#[test]
fn fs_write_chunk_queue_overflow_poisons_stream_and_aborts_guest_stream() {
    let dir = test_dir("mux-write-overflow");
    let socket = dir.path().join("control.sock");
    let server = WardenControlServer::bind(&socket).unwrap();
    let mut client = connect_control_client(&socket);

    let (outbound_tx, outbound_rx) = super::super::outbound::outbound_channel();
    let mut mux = GuestMux::new(outbound_tx);

    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        // Saturate the normal outbound lane (512 frames).
        for i in 0..512u64 {
            mux.forward(
                Destination {
                    client_id: 1,
                    correlation_id: 1000 + i,
                },
                GuestCommand::FsWriteChunk {
                    stream_id: 99,
                    data: vec![b'a'],
                    finish: false,
                },
                &answers,
            );
        }

        // The 513th chunk overflows Priority::Normal: must reply -EAGAIN (-11),
        // enqueue high-priority FsWriteAbort { stream_id: 99 }, and poison stream 99.
        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 2001,
            },
            GuestCommand::FsWriteChunk {
                stream_id: 99,
                data: vec![b'b'],
                finish: false,
            },
            &answers,
        );

        // Drain the first frame from the outbound queue — it MUST be the high-priority
        // FsWriteAbort ahead of all 512 queued bulk chunks!
        let first = outbound_rx.recv().expect("expected high-priority abort");
        assert_eq!(first.msg, Msg::FsWriteAbort { stream_id: 99 });

        // Even now that space exists in Priority::Normal, subsequent chunks (including
        // finish: true) for poisoned stream 99 MUST be rejected without reaching the guest.
        let before = outbound_rx.recv().expect("drain one normal slot");
        assert!(matches!(
            before.msg,
            Msg::FsWriteChunk {
                stream_id: 99,
                finish: false,
                ..
            }
        ));
        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 2002,
            },
            GuestCommand::FsWriteChunk {
                stream_id: 99,
                data: vec![b'c'],
                finish: false,
            },
            &answers,
        );
        mux.forward(
            Destination {
                client_id: 1,
                correlation_id: 2003,
            },
            GuestCommand::FsWriteChunk {
                stream_id: 99,
                data: vec![b'd'],
                finish: true,
            },
            &answers,
        );

        answers.flush(LIVENESS);
    });

    // Verify none of the remaining queued outbound frames is finish: true or data 'c'/'d'.
    for _ in 0..511 {
        let frame = outbound_rx.recv().expect("queued bulk chunk");
        assert_eq!(
            frame.msg,
            Msg::FsWriteChunk {
                stream_id: 99,
                data: vec![b'a'],
                finish: false,
            }
        );
    }

    // Client received -11 (-EAGAIN) for the overflowed chunk and both rejected follow-ups.
    for expected_corr in [2001u64, 2002, 2003] {
        let (corr, msg) = read_control_frame(&mut client);
        assert_eq!(corr, expected_corr);
        assert!(
            matches!(msg, Msg::Error { code: -11, .. }),
            "expected -EAGAIN for corr {expected_corr}, got {msg:?}"
        );
    }
    server.shutdown();
}
