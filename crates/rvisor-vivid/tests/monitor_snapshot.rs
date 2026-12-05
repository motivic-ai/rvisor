//! End-to-end KVM snapshot and manifest-restore integration tests for `rvisor-vivid-monitor`.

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
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_blob::{BlobStore, LocalDirStore, hash_index};
    use rvisor_kernel_core::PlatformError;
    use rvisor_protocol::{
        Attempt, BlobId, FrameHeader, JobId, PlacementEpoch, RuntimeControlMessage as Msg,
        RuntimeExec, RuntimeExecResult, RuntimeSnapshot, RuntimeStartColdBoot,
        RuntimeStartFromManifest, RuntimeStatus, RuntimeTerminate, SnapshotMode, SnapshotParts,
        SpawnMode,
    };
    use rvisor_vivid::monitor::{
        DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, MonitorConfig, MonitorOutcome, error_codes, probe_kvm,
        run_monitor,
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
            .prefix(&format!("rvisor-vivid-snap-{tag}-"))
            .tempdir()
            .expect("create temp dir")
    }

    fn kvm_and_fixture() -> Option<(PathBuf, PathBuf)> {
        match probe_kvm() {
            Ok(_) => {}
            Err(rvisor_vivid::Error::Platform(PlatformError::Unsupported)) => {
                eprintln!("skipping Vivid snapshot test: KVM unavailable on this host");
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
                eprintln!("skipping Vivid snapshot test: missing {}", file.display());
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

    fn exec_shell(stream: &mut UnixStream, corr_id: u64, script: &str) -> String {
        send(
            stream,
            corr_id,
            &Msg::Exec(RuntimeExec {
                argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
                env: vec![],
                workdir: None,
                timeout_ms: 10_000,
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

    fn base_config(
        dir: &Path,
        kernel: &Path,
        root_disk: PathBuf,
        blob_dir: PathBuf,
        use_agent: bool,
    ) -> MonitorConfig {
        MonitorConfig {
            control_socket: dir.join("warden.sock"),
            exit_journal: dir.join("exit.journal"),
            kernel: kernel.to_path_buf(),
            initrd: None,
            root_disk: Some(root_disk),
            overlay: None,
            vcpus: DEFAULT_VCPUS,
            memory_mib: DEFAULT_MEMORY_MIB,
            agent_timeout: use_agent.then_some(READY_TIMEOUT),
            cmdline: if use_agent {
                String::from("init=/sbin/rvisor-vivid-agent")
            } else {
                String::from("init=/sbin/vivid-init")
            },
            cpu_tag: None,
            blob_dir: Some(blob_dir),
            base_image_id: None,
            pager_socket: None,
        }
    }

    #[test]
    fn snapshot_fork_clone_round_trip_and_tampered_digest_rejected() {
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let use_agent = fixture_has_agent(&fixture_rootfs);
        let blob_tmp = temp_dir("blobs");
        let blob_dir = blob_tmp.path().to_path_buf();

        // 1. Boot VM1 and take a live Fork snapshot.
        let dir1 = temp_dir("vm1");
        let root1 = dir1.path().join("rootfs.ext4");
        fs::copy(&fixture_rootfs, &root1).expect("copy rootfs for vm1");
        let cfg1 = base_config(dir1.path(), &kernel, root1, blob_dir.clone(), use_agent);
        let sock1 = cfg1.control_socket.clone();
        let monitor1 = thread::spawn(move || run_monitor(&cfg1));

        let mut client1 = connect_retry(&sock1, Instant::now() + CONNECT_TIMEOUT);
        send(
            &mut client1,
            1,
            &Msg::StartColdBoot(RuntimeStartColdBoot {
                job_id: JobId::new(1, 1001),
                worker_id: 7,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: BlobId::ZERO,
                lease_deadline_ms: 120_000,
            }),
        );
        let (hdr, msg) = recv(&mut client1, READY_TIMEOUT);
        assert_eq!((hdr.correlation_id, msg), (1, Msg::Ready));

        if use_agent {
            exec_shell(
                &mut client1,
                2,
                "printf 'ram-before' > /tmp/snap-ram && printf 'disk-before' > /snap-disk && sync",
            );
        }

        send(
            &mut client1,
            3,
            &Msg::Snapshot(RuntimeSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        );
        let (hdr, msg) = recv(&mut client1, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 3);
        let Msg::SnapshotCommitted(committed) = msg else {
            panic!("expected SnapshotCommitted, got {msg:?}");
        };
        assert!(!committed.manifest.is_zero());
        assert_eq!(committed.captured_parts, SnapshotParts::FS_AND_MEMORY);
        assert!(committed.bytes_written > 0);

        // Original VM1 must still be running after Fork snapshot.
        if use_agent {
            exec_shell(
                &mut client1,
                4,
                "printf 'ram-after-vm1' > /tmp/snap-ram && printf 'disk-after-vm1' > /snap-disk",
            );
        } else {
            send(&mut client1, 4, &Msg::QueryStatus);
            let (_, status) = recv(&mut client1, CONTROL_TIMEOUT);
            assert_eq!(status, Msg::Status(RuntimeStatus::Running));
        }

        // 2. Restore VM2 via StartFromManifest (Clone) and verify state + isolation.
        let dir2 = temp_dir("vm2");
        let root2 = dir2.path().join("rootfs.ext4");
        let cfg2 = base_config(dir2.path(), &kernel, root2, blob_dir.clone(), use_agent);
        let sock2 = cfg2.control_socket.clone();
        let monitor2 = thread::spawn(move || run_monitor(&cfg2));

        let mut client2 = connect_retry(&sock2, Instant::now() + CONNECT_TIMEOUT);
        send(
            &mut client2,
            10,
            &Msg::StartFromManifest(RuntimeStartFromManifest {
                job_id: JobId::new(1, 1002),
                worker_id: 7,
                attempt: Attempt(1),
                epoch: PlacementEpoch(2),
                manifest: committed.manifest,
                spec_blob: BlobId::ZERO,
                mode: SpawnMode::Clone,
                lease_deadline_ms: 120_000,
            }),
        );
        let (hdr, msg) = recv(&mut client2, READY_TIMEOUT);
        assert_eq!((hdr.correlation_id, msg), (10, Msg::Ready));

        if use_agent {
            let ram_val = exec_shell(&mut client2, 11, "cat /tmp/snap-ram");
            let disk_val = exec_shell(&mut client2, 12, "cat /snap-disk");
            assert_eq!(ram_val, "ram-before");
            assert_eq!(disk_val, "disk-before");
        } else {
            send(&mut client2, 11, &Msg::QueryStatus);
            let (_, status) = recv(&mut client2, CONTROL_TIMEOUT);
            assert_eq!(status, Msg::Status(RuntimeStatus::Running));
        }

        // Cleanly shut down VM1 and VM2.
        send(
            &mut client1,
            5,
            &Msg::Terminate(RuntimeTerminate { grace_ms: 0 }),
        );
        let (_, msg) = recv(&mut client1, CONTROL_TIMEOUT);
        assert!(matches!(msg, Msg::Exited(_)));
        drop(client1);
        let outcome1: MonitorOutcome = monitor1.join().expect("vm1 thread").expect("vm1 run");
        assert!(outcome1.exit_record.is_some());

        send(
            &mut client2,
            13,
            &Msg::Terminate(RuntimeTerminate { grace_ms: 0 }),
        );
        let (_, msg) = recv(&mut client2, CONTROL_TIMEOUT);
        assert!(matches!(msg, Msg::Exited(_)));
        drop(client2);
        let outcome2: MonitorOutcome = monitor2.join().expect("vm2 thread").expect("vm2 run");
        assert!(outcome2.exit_record.is_some());

        // 3. Fail-closed StartFromManifest with a tampered machine_view_digest.
        let store = LocalDirStore::open(&blob_dir).expect("open blob store");
        let mut tampered = store
            .get_verified(&committed.manifest)
            .expect("read manifest bytes");
        // machine_view_digest starts at byte offset 24 (8 magic + 4 version + 1 arch + 2 parts + 8 ram + 1 vcpus).
        tampered[24] ^= 0xff;
        let tampered_id = hash_index(&tampered);
        store
            .put(&tampered_id, &tampered)
            .expect("store tampered manifest");

        let dir3 = temp_dir("vm3-tampered");
        let root3 = dir3.path().join("rootfs.ext4");
        let cfg3 = base_config(dir3.path(), &kernel, root3, blob_dir, use_agent);
        let sock3 = cfg3.control_socket.clone();
        let monitor3 = thread::spawn(move || run_monitor(&cfg3));

        let mut client3 = connect_retry(&sock3, Instant::now() + CONNECT_TIMEOUT);
        send(
            &mut client3,
            20,
            &Msg::StartFromManifest(RuntimeStartFromManifest {
                job_id: JobId::new(1, 1003),
                worker_id: 7,
                attempt: Attempt(1),
                epoch: PlacementEpoch(3),
                manifest: tampered_id,
                spec_blob: BlobId::ZERO,
                mode: SpawnMode::Clone,
                lease_deadline_ms: 120_000,
            }),
        );
        let (hdr, msg) = recv(&mut client3, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 20);
        match msg {
            Msg::Error { code, message } => {
                assert_eq!(code, error_codes::SNAPSHOT_FAILED);
                assert!(message.contains("machine_view_digest"), "msg: {message}");
            }
            other => panic!("expected Error(SNAPSHOT_FAILED), got {other:?}"),
        }
        drop(client3);
        let outcome3 = monitor3.join().expect("vm3 thread").expect("vm3 run");
        assert!(outcome3.exit_record.is_none());
    }

    #[test]
    fn snapshot_stop_commits_and_exits_cleanly() {
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let use_agent = fixture_has_agent(&fixture_rootfs);
        let blob_tmp = temp_dir("stop-blobs");
        let dir = temp_dir("stop-vm");
        let root = dir.path().join("rootfs.ext4");
        fs::copy(&fixture_rootfs, &root).expect("copy rootfs");
        let cfg = base_config(
            dir.path(),
            &kernel,
            root,
            blob_tmp.path().to_path_buf(),
            use_agent,
        );
        let sock = cfg.control_socket.clone();
        let journal = cfg.exit_journal.clone();
        let monitor = thread::spawn(move || run_monitor(&cfg));

        let mut client = connect_retry(&sock, Instant::now() + CONNECT_TIMEOUT);
        send(
            &mut client,
            1,
            &Msg::StartColdBoot(RuntimeStartColdBoot {
                job_id: JobId::new(1, 2001),
                worker_id: 7,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: BlobId::ZERO,
                lease_deadline_ms: 120_000,
            }),
        );
        let (hdr, msg) = recv(&mut client, READY_TIMEOUT);
        assert_eq!((hdr.correlation_id, msg), (1, Msg::Ready));

        send(
            &mut client,
            2,
            &Msg::Snapshot(RuntimeSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        );
        let (hdr, msg) = recv(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 2);
        let Msg::SnapshotCommitted(committed) = msg else {
            panic!("expected SnapshotCommitted, got {msg:?}");
        };
        assert!(!committed.manifest.is_zero());
        assert!(committed.bytes_written > 0);

        let (_, msg) = recv(&mut client, CONTROL_TIMEOUT);
        let Msg::Exited(record) = msg else {
            panic!("expected Exited after SnapshotMode::Stop, got {msg:?}");
        };
        assert_eq!(
            ExitJournal::read_file(&journal).expect("read exit journal"),
            record
        );
        drop(client);

        let outcome = monitor
            .join()
            .expect("monitor thread")
            .expect("run_monitor");
        assert_eq!(outcome.exit_record, Some(record));
    }
}
