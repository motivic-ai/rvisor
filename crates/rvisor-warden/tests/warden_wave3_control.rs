#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end Linux integration tests for Wave 3A control-socket wiring (`#2893`, `#2894`, `#2903`):
//! 1. Direct sandbox FS CRUD, atomic streaming writes, streaming reads, and live VFS watch over
//!    the real warden Unix control socket.
//! 2. Managed `ExecHandle` (`ExecStart`, `ExecPoll`, `ExecOutput`, `ExecSubscribe`, `ExecKill`)
//!    over the real warden Unix control socket.
//! 3. `NotifyMaintenance` over the real warden Unix control socket triggering `/run/rvisor/signal`
//!    and `/run/rvisor/maintenance` inside the guest.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore};
use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
use rvisor_protocol::{
    Attempt, ExitReason, FrameHeader, JobId, PlacementEpoch, RuntimeControlMessage, RuntimeExec,
    RuntimeExecStart, RuntimeExecState, RuntimeExecStreamEvent, RuntimeExecStreamKind,
    RuntimeFsFileKind, RuntimeFsRequest, RuntimeFsResponse, RuntimeMaintenanceKind,
    RuntimeMaintenanceNotice, RuntimeStartColdBoot, RuntimeTerminate,
};
use rvisor_warden::cli::ControlSocketArgs;
use rvisor_warden::control::run_control_socket;
use rvisor_warden::runtime::PlatformBackend;

#[path = "common/busybox.rs"]
mod common;

const SOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TEST_OP_TIMEOUT: Duration = Duration::from_secs(15);

fn connect_with_retry(sock: &Path, timeout: Duration) -> UnixStream {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(sock) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .expect("set read timeout");
                stream
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .expect("set write timeout");
                return stream;
            }
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
            Err(err) => panic!(
                "rvisor-warden did not bind control socket {} within {timeout:?}: {err}",
                sock.display()
            ),
        }
    }
}

fn send_msg(stream: &mut UnixStream, corr_id: u64, msg: &RuntimeControlMessage) {
    let frame = msg.encode_frame(corr_id).expect("encode control frame");
    stream.write_all(&frame).expect("write control frame");
}

fn recv_msg(stream: &mut UnixStream) -> (FrameHeader, RuntimeControlMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read frame header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read frame payload");
        full.extend_from_slice(&payload);
    }
    RuntimeControlMessage::decode_frame(&full).expect("decode warden frame")
}

type WardenThreadHandle = thread::JoinHandle<
    Result<rvisor_warden::control::ControlRunOutcome, rvisor_warden::error::WardenError>,
>;

fn start_busybox_warden(
    tmp: &tempfile::TempDir,
    applets: &[&str],
    init_script: &str,
) -> Option<(WardenThreadHandle, UnixStream, std::path::PathBuf)> {
    let elf = common::busybox()?;
    let root = common::RootDir::with_busybox(&elf, applets);
    let tmp_dir = root.0.join("tmp");
    fs::create_dir_all(&tmp_dir).unwrap();
    fs::set_permissions(&tmp_dir, fs::Permissions::from_mode(0o777)).unwrap();

    let blob_dir = tmp.path().join("blobs");
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let cfg = ImageConfig {
        entrypoint: vec!["/bin/sh".into()],
        cmd: vec![],
        env: vec!["PATH=/bin".into(), "HOME=/".into()],
        working_dir: "/".into(),
        user: String::new(),
    };
    let image_id = ingest_dir(store.as_ref(), &root.0, cfg, &IngestOptions::default())
        .expect("ingest busybox rootfs")
        .image_id;
    let spec = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/sh".into(), "-c".into(), init_script.into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions::default(),
    };
    let (spec_blob, _) = store.put_cold_boot_spec(&spec).unwrap();

    let sock_path = tmp.path().join("warden.sock");
    let journal_path = tmp.path().join("exit.journal");
    let args = ControlSocketArgs {
        control_socket: sock_path.clone(),
        blob_dir,
        exit_journal: journal_path,
        pager_socket: None,
        platform: PlatformBackend::Auto,
        nic_socket: None,
        net_policy_enforced: false,
        data_socket: None,
        data_worker_socket: None,
        data_namespace: None,
        guest_cgroup: None,
        gpus: None,
        gpu_resume_stall_ms: 180_000,
        export_root: None,
        export_root_from_job_dir: false,
        export_blob_dir: None,
        volumes: vec![],
        buckets: vec![],
    };
    let server_thread = thread::spawn(move || run_control_socket(&args));

    let mut conn = connect_with_retry(&sock_path, SOCKET_CONNECT_TIMEOUT);
    send_msg(
        &mut conn,
        1,
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: JobId::new(1, 300),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 60_000,
        }),
    );
    let (hdr, ready) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 1);
    assert_eq!(ready, RuntimeControlMessage::Ready);

    Some((server_thread, conn, sock_path))
}

