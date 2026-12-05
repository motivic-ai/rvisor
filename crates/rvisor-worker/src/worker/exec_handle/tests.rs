use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    Attempt, JobId, JobLimits, JobRuntime, PROTOCOL_VERSION, PlacementEpoch,
    RuntimeControlMessage as WMsg, RuntimeExec, RuntimeExecOutputSlice, RuntimeExecStart,
    RuntimeExecState, RuntimeExecStatus, RuntimeExecStreamEvent, RuntimeExecStreamKind,
    WorkerExecHandleOp, WorkerExecHandleRequest, WorkerExecHandleResult, WorkerMessage,
};
use tempfile::TempDir;

use crate::exposure::LocalSnapshotBackend;
use crate::journal::ActiveSandboxRecord;
use crate::supervisor::SandboxControl;
use crate::wire::{
    FrameRead, FrameWriter, WardenFrameReader, read_worker_frame, write_warden_frame_with_version,
};

use super::super::state::ActiveSandboxEntry;
use super::super::tests::{TestTempDir, make_test_shared, test_worker_state};
use super::handle;

fn register_sandbox(
    shared: &super::super::WorkerShared,
    job_id: JobId,
    epoch: PlacementEpoch,
    runtime: JobRuntime,
    socket_path: PathBuf,
) {
    let control = Arc::new(SandboxControl::new());
    control.mark_ready();
    let entry = ActiveSandboxEntry {
        record: ActiveSandboxRecord {
            job_id,
            request_id: [1; 16],
            attempt: Attempt(1),
            epoch,
            worker_id: 1,
            limits: JobLimits {
                cpu_millis: 1000,
                memory_mib: 512,
            },
            deadline_unix_ms: u64::MAX,
            control_socket_path: socket_path,
            exit_journal_path: PathBuf::new(),
            runtime,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        },
        control,
        console: None,
        tenant_id: 1,
        is_checkpointable: true,
        has_gpu: false,
        gpu_vram_mib: 0,
        vivid_cpu_tag: None,
    };
    let mut state = shared.state.lock().unwrap();
    state.sandboxes.insert(job_id, entry);
}

fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).expect("connect loopback");
    let (server, _) = listener.accept().expect("accept loopback");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    (client, server)
}

