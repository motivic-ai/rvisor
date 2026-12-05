#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end Linux integration tests for Wave 4 PR 2 (`#3163`):
//! 1. In-place `Rollback` under the exact same `job_id`, warden process, and live
//!    Unix control socket (discarding dirty upper RAM + overlay FS, zero leaked
//!    frames, never emitting `Exited`, repeatable across multiple rollbacks).
//! 2. Fail-closed pre-validation on stale epoch / missing manifest without
//!    disrupting the running sandbox.
//! 3. Opt-in GPU snapshotting (`gpu=False` default): fails closed with distinct
//!    wire error code `error_codes::ACTIVE_CUDA_CONTEXT` (`-18`, mapped to HTTP
//!    `409 Conflict`) while an active CUDA context is open, and succeeds cleanly
//!    pre-CUDA without invoking `rvisor-gpu-checkpoint`.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore};
use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
use rvisor_protocol::{
    Attempt, FrameHeader, JobId, PlacementEpoch, RuntimeControlMessage, RuntimeExec,
    RuntimeExecResult, RuntimeFsRequest, RuntimeFsResponse, RuntimeSnapshot, RuntimeStartColdBoot,
    RuntimeStatus, RuntimeTerminate, SnapshotMode, SnapshotParts,
};
use rvisor_warden::cli::ControlSocketArgs;
use rvisor_warden::control::{ControlRuntimeOptions, run_control_socket_with_options};
use rvisor_warden::gpu_snapshot::GpuActiveContextProbe;
use rvisor_warden::runtime::PlatformBackend;
use rvisor_warden_control::{ControlHandle, RollbackRequest, error_codes};

#[path = "common/busybox.rs"]
mod common;

const SOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const OP_TIMEOUT: Duration = Duration::from_secs(15);

struct ToggleCudaProbe(Arc<AtomicBool>);

impl GpuActiveContextProbe for ToggleCudaProbe {
    fn has_active_cuda_context(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

fn connect_with_retry(sock: &Path, timeout: Duration) -> UnixStream {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(sock) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(15)))
                    .expect("set read timeout");
                stream
                    .set_write_timeout(Some(Duration::from_secs(15)))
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

fn exec_shell(conn: &mut UnixStream, corr_id: u64, script: &str) -> (i32, String) {
    send_msg(
        conn,
        corr_id,
        &RuntimeControlMessage::Exec(RuntimeExec {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: vec![],
            workdir: None,
            timeout_ms: 10_000,
        }),
    );
    let (hdr, msg) = recv_msg(conn);
    assert_eq!(hdr.correlation_id, corr_id);
    match msg {
        RuntimeControlMessage::ExecResult(RuntimeExecResult::Exited {
            exit_code, stdout, ..
        }) => (exit_code, String::from_utf8_lossy(&stdout).into_owned()),
        other => panic!("expected ExecResult::Exited, got {other:?}"),
    }
}

type WardenThreadHandle = thread::JoinHandle<
    Result<rvisor_warden::control::ControlRunOutcome, rvisor_warden::error::WardenError>,
>;

struct RunningTestWarden {
    server_thread: WardenThreadHandle,
    conn: UnixStream,
    handle: ControlHandle,
    journal_path: std::path::PathBuf,
}

fn start_busybox_warden_with_probe(
    tmp: &tempfile::TempDir,
    job_id: JobId,
    probe: Option<Arc<dyn GpuActiveContextProbe>>,
) -> Option<RunningTestWarden> {
    let elf = common::busybox()?;
    let root = common::RootDir::with_busybox(&elf, &["sh", "sleep", "cat"]);
    let tmp_dir = root.0.join("tmp");
    fs::create_dir_all(&tmp_dir).unwrap();
    fs::set_permissions(&tmp_dir, fs::Permissions::from_mode(0o777)).unwrap();
    fs::write(root.0.join("state.txt"), b"initial-base\n").unwrap();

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
        argv: vec!["/bin/sh".into(), "-c".into(), "exec sleep 60".into()],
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
        exit_journal: journal_path.clone(),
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

    let (handle_tx, handle_rx) = mpsc::channel();
    let mut opts = ControlRuntimeOptions::default();
    opts.on_server_bound = Some(Box::new(move |h| {
        let _ = handle_tx.send(h);
    }));
    opts.gpu_active_context_probe = probe;
    let server_thread = thread::spawn(move || run_control_socket_with_options(&args, opts));

    let handle = handle_rx
        .recv_timeout(SOCKET_CONNECT_TIMEOUT)
        .expect("receive bound ControlHandle");
    let mut conn = connect_with_retry(&sock_path, SOCKET_CONNECT_TIMEOUT);
    send_msg(
        &mut conn,
        1,
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id,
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

    Some(RunningTestWarden {
        server_thread,
        conn,
        handle,
        journal_path,
    })
}

fn shutdown_warden(mut w: RunningTestWarden) {
    send_msg(
        &mut w.conn,
        999,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
    );
    let (_hdr, exited) = recv_msg(&mut w.conn);
    assert!(
        matches!(exited, RuntimeControlMessage::Exited(_)),
        "expected Exited, got {exited:?}"
    );
    let outcome = w
        .server_thread
        .join()
        .expect("join warden thread")
        .expect("warden clean exit");
    assert_eq!(outcome.live_frames_after_teardown, 0);
}

#[test]
fn in_place_rollback_preserves_job_id_control_socket_and_restores_state() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-w4-rollback-")
        .tempdir()
        .unwrap();
    let job_id = JobId::new(1, 410);
    let Some(mut w) = start_busybox_warden_with_probe(&tmp, job_id, None) else {
        eprintln!("skipping: busybox fixture not available");
        return;
    };

    // 1. Mutate guest filesystem before snapshot S1.
    let (code, _) = exec_shell(&mut w.conn, 10, "echo checkpoint-v1 > /state.txt");
    assert_eq!(code, 0);
    let (code, out) = exec_shell(&mut w.conn, 11, "cat /run/rvisor/meta/job_id");
    assert_eq!(code, 0);
    let original_meta_job_id = out.trim().to_owned();

    // 2. Capture live snapshot S1 (FS + MEMORY).
    send_msg(
        &mut w.conn,
        12,
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
    );
    let (hdr, msg) = recv_msg(&mut w.conn);
    assert_eq!(hdr.correlation_id, 12);
    let manifest_s1 = match msg {
        RuntimeControlMessage::SnapshotCommitted(c) => c.manifest,
        other => panic!("expected SnapshotCommitted, got {other:?}"),
    };

    // 3. Mutate state AFTER S1: overwrite /state.txt and add /post_s1_only.txt.
    let (code, _) = exec_shell(
        &mut w.conn,
        13,
        "echo dirty-v2 > /state.txt && echo extra > /post_s1_only.txt",
    );
    assert_eq!(code, 0);
    let (code, out) = exec_shell(&mut w.conn, 14, "cat /state.txt");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "dirty-v2");