#[test]
fn control_socket_direct_fs_crud_streaming_and_watch() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-w3-fs-")
        .tempdir()
        .unwrap();
    let Some((server_thread, mut conn, sock_path)) =
        start_busybox_warden(&tmp, &["sh", "sleep"], "exec sleep 60")
    else {
        return;
    };

    // 1. Mkdir(parents=true)
    send_msg(
        &mut conn,
        10,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Mkdir {
            path: "/tmp/w3/sub".into(),
            mode: 0o755,
            parents: true,
            as_root: false,
        }),
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 10);
    assert_eq!(
        msg,
        RuntimeControlMessage::FsResponse(RuntimeFsResponse::Ok)
    );

    // 2. Open a live watch on /tmp/w3 using a dedicated connection.
    let mut watch_conn = connect_with_retry(&sock_path, SOCKET_CONNECT_TIMEOUT);
    send_msg(
        &mut watch_conn,
        20,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::WatchOpen {
            path: "/tmp/w3".into(),
            recursive: true,
            as_root: false,
        }),
    );
    let (hdr, msg) = recv_msg(&mut watch_conn);
    assert_eq!(hdr.correlation_id, 20);
    let RuntimeControlMessage::FsResponse(RuntimeFsResponse::WatchOpened { watch_id }) = msg else {
        panic!("expected WatchOpened, got {msg:?}");
    };

    // 3. Atomic WriteOpen + multiple pipelined FsWriteChunk + finish=true
    send_msg(
        &mut conn,
        11,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::WriteOpen {
            path: "/tmp/w3/sub/data.txt".into(),
            atomic: true,
            mode: 0o644,
            create_parents: false,
            as_root: false,
        }),
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 11);
    let RuntimeControlMessage::FsResponse(RuntimeFsResponse::StreamOpened { stream_id }) = msg
    else {
        panic!("expected StreamOpened, got {msg:?}");
    };
    send_msg(
        &mut conn,
        12,
        &RuntimeControlMessage::FsWriteChunk {
            stream_id,
            data: b"hello ".to_vec(),
            finish: false,
        },
    );
    send_msg(
        &mut conn,
        13,
        &RuntimeControlMessage::FsWriteChunk {
            stream_id,
            data: b"wave3!".to_vec(),
            finish: true,
        },
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 13);
    assert_eq!(
        msg,
        RuntimeControlMessage::FsResponse(RuntimeFsResponse::Ok)
    );

    // 4. Stat
    send_msg(
        &mut conn,
        14,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Stat {
            path: "/tmp/w3/sub/data.txt".into(),
            follow_symlinks: true,
            as_root: false,
        }),
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 14);
    let RuntimeControlMessage::FsResponse(RuntimeFsResponse::Stat(st)) = msg else {
        panic!("expected Stat, got {msg:?}");
    };
    assert_eq!(st.kind, RuntimeFsFileKind::Regular);
    assert_eq!(st.size, 12);

    // 5. Ls
    send_msg(
        &mut conn,
        15,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Ls {
            path: "/tmp/w3/sub".into(),
            as_root: false,
        }),
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 15);
    let RuntimeControlMessage::FsResponse(RuntimeFsResponse::Entries(entries)) = msg else {
        panic!("expected Entries, got {msg:?}");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "data.txt");

    // 6. Streaming Read (full file)
    send_msg(
        &mut conn,
        16,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Read {
            path: "/tmp/w3/sub/data.txt".into(),
            offset: 0,
            max_bytes: 0,
            as_root: false,
        }),
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 16);
    let RuntimeControlMessage::FsResponse(RuntimeFsResponse::StreamOpened {
        stream_id: read_sid,
    }) = msg
    else {
        panic!("expected StreamOpened for read, got {msg:?}");
    };
    let mut read_bytes = Vec::new();
    loop {
        let (hdr, msg) = recv_msg(&mut conn);
        assert_eq!(hdr.correlation_id, 16);
        let RuntimeControlMessage::FsDataChunk {
            stream_id,
            data,
            eof,
        } = msg
        else {
            panic!("expected FsDataChunk, got {msg:?}");
        };
        assert_eq!(stream_id, read_sid);
        read_bytes.extend_from_slice(&data);
        if eof {
            break;
        }
    }
    assert_eq!(read_bytes, b"hello wave3!");

    // 7. Streaming Read with exact offset + max_bytes
    send_msg(
        &mut conn,
        17,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Read {
            path: "/tmp/w3/sub/data.txt".into(),
            offset: 6,
            max_bytes: 5,
            as_root: false,
        }),
    );
    let (_, msg) = recv_msg(&mut conn);
    assert!(matches!(
        msg,
        RuntimeControlMessage::FsResponse(RuntimeFsResponse::StreamOpened { .. })
    ));
    let mut slice_bytes = Vec::new();
    loop {
        let (_, msg) = recv_msg(&mut conn);
        let RuntimeControlMessage::FsDataChunk { data, eof, .. } = msg else {
            panic!("expected FsDataChunk, got {msg:?}");
        };
        slice_bytes.extend_from_slice(&data);
        if eof {
            break;
        }
    }
    assert_eq!(slice_bytes, b"wave3");

    // 8. Mv
    send_msg(
        &mut conn,
        18,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Mv {
            src: "/tmp/w3/sub/data.txt".into(),
            dst: "/tmp/w3/sub/moved.txt".into(),
            replace: true,
            as_root: false,
        }),
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 18);
    assert_eq!(
        msg,
        RuntimeControlMessage::FsResponse(RuntimeFsResponse::Ok)
    );

    // 9. Verify live watch received an event under /tmp/w3 and close watch
    let (hdr, ev_msg) = recv_msg(&mut watch_conn);
    assert_eq!(hdr.correlation_id, 20);
    let RuntimeControlMessage::FsWatchEvent(ev) = ev_msg else {
        panic!("expected FsWatchEvent, got {ev_msg:?}");
    };
    assert_eq!(ev.watch_id, watch_id);
    assert!(
        ev.path.starts_with("/tmp/w3"),
        "unexpected watch path: {ev:?}"
    );
    send_msg(
        &mut watch_conn,
        21,
        &RuntimeControlMessage::FsWatchClose { watch_id },
    );

    // 10. Rm(recursive=true) and verify negative POSIX -ENOENT on Stat
    send_msg(
        &mut conn,
        19,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Rm {
            path: "/tmp/w3".into(),
            recursive: true,
            force: false,
            as_root: false,
        }),
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 19);
    assert_eq!(
        msg,
        RuntimeControlMessage::FsResponse(RuntimeFsResponse::Ok)
    );

    send_msg(
        &mut conn,
        22,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Stat {
            path: "/tmp/w3".into(),
            follow_symlinks: true,
            as_root: false,
        }),
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 22);
    assert!(
        matches!(msg, RuntimeControlMessage::Error { code: -2, .. }),
        "expected -ENOENT (-2), got {msg:?}"
    );

    // Clean termination
    send_msg(
        &mut conn,
        99,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
    );
    let outcome = server_thread.join().unwrap().unwrap();
    assert_eq!(outcome.live_frames_after_teardown, 0);
}

