//! End-to-end KVM integration tests for Wave 4 Vivid agent primitives (#3163):
//!
//! 1. In-place snapshot rollback under the exact same `job_id` and control socket
//!    (x86-64 in-place vCPU/RAM/disk reset, multiple rollbacks, non-destructive error handling).
//! 2. Host-side `O(dirty_inodes)` `FsDiff` (reading live ext4+JBD2 overlay upper disk without
//!    guest exec, against both `RVIM` and `EROFS` lowers, with unified text patches).
//! 3. Portable `RVIM` rootfs image export (`sb.image()`) from the live overlay upper disk
//!    reusing untouched base extents.

#![forbid(unsafe_code)]

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux {
    use std::fs;
    use std::io;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_blob::LocalDirStore;
    use rvisor_image::{
        ImageOverlay, ImageReader, IngestOptions, InodeKind, OverlayNodeMeta,
        apply_overlay_to_image, build_root_lower, build_root_upper, ingest_single_binary,
    };
    use rvisor_kernel_core::PlatformError;
    use rvisor_protocol::{
        Attempt, BlobId, BlobTag, FrameHeader, JobId, PlacementEpoch, RuntimeControlMessage as Msg,
        RuntimeExec, RuntimeExecResult, RuntimeSnapshot, RuntimeStartColdBoot, RuntimeStatus,
        RuntimeTerminate, SnapshotMode, SnapshotParts,
    };
    use rvisor_vivid::ext4_reader::Ext4Reader;
    use rvisor_vivid::fs_diff::{
        FsDiffFileKind, FsDiffOptions, compute_upper_disk_diff_against_erofs,
    };
    use rvisor_vivid::monitor::{
        DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, MonitorConfig, MonitorHandle, OverlayDisks,
        VividFsDiffRequest, VividImageExportRequest, VividRollbackRequest, probe_kvm,
        run_monitor_with_handle,
    };
    use rvisor_warden_control::{
        DEFAULT_MAX_FRAME_PAYLOAD_LEN, ExitJournal, read_frame, write_frame,
    };
    use tempfile::TempDir;

    #[cfg(target_arch = "aarch64")]
    const FIXTURE: (&str, &str) = ("arm64-vivid", "Image");
    #[cfg(target_arch = "x86_64")]
    const FIXTURE: (&str, &str) = ("x86_64-vivid", "vmlinux");

    const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
    const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
    #[cfg(target_arch = "aarch64")]
    const READY_TIMEOUT: Duration = Duration::from_secs(120);
    #[cfg(target_arch = "x86_64")]
    const READY_TIMEOUT: Duration = Duration::from_secs(60);

    fn temp_dir(tag: &str) -> TempDir {
        tempfile::Builder::new()
            .prefix(&format!("rvisor-vivid-w4-{tag}-"))
            .tempdir()
            .expect("create temp dir")
    }

    fn kvm_and_fixture() -> Option<(PathBuf, PathBuf)> {
        match probe_kvm() {
            Ok(_) => {}
            Err(rvisor_vivid::Error::Platform(PlatformError::Unsupported)) => {
                eprintln!("skipping Vivid Wave 4 test: KVM unavailable on this host");
                return None;
            }
            Err(err) => panic!("unexpected KVM probe error: {err:?}"),
        }

        let (default_dir, kernel_name) = FIXTURE;
        let dir = std::env::var_os("RVISOR_VIVID_FIXTURE");
        let base = dir.as_deref().map(PathBuf::from).unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/fixtures")
                .join(default_dir)
        });
        let kernel = base.join(kernel_name);
        let rootfs = base.join("rootfs.ext4");
        for file in [&kernel, &rootfs] {
            if !file.is_file() {
                assert!(
                    dir.is_none(),
                    "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
                    file.display()
                );
                eprintln!("skipping Vivid Wave 4 test: missing {}", file.display());
                return None;
            }
        }
        Some((kernel, rootfs))
    }

    fn fixture_has_agent(fixture_rootfs: &Path) -> bool {
        let manifest_path = fixture_rootfs.with_file_name("MANIFEST");
        fs::read_to_string(manifest_path)
            .map(|text| text.lines().any(|l| l.starts_with("vivid_agent_sha256=")))
            .unwrap_or(false)
    }

    fn connect_retry(sock: &Path, deadline: Instant) -> UnixStream {
        loop {
            match UnixStream::connect(sock) {
                Ok(stream) => return stream,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for control socket {}: {err}",
                        sock.display()
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("connect {} failed: {err}", sock.display()),
            }
        }
    }

    fn send(stream: &mut UnixStream, corr_id: u64, msg: &Msg) {
        write_frame(stream, corr_id, msg).expect("write frame");
    }

    fn recv(stream: &mut UnixStream, timeout: Duration) -> (FrameHeader, Msg) {
        stream
            .set_read_timeout(Some(timeout))
            .expect("set read timeout");
        read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
            .expect("read frame")
            .expect("unexpected EOF")
    }

    fn exec_argv(stream: &mut UnixStream, corr_id: u64, argv: &[&str]) -> String {
        send(
            stream,
            corr_id,
            &Msg::Exec(RuntimeExec {
                argv: argv.iter().map(|s| (*s).to_owned()).collect(),
                env: vec![],
                workdir: None,
                timeout_ms: 15_000,
            }),
        );
        let (hdr, msg) = recv(stream, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, corr_id);
        match msg {
            Msg::ExecResult(RuntimeExecResult::Exited {
                exit_code: 0,
                stdout,
                ..
            }) => String::from_utf8(stdout).expect("utf8 stdout"),
            other => panic!("expected ExecResult Exited(0), got {other:?}"),
        }
    }

    fn exec_shell(stream: &mut UnixStream, corr_id: u64, script: &str) -> String {
        exec_argv(stream, corr_id, &["/bin/sh", "-c", script])
    }

    fn spawn_monitor(
        config: MonitorConfig,
    ) -> (
        MonitorHandle,
        thread::JoinHandle<
            Result<rvisor_vivid::monitor::MonitorOutcome, rvisor_vivid::monitor::MonitorError>,
        >,
    ) {
        let (tx, rx) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || {
            run_monitor_with_handle(&config, move |handle| {
                let _ = tx.send(handle);
            })
        });
        let handle = rx
            .recv_timeout(CONNECT_TIMEOUT)
            .expect("receive MonitorHandle");
        (handle, thread)
    }

    #[test]
    fn in_place_rollback_preserves_control_socket_job_id_and_discards_ram_and_disk_mutations() {
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        if !fixture_has_agent(&fixture_rootfs) {
            eprintln!("skipping rollback E2E test: fixture rootfs lacks vivid agent");
            return;
        }

        let blob_tmp = temp_dir("rollback-blobs");
        let vm_dir = temp_dir("rollback-vm");
        let root_disk = vm_dir.path().join("rootfs.ext4");
        fs::copy(&fixture_rootfs, &root_disk).expect("copy rootfs");

        let job_id = JobId::new(4, 4001);
        let cfg = MonitorConfig {
            control_socket: vm_dir.path().join("warden.sock"),
            exit_journal: vm_dir.path().join("exit.journal"),
            kernel,
            initrd: None,
            root_disk: Some(root_disk),
            overlay: None,
            vcpus: DEFAULT_VCPUS,
            memory_mib: DEFAULT_MEMORY_MIB,
            agent_timeout: Some(READY_TIMEOUT),
            cmdline: String::from("init=/sbin/rvisor-vivid-agent"),
            cpu_tag: None,
            blob_dir: Some(blob_tmp.path().to_path_buf()),
            base_image_id: None,
            pager_socket: None,
        };
        let sock = cfg.control_socket.clone();
        let journal = cfg.exit_journal.clone();
        let (handle, monitor) = spawn_monitor(cfg);

        // Same single control-socket client used for the entire lifecycle across rollbacks.
        let mut client = connect_retry(&sock, Instant::now() + CONNECT_TIMEOUT);
        send(
            &mut client,
            1,
            &Msg::StartColdBoot(RuntimeStartColdBoot {
                job_id,
                worker_id: 11,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: BlobId::ZERO,
                lease_deadline_ms: 180_000,
            }),
        );
        let (hdr, msg) = recv(&mut client, READY_TIMEOUT);
        assert_eq!((hdr.correlation_id, msg), (1, Msg::Ready));

        // State v1 -> take Fork snapshot S1.
        exec_shell(
            &mut client,
            2,
            "printf 'ram-v1' > /tmp/ram-state && printf 'disk-v1' > /disk-state && sync",
        );
        send(
            &mut client,
            3,
            &Msg::Snapshot(RuntimeSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        );
        let (hdr, msg) = recv(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 3);
        let Msg::SnapshotCommitted(s1) = msg else {
            panic!("expected SnapshotCommitted S1, got {msg:?}");
        };

        // Mutate to state v2 -> take Fork snapshot S2.
        exec_shell(
            &mut client,
            4,
            "printf 'ram-v2' > /tmp/ram-state && printf 'disk-v2' > /disk-state && \
             printf 'ephem' > /tmp/ephemeral && printf 'disk-ephem' > /disk-ephemeral && sync",
        );
        send(
            &mut client,
            5,
            &Msg::Snapshot(RuntimeSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        );
        let (hdr, msg) = recv(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 5);
        let Msg::SnapshotCommitted(s2) = msg else {
            panic!("expected SnapshotCommitted S2, got {msg:?}");
        };

        // Mutate further to v3 (dirty RAM + dirty disk).
        exec_shell(
            &mut client,
            6,
            "printf 'ram-v3' > /tmp/ram-state && printf 'disk-v3' > /disk-state && sync",
        );

        // Rollback in place to S1!
        let rb1 = handle
            .rollback(VividRollbackRequest::new(s1.manifest))
            .expect("rollback to S1");
        assert_eq!(rb1.manifest, s1.manifest);
        #[cfg(target_arch = "x86_64")]
        assert!(
            rb1.in_place_vcpu_reset,
            "x86-64 local rollback must reuse live KVM VM and vCPUs in place"
        );

        // Exact same control socket must still report Running and execute immediately!
        send(&mut client, 7, &Msg::QueryStatus);
        let (hdr, status) = recv(&mut client, CONTROL_TIMEOUT);
        assert_eq!(
            (hdr.correlation_id, status),
            (7, Msg::Status(RuntimeStatus::Running))
        );

        let out_v1 = exec_shell(
            &mut client,
            8,
            "printf '%s|%s|%d|%d' \
             \"$(cat /tmp/ram-state)\" \
             \"$(cat /disk-state)\" \
             \"$(test -e /tmp/ephemeral && echo 1 || echo 0)\" \
             \"$(test -e /disk-ephemeral && echo 1 || echo 0)\"",
        );
        assert_eq!(out_v1, "ram-v1|disk-v1|0|0");

        // Rollback a second time in place to S2!
        let rb2 = handle
            .rollback(VividRollbackRequest::new(s2.manifest))
            .expect("rollback to S2");
        assert_eq!(rb2.manifest, s2.manifest);
        #[cfg(target_arch = "x86_64")]
        assert!(rb2.in_place_vcpu_reset);

        let out_v2 = exec_shell(
            &mut client,
            9,
            "printf '%s|%s|%s|%s' \
             \"$(cat /tmp/ram-state)\" \
             \"$(cat /disk-state)\" \
             \"$(cat /tmp/ephemeral)\" \
             \"$(cat /disk-ephemeral)\"",
        );
        assert_eq!(out_v2, "ram-v2|disk-v2|ephem|disk-ephem");

        // Failed rollback to a nonexistent manifest MUST be non-destructive (VM stays alive).
        let missing = BlobId::new(BlobTag(2), [0xee; 32]);
        assert!(handle.rollback(VividRollbackRequest::new(missing)).is_err());

        send(&mut client, 10, &Msg::QueryStatus);
        let (hdr, status) = recv(&mut client, CONTROL_TIMEOUT);
        assert_eq!(
            (hdr.correlation_id, status),
            (10, Msg::Status(RuntimeStatus::Running))
        );
        assert_eq!(exec_shell(&mut client, 11, "cat /tmp/ram-state"), "ram-v2");

        // Terminate cleanly and verify ExitJournal keeps exact same job_id.
        send(
            &mut client,
            12,
            &Msg::Terminate(RuntimeTerminate { grace_ms: 0 }),
        );
        let (_, exited) = recv(&mut client, CONTROL_TIMEOUT);
        match exited {
            Msg::Exited(rec) => assert_eq!(rec.job_id, job_id),
            other => panic!("expected Exited, got {other:?}"),
        }
        monitor.join().expect("join monitor").expect("monitor ok");
        let rec = ExitJournal::new(&journal).read().expect("read journal");
        assert_eq!(rec.job_id, job_id);
    }

    #[test]
    fn live_overlay_host_fs_diff_and_portable_image_export() {
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let initrd = kernel.with_file_name("initrd.cpio");
        if !initrd.is_file() {
            eprintln!("skipping Vivid overlay Wave 4 test: missing initrd.cpio");
            return;
        }

        // Read `/bin/busybox` directly from `fixture_rootfs` using our pure-Rust Ext4Reader
        // (zero external tools).
        let fixture_ext4 = Ext4Reader::open(&fixture_rootfs).expect("open fixture ext4");
        let busybox_ino = fixture_ext4
            .lookup_path("/bin/busybox")
            .expect("lookup busybox")
            .expect("fixture rootfs has /bin/busybox");
        let busybox_inode = fixture_ext4
            .read_inode(busybox_ino)
            .expect("read busybox inode");
        let busybox = fixture_ext4
            .read_file_bytes(&busybox_inode)
            .expect("read busybox");
        assert!(busybox.starts_with(b"\x7fELF"));

        let blob_tmp = temp_dir("overlay-blobs");
        let store = LocalDirStore::open(blob_tmp.path()).expect("open LocalDirStore");

        // Build base RVIM image with /busybox + base files/dirs.
        let seed = ingest_single_binary(
            &store,
            "/busybox",
            &busybox,
            Default::default(),
            &IngestOptions::default(),
        )
        .expect("ingest busybox");
        let mut init_overlay = ImageOverlay::new();
        init_overlay
            .mkdir("/base", OverlayNodeMeta::default_dir())
            .unwrap()
            .mkdir("/base/opaque_dir", OverlayNodeMeta::default_dir())
            .unwrap()
            .write_file("/base/keep.txt", b"untouched\n".to_vec())
            .unwrap()
            .write_file("/base/modify.txt", b"line1\nbefore\nline3\n".to_vec())
            .unwrap()
            .write_file("/base/delete.txt", b"bye\n".to_vec())
            .unwrap()
            .write_file("/base/opaque_dir/old.txt", b"stale\n".to_vec())
            .unwrap();
        let seed_reader = ImageReader::load(&store, &seed.image_id).expect("load seed image");
        let base_committed = apply_overlay_to_image(
            &store,
            Some(&seed_reader),
            &init_overlay,
            &IngestOptions::default(),
        )
        .expect("commit base RVIM image");
        let base_image_id = base_committed.image_id;

        let vm_dir = temp_dir("overlay-vm");
        let lower_disk = vm_dir.path().join("lower.erofs");
        let upper_disk = vm_dir.path().join("upper.ext4");
        build_root_lower(&store, &base_image_id, &lower_disk).expect("build_root_lower");
        build_root_upper(64 << 20, &upper_disk).expect("build_root_upper");

        let cfg = MonitorConfig {
            control_socket: vm_dir.path().join("warden.sock"),
            exit_journal: vm_dir.path().join("exit.journal"),
            kernel,
            initrd: Some(initrd),
            root_disk: None,
            overlay: Some(OverlayDisks {
                lower: lower_disk.clone(),
                upper: upper_disk.clone(),
            }),
            vcpus: DEFAULT_VCPUS,
            memory_mib: DEFAULT_MEMORY_MIB,
            agent_timeout: Some(READY_TIMEOUT),
            cmdline: String::new(),
            cpu_tag: None,
            blob_dir: Some(blob_tmp.path().to_path_buf()),
            base_image_id: Some(base_image_id),
            pager_socket: None,
        };
        let sock = cfg.control_socket.clone();
        let (handle, monitor) = spawn_monitor(cfg);

        let mut client = connect_retry(&sock, Instant::now() + CONNECT_TIMEOUT);
        send(
            &mut client,
            1,
            &Msg::StartColdBoot(RuntimeStartColdBoot {
                job_id: JobId::new(4, 4002),
                worker_id: 12,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: BlobId::ZERO,
                lease_deadline_ms: 180_000,
            }),
        );
        let (hdr, msg) = recv(&mut client, READY_TIMEOUT);
        assert_eq!((hdr.correlation_id, msg), (1, Msg::Ready));

        // Perform real overlayfs mutations inside the live Linux VM (added, modified, whiteout
        // delete, symlink, opaque directory replacement).
        exec_argv(
            &mut client,
            2,
            &[
                "/busybox",
                "sh",
                "-c",
                "printf 'hello vivid wave4\\n' > /added.txt && \
                 printf 'line1\\nafter\\nline3\\n' > /base/modify.txt && \
                 /busybox rm /base/delete.txt && \
                 /busybox ln -s /added.txt /link.txt && \
                 /busybox rm -rf /base/opaque_dir && \
                 /busybox mkdir /base/opaque_dir && \
                 printf 'fresh\\n' > /base/opaque_dir/new.txt",
            ],
        );

        // 1. Live host-side O(dirty_inodes) FsDiff against RVIM lower (ZERO guest exec; reads
        //    live ext4+JBD2 upper disk after quiesce+pause!).
        let diff = handle
            .fs_diff(VividFsDiffRequest {
                options: FsDiffOptions {
                    include_patch: true,
                    ..FsDiffOptions::default()
                },
                base_image_id: None,
            })
            .expect("live host-side FsDiff");

        let added_paths: Vec<&str> = diff.added.iter().map(|e| e.path.as_str()).collect();
        let modified_paths: Vec<&str> = diff.modified.iter().map(|e| e.path.as_str()).collect();
        let deleted_paths: Vec<&str> = diff.deleted.iter().map(|e| e.path.as_str()).collect();

        assert!(added_paths.contains(&"/added.txt"), "added={added_paths:?}");
        assert!(added_paths.contains(&"/link.txt"), "added={added_paths:?}");
        assert!(
            added_paths.contains(&"/base/opaque_dir/new.txt"),
            "added={added_paths:?}"
        );
        assert!(
            modified_paths.contains(&"/base/modify.txt"),
            "modified={modified_paths:?}"
        );
        assert!(
            deleted_paths.contains(&"/base/delete.txt"),
            "deleted={deleted_paths:?}"
        );
        assert!(
            deleted_paths.contains(&"/base/opaque_dir/old.txt"),
            "deleted={deleted_paths:?}"
        );
        assert!(
            !added_paths.contains(&"/base/keep.txt")
                && !modified_paths.contains(&"/base/keep.txt")
                && !deleted_paths.contains(&"/base/keep.txt"),
            "untouched base file must not appear in diff"
        );
        assert!(diff.total_delta_bytes > 0);
        let patch = diff.patch.as_deref().expect("unified patch present");
        assert!(patch.contains("-before"), "patch={patch}");
        assert!(patch.contains("+after"), "patch={patch}");
        assert!(patch.contains("+hello vivid wave4"), "patch={patch}");
        assert_eq!(
            diff.added
                .iter()
                .find(|e| e.path == "/link.txt")
                .map(|e| e.kind),
            Some(FsDiffFileKind::Symlink)
        );

        // Also check direct EROFS lower diff matches RVIM lower diff!
        let erofs_diff = compute_upper_disk_diff_against_erofs(
            &lower_disk,
            &upper_disk,
            &FsDiffOptions::default(),
        )
        .expect("EROFS lower FsDiff");
        assert_eq!(erofs_diff.added, diff.added);
        assert_eq!(erofs_diff.modified, diff.modified);
        assert_eq!(erofs_diff.deleted, diff.deleted);

        // 2. Live sb.image() portable RVIM rootfs image export!
        let exported = handle
            .export_image(VividImageExportRequest::default())
            .expect("live export_image");
        assert!(
            exported.stats.reused_base_extents > 0,
            "untouched /busybox and /base/keep.txt extents must be reused"
        );
        assert!(exported.stats.whiteouts >= 1);
        assert!(exported.stats.opaque_dirs >= 1);

        let reader = ImageReader::load(&store, &exported.image_id).expect("load exported RVIM");
        let read_rvim = |path: &str| {
            let ino = reader
                .resolve_path(path)
                .unwrap()
                .unwrap_or_else(|| panic!("expected {path} in exported RVIM"));
            reader.read_file(&store, ino).unwrap()
        };
        assert_eq!(read_rvim("/added.txt"), b"hello vivid wave4\n");
        assert_eq!(read_rvim("/base/modify.txt"), b"line1\nafter\nline3\n");
        assert_eq!(read_rvim("/base/keep.txt"), b"untouched\n");
        assert_eq!(read_rvim("/base/opaque_dir/new.txt"), b"fresh\n");
        assert_eq!(reader.resolve_path("/base/delete.txt").unwrap(), None);
        assert_eq!(
            reader.resolve_path("/base/opaque_dir/old.txt").unwrap(),
            None
        );
        let link_ino = reader
            .resolve_path("/link.txt")
            .unwrap()
            .expect("/link.txt present");
        let link = reader.getattr(link_ino).unwrap();
        assert_eq!(link.kind, InodeKind::Symlink);
        assert_eq!(reader.readlink(link_ino).unwrap(), b"/added.txt");

        // VM must still be alive and responsive after live FsDiff & sb.image() export!
        let check = exec_argv(&mut client, 3, &["/busybox", "cat", "/added.txt"]);
        assert_eq!(check, "hello vivid wave4\n");

        send(
            &mut client,
            4,
            &Msg::Terminate(RuntimeTerminate { grace_ms: 0 }),
        );
        let _ = recv(&mut client, CONTROL_TIMEOUT);
        monitor.join().expect("join monitor").expect("monitor ok");
    }
}
