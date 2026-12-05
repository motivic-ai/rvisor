#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end Linux integration tests for Wave 4 PR 1 (#3163):
//! 1. Host-side `O(dirty_inodes)` `RunningSandbox::fs_diff` (with and without unified patch)
//!    on a live RVIM-backed guest with ZERO guest exec.
//! 2. Live `sb.image()` over the real Unix control socket
//!    (`RuntimeControlMessage::Snapshot { mode: SnapshotMode::Fork, parts: SnapshotParts::FILESYSTEM }`),
//!    verifying guest stays alive and a fresh cold-boot sandbox from the returned `RVIM` `BlobId`
//!    sees the guest's written files.
//! 3. Stopped `sb.image()` via BOTH `SnapshotMode::Stop + SnapshotParts::FILESYSTEM` AND
//!    `export_image_from_snapshot` from a stopped full `SnapshotManifest`, verifying a fresh
//!    cold-boot sandbox from each returned `RVIM` `BlobId` boots cleanly and sees the guest's files.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore};
use rvisor_image::{ImageConfig, ImageReader, IngestOptions, ingest_dir};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{
    Attempt, FrameHeader, JobId, PlacementEpoch, RuntimeControlMessage, RuntimeSnapshot,
    RuntimeStartColdBoot, RuntimeTerminate, SnapshotMode, SnapshotParts,
};
use rvisor_warden::cli::ControlSocketArgs;
use rvisor_warden::control::run_control_socket;
use rvisor_warden::fs_diff::{FsDiffFileKind, FsDiffOptions};
use rvisor_warden::fs_mount::SandboxFsConfig;
use rvisor_warden::image::resolve_image_boot;
use rvisor_warden::rootfs::export_image_from_snapshot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};

#[path = "common/busybox.rs"]
mod common;

const SOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const GUEST_TIMEOUT: Duration = Duration::from_secs(30);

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

/// Receive frames until one matches `corr_id` (skipping async `GuestReady` broadcasts).
fn recv_for_corr(stream: &mut UnixStream, corr_id: u64) -> RuntimeControlMessage {
    loop {
        let (hdr, msg) = recv_msg(stream);
        if hdr.correlation_id == corr_id {
            return msg;
        }
        assert!(
            matches!(msg, RuntimeControlMessage::GuestReady),
            "unexpected out-of-band frame (corr {}): {msg:?}",
            hdr.correlation_id
        );
    }
}

/// Build a BusyBox RVIM image with `/etc/app.conf` and `/etc/remove_me.txt`.
fn build_busybox_base_image(
    tmp: &tempfile::TempDir,
) -> Option<(Arc<dyn BlobStore>, BlobId, std::path::PathBuf)> {
    let elf = common::busybox()?;
    let root = common::RootDir::with_busybox(&elf, &["sh", "cat", "rm", "sleep", "echo"]);
    let etc_dir = root.0.join("etc");
    fs::create_dir_all(&etc_dir).unwrap();
    fs::write(etc_dir.join("app.conf"), b"listen=80\nmode=dev\n").unwrap();
    fs::write(etc_dir.join("remove_me.txt"), b"obsolete\n").unwrap();

    let tmp_dir = root.0.join("tmp");
    fs::create_dir_all(&tmp_dir).unwrap();
    fs::set_permissions(&tmp_dir, fs::Permissions::from_mode(0o1777)).unwrap();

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
    Some((store, image_id, blob_dir))
}

/// Cold-boot a fresh sandbox from `image_id` running `script` and assert it exits 0.
fn cold_boot_and_verify(store: &Arc<dyn BlobStore>, image_id: &BlobId, script: &str) {
    let boot = resolve_image_boot(
        store,
        image_id,
        vec!["/bin/sh".into(), "-c".into(), script.into()],
        &[],
    )
    .expect("resolve exported image boot");
    let mut sandbox =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, SandboxFsConfig::default())
            .expect("launch cold-boot sandbox from exported image");
    let completion = sandbox
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("cold-boot verification sandbox timed out");
    sandbox.finish_after_completion();
    assert!(
        matches!(
            completion.result,
            Ok(TaskExit::Exited(0) | TaskExit::GroupExited(0))
        ),
        "exported image cold-boot verification failed: {:?}",
        completion.result
    );
}

