//! Black-box integration tests for the `rvisor-vivid-monitor` binary (x86-64 Linux).

#![forbid(unsafe_code)]

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_linux {
    use std::fs::{self, OpenOptions, Permissions};
    use std::io::{self, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::Kvm;
    use rvisor_protocol::{
        Attempt, BlobId, CONSOLE_PROTOCOL_VERSION, ExitReason, FrameHeader, JobId,
        MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION,
        SnapshotMode, SnapshotParts, SpawnMode, WardenControlMessage, WardenExec, WardenExecResult,
        WardenSnapshot, WardenStartColdBoot, WardenStartFromManifest, WardenStatus,
        WardenTerminate,
    };
    use rvisor_vivid::monitor::error_codes;
    use rvisor_warden_control::{
        DEFAULT_MAX_FRAME_PAYLOAD_LEN, ExitJournal, error_codes as control_error_codes, read_frame,
        write_frame,
    };

    const CONNECT_DEADLINE: Duration = Duration::from_secs(10);
    const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
    const BOOT_EXIT_TIMEOUT: Duration = Duration::from_secs(30);
    const EXIT_WAIT_DEADLINE: Duration = Duration::from_secs(10);

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let pid = std::process::id();
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rvisor-vivid-mon-{pid}-{seq}-{tag}"));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct ChildGuard {
        child: Option<Child>,
    }

    impl ChildGuard {
        fn spawn(args: &[&str]) -> Self {
            let child = Command::new(env!("CARGO_BIN_EXE_rvisor-vivid-monitor"))
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn rvisor-vivid-monitor");
            Self { child: Some(child) }
        }

        fn try_wait(&mut self) -> Option<ExitStatus> {
            self.child
                .as_mut()
                .and_then(|c| c.try_wait().expect("try_wait monitor"))
        }

        fn wait_with_deadline(&mut self, deadline: Instant) -> (ExitStatus, String, String) {
            let mut child = self.child.take().expect("child already waited");
            let status = loop {
                if let Some(status) = child.try_wait().expect("try_wait monitor") {
                    break status;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("rvisor-vivid-monitor did not exit before deadline");
                }
                thread::sleep(Duration::from_millis(5));
            };
            let mut stdout = String::new();
            if let Some(mut out) = child.stdout.take() {
                let _ = out.read_to_string(&mut stdout);
            }
            let mut stderr = String::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = err.read_to_string(&mut stderr);
            }
            (status, stdout, stderr)
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn monitor_bin() -> &'static str {
        env!("CARGO_BIN_EXE_rvisor-vivid-monitor")
    }

    fn kvm_and_fixture() -> Option<(PathBuf, PathBuf)> {
        match Kvm::open() {
            Ok(_) => {}
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping Vivid monitor test: /dev/kvm is not available on this host");
                return None;
            }
            Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
        }

        if let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") {
            let base = PathBuf::from(dir);
            let vmlinux = base.join("vmlinux");
            let rootfs = base.join("rootfs.ext4");
            assert!(
                vmlinux.is_file(),
                "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
                vmlinux.display()
            );
            assert!(
                rootfs.is_file(),
                "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
                rootfs.display()
            );
            return Some((vmlinux, rootfs));
        }

        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid");
        let vmlinux = base.join("vmlinux");
        let rootfs = base.join("rootfs.ext4");
        if vmlinux.is_file() && rootfs.is_file() {
            Some((vmlinux, rootfs))
        } else {
            eprintln!(
                "skipping Vivid monitor test: RVISOR_VIVID_FIXTURE is unset and {} does not exist",
                base.display()
            );
            None
        }
    }

    fn copy_rootfs_into(fixture_rootfs: &Path, dir: &Path) -> PathBuf {
        let dst = dir.join("rootfs.ext4");
        fs::copy(fixture_rootfs, &dst).expect("copy rootfs.ext4 into temp dir");
        dst
    }

    fn connect_with_deadline(
        sock_path: &Path,
        child: &mut ChildGuard,
        deadline: Instant,
    ) -> UnixStream {
        loop {
            match UnixStream::connect(sock_path) {
                Ok(stream) => return stream,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    if let Some(status) = child.try_wait() {
                        panic!("monitor exited early ({status}) before socket became reachable");
                    }
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for control socket {}: {err}",
                        sock_path.display()
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("unexpected connect error on {}: {err}", sock_path.display()),
            }
        }
    }

    fn send_msg(stream: &mut UnixStream, corr_id: u64, msg: &WardenControlMessage) {
        write_frame(stream, corr_id, msg).expect("write control frame");
    }

    fn send_msg_versioned(
        stream: &mut UnixStream,
        version: u16,
        corr_id: u64,
        msg: &WardenControlMessage,
    ) {
        let frame = msg
            .encode_frame_with_version(version, corr_id)
            .expect("encode versioned control frame");
        stream.write_all(&frame).expect("write versioned frame");
        stream.flush().expect("flush versioned frame");
    }

    fn recv_msg(stream: &mut UnixStream, timeout: Duration) -> (FrameHeader, WardenControlMessage) {
        stream
            .set_read_timeout(Some(timeout))
            .expect("set read timeout");
        read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
            .expect("read control frame")
            .expect("unexpected EOF before control frame")
    }

    fn sample_cold_boot(seq: u64, lease_deadline_ms: u64) -> WardenStartColdBoot {
        WardenStartColdBoot {
            job_id: JobId::new(1, seq),
            worker_id: 7,
            attempt: Attempt(1),
            epoch: PlacementEpoch(3),
            spec_blob: BlobId::ZERO,
            lease_deadline_ms,
        }
    }

    fn assert_dir_entries(dir: &Path, expected: &[&str]) {
        let mut actual: Vec<String> = fs::read_dir(dir)
            .expect("read temp dir")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        actual.sort();
        let mut want: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
        want.sort();
        assert_eq!(actual, want, "unexpected entries in {}", dir.display());
    }

    fn spawn_fixture_monitor(
        dir: &Path,
        vmlinux: &Path,
        rootfs: &Path,
        cmdline: &str,
    ) -> (ChildGuard, PathBuf, PathBuf) {
        let sock_path = dir.join("warden.sock");
        let journal_path = dir.join("exit.journal");
        let sock_s = sock_path.to_str().expect("utf8 sock path");
        let journal_s = journal_path.to_str().expect("utf8 journal path");
        let kernel_s = vmlinux.to_str().expect("utf8 kernel path");
        let rootfs_s = rootfs.to_str().expect("utf8 rootfs path");
        let child = ChildGuard::spawn(&[
            "--control-socket",
            sock_s,
            "--exit-journal",
            journal_s,
            "--kernel",
            kernel_s,
            "--root-disk",
            rootfs_s,
            "--vcpus",
            "1",
            "--memory-mib",
            "256",
            "--cmdline",
            cmdline,
        ]);
        (child, sock_path, journal_path)
    }

    #[test]
    fn monitor_start_to_ready() {
        let Some((vmlinux, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("start-ready");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &vmlinux, &rootfs, "init=/sbin/vivid-init");

        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);

        send_msg(
            &mut client,
            1,
            &WardenControlMessage::Hello {
                min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 1);
        assert!(matches!(msg, WardenControlMessage::HelloAck { .. }));

        send_msg(&mut client, 2, &WardenControlMessage::QueryStatus);
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 2);
        assert_eq!(msg, WardenControlMessage::Status(WardenStatus::Idle));

        let start = sample_cold_boot(101, 60_000);
        send_msg(&mut client, 3, &WardenControlMessage::StartColdBoot(start));
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 3);
        assert_eq!(msg, WardenControlMessage::Ready);

        send_msg(&mut client, 4, &WardenControlMessage::QueryStatus);
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 4);
        assert_eq!(msg, WardenControlMessage::Status(WardenStatus::Running));

        send_msg(
            &mut client,
            5,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 500 }),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 5);
        assert!(matches!(msg, WardenControlMessage::Exited(_)));
        drop(client);

        let (status, stdout, stderr) =
            child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        assert_eq!(status.code(), Some(0), "stderr: {stderr}");
        assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
        assert!(journal_path.is_file());
        assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
    }

    #[test]
    fn monitor_terminate_writes_journal_before_exited_and_answers_second_client() {
        let Some((vmlinux, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("terminate");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &vmlinux, &rootfs, "init=/sbin/vivid-init");

        let mut client1 =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        let start = sample_cold_boot(202, 60_000);
        send_msg(
            &mut client1,
            10,
            &WardenControlMessage::StartColdBoot(start),
        );
        let (_, msg) = recv_msg(&mut client1, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Ready);

        send_msg(
            &mut client1,
            11,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 500 }),
        );
        let (hdr, msg) = recv_msg(&mut client1, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 11);
        let WardenControlMessage::Exited(record) = msg else {
            panic!("expected Exited after Terminate, got {msg:?}");
        };

        // Read the journal immediately upon receiving `Exited` (before any wait) to
        // verify the monitor persists the journal atomically before sending `Exited`.
        let on_disk = ExitJournal::read_file(&journal_path)
            .expect("exit journal must exist on disk before Exited is sent");
        assert_eq!(on_disk, record);
        assert_eq!(record.record_version, RECORD_VERSION);
        assert_eq!(record.job_id, start.job_id);
        assert_eq!(record.worker_id, start.worker_id);
        assert_eq!(record.epoch, start.epoch);
        assert_eq!(record.attempt, start.attempt);
        assert_eq!(record.reason, ExitReason::Killed);
        assert_eq!(record.exit_code, 9);
        assert!(record.exited_at_unix_ms > 0);

        // Keep client1 connected so the monitor stays inside its client-drain window
        // while client2 connects and queries the final state.
        let mut client2 = UnixStream::connect(&sock_path)
            .expect("second client must connect before monitor exits");
        send_msg(&mut client2, 20, &WardenControlMessage::QueryStatus);
        let (hdr2, status_msg) = recv_msg(&mut client2, CONTROL_TIMEOUT);
        assert_eq!(hdr2.correlation_id, 20);
        assert_eq!(
            status_msg,
            WardenControlMessage::Status(WardenStatus::Exited)
        );
        let (hdr2_ex, exited_msg2) = recv_msg(&mut client2, CONTROL_TIMEOUT);
        assert_eq!(hdr2_ex.correlation_id, 20);
        assert_eq!(exited_msg2, WardenControlMessage::Exited(record));

        drop(client2);
        drop(client1);

        let (status, stdout, stderr) =
            child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        assert_eq!(status.code(), Some(0), "stderr: {stderr}");
        assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
        assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
    }

    #[test]
    fn monitor_guest_self_exit_via_reboot() {
        let Some((vmlinux, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("guest-self-exit");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) = spawn_fixture_monitor(
            dir.path(),
            &vmlinux,
            &rootfs,
            "init=/sbin/vivid-init vivid.exit=reboot",
        );

        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        let start = sample_cold_boot(303, 60_000);
        send_msg(&mut client, 1, &WardenControlMessage::StartColdBoot(start));
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Ready);

        let (_, msg) = recv_msg(&mut client, BOOT_EXIT_TIMEOUT);
        let WardenControlMessage::Exited(record) = msg else {
            panic!("expected Exited from guest self-exit, got {msg:?}");
        };
        let on_disk = ExitJournal::read_file(&journal_path)
            .expect("exit journal must exist before Exited is sent");
        assert_eq!(on_disk, record);
        assert_eq!(record.job_id, start.job_id);
        assert_eq!(record.worker_id, start.worker_id);
        assert_eq!(record.epoch, start.epoch);
        assert_eq!(record.attempt, start.attempt);
        assert_eq!(record.reason, ExitReason::Exited);
        assert_eq!(record.exit_code, 0);
        drop(client);

        let (status, stdout, stderr) =
            child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        assert_eq!(status.code(), Some(0), "stderr: {stderr}");
        assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
        assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
    }

    /// A static x86-64 program that restarts the machine: `reboot(2)` with its magic numbers.
    fn restarting_init() -> Vec<u8> {
        const BASE: u64 = 0x40_0000;
        const CODE_OFF: u64 = 120;
        let code: [u8; 24] = [
            0xb8, 0xa9, 0x00, 0x00, 0x00, // mov eax, 169
            0xbf, 0xad, 0xde, 0xe1, 0xfe, // mov edi, 0xfee1dead
            0xbe, 0x69, 0x19, 0x12, 0x28, // mov esi, 0x28121969
            0xba, 0x67, 0x45, 0x23, 0x01, // mov edx, 0x01234567
            0x0f, 0x05, // syscall
            0xeb, 0xfe, // jmp .
        ];
        let len = CODE_OFF + code.len() as u64;
        let mut elf = Vec::new();
        elf.extend_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
        elf.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        elf.extend_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        elf.extend_from_slice(&1u32.to_le_bytes());
        elf.extend_from_slice(&(BASE + CODE_OFF).to_le_bytes());
        elf.extend_from_slice(&64u64.to_le_bytes()); // program headers follow the header
        elf.extend_from_slice(&0u64.to_le_bytes());
        elf.extend_from_slice(&0u32.to_le_bytes());
        for half in [64u16, 56, 1, 0, 0, 0] {
            elf.extend_from_slice(&half.to_le_bytes());
        }
        elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        elf.extend_from_slice(&5u32.to_le_bytes()); // read and execute
        for word in [0, BASE, BASE, len, len, 4096] {
            elf.extend_from_slice(&word.to_le_bytes());
        }
        elf.extend_from_slice(&code);
        elf
    }

    fn newc_entry(out: &mut Vec<u8>, name: &str, mode: u32, rdev: (u32, u32), data: &[u8]) {
        let ino = out.len() as u32 + 1;
        out.extend_from_slice(b"070701");
        for field in [
            ino,
            mode,
            0,
            0,
            1,
            0,
            data.len() as u32,
            0,
            0,
            rdev.0,
            rdev.1,
            name.len() as u32 + 1,
            0,
        ] {
            write!(out, "{field:08x}").unwrap();
        }
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }

    /// With `--initrd` and no root disk, the guest's first program is the RAM disk's `/init`.
    /// Without the RAM disk the kernel has no root and never restarts.
    #[test]
    fn monitor_boots_the_init_of_its_initial_ram_disk() {
        let Some((vmlinux, _)) = kvm_and_fixture() else {
            return;
        };
        let config = fs::read_to_string(vmlinux.with_file_name("kernel.config"))
            .expect("read Vivid fixture kernel.config");
        assert!(
            config.lines().any(|line| line == "CONFIG_BLK_DEV_INITRD=y"),
            "Vivid fixture is old: rebuild with CONFIG_BLK_DEV_INITRD=y"
        );
        let dir = TempDir::new("initrd");
        let mut archive = Vec::new();
        newc_entry(&mut archive, "dev", 0o040755, (0, 0), &[]);
        newc_entry(&mut archive, "dev/console", 0o020600, (5, 1), &[]);
        newc_entry(&mut archive, "init", 0o100755, (0, 0), &restarting_init());
        newc_entry(&mut archive, "TRAILER!!!", 0, (0, 0), &[]);
        let initrd = dir.path().join("initrd.cpio");
        fs::write(&initrd, archive).expect("write initrd");

        let sock_path = dir.path().join("warden.sock");
        let journal_path = dir.path().join("exit.journal");
        let mut child = ChildGuard::spawn(&[
            "--control-socket",
            sock_path.to_str().expect("utf8 sock path"),
            "--exit-journal",
            journal_path.to_str().expect("utf8 journal path"),
            "--kernel",
            vmlinux.to_str().expect("utf8 kernel path"),
            "--initrd",
            initrd.to_str().expect("utf8 initrd path"),
        ]);
        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        let start = sample_cold_boot(309, 60_000);
        send_msg(&mut client, 1, &WardenControlMessage::StartColdBoot(start));
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Ready);
        let (_, msg) = recv_msg(&mut client, BOOT_EXIT_TIMEOUT);
        let WardenControlMessage::Exited(record) = msg else {
            panic!("expected Exited from the RAM disk's init, got {msg:?}");
        };
        assert_eq!(record.reason, ExitReason::Exited);
        assert_eq!(record.exit_code, 0);
    }

    #[test]
    fn monitor_start_failure_missing_kernel_and_unreadable_root_disk() {
        // Case A: nonexistent kernel path.
        {
            let dir = TempDir::new("fail-missing-kernel");
            let sock_path = dir.path().join("warden.sock");
            let journal_path = dir.path().join("exit.journal");
            let missing_kernel = dir.path().join("no-such-vmlinux");

            let mut child = ChildGuard::spawn(&[
                "--control-socket",
                sock_path.to_str().unwrap(),
                "--exit-journal",
                journal_path.to_str().unwrap(),
                "--kernel",
                missing_kernel.to_str().unwrap(),
            ]);

            let mut client =
                connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
            send_msg(
                &mut client,
                40,
                &WardenControlMessage::StartColdBoot(sample_cold_boot(401, 60_000)),
            );
            let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
            assert_eq!(hdr.correlation_id, 40);
            match msg {
                WardenControlMessage::Error { code, message } => {
                    assert_eq!(code, error_codes::IMAGE_RESOLVE_FAILED);
                    assert!(
                        message.contains("kernel"),
                        "expected kernel mention in error: {message}"
                    );
                }
                other => panic!("expected Error for missing kernel, got {other:?}"),
            }
            drop(client);

            let (status, stdout, stderr) =
                child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
            assert_eq!(status.code(), Some(0), "stderr: {stderr}");
            assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
            assert!(
                !journal_path.exists(),
                "no journal should be written on start failure"
            );
            assert_dir_entries(dir.path(), &[]);
        }

        // Case B: existing kernel file + unreadable root disk.
        {
            let dir = TempDir::new("fail-unreadable-disk");
            let sock_path = dir.path().join("warden.sock");
            let journal_path = dir.path().join("exit.journal");
            let dummy_kernel = dir.path().join("dummy-vmlinux");
            fs::write(&dummy_kernel, b"not-an-elf").expect("write dummy kernel");

            let disk_file = dir.path().join("unreadable.img");
            fs::write(&disk_file, vec![0u8; 512]).expect("write dummy disk");
            fs::set_permissions(&disk_file, Permissions::from_mode(0o000))
                .expect("chmod 000 dummy disk");

            let (bad_disk, expected_entries): (PathBuf, Vec<&str>) = if OpenOptions::new()
                .read(true)
                .write(true)
                .open(&disk_file)
                .is_err()
            {
                (disk_file.clone(), vec!["dummy-vmlinux", "unreadable.img"])
            } else {
                // Running with root bypasses 000 mode bits; a directory always fails O_RDWR with EISDIR.
                let disk_dir = dir.path().join("unreadable-dir");
                fs::create_dir(&disk_dir).expect("create unreadable disk dir");
                (
                    disk_dir,
                    vec!["dummy-vmlinux", "unreadable-dir", "unreadable.img"],
                )
            };

            let mut child = ChildGuard::spawn(&[
                "--control-socket",
                sock_path.to_str().unwrap(),
                "--exit-journal",
                journal_path.to_str().unwrap(),
                "--kernel",
                dummy_kernel.to_str().unwrap(),
                "--root-disk",
                bad_disk.to_str().unwrap(),
            ]);

            let mut client =
                connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
            send_msg(
                &mut client,
                41,
                &WardenControlMessage::StartColdBoot(sample_cold_boot(402, 60_000)),
            );
            let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
            assert_eq!(hdr.correlation_id, 41);
            match msg {
                WardenControlMessage::Error { code, message } => {
                    assert_eq!(code, error_codes::IMAGE_RESOLVE_FAILED);
                    assert!(
                        message.contains("root disk"),
                        "expected root disk mention in error: {message}"
                    );
                }
                other => panic!("expected Error for unreadable root disk, got {other:?}"),
            }
            drop(client);

            let (status, stdout, stderr) =
                child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
            assert_eq!(status.code(), Some(0), "stderr: {stderr}");
            assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
            assert!(
                !journal_path.exists(),
                "no journal should be written on start failure"
            );
            assert_dir_entries(dir.path(), &expected_entries);

            // Restore mode so TempDir drop can remove the file cleanly.
            let _ = fs::set_permissions(&disk_file, Permissions::from_mode(0o600));
        }
    }

    #[test]
    fn monitor_refuses_unsupported_commands_without_ending_machine() {
        let Some((vmlinux, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("refusals");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &vmlinux, &rootfs, "init=/sbin/vivid-init");

        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);

        send_msg(
            &mut client,
            1,
            &WardenControlMessage::Hello {
                min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
        );
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        let WardenControlMessage::HelloAck {
            negotiated_protocol_version: wire_ver,
        } = msg
        else {
            panic!("expected HelloAck, got {msg:?}");
        };
        assert!(wire_ver >= CONSOLE_PROTOCOL_VERSION);

        // StartFromManifest while Idle is refused by name and leaves monitor Idle.
        let manifest_start = WardenStartFromManifest {
            job_id: JobId::new(1, 500),
            worker_id: 7,
            attempt: Attempt(1),
            epoch: PlacementEpoch(3),
            manifest: BlobId::ZERO,
            spec_blob: BlobId::ZERO,
            mode: SpawnMode::Resume,
            lease_deadline_ms: 60_000,
        };
        send_msg_versioned(
            &mut client,
            wire_ver,
            2,
            &WardenControlMessage::StartFromManifest(manifest_start),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 2);
        match msg {
            WardenControlMessage::Error { code, message } => {
                assert_eq!(code, error_codes::EOPNOTSUPP);
                assert!(message.contains("StartFromManifest"), "msg: {message}");
            }
            other => panic!("expected Error for StartFromManifest, got {other:?}"),
        }

        send_msg(&mut client, 3, &WardenControlMessage::QueryStatus);
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Status(WardenStatus::Idle));

        // Now start via StartColdBoot.
        let start = sample_cold_boot(501, 60_000);
        send_msg(&mut client, 4, &WardenControlMessage::StartColdBoot(start));
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Ready);

        // ConsoleResize is ignored without affecting the running machine.
        send_msg_versioned(
            &mut client,
            wire_ver,
            5,
            &WardenControlMessage::ConsoleResize { rows: 24, cols: 80 },
        );

        // Exec is answered with ExecResult::Failed(-EOPNOTSUPP) naming Exec.
        send_msg_versioned(
            &mut client,
            wire_ver,
            6,
            &WardenControlMessage::Exec(WardenExec {
                argv: vec![String::from("/bin/true")],
                env: Vec::new(),
                workdir: None,
                timeout_ms: 5_000,
            }),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 6);
        match msg {
            WardenControlMessage::ExecResult(WardenExecResult::Failed { code, message }) => {
                assert_eq!(code, error_codes::EOPNOTSUPP);
                assert!(message.contains("Exec"), "msg: {message}");
            }
            other => panic!("expected ExecResult::Failed, got {other:?}"),
        }

        // Snapshot is answered with Error(-EOPNOTSUPP) naming Snapshot.
        send_msg_versioned(
            &mut client,
            wire_ver,
            7,
            &WardenControlMessage::Snapshot(WardenSnapshot {
                epoch: PlacementEpoch(3),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 7);
        match msg {
            WardenControlMessage::Error { code, message } => {
                assert_eq!(code, error_codes::EOPNOTSUPP);
                assert!(message.contains("Snapshot"), "msg: {message}");
            }
            other => panic!("expected Error for Snapshot, got {other:?}"),
        }

        // StartFromManifest while Running is rejected by WardenControlServer without ending machine.
        send_msg_versioned(
            &mut client,
            wire_ver,
            8,
            &WardenControlMessage::StartFromManifest(manifest_start),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 8);
        assert!(matches!(
            msg,
            WardenControlMessage::Error {
                code: control_error_codes::INVALID_STATE,
                ..
            }
        ));

        // Machine is still running and Terminate afterwards works cleanly.
        send_msg(&mut client, 9, &WardenControlMessage::QueryStatus);
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Status(WardenStatus::Running));

        send_msg(
            &mut client,
            10,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 500 }),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 10);
        let WardenControlMessage::Exited(record) = msg else {
            panic!("expected Exited after Terminate, got {msg:?}");
        };
        assert_eq!(record.reason, ExitReason::Killed);
        assert_eq!(record.exit_code, 9);
        assert_eq!(
            ExitJournal::read_file(&journal_path).expect("journal"),
            record
        );
        drop(client);

        let (status, stdout, stderr) =
            child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        assert_eq!(status.code(), Some(0), "stderr: {stderr}");
        assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
        assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
    }

    #[test]
    fn monitor_cli_bad_invocations_exit_2_without_socket() {
        let dir = TempDir::new("cli-bad");
        let sock = dir.path().join("warden.sock");
        let journal = dir.path().join("exit.journal");
        let kernel = dir.path().join("vmlinux");
        let s = sock.to_str().unwrap();
        let j = journal.to_str().unwrap();
        let k = kernel.to_str().unwrap();

        let cases: &[(&[&str], &str)] = &[
            (
                &[
                    "--control-socket",
                    s,
                    "--exit-journal",
                    j,
                    "--kernel",
                    k,
                    "--blob-dir",
                    "/tmp",
                ],
                "--blob-dir",
            ),
            (&["--control-socket"], "--control-socket"),
            (&["--exit-journal", j, "--kernel", k], "--control-socket"),
            (&["--control-socket", s, "--kernel", k], "--exit-journal"),
            (&["--control-socket", s, "--exit-journal", j], "--kernel"),
            (
                &[
                    "--control-socket",
                    s,
                    "--exit-journal",
                    j,
                    "--kernel",
                    k,
                    "--vcpus",
                    "0",
                ],
                "--vcpus",
            ),
            (
                &[
                    "--control-socket",
                    s,
                    "--exit-journal",
                    j,
                    "--kernel",
                    k,
                    "--vcpus",
                    "255",
                ],
                "--vcpus",
            ),
            (
                &[
                    "--control-socket",
                    s,
                    "--exit-journal",
                    j,
                    "--kernel",
                    k,
                    "--memory-mib",
                    "16",
                ],
                "--memory-mib",
            ),
            (
                &[
                    "--control-socket",
                    s,
                    "--exit-journal",
                    j,
                    "--kernel",
                    k,
                    "--memory-mib",
                    "33",
                ],
                "--memory-mib",
            ),
            (
                &[
                    "--control-socket",
                    s,
                    "--exit-journal",
                    j,
                    "--kernel",
                    k,
                    "--kernel",
                    k,
                ],
                "--kernel",
            ),
            (
                &[
                    "--control-socket",
                    s,
                    "--exit-journal",
                    j,
                    "--kernel",
                    k,
                    "stray-arg",
                ],
                "stray-arg",
            ),
        ];

        for (args, expected_token) in cases {
            let output = Command::new(monitor_bin())
                .args(*args)
                .stdin(Stdio::null())
                .output()
                .expect("run monitor cli");
            assert_eq!(
                output.status.code(),
                Some(2),
                "expected exit 2 for {args:?}, got {:?} (stderr: {:?})",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.stdout.is_empty(),
                "expected empty stdout for {args:?}, got {:?}",
                String::from_utf8_lossy(&output.stdout)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            let lines: Vec<&str> = stderr.lines().collect();
            assert_eq!(
                lines.len(),
                1,
                "expected exactly one line on stderr for {args:?}, got: {stderr:?}"
            );
            assert!(
                lines[0].contains(expected_token),
                "expected stderr line to name {expected_token:?} for {args:?}, got: {:?}",
                lines[0]
            );
            assert!(
                !sock.exists(),
                "socket must not be created on bad CLI {args:?}"
            );
            assert_dir_entries(dir.path(), &[]);
        }
    }

    #[test]
    fn monitor_survives_worker_disconnect_and_reconnect() {
        let Some((vmlinux, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("reconnect");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &vmlinux, &rootfs, "init=/sbin/vivid-init");

        let mut client1 =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        let start = sample_cold_boot(707, 60_000);
        send_msg(&mut client1, 1, &WardenControlMessage::StartColdBoot(start));
        let (_, msg) = recv_msg(&mut client1, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Ready);

        // Worker goes away completely.
        drop(client1);
        thread::sleep(Duration::from_millis(100));
        assert!(
            child.try_wait().is_none(),
            "monitor must stay alive after all clients disconnect"
        );

        // New worker connects, checks status, and terminates the job.
        let mut client2 =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        send_msg(&mut client2, 2, &WardenControlMessage::QueryStatus);
        let (hdr, msg) = recv_msg(&mut client2, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 2);
        assert_eq!(msg, WardenControlMessage::Status(WardenStatus::Running));

        send_msg(
            &mut client2,
            3,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 500 }),
        );
        let (hdr, msg) = recv_msg(&mut client2, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 3);
        let WardenControlMessage::Exited(record) = msg else {
            panic!("expected Exited after reconnect Terminate, got {msg:?}");
        };
        assert_eq!(record.reason, ExitReason::Killed);
        assert_eq!(record.exit_code, 9);
        assert_eq!(
            ExitJournal::read_file(&journal_path).expect("journal"),
            record
        );
        drop(client2);

        let (status, stdout, stderr) =
            child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        assert_eq!(status.code(), Some(0), "stderr: {stderr}");
        assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
        assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
    }

    #[test]
    fn monitor_lease_fence_expiry_ends_machine() {
        let Some((vmlinux, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("lease-expiry");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &vmlinux, &rootfs, "init=/sbin/vivid-init");

        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        let start = sample_cold_boot(808, 300);
        send_msg(&mut client, 1, &WardenControlMessage::StartColdBoot(start));
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Ready);

        // Do not renew the 300ms lease; wait for the monitor to fence itself.
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        let WardenControlMessage::Exited(record) = msg else {
            panic!("expected Exited on lease expiry, got {msg:?}");
        };
        let on_disk = ExitJournal::read_file(&journal_path)
            .expect("exit journal must exist before Exited is sent");
        assert_eq!(on_disk, record);
        assert_eq!(record.job_id, start.job_id);
        assert_eq!(record.reason, ExitReason::Failed);
        assert_eq!(record.exit_code, -1);
        drop(client);

        let (status, stdout, stderr) =
            child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        assert_eq!(status.code(), Some(0), "stderr: {stderr}");
        assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
        assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
    }

    #[test]
    fn monitor_renewed_lease_outlives_its_first_deadline() {
        let Some((vmlinux, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("lease-renew");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, _journal_path) =
            spawn_fixture_monitor(dir.path(), &vmlinux, &rootfs, "init=/sbin/vivid-init");

        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        send_msg(
            &mut client,
            1,
            &WardenControlMessage::StartColdBoot(sample_cold_boot(909, 3_000)),
        );
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Ready);

        send_msg_versioned(
            &mut client,
            PROTOCOL_VERSION,
            2,
            &WardenControlMessage::RenewLease {
                lease_deadline_ms: 60_000,
            },
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 2);
        assert_eq!(msg, WardenControlMessage::RenewLeaseAck);

        // Past the first deadline of 3 s.
        thread::sleep(Duration::from_millis(4_000));
        send_msg(&mut client, 3, &WardenControlMessage::QueryStatus);
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Status(WardenStatus::Running));

        send_msg(
            &mut client,
            4,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        );
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        let WardenControlMessage::Exited(record) = msg else {
            panic!("expected Exited after Terminate, got {msg:?}");
        };
        assert_eq!(record.reason, ExitReason::Killed);
        drop(client);

        let (status, _, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    }

    #[test]
    fn monitor_terminate_while_idle_ends_the_process_without_a_journal() {
        let dir = TempDir::new("idle-terminate");
        let sock_path = dir.path().join("warden.sock");
        let journal_path = dir.path().join("exit.journal");
        let kernel = dir.path().join("no-such-vmlinux");
        let mut child = ChildGuard::spawn(&[
            "--control-socket",
            sock_path.to_str().unwrap(),
            "--exit-journal",
            journal_path.to_str().unwrap(),
            "--kernel",
            kernel.to_str().unwrap(),
        ]);

        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        send_msg(&mut client, 1, &WardenControlMessage::QueryStatus);
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Status(WardenStatus::Idle));

        send_msg(
            &mut client,
            2,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        );
        let (status, stdout, stderr) =
            child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        assert_eq!(status.code(), Some(0), "stderr: {stderr}");
        assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
        assert_dir_entries(dir.path(), &[]);
    }
}