    // 4. Fail-closed pre-validation: stale epoch & missing manifest must NOT harm the live sandbox.
    let stale_res = w
        .handle
        .submit_rollback(RollbackRequest {
            epoch: PlacementEpoch(99),
            manifest: manifest_s1,
        })
        .expect("submit stale rollback")
        .recv_timeout(OP_TIMEOUT)
        .expect("recv stale rollback reply");
    assert!(stale_res.is_err(), "stale epoch must be rejected");

    let missing_res = w
        .handle
        .submit_rollback(RollbackRequest {
            epoch: PlacementEpoch(1),
            manifest: BlobId::ZERO,
        })
        .expect("submit missing manifest rollback")
        .recv_timeout(OP_TIMEOUT)
        .expect("recv missing manifest reply");
    assert!(missing_res.is_err(), "missing manifest must be rejected");

    // Sandbox is still running with dirty-v2 intact after refused rollbacks.
    let (code, out) = exec_shell(&mut w.conn, 15, "cat /state.txt");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "dirty-v2");

    // 5. Commit real in-place Rollback to S1!
    let committed = w
        .handle
        .submit_rollback(RollbackRequest {
            epoch: PlacementEpoch(1),
            manifest: manifest_s1,
        })
        .expect("submit rollback S1")
        .recv_timeout(OP_TIMEOUT)
        .expect("recv rollback S1 reply")
        .expect("in-place rollback S1 must succeed");
    assert_eq!(committed.manifest, manifest_s1);
    assert_eq!(committed.effective_job_id, job_id);
    assert!(!committed.restored_gpu);
    assert_eq!(committed.prior_live_frames_after_teardown, 0);

    // Control socket MUST stay Running with zero Exited frame and no exit journal!
    assert!(
        !w.journal_path.exists(),
        "in-place rollback must not write exit journal"
    );
    send_msg(&mut w.conn, 16, &RuntimeControlMessage::QueryStatus);
    let (hdr, status) = recv_msg(&mut w.conn);
    assert_eq!(hdr.correlation_id, 16);
    assert_eq!(
        status,
        RuntimeControlMessage::Status(RuntimeStatus::Running)
    );

    // Verify S1 filesystem & identity restored and post-S1 dirty file discarded!
    let (code, out) = exec_shell(&mut w.conn, 17, "cat /state.txt");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "checkpoint-v1");
    let (code, out) = exec_shell(&mut w.conn, 18, "cat /run/rvisor/meta/job_id");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), original_meta_job_id);

    send_msg(
        &mut w.conn,
        19,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Stat {
            path: "/post_s1_only.txt".into(),
            follow_symlinks: true,
            as_root: true,
        }),
    );
    let (hdr, stat_reply) = recv_msg(&mut w.conn);
    assert_eq!(hdr.correlation_id, 19);
    assert!(
        matches!(stat_reply, RuntimeControlMessage::Error { code: -2, .. }),
        "expected ENOENT (-2) for post-S1 file after rollback, got {stat_reply:?}"
    );

    // 6. Mutate again and perform a SECOND in-place Rollback to S1!
    let (code, _) = exec_shell(&mut w.conn, 20, "echo dirty-v3 > /state.txt");
    assert_eq!(code, 0);
    let committed2 = w
        .handle
        .submit_rollback(RollbackRequest {
            epoch: PlacementEpoch(1),
            manifest: manifest_s1,
        })
        .expect("submit second rollback S1")
        .recv_timeout(OP_TIMEOUT)
        .expect("recv second rollback reply")
        .expect("second in-place rollback must succeed");
    assert_eq!(committed2.effective_job_id, job_id);
    assert_eq!(committed2.prior_live_frames_after_teardown, 0);

    // Verify direct FS Stat on /state.txt works seamlessly after second rollback.
    send_msg(
        &mut w.conn,
        21,
        &RuntimeControlMessage::FsRequest(RuntimeFsRequest::Stat {
            path: "/state.txt".into(),
            follow_symlinks: true,
            as_root: true,
        }),
    );
    let (hdr, stat_ok) = recv_msg(&mut w.conn);
    assert_eq!(hdr.correlation_id, 21);
    assert!(matches!(
        stat_ok,
        RuntimeControlMessage::FsResponse(RuntimeFsResponse::Stat(_))
    ));
    let (code, out) = exec_shell(&mut w.conn, 22, "cat /state.txt");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "checkpoint-v1");

    shutdown_warden(w);
}