#[test]
fn wave4_live_fs_diff_and_patch_with_zero_guest_exec() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let Some((store, base_id, _blob_dir)) = build_busybox_base_image(&tmp) else {
        eprintln!("skipping wave4_live_fs_diff_and_patch_with_zero_guest_exec: no busybox fixture");
        return;
    };

    let script = concat!(
        "echo 'created=yes' > /etc/added.txt && ",
        "printf 'listen=443\\nmode=prod\\n' > /etc/app.conf && ",
        "rm /etc/remove_me.txt && ",
        "echo 1 > /run/rvisor/ready && ",
        "sleep 30"
    );
    let boot = resolve_image_boot(
        &store,
        &base_id,
        vec!["/bin/sh".into(), "-c".into(), script.into()],
        &[],
    )
    .expect("resolve image boot");
    let mut sandbox =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, SandboxFsConfig::default())
            .expect("launch sandbox");

    let deadline = Instant::now() + GUEST_TIMEOUT;
    while !sandbox.guestfs().is_ready() {
        assert!(
            Instant::now() < deadline,
            "guest did not signal /run/rvisor/ready"
        );
        thread::sleep(Duration::from_millis(15));
    }

    // 1. Metadata-only `fs_diff` (default options: no patch, exclude scaffold dirs).
    let diff = sandbox
        .fs_diff(&FsDiffOptions::default())
        .expect("fs_diff failed");
    assert!(diff.patch.is_none());
    assert!(!diff.patch_truncated);
    assert_eq!(diff.added.len(), 1);
    assert_eq!(diff.added[0].path, "/etc/added.txt");
    assert_eq!(diff.added[0].kind, FsDiffFileKind::Regular);
    assert_eq!(diff.added[0].size, 12);
    assert_eq!(diff.added[0].old_size, None);

    assert_eq!(diff.modified.len(), 1);
    assert_eq!(diff.modified[0].path, "/etc/app.conf");
    assert_eq!(diff.modified[0].old_size, Some(19));
    assert_eq!(diff.modified[0].size, 21);

    assert_eq!(diff.deleted.len(), 1);
    assert_eq!(diff.deleted[0].path, "/etc/remove_me.txt");
    assert_eq!(diff.deleted[0].old_size, Some(9));
    assert!(diff.total_delta_bytes >= 12 + 9);

    // 2. Unified patch `fs_diff`.
    let patched = sandbox
        .fs_diff(&FsDiffOptions {
            include_patch: true,
            ..FsDiffOptions::default()
        })
        .expect("fs_diff with patch failed");
    let patch = patched.patch.as_deref().expect("patch must be Some");
    assert!(!patched.patch_truncated);
    assert!(patch.contains("--- /dev/null\n+++ b/etc/added.txt\n"));
    assert!(patch.contains("+created=yes\n"));
    assert!(patch.contains("--- a/etc/app.conf\n+++ b/etc/app.conf\n"));
    assert!(patch.contains("-listen=80\n-mode=dev\n+listen=443\n+mode=prod\n"));
    assert!(patch.contains("--- a/etc/remove_me.txt\n+++ /dev/null\n"));
    assert!(patch.contains("-obsolete\n"));

    let _ = sandbox.send_sigkill();
    let _ = sandbox.recv_completion_timeout(GUEST_TIMEOUT);
    sandbox.finish_after_completion();
}

#[test]
fn wave4_live_image_export_over_control_socket_fork_mode() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let Some((store, base_id, blob_dir)) = build_busybox_base_image(&tmp) else {
        eprintln!(
            "skipping wave4_live_image_export_over_control_socket_fork_mode: no busybox fixture"
        );
        return;
    };

    let script = concat!(
        "echo 'from-live-fork-image' > /etc/live_export.txt && ",
        "echo 1 > /run/rvisor/ready && ",
        "sleep 30"
    );
    let spec = ColdBootSpec {
        image: base_id,
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions::default(),
    };
    let (spec_blob, _) = store.put_cold_boot_spec(&spec).unwrap();

    let sock_path = tmp.path().join("warden-fork.sock");
    let journal_path = tmp.path().join("exit-fork.journal");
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
            job_id: JobId::new(4, 1),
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

    // Wait for GuestReady broadcast so `/etc/live_export.txt` is written.
    let (_hdr, gr) = recv_msg(&mut conn);
    assert_eq!(gr, RuntimeControlMessage::GuestReady);

    // Request live portable image export (`SnapshotMode::Fork`, `SnapshotParts::FILESYSTEM`).
    send_msg(
        &mut conn,
        2,
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FILESYSTEM,
        }),
    );
    let committed = match recv_for_corr(&mut conn, 2) {
        RuntimeControlMessage::SnapshotCommitted(c) => c,
        other => panic!("expected SnapshotCommitted, got {other:?}"),
    };
    assert_eq!(committed.captured_parts, SnapshotParts::FILESYSTEM);
    assert!(committed.bytes_written > 0);

    // Verify guest is still alive after Fork-mode image export by terminating cleanly.
    send_msg(
        &mut conn,
        3,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 100 }),
    );
    loop {
        let (_hdr, msg) = recv_msg(&mut conn);
        if matches!(msg, RuntimeControlMessage::Exited(_)) {
            break;
        }
    }
    server_thread
        .join()
        .expect("join warden thread")
        .expect("warden exit");

    // Verify returned `RVIM` BlobId loads and cold-boots cleanly with the guest's file!
    let _reader = ImageReader::load(store.as_ref(), &committed.manifest)
        .expect("returned BlobId must be a valid RVIM image");
    cold_boot_and_verify(
        &store,
        &committed.manifest,
        "test \"$(cat /etc/live_export.txt)\" = 'from-live-fork-image'",
    );
}