fn run_mock_warden(
    sock_path: PathBuf,
    stop: Arc<AtomicBool>,
    captured_stdin: Arc<std::sync::Mutex<Option<Vec<u8>>>>,
) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(&sock_path).expect("bind mock warden socket");
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            let (mut stream, _) = match listener.accept() {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();

            let mut reader = WardenFrameReader::new();
            let Ok(FrameRead::Frame(hello_hdr, WMsg::Hello { .. })) = reader.read_next(&mut stream)
            else {
                continue;
            };
            let _ = write_warden_frame_with_version(
                &mut stream,
                PROTOCOL_VERSION,
                &WMsg::HelloAck {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                },
                hello_hdr.correlation_id,
            );

            let Ok(FrameRead::Frame(req_hdr, req_msg)) = reader.read_next(&mut stream) else {
                continue;
            };
            match req_msg {
                WMsg::ExecStart(start) => {
                    *captured_stdin.lock().unwrap() = start.stdin;
                    let _ = write_warden_frame_with_version(
                        &mut stream,
                        PROTOCOL_VERSION,
                        &WMsg::ExecStarted {
                            exec_id: 77,
                            pid: 4242,
                        },
                        req_hdr.correlation_id,
                    );
                }
                WMsg::ExecPoll { exec_id } => {
                    let _ = write_warden_frame_with_version(
                        &mut stream,
                        PROTOCOL_VERSION,
                        &WMsg::ExecStatus(RuntimeExecStatus {
                            exec_id,
                            state: RuntimeExecState::Running { pid: 4242 },
                            stdout_bytes: 12,
                            stderr_bytes: 3,
                            stdout_dropped_bytes: 0,
                            stderr_dropped_bytes: 0,
                        }),
                        req_hdr.correlation_id,
                    );
                }
                WMsg::ExecOutput {
                    exec_id,
                    stdout_offset,
                    stderr_offset,
                    ..
                } => {
                    let _ = write_warden_frame_with_version(
                        &mut stream,
                        PROTOCOL_VERSION,
                        &WMsg::ExecOutputSlice(RuntimeExecOutputSlice {
                            exec_id,
                            stdout: b"hello\n".to_vec(),
                            stdout_offset,
                            stdout_next_offset: stdout_offset + 6,
                            stderr: b"warn".to_vec(),
                            stderr_offset,
                            stderr_next_offset: stderr_offset + 4,
                            done: false,
                        }),
                        req_hdr.correlation_id,
                    );
                }
                WMsg::ExecKill { .. } => {
                    let _ = write_warden_frame_with_version(
                        &mut stream,
                        PROTOCOL_VERSION,
                        &WMsg::ExecKillAck,
                        req_hdr.correlation_id,
                    );
                }
                WMsg::ExecSubscribe { exec_id: 999, .. } => {
                    // Quiet stream: stay open without sending events until worker drops the UnixStream.
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                    let mut buf = [0u8; 1];
                    while !stop.load(Ordering::Acquire) {
                        match std::io::Read::read(&mut stream, &mut buf) {
                            Ok(0) => break,
                            Ok(_) => continue,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::TimedOut
                                        | std::io::ErrorKind::WouldBlock
                                        | std::io::ErrorKind::Interrupted
                                ) => {}
                            Err(_) => break,
                        }
                    }
                }
                WMsg::ExecSubscribe { exec_id, .. } => {
                    let events = [
                        RuntimeExecStreamEvent::Chunk {
                            exec_id,
                            stream: RuntimeExecStreamKind::Stdout,
                            offset: 0,
                            data: b"line1\n".to_vec(),
                        },
                        RuntimeExecStreamEvent::Truncated {
                            exec_id,
                            stream: RuntimeExecStreamKind::Stderr,
                            dropped_until: 64,
                        },
                        RuntimeExecStreamEvent::Done {
                            exec_id,
                            state: RuntimeExecState::Exited {
                                exit_code: 0,
                                signal: None,
                            },
                        },
                    ];
                    for ev in events {
                        let _ = write_warden_frame_with_version(
                            &mut stream,
                            PROTOCOL_VERSION,
                            &WMsg::ExecStreamEvent(ev),
                            req_hdr.correlation_id,
                        );
                    }
                }
                _ => {}
            }
        }
    })
}

