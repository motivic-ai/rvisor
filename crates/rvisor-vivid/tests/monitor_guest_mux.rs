//! End-to-end KVM integration test exercising the Vivid monitor's transparent guest-frame
//! multiplexer (`FsRequest`, `FsWriteChunk`, `ExecStart`/`ExecPoll`/`ExecOutput`/`ExecKill`,
//! and `NotifyMaintenance`) against a real booted `rvisor-vivid-agent` guest.

#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, BlobId, ExitReason, JobId, PlacementEpoch, RuntimeControlMessage as Msg, RuntimeExec,
    RuntimeExecStart, RuntimeExecState, RuntimeExecStreamEvent, RuntimeFsFileKind,
    RuntimeFsRequest, RuntimeFsResponse, RuntimeMaintenanceKind, RuntimeMaintenanceNotice,
    RuntimeStartColdBoot, RuntimeTerminate,
};
use rvisor_vivid::monitor::{DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, MonitorConfig, run_monitor};
use rvisor_warden_control::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame, write_frame};
use tempfile::TempDir;

#[cfg(target_arch = "aarch64")]
const FIXTURE: (&str, &str) = ("arm64-vivid", "Image");
#[cfg(target_arch = "x86_64")]
const FIXTURE: (&str, &str) = ("x86_64-vivid", "vmlinux");

#[cfg(target_arch = "aarch64")]
const BOOT_TIMEOUT: Duration = Duration::from_secs(300);
#[cfg(target_arch = "x86_64")]
const BOOT_TIMEOUT: Duration = Duration::from_secs(30);

const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);

fn fixture_with_agent() -> Option<(PathBuf, PathBuf)> {
    match OpenOptions::new().read(true).write(true).open("/dev/kvm") {
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            eprintln!("skipping monitor guest mux test: /dev/kvm: {err}");
            return None;
        }
        result => drop(result.expect("open /dev/kvm")),
    }

    let named = std::env::var_os("RVISOR_VIVID_FIXTURE");
    let base = named.as_deref().map(PathBuf::from).unwrap_or_else(|| {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(FIXTURE.0)
    });
    let kernel = base.join(FIXTURE.1);
    let rootfs = base.join("rootfs.ext4");
    for file in [&kernel, &rootfs] {
        if !file.is_file() {
            assert!(
                named.is_none(),
                "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
                file.display()
            );
            eprintln!(
                "skipping monitor guest mux test: missing {}",
                file.display()
            );
            return None;
        }
    }
    let manifest = fs::read_to_string(base.join("MANIFEST")).expect("read fixture MANIFEST");
    if !manifest
        .lines()
        .any(|line| line.starts_with("vivid_agent_sha256="))
    {
        assert!(named.is_none(), "{} has no agent", base.display());
        eprintln!("skipping monitor guest mux test: fixture has no guest agent");
        return None;
    }
    Some((kernel, rootfs))
}