#[test]
fn opt_in_gpu_snapshot_guard_fails_closed_with_active_cuda_and_allows_pre_cuda() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-w4-cuda-guard-")
        .tempdir()
        .unwrap();
    let active_cuda = Arc::new(AtomicBool::new(true));
    let probe: Arc<dyn GpuActiveContextProbe> = Arc::new(ToggleCudaProbe(Arc::clone(&active_cuda)));
    let Some(mut w) = start_busybox_warden_with_probe(&tmp, JobId::new(1, 411), Some(probe)) else {
        eprintln!("skipping: busybox fixture not available");
        return;
    };

    // 1. Active CUDA context open + gpu=False (FS_AND_MEMORY): MUST fail closed with ACTIVE_CUDA_CONTEXT (-18).
    send_msg(
        &mut w.conn,
        30,
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
    );
    let (hdr, reply) = recv_msg(&mut w.conn);
    assert_eq!(hdr.correlation_id, 30);
    match reply {
        RuntimeControlMessage::Error { code, message } => {
            assert_eq!(
                code,
                error_codes::ACTIVE_CUDA_CONTEXT,
                "active CUDA refusal must return distinct ACTIVE_CUDA_CONTEXT (-18) code"
            );
            assert!(
                message.contains("active CUDA context"),
                "unexpected active CUDA error message: {message}"
            );
        }
        other => panic!("expected Error(ACTIVE_CUDA_CONTEXT), got {other:?}"),
    }

    // Sandbox stays alive after active-CUDA refusal.
    send_msg(&mut w.conn, 31, &RuntimeControlMessage::QueryStatus);
    let (hdr, status) = recv_msg(&mut w.conn);
    assert_eq!(hdr.correlation_id, 31);
    assert_eq!(
        status,
        RuntimeControlMessage::Status(RuntimeStatus::Running)
    );

    // 2. Pre-CUDA (active_cuda == false) + gpu=False (FS_AND_MEMORY): MUST succeed cleanly!
    active_cuda.store(false, Ordering::Release);
    send_msg(
        &mut w.conn,
        32,
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
    );
    let (hdr, reply) = recv_msg(&mut w.conn);
    assert_eq!(hdr.correlation_id, 32);
    match reply {
        RuntimeControlMessage::SnapshotCommitted(committed) => {
            assert!(!committed.captured_parts.contains(SnapshotParts::GPU));
            assert!(committed.captured_parts.contains(SnapshotParts::MEMORY));
        }
        other => panic!("expected SnapshotCommitted for pre-CUDA gpu=False, got {other:?}"),
    }

    shutdown_warden(w);
}