#[test]
fn wave4_stopped_image_export_via_control_stop_and_manifest_extract() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let Some((store, base_id, blob_dir)) = build_busybox_base_image(&tmp) else {
        eprintln!(
            "skipping wave4_stopped_image_export_via_control_stop_and_manifest_extract: no busybox fixture"
        );
        return;
    };

    // Part A: `SnapshotMode::Stop` + `SnapshotParts::FILESYSTEM` over control socket.
    let script_a = concat!(
        "echo 'from-stop-fs-only' > /etc/stop_image.txt && ",
        "echo 1 > /run/rvisor/ready && ",
        "sleep 30"
    );
    let (spec_a, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: base_id,
            argv: vec!["/bin/sh".into(), "-c".into(), script_a.into()],
            env: vec![],
            tty: false,
            options: ColdBootOptions::default(),
        })
        .unwrap();

    let sock_a = tmp.path().join("warden-stop-fs.sock");
    let args_a = ControlSocketArgs {
        control_socket: sock_a.clone(),
        blob_dir: blob_dir.clone(),
        exit_journal: tmp.path().join("exit-stop-fs.journal"),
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
    let thread_a = thread::spawn(move || run_control_socket(&args_a));
    let mut conn_a = connect_with_retry(&sock_a, SOCKET_CONNECT_TIMEOUT);
    send_msg(
        &mut conn_a,
        1,
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: JobId::new(4, 2),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: spec_a,
            lease_deadline_ms: 60_000,
        }),
    );
    assert_eq!(recv_for_corr(&mut conn_a, 1), RuntimeControlMessage::Ready);
    assert_eq!(recv_msg(&mut conn_a).1, RuntimeControlMessage::GuestReady);

    send_msg(
        &mut conn_a,
        2,
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FILESYSTEM,
        }),
    );
    let committed_a = match recv_for_corr(&mut conn_a, 2) {
        RuntimeControlMessage::SnapshotCommitted(c) => c,
        other => panic!("expected SnapshotCommitted, got {other:?}"),
    };
    assert_eq!(committed_a.captured_parts, SnapshotParts::FILESYSTEM);
    // Stop mode must terminate the sandbox without needing a separate Terminate.
    loop {
        let (_hdr, msg) = recv_msg(&mut conn_a);
        if matches!(msg, RuntimeControlMessage::Exited(_)) {
            break;
        }
    }
    thread_a
        .join()
        .expect("join thread_a")
        .expect("warden a exit");

    cold_boot_and_verify(
        &store,
        &committed_a.manifest,
        "test \"$(cat /etc/stop_image.txt)\" = 'from-stop-fs-only'",
    );

    // Part B: Full `SnapshotMode::Stop` + `SnapshotParts::FS_AND_MEMORY`, then
    // `export_image_from_snapshot` extracts the portable `RVIM` image without loading RAM.
    let script_b = concat!(
        "echo 'from-manifest-extract' > /etc/manifest_extract.txt && ",
        "echo 1 > /run/rvisor/ready && ",
        "sleep 30"
    );
    let (spec_b, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: base_id,
            argv: vec!["/bin/sh".into(), "-c".into(), script_b.into()],
            env: vec![],
            tty: false,
            options: ColdBootOptions::default(),
        })
        .unwrap();

    let sock_b = tmp.path().join("warden-stop-full.sock");
    let args_b = ControlSocketArgs {
        control_socket: sock_b.clone(),
        blob_dir,
        exit_journal: tmp.path().join("exit-stop-full.journal"),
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
    let thread_b = thread::spawn(move || run_control_socket(&args_b));
    let mut conn_b = connect_with_retry(&sock_b, SOCKET_CONNECT_TIMEOUT);
    send_msg(
        &mut conn_b,
        1,
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: JobId::new(4, 3),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: spec_b,
            lease_deadline_ms: 60_000,
        }),
    );
    assert_eq!(recv_for_corr(&mut conn_b, 1), RuntimeControlMessage::Ready);
    assert_eq!(recv_msg(&mut conn_b).1, RuntimeControlMessage::GuestReady);

    send_msg(
        &mut conn_b,
        2,
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
    );
    let committed_b = match recv_for_corr(&mut conn_b, 2) {
        RuntimeControlMessage::SnapshotCommitted(c) => c,
        other => panic!("expected SnapshotCommitted, got {other:?}"),
    };
    loop {
        let (_hdr, msg) = recv_msg(&mut conn_b);
        if matches!(msg, RuntimeControlMessage::Exited(_)) {
            break;
        }
    }
    thread_b
        .join()
        .expect("join thread_b")
        .expect("warden b exit");

    let extracted = export_image_from_snapshot(store.as_ref(), &committed_b.manifest)
        .expect("export_image_from_snapshot must succeed on stopped full manifest");
    cold_boot_and_verify(
        &store,
        &extracted.image_id,
        "test \"$(cat /etc/manifest_extract.txt)\" = 'from-manifest-extract'",
    );
}