#[test]
fn control_socket_managed_exec_handle_lifecycle() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-w3-exec-")
        .tempdir()
        .unwrap();
    let Some((server_thread, mut conn, sock_path)) =
        start_busybox_warden(&tmp, &["sh", "sleep"], "exec sleep 60")
    else {
        return;
    };

    // 1. ExecStart(detached=true, stream=false)
    send_msg(
        &mut conn,
        10,
        &RuntimeControlMessage::ExecStart(RuntimeExecStart {
            exec: RuntimeExec {
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "echo out-line; echo err-line >&2; exit 7".into(),
                ],
                env: vec![],
                workdir: None,
                timeout_ms: 30_000,
            },
            detached: true,
            stream: false,
            max_output_buffer_bytes: 0,
            stdin: None,
        }),
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, 10);
    let RuntimeControlMessage::ExecStarted { exec_id, .. } = msg else {
        panic!("expected ExecStarted, got {msg:?}");
    };

    // 2. Poll until Exited(7)
    let deadline = Instant::now() + TEST_OP_TIMEOUT;
    let mut corr = 11u64;
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out polling exec {exec_id}"
        );
        send_msg(
            &mut conn,
            corr,
            &RuntimeControlMessage::ExecPoll { exec_id },
        );
        let (hdr, msg) = recv_msg(&mut conn);
        assert_eq!(hdr.correlation_id, corr);
        corr += 1;
        let RuntimeControlMessage::ExecStatus(status) = msg else {
            panic!("expected ExecStatus, got {msg:?}");
        };
        if let RuntimeExecState::Exited { exit_code, signal } = status.state {
            assert_eq!(exit_code, 7);
            assert_eq!(signal, None);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    // 3. ExecOutput
    send_msg(
        &mut conn,
        corr,
        &RuntimeControlMessage::ExecOutput {
            exec_id,
            stdout_offset: 0,
            stderr_offset: 0,
            max_bytes: 4096,
        },
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, corr);
    corr += 1;
    let RuntimeControlMessage::ExecOutputSlice(slice) = msg else {
        panic!("expected ExecOutputSlice, got {msg:?}");
    };
    assert_eq!(slice.exec_id, exec_id);
    assert_eq!(slice.stdout, b"out-line\n");
    assert_eq!(slice.stderr, b"err-line\n");
    assert!(slice.done);

    // 3b. ExecOutput with max_bytes == 0 defaults to MAX_EXEC_OUTPUT_BYTES.
    send_msg(
        &mut conn,
        corr,
        &RuntimeControlMessage::ExecOutput {
            exec_id,
            stdout_offset: 0,
            stderr_offset: 0,
            max_bytes: 0,
        },
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, corr);
    corr += 1;
    let RuntimeControlMessage::ExecOutputSlice(default_slice) = msg else {
        panic!("expected ExecOutputSlice for max_bytes=0, got {msg:?}");
    };
    assert_eq!(default_slice.stdout, b"out-line\n");
    assert_eq!(default_slice.stderr, b"err-line\n");
    assert!(default_slice.done);

    // 4. ExecSubscribe replays chunks + Done
    let mut sub_conn = connect_with_retry(&sock_path, SOCKET_CONNECT_TIMEOUT);
    send_msg(
        &mut sub_conn,
        50,
        &RuntimeControlMessage::ExecSubscribe {
            exec_id,
            stdout_offset: 0,
            stderr_offset: 0,
        },
    );
    let mut sub_stdout = Vec::new();
    let mut sub_stderr = Vec::new();
    loop {
        let (hdr, msg) = recv_msg(&mut sub_conn);
        assert_eq!(hdr.correlation_id, 50);
        let RuntimeControlMessage::ExecStreamEvent(ev) = msg else {
            panic!("expected ExecStreamEvent, got {msg:?}");
        };
        match ev {
            RuntimeExecStreamEvent::Chunk {
                stream: RuntimeExecStreamKind::Stdout,
                data,
                ..
            } => sub_stdout.extend_from_slice(&data),
            RuntimeExecStreamEvent::Chunk {
                stream: RuntimeExecStreamKind::Stderr,
                data,
                ..
            } => sub_stderr.extend_from_slice(&data),
            RuntimeExecStreamEvent::Truncated { .. } => {}
            RuntimeExecStreamEvent::Done { state, .. } => {
                assert_eq!(
                    state,
                    RuntimeExecState::Exited {
                        exit_code: 7,
                        signal: None,
                    }
                );
                break;
            }
        }
    }
    assert_eq!(sub_stdout, b"out-line\n");
    assert_eq!(sub_stderr, b"err-line\n");

    // 5. ExecStart(stream=true) long sleeper + ExecKill(SIGKILL)
    let mut live_conn = connect_with_retry(&sock_path, SOCKET_CONNECT_TIMEOUT);
    send_msg(
        &mut live_conn,
        60,
        &RuntimeControlMessage::ExecStart(RuntimeExecStart {
            exec: RuntimeExec {
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "echo live-msg; exec sleep 30".into(),
                ],
                env: vec![],
                workdir: None,
                timeout_ms: 30_000,
            },
            detached: true,
            stream: true,
            max_output_buffer_bytes: 0,
            stdin: None,
        }),
    );
    let (hdr, msg) = recv_msg(&mut live_conn);
    assert_eq!(hdr.correlation_id, 60);
    let RuntimeControlMessage::ExecStarted {
        exec_id: sleep_id, ..
    } = msg
    else {
        panic!("expected ExecStarted, got {msg:?}");
    };

    // Wait for first streamed chunk before killing.
    let mut live_out = Vec::new();
    while !live_out.ends_with(b"live-msg\n") {
        let (hdr, msg) = recv_msg(&mut live_conn);
        assert_eq!(hdr.correlation_id, 60);
        let RuntimeControlMessage::ExecStreamEvent(RuntimeExecStreamEvent::Chunk { data, .. }) =
            msg
        else {
            panic!("expected live Chunk, got {msg:?}");
        };
        live_out.extend_from_slice(&data);
    }

    send_msg(
        &mut conn,
        corr,
        &RuntimeControlMessage::ExecKill {
            exec_id: sleep_id,
            signo: 9,
        },
    );
    let (hdr, msg) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, corr);
    assert_eq!(msg, RuntimeControlMessage::ExecKillAck);

    // Streaming connection must observe Done after SIGKILL.
    loop {
        let (hdr, msg) = recv_msg(&mut live_conn);
        assert_eq!(hdr.correlation_id, 60);
        let RuntimeControlMessage::ExecStreamEvent(ev) = msg else {
            panic!("expected ExecStreamEvent, got {msg:?}");
        };
        if let RuntimeExecStreamEvent::Done { state, .. } = ev {
            assert!(
                matches!(
                    state,
                    RuntimeExecState::Exited {
                        signal: Some(9),
                        ..
                    }
                ),
                "expected SIGKILL exit, got {state:?}"
            );
            break;
        }
    }

    // 6. Unknown exec_id returns negative -ENOENT (-2)
    send_msg(
        &mut conn,
        corr + 1,
        &RuntimeControlMessage::ExecPoll { exec_id: 999_999 },
    );
    let (_, msg) = recv_msg(&mut conn);
    assert!(
        matches!(msg, RuntimeControlMessage::Error { code: -2, .. }),
        "expected -ENOENT (-2), got {msg:?}"
    );

    send_msg(
        &mut conn,
        99,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
    );
    let outcome = server_thread.join().unwrap().unwrap();
    assert_eq!(outcome.live_frames_after_teardown, 0);
}