#[test]
fn exec_handle_bridge_proxies_start_poll_output_kill_and_stream() {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("warden.sock");
    let stop = Arc::new(AtomicBool::new(false));
    let captured_stdin = Arc::new(std::sync::Mutex::new(None));
    let warden = run_mock_warden(
        sock_path.clone(),
        Arc::clone(&stop),
        Arc::clone(&captured_stdin),
    );

    let tmp = TestTempDir::new("rvisor-worker-exec-handle");
    let shared = make_test_shared(
        &tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    );
    let job_id = JobId::new(1, 55);
    let epoch = PlacementEpoch(3);
    register_sandbox(&shared, job_id, epoch, JobRuntime::Warden, sock_path);

    let call_unary = |op: WorkerExecHandleOp, corr: u64| -> WorkerExecHandleResult {
        let (mut client, server) = tcp_pair();
        let writer = FrameWriter::with_protocol_version(server, PROTOCOL_VERSION);
        handle(
            &shared,
            &writer,
            corr,
            WorkerExecHandleRequest {
                job_id,
                epoch,
                op,
                auth: [0; 32],
            },
            true,
        )
        .expect("handle unary");
        drop(writer);
        let (hdr, msg) = read_worker_frame(&mut client)
            .expect("read frame")
            .expect("some frame");
        assert_eq!(hdr.correlation_id, corr);
        match msg {
            WorkerMessage::ExecHandleResponse(resp) => {
                assert_eq!(resp.job_id, job_id);
                resp.result
            }
            other => panic!("unexpected reply: {other:?}"),
        }
    };

    // 1. Start
    let start_res = call_unary(
        WorkerExecHandleOp::Start(RuntimeExecStart {
            exec: RuntimeExec {
                argv: vec!["/bin/echo".into(), "hi".into()],
                env: Vec::new(),
                workdir: None,
                timeout_ms: 5_000,
            },
            detached: true,
            stream: true,
            max_output_buffer_bytes: 0,
            stdin: Some(b"hello from worker\n".to_vec()),
        }),
        10,
    );
    assert_eq!(
        start_res,
        WorkerExecHandleResult::Started {
            exec_id: 77,
            pid: 4242,
        }
    );
    assert_eq!(
        *captured_stdin.lock().unwrap(),
        Some(b"hello from worker\n".to_vec())
    );

    // 2. Poll
    let poll_res = call_unary(WorkerExecHandleOp::Poll { exec_id: 77 }, 11);
    assert_eq!(
        poll_res,
        WorkerExecHandleResult::Status(RuntimeExecStatus {
            exec_id: 77,
            state: RuntimeExecState::Running { pid: 4242 },
            stdout_bytes: 12,
            stderr_bytes: 3,
            stdout_dropped_bytes: 0,
            stderr_dropped_bytes: 0,
        })
    );

    // 3. Output slice
    let out_res = call_unary(
        WorkerExecHandleOp::Output {
            exec_id: 77,
            stdout_offset: 0,
            stderr_offset: 0,
            max_bytes: 1024,
        },
        12,
    );
    assert_eq!(
        out_res,
        WorkerExecHandleResult::Output(RuntimeExecOutputSlice {
            exec_id: 77,
            stdout: b"hello\n".to_vec(),
            stdout_offset: 0,
            stdout_next_offset: 6,
            stderr: b"warn".to_vec(),
            stderr_offset: 0,
            stderr_next_offset: 4,
            done: false,
        })
    );

    // 4. Kill
    let kill_res = call_unary(
        WorkerExecHandleOp::Kill {
            exec_id: 77,
            signo: 15,
        },
        13,
    );
    assert_eq!(kill_res, WorkerExecHandleResult::KillAck);

    // 5. Subscribe -> Subscribed + Chunk + Truncated + Done
    let (mut client, server) = tcp_pair();
    let writer = FrameWriter::with_protocol_version(server, PROTOCOL_VERSION);
    let shared_bg = Arc::clone(&shared);
    let bg = thread::spawn(move || {
        handle(
            &shared_bg,
            &writer,
            14,
            WorkerExecHandleRequest {
                job_id,
                epoch,
                op: WorkerExecHandleOp::Subscribe {
                    exec_id: 77,
                    stdout_offset: 0,
                    stderr_offset: 0,
                },
                auth: [0; 32],
            },
            true,
        )
        .expect("handle subscribe");
    });

    let (_, first) = read_worker_frame(&mut client).unwrap().unwrap();
    assert_eq!(
        first,
        WorkerMessage::ExecHandleResponse(rvisor_protocol::WorkerExecHandleResponse {
            job_id,
            result: WorkerExecHandleResult::Subscribed,
        })
    );

    let mut streamed = Vec::new();
    while let Some((_, msg)) = read_worker_frame(&mut client).unwrap() {
        match msg {
            WorkerMessage::ExecStreamEvent(ev) => {
                let done = matches!(ev, RuntimeExecStreamEvent::Done { .. });
                streamed.push(ev);
                if done {
                    break;
                }
            }
            other => panic!("unexpected stream frame: {other:?}"),
        }
    }
    bg.join().unwrap();

    assert_eq!(streamed.len(), 3);
    assert_eq!(
        streamed[0],
        RuntimeExecStreamEvent::Chunk {
            exec_id: 77,
            stream: RuntimeExecStreamKind::Stdout,
            offset: 0,
            data: b"line1\n".to_vec(),
        }
    );
    assert_eq!(
        streamed[1],
        RuntimeExecStreamEvent::Truncated {
            exec_id: 77,
            stream: RuntimeExecStreamKind::Stderr,
            dropped_until: 64,
        }
    );
    assert_eq!(
        streamed[2],
        RuntimeExecStreamEvent::Done {
            exec_id: 77,
            state: RuntimeExecState::Exited {
                exit_code: 0,
                signal: None,
            },
        }
    );

    stop.store(true, Ordering::Release);
    warden.join().unwrap();
}