fn connect_control(path: &Path, deadline: Instant) -> UnixStream {
    loop {
        match UnixStream::connect(path) {
            Ok(stream) => return stream,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                assert!(
                    Instant::now() < deadline,
                    "timed out connecting to {}: {err}",
                    path.display()
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("connect {}: {err}", path.display()),
        }
    }
}

fn send_msg(stream: &mut UnixStream, corr_id: u64, msg: &Msg) {
    write_frame(stream, corr_id, msg).expect("write control frame");
}

fn recv_msg(stream: &mut UnixStream, timeout: Duration) -> (u64, Msg) {
    stream.set_read_timeout(Some(timeout)).unwrap();
    let (hdr, msg) = read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
        .expect("read control frame")
        .expect("unexpected EOF");
    (hdr.correlation_id, msg)
}

#[test]
fn monitor_multiplexes_fs_exec_handle_and_maintenance_end_to_end() {
    let Some((kernel, fixture_rootfs)) = fixture_with_agent() else {
        return;
    };

    let dir: TempDir = tempfile::Builder::new()
        .prefix("rvisor-vivid-mux-e2e-")
        .tempdir()
        .expect("create temp dir");
    let rootfs = dir.path().join("rootfs.ext4");
    fs::copy(&fixture_rootfs, &rootfs).expect("copy rootfs");
    let control_socket = dir.path().join("warden.sock");
    let exit_journal = dir.path().join("exit.journal");

    let cfg = MonitorConfig {
        control_socket: control_socket.clone(),
        exit_journal,
        kernel,
        initrd: None,
        root_disk: Some(rootfs),
        overlay: None,
        vcpus: DEFAULT_VCPUS,
        memory_mib: DEFAULT_MEMORY_MIB,
        agent_timeout: Some(BOOT_TIMEOUT),
        cmdline: "init=/sbin/rvisor-vivid-agent".into(),
        cpu_tag: None,
        blob_dir: None,
        base_image_id: None,
        pager_socket: None,
    };

    let handle = thread::spawn(move || run_monitor(&cfg));
    let mut client = connect_control(&control_socket, Instant::now() + CONTROL_TIMEOUT);

    send_msg(
        &mut client,
        1,
        &Msg::StartColdBoot(RuntimeStartColdBoot {
            job_id: JobId::new(1, 9001),
            worker_id: 7,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: BlobId::ZERO,
            lease_deadline_ms: 120_000,
        }),
    );
    assert_eq!(recv_msg(&mut client, BOOT_TIMEOUT), (1, Msg::Ready));

    // 1. Direct filesystem CRUD + streaming write + streaming read.
    send_msg(
        &mut client,
        10,
        &Msg::FsRequest(RuntimeFsRequest::Mkdir {
            path: "/tmp/mux-e2e".into(),
            mode: 0o755,
            parents: true,
            as_root: false,
        }),
    );
    assert_eq!(
        recv_msg(&mut client, CONTROL_TIMEOUT),
        (10, Msg::FsResponse(RuntimeFsResponse::Ok))
    );

    send_msg(
        &mut client,
        11,
        &Msg::FsRequest(RuntimeFsRequest::WriteOpen {
            path: "/tmp/mux-e2e/hello.txt".into(),
            atomic: true,
            mode: 0o644,
            create_parents: false,
            as_root: false,
        }),
    );
    let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(id, 11);
    let Msg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id }) = msg else {
        panic!("expected StreamOpened, got {msg:?}");
    };
    send_msg(
        &mut client,
        12,
        &Msg::FsWriteChunk {
            stream_id,
            data: b"hello ".to_vec(),
            finish: false,
        },
    );
    send_msg(
        &mut client,
        13,
        &Msg::FsWriteChunk {
            stream_id,
            data: b"vivid!".to_vec(),
            finish: true,
        },
    );
    assert_eq!(
        recv_msg(&mut client, CONTROL_TIMEOUT),
        (13, Msg::FsResponse(RuntimeFsResponse::Ok))
    );

    send_msg(
        &mut client,
        14,
        &Msg::FsRequest(RuntimeFsRequest::Stat {
            path: "/tmp/mux-e2e/hello.txt".into(),
            follow_symlinks: true,
            as_root: false,
        }),
    );
    let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(id, 14);
    let Msg::FsResponse(RuntimeFsResponse::Stat(st)) = msg else {
        panic!("expected Stat, got {msg:?}");
    };
    assert_eq!(st.kind, RuntimeFsFileKind::Regular);
    assert_eq!(st.size, 12);

    send_msg(
        &mut client,
        15,
        &Msg::FsRequest(RuntimeFsRequest::Read {
            path: "/tmp/mux-e2e/hello.txt".into(),
            offset: 0,
            max_bytes: 0,
            as_root: false,
        }),
    );
    let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(id, 15);
    assert!(matches!(
        msg,
        Msg::FsResponse(RuntimeFsResponse::StreamOpened { .. })
    ));
    let mut read_buf = Vec::new();
    loop {
        let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(id, 15);
        match msg {
            Msg::FsDataChunk { data, eof, .. } => {
                read_buf.extend_from_slice(&data);
                if eof {
                    break;
                }
            }
            other => panic!("expected FsDataChunk, got {other:?}"),
        }
    }
    assert_eq!(read_buf, b"hello vivid!");

    send_msg(
        &mut client,
        16,
        &Msg::FsRequest(RuntimeFsRequest::Ls {
            path: "/tmp/mux-e2e".into(),
            as_root: false,
        }),
    );
    let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(id, 16);
    let Msg::FsResponse(RuntimeFsResponse::Entries(entries)) = msg else {
        panic!("expected Entries, got {msg:?}");
    };
    assert!(entries.iter().any(|e| e.name == "hello.txt"));

    send_msg(
        &mut client,
        17,
        &Msg::FsRequest(RuntimeFsRequest::Rm {
            path: "/tmp/mux-e2e".into(),
            recursive: true,
            force: false,
            as_root: false,
        }),
    );
    assert_eq!(
        recv_msg(&mut client, CONTROL_TIMEOUT),
        (17, Msg::FsResponse(RuntimeFsResponse::Ok))
    );

    // 2. Managed ExecStart (streaming) + ExecStart/ExecPoll/ExecOutput/ExecKill.
    send_msg(
        &mut client,
        20,
        &Msg::ExecStart(RuntimeExecStart {
            exec: RuntimeExec {
                argv: vec!["/bin/sh".into(), "-c".into(), "printf streaming-ok".into()],
                env: vec![],
                workdir: None,
                timeout_ms: 10_000,
            },
            detached: false,
            stream: true,
            max_output_buffer_bytes: 0,
            stdin: None,
        }),
    );
    let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(id, 20);
    assert!(matches!(msg, Msg::ExecStarted { .. }));
    let mut streamed = Vec::new();
    loop {
        let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(id, 20);
        match msg {
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Chunk { data, .. }) => {
                streamed.extend_from_slice(&data);
            }
            Msg::ExecStreamEvent(RuntimeExecStreamEvent::Done { state, .. }) => {
                assert_eq!(
                    state,
                    RuntimeExecState::Exited {
                        exit_code: 0,
                        signal: None,
                    }
                );
                break;
            }
            other => panic!("unexpected stream event: {other:?}"),
        }
    }
    assert_eq!(streamed, b"streaming-ok");

    send_msg(
        &mut client,
        21,
        &Msg::ExecStart(RuntimeExecStart {
            exec: RuntimeExec {
                argv: vec!["/bin/sleep".into(), "60".into()],
                env: vec![],
                workdir: None,
                timeout_ms: 60_000,
            },
            detached: true,
            stream: false,
            max_output_buffer_bytes: 0,
            stdin: None,
        }),
    );
    let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(id, 21);
    let Msg::ExecStarted { exec_id, .. } = msg else {
        panic!("expected ExecStarted, got {msg:?}");
    };

    send_msg(&mut client, 22, &Msg::ExecPoll { exec_id });
    let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(id, 22);
    assert!(matches!(msg, Msg::ExecStatus(_)));

    send_msg(
        &mut client,
        23,
        &Msg::ExecOutput {
            exec_id,
            stdout_offset: 0,
            stderr_offset: 0,
            max_bytes: 1024,
        },
    );
    let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(id, 23);
    assert!(matches!(msg, Msg::ExecOutputSlice(_)));

    send_msg(&mut client, 24, &Msg::ExecKill { exec_id, signo: 9 });
    assert_eq!(
        recv_msg(&mut client, CONTROL_TIMEOUT),
        (24, Msg::ExecKillAck)
    );

    // 3. NotifyMaintenance.
    send_msg(
        &mut client,
        30,
        &Msg::NotifyMaintenance(RuntimeMaintenanceNotice {
            id: "maint-e2e-1".into(),
            kind: RuntimeMaintenanceKind::Migrate,
            grace_ms: 5_000,
            reason: Some("test_drain".into()),
        }),
    );
    assert_eq!(
        recv_msg(&mut client, CONTROL_TIMEOUT),
        (30, Msg::NotifyMaintenanceAck)
    );

    // 4. Clean terminate.
    send_msg(
        &mut client,
        99,
        &Msg::Terminate(RuntimeTerminate { grace_ms: 0 }),
    );
    let (id, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(id, 99);
    let Msg::Exited(rec) = msg else {
        panic!("expected Exited, got {msg:?}");
    };
    assert_eq!(rec.reason, ExitReason::Killed);
    drop(client);

    let outcome = handle
        .join()
        .expect("join monitor thread")
        .expect("run_monitor");
    assert_eq!(outcome.exit_record, Some(rec));
}