#[test]
fn control_socket_notify_maintenance_reaches_guest() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-w3-maint-")
        .tempdir()
        .unwrap();
    let script = "\
trap 'line=$(cat /run/rvisor/maintenance); echo \"$line\" > /tmp/notice; grep -q \"quota-1 terminate .* quota_exhausted\" /tmp/notice && exit 42 || exit 99' USR1
printf 'maintenance SIGUSR1\\n' > /run/rvisor/signal
printf 'ready\\n' > /tmp/guest_ready
sleep 30 &
wait $!
exit 1
";
    let Some((server_thread, mut conn, _sock_path)) =
        start_busybox_warden(&tmp, &["sh", "cat", "sleep", "printf", "grep"], script)
    else {
        return;
    };

    // Wait for guest to register `/run/rvisor/signal` via direct FS Stat on `/tmp/guest_ready`.
    let deadline = Instant::now() + TEST_OP_TIMEOUT;
    let mut corr = 10u64;
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for /tmp/guest_ready"
        );
        send_msg(
            &mut conn,
            corr,
            &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Stat {
                path: "/tmp/guest_ready".into(),
                follow_symlinks: true,
                as_root: false,
            }),
        );
        let (_, msg) = recv_msg(&mut conn);
        corr += 1;
        if matches!(
            msg,
            RuntimeControlMessage::FsResponse(RuntimeFsResponse::Stat(_))
        ) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Send NotifyMaintenance over the control socket.
    send_msg(
        &mut conn,
        corr,
        &RuntimeControlMessage::NotifyMaintenance(RuntimeMaintenanceNotice {
            id: "quota-1".into(),
            kind: RuntimeMaintenanceKind::Terminate,
            grace_ms: 5_000,
            reason: Some("quota_exhausted".into()),
        }),
    );
    let (hdr, ack) = recv_msg(&mut conn);
    assert_eq!(hdr.correlation_id, corr);
    assert_eq!(ack, RuntimeControlMessage::NotifyMaintenanceAck);

    // Wait for Exited with code 42 confirming the guest observed the exact maintenance notice.
    let (_, exited) = recv_msg(&mut conn);
    let RuntimeControlMessage::Exited(record) = exited else {
        panic!("expected Exited after maintenance trap, got {exited:?}");
    };
    assert_eq!(record.reason, ExitReason::Exited);
    assert_eq!(record.exit_code, 42);

    let outcome = server_thread.join().unwrap().unwrap();
    assert_eq!(outcome.live_frames_after_teardown, 0);
}