#[test]
fn exec_handle_bridge_rejects_unauthorized_bare_and_stale_epoch() {
    let tmp = TestTempDir::new("rvisor-worker-exec-handle-err");
    let shared = make_test_shared(
        &tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    );
    let bare_job = JobId::new(1, 88);
    register_sandbox(
        &shared,
        bare_job,
        PlacementEpoch(2),
        JobRuntime::Bare,
        PathBuf::new(),
    );

    let run_req = |job_id: JobId, epoch: PlacementEpoch, authorized: bool| {
        let (mut client, server) = tcp_pair();
        let writer = FrameWriter::with_protocol_version(server, PROTOCOL_VERSION);
        handle(
            &shared,
            &writer,
            1,
            WorkerExecHandleRequest {
                job_id,
                epoch,
                op: WorkerExecHandleOp::Poll { exec_id: 1 },
                auth: [0; 32],
            },
            authorized,
        )
        .expect("handle");
        drop(writer);
        let (_, msg) = read_worker_frame(&mut client).unwrap().unwrap();
        match msg {
            WorkerMessage::ExecHandleResponse(r) => r.result,
            other => panic!("unexpected: {other:?}"),
        }
    };

    // Unauthorized -> -3
    assert!(matches!(
        run_req(bare_job, PlacementEpoch(2), false),
        WorkerExecHandleResult::Error { code: -3, .. }
    ));

    // Stale epoch -> -116
    assert!(matches!(
        run_req(bare_job, PlacementEpoch(1), true),
        WorkerExecHandleResult::Error { code: -116, .. }
    ));

    // Bare runtime -> -95
    assert!(matches!(
        run_req(bare_job, PlacementEpoch(2), true),
        WorkerExecHandleResult::Error { code: -95, .. }
    ));
}

#[test]
fn exec_handle_subscribe_exits_promptly_when_peer_disconnects_on_quiet_stream() {
    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("warden-quiet.sock");
    let stop = Arc::new(AtomicBool::new(false));
    let captured_stdin = Arc::new(std::sync::Mutex::new(None));
    let warden = run_mock_warden(
        sock_path.clone(),
        Arc::clone(&stop),
        Arc::clone(&captured_stdin),
    );

    let tmp = TestTempDir::new("rvisor-worker-exec-handle-quiet");
    let shared = make_test_shared(
        &tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    );
    let job_id = JobId::new(1, 99);
    let epoch = PlacementEpoch(4);
    register_sandbox(&shared, job_id, epoch, JobRuntime::Warden, sock_path);

    let (mut client, server) = tcp_pair();
    let writer = FrameWriter::with_protocol_version(server, PROTOCOL_VERSION);
    let shared_bg = Arc::clone(&shared);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let bg = thread::spawn(move || {
        let res = handle(
            &shared_bg,
            &writer,
            10,
            WorkerExecHandleRequest {
                job_id,
                epoch,
                op: WorkerExecHandleOp::Subscribe {
                    exec_id: 999,
                    stdout_offset: 0,
                    stderr_offset: 0,
                },
                auth: [0; 32],
            },
            true,
        );
        let _ = done_tx.send(res);
    });

    let (_, first) = read_worker_frame(&mut client).unwrap().unwrap();
    assert_eq!(
        first,
        WorkerMessage::ExecHandleResponse(rvisor_protocol::WorkerExecHandleResponse {
            job_id,
            result: WorkerExecHandleResult::Subscribed,
        })
    );

    // Close the client while the mock warden emits no events; run_subscribe must
    // detect the peer disconnect on FrameRead::Timeout and return promptly.
    drop(client);
    let res = done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("run_subscribe should exit promptly when peer disconnects on quiet stream");
    res.expect("handle subscribe clean exit");
    bg.join().unwrap();

    stop.store(true, Ordering::Release);
    warden.join().unwrap();
}
