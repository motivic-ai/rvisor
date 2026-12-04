//! Black-box integration tests for the `rvisor-vivid-monitor` binary on x86-64 and arm64 Linux.

#![forbid(unsafe_code)]

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux {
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
    use rvisor_kernel_platform::kvm::missing::probe_userfaultfd;
    use rvisor_protocol::{
        Attempt, BlobId, CONSOLE_PROTOCOL_VERSION, ExitReason, FrameHeader, JobId,
        MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION,
        SnapshotMode, SnapshotParts, SpawnMode, WardenControlMessage, WardenExec, WardenExecResult,
        WardenSnapshot, WardenStartColdBoot, WardenStartFromManifest, WardenStatus,
        WardenTerminate,
    };
    use rvisor_vivid::monitor::{error_codes, probe_kvm};
    use rvisor_warden_control::{
        DEFAULT_MAX_FRAME_PAYLOAD_LEN, ExitJournal, error_codes as control_error_codes, read_frame,
        write_frame,
    };

    #[cfg(target_arch = "aarch64")]
    use rvisor_vivid::arm64::layout::{MAX_VCPUS, MIN_RAM_BYTES};
    #[cfg(target_arch = "x86_64")]
    use rvisor_vivid::x86_64::{boot::MAX_VCPUS, layout::MIN_RAM_BYTES};

    #[cfg(target_arch = "aarch64")]
    const FIXTURE: (&str, &str) = ("arm64-vivid", "Image");
    #[cfg(target_arch = "x86_64")]
    const FIXTURE: (&str, &str) = ("x86_64-vivid", "vmlinux");

    pub(super) const CONNECT_DEADLINE: Duration = Duration::from_secs(10);
    pub(super) const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
    #[cfg(target_arch = "aarch64")]
    pub(super) const BOOT_EXIT_TIMEOUT: Duration = Duration::from_secs(300); // arm64 EL2 emulation
    #[cfg(target_arch = "x86_64")]
    pub(super) const BOOT_EXIT_TIMEOUT: Duration = Duration::from_secs(30);
    pub(super) const EXIT_WAIT_DEADLINE: Duration = Duration::from_secs(10);

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    pub(super) struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        pub(super) fn new(tag: &str) -> Self {
            let pid = std::process::id();
            loop {
                let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!("rvisor-vivid-mon-{pid}-{seq}-{tag}"));
                match fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => panic!("create temp dir: {err}"),
                }
            }
        }

        pub(super) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    pub(super) struct ChildGuard {
        child: Option<Child>,
    }

    impl ChildGuard {
        fn spawn(args: &[&str]) -> Self {
            let child = Command::new(monitor_bin())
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

        pub(super) fn wait_with_deadline(
            &mut self,
            deadline: Instant,
        ) -> (ExitStatus, String, String) {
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

    fn monitor_bin() -> PathBuf {
        std::env::var_os("RVISOR_VIVID_MONITOR")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_rvisor-vivid-monitor")))
    }

    fn kvm_available() -> bool {
        #[cfg(target_arch = "x86_64")]
        let kvm = rvisor_kernel_platform::Kvm::open().map_err(rvisor_vivid::Error::Platform);
        #[cfg(target_arch = "aarch64")]
        let kvm = probe_kvm(); // An open /dev/kvm alone does not guarantee GICv3 and PSCI.
        match kvm {
            Ok(_) => true,
            Err(rvisor_vivid::Error::Platform(PlatformError::Unsupported)) => false,
            Err(err) => panic!("unexpected KVM error: {err:?}"),
        }
    }

    /// Checks the exit status and probe line, including `overlay=1 agent=1` after the architecture.
    /// Returns the reasons for `kvm` and `userfaultfd` (`None` where the line says 1) and the
    /// view reported when `kvm=1`. Ignores lines on standard error from outside the monitor.
    fn probe_report(
        context: &str,
        run: (ExitStatus, String, String),
    ) -> ([Option<String>; 2], Option<String>) {
        let (status, stdout, stderr) = run;
        assert_eq!(status.code(), Some(0), "{context}: {stderr}");
        let arch_overlay = format!(" arch={} overlay=1 agent=1", std::env::consts::ARCH);
        let fields = stdout
            .strip_prefix("kvm=")
            .and_then(|rest| rest.strip_suffix('\n'))
            .and_then(|rest| rest.split_once(" userfaultfd="))
            .and_then(|(kvm, rest)| Some((kvm, rest.split_once(arch_overlay.as_str())?)));
        let Some((kvm, (userfaultfd, rest))) = fields else {
            panic!("{context}: {stdout:?}")
        };
        let hex =
            |view: &str| view.len() == 64 && view.bytes().all(|b| b"0123456789abcdef".contains(&b));
        let view = match (kvm, rest.strip_prefix(" view=")) {
            ("1", Some(view)) if hex(view) => Some(view.to_owned()),
            ("0", None) if rest.is_empty() => None,
            _ => panic!("{context}: {stdout:?}"),
        };
        let mut reasons = stderr
            .lines()
            .filter_map(|line| line.strip_prefix("rvisor-vivid-monitor: "));
        let report = [("kvm: ", kvm), ("userfaultfd: ", userfaultfd)].map(|(key, bit)| match bit {
            "1" => None,
            "0" => match reasons.next().and_then(|line| line.strip_prefix(key)) {
                Some(reason) if !reason.is_empty() => Some(reason.to_owned()),
                _ => panic!("{context}: no reason for {key}0: {stderr}"),
            },
            _ => panic!("{context}: {stdout:?}"),
        });
        assert_eq!(reasons.next(), None, "{context}: {stderr}");
        (report, view)
    }

    /// Whether two machines built on this host have one view. Not on an arm64 host whose cores
    /// are of more than one kind, where the view depends on the core that builds the machine.
    fn one_view_per_host() -> bool {
        let mut kinds = std::collections::BTreeSet::new();
        for cpu in fs::read_dir("/sys/devices/system/cpu")
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(midr) = fs::read_to_string(cpu.path().join("regs/identification/midr_el1")) {
                kinds.insert(midr);
            }
        }
        if kinds.len() > 1 {
            eprintln!(
                "skipping the digest comparisons: this host's cores are of {} kinds",
                kinds.len()
            );
        }
        kinds.len() <= 1
    }

    /// The binary's line says what the two library probes say in this process, the view's
    /// digest included.
    #[test]
    fn probe_reports_host_capabilities() {
        let kvm = probe_kvm();
        let expected = [kvm.is_ok(), probe_userfaultfd().is_ok()];
        let run =
            ChildGuard::spawn(&["--probe"]).wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        let (report, view) = probe_report("host", run);
        assert_eq!(
            report.each_ref().map(Option::is_none),
            expected,
            "{report:?}"
        );
        let digest = kvm
            .ok()
            .map(|d| d.iter().map(|b| format!("{b:02x}")).collect::<String>());
        assert_eq!(view.is_some(), digest.is_some());
        if one_view_per_host() {
            assert_eq!(view, digest);
        }
    }

    /// A probe that runs out of descriptors says `kvm=0` and gives errno 24 as the reason,
    /// whichever step ran out. The child closes descriptors 3 to 9, so under a limit of `n` it
    /// has exactly `n - 3` free whatever the test harness passed down. Two are too few for
    /// `/dev/kvm`, a VM and a vCPU; how many are enough is the machine builder's business and is
    /// not asserted. The probe without a limit says whether this host builds a machine at all.
    #[test]
    fn probe_says_kvm_0_when_it_runs_out_of_descriptors() {
        let run =
            ChildGuard::spawn(&["--probe"]).wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        let (report, view) = probe_report("no limit", run);
        if let [Some(reason), _] = report {
            eprintln!("skipping the descriptor limits: this host builds no machine ({reason})");
            return;
        }
        let one_view = one_view_per_host();
        for limit in 4..=10 {
            let child = Command::new("sh")
                .args([
                    "-c",
                    "exec 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&-; ulimit -n \"$1\" && exec \"$0\" --probe",
                ])
                .arg(monitor_bin())
                .arg(limit.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn sh");
            let run = ChildGuard { child: Some(child) }
                .wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
            let (report, limited_view) = probe_report(&format!("limit {limit}"), run);
            match &report[0] {
                None => {
                    assert!(limit > 5, "a machine built with {} descriptors", limit - 3);
                    assert!(limited_view.is_some(), "limit {limit}");
                    if one_view {
                        assert_eq!(limited_view, view, "limit {limit}");
                    }
                }
                Some(reason) => assert!(reason.contains("errno 24"), "limit {limit}: {reason}"),
            }
        }
    }

    pub(super) fn kvm_and_fixture() -> Option<(PathBuf, PathBuf)> {
        if !kvm_available() {
            eprintln!("skipping Vivid monitor test: KVM machine unavailable on this host");
            return None;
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
                eprintln!("skipping Vivid monitor test: missing {}", file.display());
                return None;
            }
        }
        Some((kernel, rootfs))
    }

    pub(super) fn copy_rootfs_into(fixture_rootfs: &Path, dir: &Path) -> PathBuf {
        let dst = dir.join("rootfs.ext4");
        fs::copy(fixture_rootfs, &dst).expect("copy rootfs.ext4 into temp dir");
        dst
    }

    pub(super) fn connect_with_deadline(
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

    pub(super) fn send_msg(stream: &mut UnixStream, corr_id: u64, msg: &WardenControlMessage) {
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

    pub(super) fn recv_msg(
        stream: &mut UnixStream,
        timeout: Duration,
    ) -> (FrameHeader, WardenControlMessage) {
        stream
            .set_read_timeout(Some(timeout))
            .expect("set read timeout");
        read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
            .expect("read control frame")
            .expect("unexpected EOF before control frame")
    }

    pub(super) fn sample_cold_boot(seq: u64, lease_deadline_ms: u64) -> WardenStartColdBoot {
        WardenStartColdBoot {
            job_id: JobId::new(1, seq),
            worker_id: 7,
            attempt: Attempt(1),
            epoch: PlacementEpoch(3),
            spec_blob: BlobId::ZERO,
            lease_deadline_ms,
        }
    }

    pub(super) fn assert_dir_entries(dir: &Path, expected: &[&str]) {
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
        kernel: &Path,
        rootfs: &Path,
        cmdline: &str,
    ) -> (ChildGuard, PathBuf, PathBuf) {
        spawn_with_disks(
            dir,
            kernel,
            &[
                "--root-disk",
                rootfs.to_str().unwrap(),
                "--cmdline",
                cmdline,
            ],
        )
    }

    pub(super) fn spawn_with_disks(
        dir: &Path,
        kernel: &Path,
        flags: &[&str],
    ) -> (ChildGuard, PathBuf, PathBuf) {
        let sock_path = dir.join("warden.sock");
        let journal_path = dir.join("exit.journal");
        let mut args = vec![
            "--control-socket",
            sock_path.to_str().unwrap(),
            "--exit-journal",
            journal_path.to_str().unwrap(),
            "--kernel",
            kernel.to_str().unwrap(),
            "--vcpus",
            "1",
            "--memory-mib",
            "256",
        ];
        args.extend_from_slice(flags);
        let child = ChildGuard::spawn(&args);
        (child, sock_path, journal_path)
    }

    #[test]
    fn monitor_start_to_ready() {
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("start-ready");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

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
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("terminate");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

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
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("guest-self-exit");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) = spawn_fixture_monitor(
            dir.path(),
            &kernel,
            &rootfs,
            "init=/sbin/vivid-init vivid.exit=reboot",
        );

        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        let start = sample_cold_boot(303, BOOT_EXIT_TIMEOUT.as_millis() as u64 + 30_000);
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

    const INIT_TOKEN: &[u8] = b"VIVID-INITRD-INIT-RAN";

    const INIT_BASE: u32 = 0x40_0000;
    const INIT_CODE_OFF: u32 = 120;
    const INIT_NAMES: &[u8] = b"devtmpfs\0/dev\0/dev/vda\0";

    /// A static x86-64 program for `/init`: mounts devtmpfs on `/dev`, writes [`INIT_TOKEN`] at the
    /// start of `/dev/vda`, and restarts the machine with `reboot(2)` and its magic numbers.
    #[cfg(target_arch = "x86_64")]
    fn token_writing_init() -> Vec<u8> {
        const CODE_LEN: u32 = 85;
        const EAX: u8 = 0xb8;
        const EDX: u8 = 0xba;
        const ESI: u8 = 0xbe;
        const EDI: u8 = 0xbf;
        const SYSCALL: [u8; 2] = [0x0f, 0x05];
        fn mov(code: &mut Vec<u8>, register: u8, value: u32) {
            code.push(register);
            code.extend_from_slice(&value.to_le_bytes());
        }
        let names = INIT_BASE + INIT_CODE_OFF + CODE_LEN;
        let mut code = Vec::new();
        mov(&mut code, EDI, names); // mount("devtmpfs", "/dev", "devtmpfs", 0, NULL)
        mov(&mut code, ESI, names + 9);
        code.extend_from_slice(&[0x89, 0xfa]); // mov edx, edi
        code.extend_from_slice(&[0x45, 0x31, 0xd2]); // xor r10d, r10d
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
        mov(&mut code, EAX, 165);
        code.extend_from_slice(&SYSCALL);
        mov(&mut code, EDI, names + 14); // open("/dev/vda", O_WRONLY | O_SYNC)
        mov(&mut code, ESI, 0x10_1001);
        mov(&mut code, EAX, 2);
        code.extend_from_slice(&SYSCALL);
        code.extend_from_slice(&[0x89, 0xc7]); // mov edi, eax; write(fd, token, len)
        mov(&mut code, ESI, names + INIT_NAMES.len() as u32);
        mov(&mut code, EDX, INIT_TOKEN.len() as u32);
        mov(&mut code, EAX, 1);
        code.extend_from_slice(&SYSCALL);
        mov(&mut code, EAX, 169); // reboot(0xfee1dead, 0x28121969, LINUX_REBOOT_CMD_RESTART)
        mov(&mut code, EDI, 0xfee1_dead);
        mov(&mut code, ESI, 0x2812_1969);
        mov(&mut code, EDX, 0x0123_4567);
        code.extend_from_slice(&SYSCALL);
        code.extend_from_slice(&[0xeb, 0xfe]); // jmp .
        assert_eq!(code.len(), CODE_LEN as usize);
        code.extend_from_slice(INIT_NAMES);
        code.extend_from_slice(INIT_TOKEN);

        init_elf(&code, 62, 4096) // EM_X86_64
    }

    #[cfg(target_arch = "aarch64")]
    fn token_writing_init() -> Vec<u8> {
        const WORDS: usize = 27;
        let program: [u32; WORDS] = [
            0x1000_0009 | ((WORDS as u32) << 5),             // adr x9, names
            0xaa09_03e0,                                     // mov x0, x9 (devtmpfs)
            0x9100_2521,                                     // add x1, x9, #9 (/dev)
            0xaa09_03e2,                                     // mov x2, x9 (devtmpfs)
            0xd280_0003,                                     // movz x3, #0
            0xd280_0004,                                     // movz x4, #0
            0xd280_0508,                                     // movz x8, #40 (mount)
            0xd400_0001,                                     // svc #0
            0x9280_0c60,                                     // movn x0, #99 (AT_FDCWD)
            0x9100_3921,                                     // add x1, x9, #14 (/dev/vda)
            0xd282_0022,                                     // movz x2, #0x1001
            0xf2a0_0202, // movk x2, #0x10, lsl #16 (O_WRONLY | O_SYNC)
            0xd280_0708, // movz x8, #56 (openat)
            0xd400_0001, // svc #0 (fd in x0)
            0x9100_0121 | ((INIT_NAMES.len() as u32) << 10), // add x1, x9, #23 (token)
            0xd280_0002 | ((INIT_TOKEN.len() as u32) << 5), // movz x2, #21
            0xd280_0808, // movz x8, #64 (write)
            0xd400_0001, // svc #0
            0x529b_d5a0, // movz w0, #0xdead
            0x72bf_dc20, // movk w0, #0xfee1, lsl #16
            0x5283_2d21, // movz w1, #0x1969
            0x72a5_0241, // movk w1, #0x2812, lsl #16
            0x5288_ace2, // movz w2, #0x4567
            0x72a0_2462, // movk w2, #0x0123, lsl #16
            0xd280_11c8, // movz x8, #142 (reboot)
            0xd400_0001, // svc #0
            0x1400_0000, // b .
        ];
        let mut code = Vec::new();
        for word in program {
            code.extend_from_slice(&word.to_le_bytes());
        }
        code.extend_from_slice(INIT_NAMES);
        code.extend_from_slice(INIT_TOKEN);
        init_elf(&code, 183, 1 << 16) // EM_AARCH64
    }

    const OVERLAY_NAMES: &[u8] =
        b"devtmpfs\0/dev\0proc\0/proc\0/dev/vdb\0/dev/vda\0/proc/cmdline\0";

    #[cfg(target_arch = "x86_64")]
    fn overlay_init() -> Vec<u8> {
        const CODE_LEN: u8 = 208;
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x8d, 0x1d, CODE_LEN - 7, 0x00, 0x00, 0x00]); // lea rbx, [rip + 0xc9] (names)
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0x00, 0x02, 0x00, 0x00]); // sub rsp, 512
        code.extend_from_slice(&[0x48, 0x89, 0xdf]); // mov rdi, rbx (devtmpfs)
        code.extend_from_slice(&[0x48, 0x8d, 0x73, 0x09]); // lea rsi, [rbx + 9] (/dev)
        code.extend_from_slice(&[0x48, 0x89, 0xfa]); // mov rdx, rdi (devtmpfs)
        code.extend_from_slice(&[0x45, 0x31, 0xd2]); // xor r10d, r10d
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
        code.extend_from_slice(&[0xb8, 0xa5, 0x00, 0x00, 0x00]); // mov eax, 165 (mount)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x48, 0x8d, 0x7b, 0x0e]); // lea rdi, [rbx + 14] (proc)
        code.extend_from_slice(&[0x48, 0x8d, 0x73, 0x13]); // lea rsi, [rbx + 19] (/proc)
        code.extend_from_slice(&[0x48, 0x89, 0xfa]); // mov rdx, rdi (proc)
        code.extend_from_slice(&[0xb8, 0xa5, 0x00, 0x00, 0x00]); // mov eax, 165 (mount)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x48, 0x8d, 0x7b, 0x19]); // lea rdi, [rbx + 25] (/dev/vdb)
        code.extend_from_slice(&[0xbe, 0x01, 0x10, 0x10, 0x00]); // mov esi, 0x101001 (O_WRONLY | O_SYNC)
        code.extend_from_slice(&[0xb8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2 (open)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x89, 0xc5]); // mov ebp, eax (upper fd)
        code.extend_from_slice(&[0x48, 0x8d, 0x7b, 0x22]); // lea rdi, [rbx + 34] (/dev/vda)
        code.extend_from_slice(&[0x31, 0xf6]); // xor esi, esi (O_RDONLY)
        code.extend_from_slice(&[0xb8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2 (open)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x89, 0xc7]); // mov edi, eax (lower fd)
        code.extend_from_slice(&[0x48, 0x89, 0xe6]); // mov rsi, rsp
        code.extend_from_slice(&[0xba, 0x00, 0x02, 0x00, 0x00]); // mov edx, 512
        code.extend_from_slice(&[0x31, 0xc0]); // xor eax, eax (read)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x89, 0xef]); // mov edi, ebp
        code.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x48, 0x8d, 0x7b, 0x22]); // lea rdi, [rbx + 34] (/dev/vda)
        code.extend_from_slice(&[0xbe, 0x01, 0x00, 0x00, 0x00]); // mov esi, 1 (O_WRONLY)
        code.extend_from_slice(&[0xb8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2 (open)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x89, 0xc7]); // mov edi, eax (lower fd, or the open's error)
        code.extend_from_slice(&[0x48, 0x89, 0xe6]); // mov rsi, rsp
        code.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x48, 0x89, 0x04, 0x24]); // mov [rsp], rax
        code.extend_from_slice(&[0x89, 0xef]); // mov edi, ebp
        code.extend_from_slice(&[0x48, 0x89, 0xe6]); // mov rsi, rsp
        code.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x48, 0x8d, 0x7b, 0x2b]); // lea rdi, [rbx + 43] (/proc/cmdline)
        code.extend_from_slice(&[0x31, 0xf6]); // xor esi, esi (O_RDONLY)
        code.extend_from_slice(&[0xb8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2 (open)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x89, 0xc7]); // mov edi, eax (cmdline fd)
        code.extend_from_slice(&[0x48, 0x89, 0xe6]); // mov rsi, rsp
        code.extend_from_slice(&[0x31, 0xc0]); // xor eax, eax (read)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0x89, 0xef]); // mov edi, ebp
        code.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0xbf, 0xad, 0xde, 0xe1, 0xfe]); // mov edi, 0xfee1dead
        code.extend_from_slice(&[0xbe, 0x69, 0x19, 0x12, 0x28]); // mov esi, 0x28121969
        code.extend_from_slice(&[0xba, 0x67, 0x45, 0x23, 0x01]); // mov edx, 0x01234567
        code.extend_from_slice(&[0xb8, 0xa9, 0x00, 0x00, 0x00]); // mov eax, 169 (reboot)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.extend_from_slice(&[0xeb, 0xfe]); // jmp .
        assert_eq!(code.len(), usize::from(CODE_LEN));
        code.extend_from_slice(OVERLAY_NAMES);
        init_elf(&code, 62, 4096) // EM_X86_64
    }

    #[cfg(target_arch = "aarch64")]
    fn overlay_init() -> Vec<u8> {
        const WORDS: usize = 67;
        let program: [u32; WORDS] = [
            0x1000_0009 | ((WORDS as u32) << 5), // adr x9, names
            0xd108_03ff,                         // sub sp, sp, #512
            0xaa09_03e0,                         // mov x0, x9 (devtmpfs)
            0x9100_2521,                         // add x1, x9, #9 (/dev)
            0xaa09_03e2,                         // mov x2, x9 (devtmpfs)
            0xd280_0003,                         // movz x3, #0
            0xd280_0004,                         // movz x4, #0
            0xd280_0508,                         // movz x8, #40 (mount)
            0xd400_0001,                         // svc #0
            0x9100_3920,                         // add x0, x9, #14 (proc)
            0x9100_4d21,                         // add x1, x9, #19 (/proc)
            0xaa00_03e2,                         // mov x2, x0 (proc)
            0xd400_0001,                         // svc #0 (mount)
            0x9280_0c60,                         // movn x0, #99 (AT_FDCWD)
            0x9100_6521,                         // add x1, x9, #25 (/dev/vdb)
            0xd282_0022,                         // movz x2, #0x1001
            0xf2a0_0202,                         // movk x2, #0x10, lsl #16 (O_WRONLY | O_SYNC)
            0xd280_0708,                         // movz x8, #56 (openat)
            0xd400_0001,                         // svc #0
            0xaa00_03ea,                         // mov x10, x0 (upper fd)
            0x9280_0c60,                         // movn x0, #99 (AT_FDCWD)
            0x9100_8921,                         // add x1, x9, #34 (/dev/vda)
            0xd280_0002,                         // movz x2, #0 (O_RDONLY)
            0xd400_0001,                         // svc #0 (openat)
            0x9100_03e1,                         // mov x1, sp
            0xd280_4002,                         // movz x2, #512
            0xd280_07e8,                         // movz x8, #63 (read)
            0xd400_0001,                         // svc #0
            0xaa0a_03e0,                         // mov x0, x10
            0xd280_0808,                         // movz x8, #64 (write)
            0xd400_0001,                         // svc #0
            0x9280_0c60,                         // movn x0, #99 (AT_FDCWD)
            0x9100_8921,                         // add x1, x9, #34 (/dev/vda)
            0xd280_0022,                         // movz x2, #1 (O_WRONLY)
            0xd280_0708,                         // movz x8, #56 (openat)
            0xd400_0001,                         // svc #0 (lower fd, or the open's error)
            0x9100_03e1,                         // mov x1, sp
            0xd280_4002,                         // movz x2, #512
            0xd280_0808,                         // movz x8, #64 (write)
            0xd400_0001,                         // svc #0
            0xf900_03e0,                         // str x0, [sp]
            0xaa0a_03e0,                         // mov x0, x10
            0x9100_03e1,                         // mov x1, sp
            0xd280_4002,                         // movz x2, #512
            0xd280_0808,                         // movz x8, #64 (write)
            0xd400_0001,                         // svc #0
            0x9280_0c60,                         // movn x0, #99 (AT_FDCWD)
            0x9100_ad21,                         // add x1, x9, #43 (/proc/cmdline)
            0xd280_0002,                         // movz x2, #0 (O_RDONLY)
            0xd280_0708,                         // movz x8, #56 (openat)
            0xd400_0001,                         // svc #0
            0x9100_03e1,                         // mov x1, sp
            0xd280_4002,                         // movz x2, #512
            0xd280_07e8,                         // movz x8, #63 (read)
            0xd400_0001,                         // svc #0
            0xaa0a_03e0,                         // mov x0, x10
            0xd280_0808,                         // movz x8, #64 (write)
            0xd400_0001,                         // svc #0
            0x529b_d5a0,                         // movz w0, #0xdead
            0x72bf_dc20,                         // movk w0, #0xfee1, lsl #16
            0x5283_2d21,                         // movz w1, #0x1969
            0x72a5_0241,                         // movk w1, #0x2812, lsl #16
            0x5288_ace2,                         // movz w2, #0x4567
            0x72a0_2462,                         // movk w2, #0x0123, lsl #16
            0xd280_11c8,                         // movz x8, #142 (reboot)
            0xd400_0001,                         // svc #0
            0x1400_0000,                         // b .
        ];
        let mut code = Vec::new();
        for word in program {
            code.extend_from_slice(&word.to_le_bytes());
        }
        code.extend_from_slice(OVERLAY_NAMES);
        init_elf(&code, 183, 1 << 16) // EM_AARCH64
    }

    fn init_elf(code: &[u8], machine: u16, align: u64) -> Vec<u8> {
        let len = u64::from(INIT_CODE_OFF) + code.len() as u64;
        let base = u64::from(INIT_BASE);
        let mut elf = Vec::new();
        elf.extend_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
        elf.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        elf.extend_from_slice(&machine.to_le_bytes());
        elf.extend_from_slice(&1u32.to_le_bytes());
        elf.extend_from_slice(&(base + u64::from(INIT_CODE_OFF)).to_le_bytes());
        elf.extend_from_slice(&64u64.to_le_bytes()); // program headers follow the header
        elf.extend_from_slice(&0u64.to_le_bytes());
        elf.extend_from_slice(&0u32.to_le_bytes());
        for half in [64u16, 56, 1, 0, 0, 0] {
            elf.extend_from_slice(&half.to_le_bytes());
        }
        elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        elf.extend_from_slice(&5u32.to_le_bytes()); // read and execute
        for word in [0, base, base, len, len, align] {
            elf.extend_from_slice(&word.to_le_bytes());
        }
        elf.extend_from_slice(code);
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

    fn initrd_kernel() -> Option<PathBuf> {
        let (kernel, _) = kvm_and_fixture()?;
        let config = fs::read_to_string(kernel.with_file_name("kernel.config"))
            .expect("read Vivid fixture kernel.config");
        assert!(
            config.lines().any(|line| line == "CONFIG_BLK_DEV_INITRD=y"),
            "Vivid fixture is old: rebuild with CONFIG_BLK_DEV_INITRD=y"
        );
        Some(kernel)
    }

    fn boot_initrd(kernel: &Path, dir: &Path, mut archive: Vec<u8>, disk_args: &[&str]) {
        newc_entry(&mut archive, "TRAILER!!!", 0, (0, 0), &[]);
        let initrd = dir.join("initrd.cpio");
        fs::write(&initrd, archive).expect("write initrd");

        let sock_path = dir.join("warden.sock");
        let journal_path = dir.join("exit.journal");
        let mut args = vec![
            "--control-socket",
            sock_path.to_str().expect("utf8 sock path"),
            "--exit-journal",
            journal_path.to_str().expect("utf8 journal path"),
            "--kernel",
            kernel.to_str().expect("utf8 kernel path"),
            "--initrd",
            initrd.to_str().expect("utf8 initrd path"),
        ];
        args.extend_from_slice(disk_args);
        let mut child = ChildGuard::spawn(&args);
        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        let start = sample_cold_boot(309, BOOT_EXIT_TIMEOUT.as_millis() as u64 + 30_000);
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

    /// With `--initrd` the guest's first program is the RAM disk's `/init`, root disk or not: the
    /// program leaves a token on the disk, which nothing else writes, and restarts the machine.
    #[test]
    fn monitor_boots_the_init_of_its_initial_ram_disk() {
        let Some(kernel) = initrd_kernel() else {
            return;
        };
        let dir = TempDir::new("initrd");
        let mut archive = Vec::new();
        newc_entry(
            &mut archive,
            "init",
            0o100755,
            (0, 0),
            &token_writing_init(),
        );
        let disk = dir.path().join("disk.img");
        fs::write(&disk, vec![0; 1 << 20]).expect("write disk");
        boot_initrd(
            &kernel,
            dir.path(),
            archive,
            &["--root-disk", disk.to_str().unwrap()],
        );
        let written = fs::read(&disk).expect("read disk");
        assert_eq!(&written[..INIT_TOKEN.len()], INIT_TOKEN);
    }

    /// With the pair the guest has the lower as `/dev/vda`, read-only, and the upper as
    /// `/dev/vdb`, and the monitor's two words come before `--cmdline`'s text. The RAM disk's
    /// `/init` writes three sectors to the upper: the lower's first, what a write to the lower
    /// returned (this kernel opens a read-only disk for writing and refuses the write), and
    /// `/proc/cmdline`.
    #[test]
    fn monitor_boots_with_a_lower_and_an_upper_disk() {
        let Some(kernel) = initrd_kernel() else {
            return;
        };
        let dir = TempDir::new("overlay");
        let mut archive = Vec::new();
        newc_entry(&mut archive, "proc", 0o040755, (0, 0), &[]);
        newc_entry(&mut archive, "init", 0o100755, (0, 0), &overlay_init());
        let lower = dir.path().join("lower.img");
        let upper = dir.path().join("upper.img");
        let mut original = vec![0; 1 << 20];
        fs::write(&upper, &original).expect("write upper disk");
        for (i, byte) in original[..512].iter_mut().enumerate() {
            *byte = (i % 251 + 1) as u8;
        }
        fs::write(&lower, &original).expect("write lower disk");
        fs::set_permissions(&lower, Permissions::from_mode(0o444)).expect("chmod lower disk");
        boot_initrd(
            &kernel,
            dir.path(),
            archive,
            &[
                "--lower-disk",
                lower.to_str().unwrap(),
                "--upper-disk",
                upper.to_str().unwrap(),
                "--cmdline",
                "vivid.test=after",
            ],
        );

        assert!(
            fs::read(lower).expect("read lower disk") == original,
            "lower disk changed"
        );
        let written = fs::read(upper).expect("read upper disk");
        assert_eq!(&written[..512], &original[..512]);
        let result = i64::from_le_bytes(written[512..520].try_into().unwrap());
        assert!(result < 0, "a write to /dev/vda returned {result}");
        let sector = String::from_utf8_lossy(&written[1024..1536]);
        let cmdline = sector.lines().next().unwrap_or_default();
        assert!(
            cmdline.ends_with(" rvisor.lower=/dev/vda rvisor.upper=/dev/vdb vivid.test=after")
                && !cmdline.split_ascii_whitespace().any(|word| word == "--"),
            "unexpected /proc/cmdline: {cmdline:?}"
        );
    }

    /// A start fails, without waiting, on an initial RAM disk that is missing, is not a regular
    /// file (a directory, a FIFO nobody writes to), or is larger than the guest's RAM.
    #[test]
    fn monitor_refuses_an_initial_ram_disk_it_cannot_load() {
        let dir = TempDir::new("initrd-refused");
        let kernel = dir.path().join("kernel");
        fs::write(&kernel, b"").expect("write kernel placeholder");
        let fifo = dir.path().join("fifo");
        let made = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(made.success());
        let large = dir.path().join("large");
        fs::File::create(&large)
            .and_then(|file| file.set_len(MIN_RAM_BYTES + 1))
            .expect("create large file");
        let resolve = error_codes::IMAGE_RESOLVE_FAILED;
        let cases = [
            (dir.path().join("missing"), resolve, "No such file"),
            (dir.path().to_path_buf(), resolve, "not a regular file"),
            (fifo, resolve, "not a regular file"),
            (large, error_codes::RUNTIME_INIT_FAILED, "does not fit"),
        ];
        for (initrd, code, reason) in cases {
            assert_initrd_refused(&kernel, &initrd, MIN_RAM_BYTES >> 20, code, reason);
        }
    }

    fn assert_initrd_refused(
        kernel: &Path,
        initrd: &Path,
        memory_mib: u64,
        code: i32,
        reason: &str,
    ) {
        let dir = TempDir::new("initrd-start");
        let sock_path = dir.path().join("warden.sock");
        let mut child = ChildGuard::spawn(&[
            "--job-dir",
            dir.path().to_str().unwrap(),
            "--kernel",
            kernel.to_str().expect("utf8 kernel path"),
            "--initrd",
            initrd.to_str().expect("utf8 initrd path"),
            "--memory-mib",
            &memory_mib.to_string(),
        ]);
        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        let start = sample_cold_boot(420, 60_000);
        send_msg(&mut client, 1, &WardenControlMessage::StartColdBoot(start));
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        let WardenControlMessage::Error { code: got, message } = msg else {
            panic!("expected Error for {}, got {msg:?}", initrd.display());
        };
        assert_eq!(got, code, "{message}");
        assert!(message.contains(reason), "{message}");
        drop(client);
        let (status, _, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        assert_eq!(status.code(), Some(0), "stderr: {stderr}");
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

    /// A start fails, without waiting, on a lower or an upper that is not there or is a FIFO
    /// nobody writes to, and a missing upper is not created.
    #[test]
    fn monitor_refuses_an_overlay_disk_it_cannot_open() {
        for (lower, upper, reason) in [
            ("missing.img", "present.img", "lower disk"),
            ("present.img", "missing.img", "upper disk"),
            ("fifo", "present.img", "lower disk"),
            ("present.img", "fifo", "upper disk"),
        ] {
            let dir = TempDir::new("missing-overlay-disk");
            let kernel = dir.path().join("dummy-vmlinux");
            let initrd = dir.path().join("initrd.cpio");
            let sock_path = dir.path().join("warden.sock");
            fs::write(&kernel, b"not-an-elf").expect("write dummy kernel");
            let mut archive = Vec::new();
            newc_entry(&mut archive, "TRAILER!!!", 0, (0, 0), &[]);
            fs::write(&initrd, archive).expect("write initial RAM disk");
            fs::write(dir.path().join("present.img"), [0; 512]).expect("write disk");
            let made = Command::new("mkfifo")
                .arg(dir.path().join("fifo"))
                .status()
                .expect("run mkfifo");
            assert!(made.success());
            let mut child = ChildGuard::spawn(&[
                "--job-dir",
                dir.path().to_str().unwrap(),
                "--kernel",
                kernel.to_str().unwrap(),
                "--initrd",
                initrd.to_str().unwrap(),
                "--lower-disk",
                dir.path().join(lower).to_str().unwrap(),
                "--upper-disk",
                dir.path().join(upper).to_str().unwrap(),
            ]);
            let mut client =
                connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
            send_msg(
                &mut client,
                42,
                &WardenControlMessage::StartColdBoot(sample_cold_boot(403, 60_000)),
            );
            let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
            assert_eq!(hdr.correlation_id, 42);
            let WardenControlMessage::Error { code, message } = msg else {
                panic!("expected Error for {lower} and {upper}, got {msg:?}");
            };
            assert_eq!(code, error_codes::IMAGE_RESOLVE_FAILED, "{message}");
            assert!(message.contains(reason), "{message}");
            let kind = if lower == "fifo" || upper == "fifo" {
                "not a regular file"
            } else {
                "No such file"
            };
            assert!(message.contains(kind), "{message}");
            drop(client);
            let (status, stdout, stderr) =
                child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
            assert_eq!(status.code(), Some(0), "stderr: {stderr}");
            assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
            assert_dir_entries(
                dir.path(),
                &["dummy-vmlinux", "fifo", "initrd.cpio", "present.img"],
            );
        }
    }

    #[test]
    fn monitor_refuses_unsupported_commands_without_ending_machine() {
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("refusals");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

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

        // StartColdBoot with lease_deadline_ms == 0 is refused and leaves monitor Idle.
        let zero_lease = sample_cold_boot(500, 0);
        send_msg(
            &mut client,
            30,
            &WardenControlMessage::StartColdBoot(zero_lease),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 30);
        match msg {
            WardenControlMessage::Error { code, message } => {
                assert_eq!(code, error_codes::RUNTIME_INIT_FAILED);
                assert!(message.contains("lease_deadline_ms"), "msg: {message}");
            }
            other => panic!("expected Error for zero lease_deadline_ms, got {other:?}"),
        }

        // StartColdBoot with non-zero spec_blob without overlay disks is refused and leaves monitor Idle.
        let mut unresolved_spec = sample_cold_boot(500, 60_000);
        unresolved_spec.spec_blob = BlobId::new(rvisor_protocol::BlobTag(1), [0x42; 32]);
        send_msg(
            &mut client,
            31,
            &WardenControlMessage::StartColdBoot(unresolved_spec),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 31);
        match msg {
            WardenControlMessage::Error { code, message } => {
                assert_eq!(code, error_codes::EOPNOTSUPP);
                assert!(message.contains("spec_blob"), "msg: {message}");
            }
            other => panic!("expected Error for unresolved spec_blob, got {other:?}"),
        }

        send_msg(&mut client, 32, &WardenControlMessage::QueryStatus);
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
        assert!(
            stderr.contains("ConsoleResize"),
            "expected ConsoleResize diagnostic on stderr, got: {stderr:?}"
        );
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
        let job_dir = dir.path().to_str().unwrap();
        let too_many_vcpus = (MAX_VCPUS + 1).to_string();
        let min_mib = MIN_RAM_BYTES >> 20;
        let too_small = (min_mib - 2).to_string();
        let unaligned = (min_mib + 1).to_string();

        let cases: &[(&[&str], &str)] = &[
            (
                &["--job-dir", job_dir, "--kernel", k, "--agent", "--agent"],
                "duplicate flag: --agent",
            ),
            (
                &["--job-dir", job_dir, "--kernel", k, "--agent=1"],
                "--agent",
            ),
            (
                &["--job-dir", job_dir, "--kernel", k, "--agent-timeout-ms=1"],
                "requires --agent",
            ),
            (
                &[
                    "--job-dir",
                    job_dir,
                    "--kernel",
                    k,
                    "--agent",
                    "--agent-timeout-ms=0",
                ],
                "--agent-timeout-ms",
            ),
            (
                &[
                    "--job-dir",
                    job_dir,
                    "--kernel",
                    k,
                    "--agent",
                    "--agent-timeout-ms=no",
                ],
                "--agent-timeout-ms",
            ),
            (
                &[
                    "--job-dir",
                    job_dir,
                    "--kernel",
                    k,
                    "--agent",
                    "--cmdline=x -- \"rvisor.agent=/dev/other\"",
                ],
                "rvisor.agent",
            ),
            (
                &[
                    "--job-dir",
                    job_dir,
                    "--kernel",
                    k,
                    "--initrd=i",
                    "--lower-disk=l",
                ],
                "--upper-disk",
            ),
            (
                &[
                    "--job-dir",
                    job_dir,
                    "--kernel",
                    k,
                    "--initrd=i",
                    "--upper-disk=u",
                ],
                "--lower-disk",
            ),
            (
                &[
                    "--job-dir",
                    job_dir,
                    "--kernel",
                    k,
                    "--lower-disk=l",
                    "--upper-disk=u",
                    "--initrd=i",
                    "--root-disk=r",
                ],
                "--root-disk",
            ),
            (
                &[
                    "--job-dir",
                    job_dir,
                    "--kernel",
                    k,
                    "--lower-disk=l",
                    "--upper-disk=u",
                ],
                "--initrd",
            ),
            (
                &[
                    "--job-dir",
                    job_dir,
                    "--kernel",
                    k,
                    "--initrd=i",
                    "--lower-disk=l",
                    "--upper-disk=u",
                    "--cmdline",
                    "rvisor.upper=/dev/vdc",
                ],
                "--cmdline",
            ),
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
                    &too_many_vcpus,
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
                    &too_small,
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
                    &unaligned,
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
            // An invocation wrongly accepted serves its socket until it is killed.
            let (status, stdout, stderr) =
                ChildGuard::spawn(args).wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
            assert_eq!(
                status.code(),
                Some(2),
                "expected exit 2 for {args:?}, got {:?} (stderr: {stderr:?})",
                status.code(),
            );
            assert!(
                stdout.is_empty(),
                "expected empty stdout for {args:?}, got {stdout:?}"
            );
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
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("reconnect");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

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
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("lease-expiry");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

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
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("lease-renew");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, _journal_path) =
            spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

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

    #[test]
    fn monitor_terminate_honors_grace_period_and_allows_immediate_override() {
        let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("terminate-grace");
        let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
        let (mut child, sock_path, journal_path) =
            spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

        let mut client =
            connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
        let start = sample_cold_boot(950, 60_000);
        send_msg(&mut client, 1, &WardenControlMessage::StartColdBoot(start));
        let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(msg, WardenControlMessage::Ready);

        // Request a long grace period and verify the machine remains running during it.
        send_msg(
            &mut client,
            2,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 10_000 }),
        );
        thread::sleep(Duration::from_millis(150));
        send_msg(&mut client, 3, &WardenControlMessage::QueryStatus);
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 3);
        assert_eq!(msg, WardenControlMessage::Status(WardenStatus::Running));

        // A follow-up Terminate with grace_ms == 0 cuts the grace window short immediately.
        let t0 = Instant::now();
        send_msg(
            &mut client,
            4,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 4);
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "immediate Terminate override should not wait for the 10s grace window"
        );
        let WardenControlMessage::Exited(record) = msg else {
            panic!("expected Exited after immediate Terminate override, got {msg:?}");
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
}

// CI reruns fully qualified names beginning with linux_ with capture disabled and checks for skips.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux_agent {
    use super::linux::*;
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Instant;

    use rvisor_blob::MemoryStore;
    use rvisor_image::{build_root_lower, build_root_upper, ingest_single_binary};
    use rvisor_protocol::{
        ExitReason, PlacementEpoch, SnapshotMode, SnapshotParts, WardenControlMessage as Msg,
        WardenExec, WardenExecResult as ResultMsg, WardenSnapshot, WardenTerminate,
    };
    use rvisor_warden_control::{
        DEFAULT_MAX_FRAME_PAYLOAD_LEN, ExitJournal, error_codes, read_frame,
    };

    struct Monitor {
        child: ChildGuard,
        client: UnixStream,
        socket: PathBuf,
        journal: PathBuf,
        dir: TempDir,
    }

    impl Monitor {
        fn start(dir: TempDir, kernel: &Path, flags: &[&str]) -> Self {
            Self::start_with_lease(dir, kernel, flags, 120_000)
        }

        fn start_with_lease(dir: TempDir, kernel: &Path, flags: &[&str], lease_ms: u64) -> Self {
            let (mut child, socket, journal) = spawn_with_disks(dir.path(), kernel, flags);
            let mut client =
                connect_with_deadline(&socket, &mut child, Instant::now() + CONNECT_DEADLINE);
            send_msg(
                &mut client,
                1,
                &Msg::StartColdBoot(sample_cold_boot(1, lease_ms)),
            );
            Self {
                child,
                client,
                socket,
                journal,
                dir,
            }
        }

        fn disk(cmdline: &str) -> Option<Self> {
            let (kernel, fixture) = kvm_and_fixture()?;
            let dir = TempDir::new("agent");
            let root = copy_rootfs_into(&fixture, dir.path());
            if cmdline.contains("/sbin/rvisor-vivid-agent") && !has_agent(&fixture) {
                return None;
            }
            Some(Self::start(
                dir,
                &kernel,
                &[
                    "--root-disk",
                    root.to_str().unwrap(),
                    "--agent",
                    "--cmdline",
                    cmdline,
                ],
            ))
        }

        fn ready(&mut self) {
            let (hdr, msg) = recv_msg(&mut self.client, BOOT_EXIT_TIMEOUT);
            assert_eq!((hdr.correlation_id, msg), (1, Msg::Ready));
        }

        fn terminate(&mut self) {
            send_msg(
                &mut self.client,
                99,
                &Msg::Terminate(WardenTerminate { grace_ms: 0 }),
            );
        }

        fn exited(&mut self, id: u64, reason: ExitReason) {
            let (hdr, msg) = recv_msg(&mut self.client, CONTROL_TIMEOUT);
            let Msg::Exited(record) = msg else {
                panic!("expected Exited, got {msg:?}")
            };
            assert_eq!((hdr.correlation_id, record.reason), (id, reason));
            assert_eq!(ExitJournal::read_file(&self.journal).unwrap(), record);
            self.ended();
        }

        fn ended(&mut self) {
            let (status, _, stderr) = self
                .child
                .wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
            assert_eq!(status.code(), Some(0), "{stderr}");
            assert_eq!(
                read_frame(&mut self.client, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap(),
                None,
                "extra reply"
            );
        }
    }

    fn has_agent(rootfs: &Path) -> bool {
        let manifest = fs::read_to_string(rootfs.with_file_name("MANIFEST")).unwrap();
        if manifest
            .lines()
            .any(|l| l.starts_with("vivid_agent_sha256="))
        {
            return true;
        }
        assert!(
            std::env::var_os("RVISOR_VIVID_FIXTURE").is_none(),
            "named fixture has no agent"
        );
        eprintln!("skipping Vivid monitor test: fixture has no guest agent");
        false
    }

    fn send_exec(client: &mut UnixStream, id: u64, argv: &[&str], timeout_ms: u64) {
        send_msg(
            client,
            id,
            &Msg::Exec(WardenExec {
                argv: argv.iter().map(|s| s.to_string()).collect(),
                env: vec![],
                workdir: None,
                timeout_ms,
            }),
        );
    }

    fn result(client: &mut UnixStream, id: u64) -> ResultMsg {
        let (hdr, msg) = recv_msg(client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, id, "{msg:?}");
        let Msg::ExecResult(result) = msg else {
            panic!("expected ExecResult, got {msg:?}")
        };
        result
    }

    fn exited(code: i32, stdout: &[u8], stderr: &[u8]) -> ResultMsg {
        ResultMsg::Exited {
            exit_code: code,
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        }
    }

    const AGENT_INIT: &str = "init=/sbin/rvisor-vivid-agent -- init-argument";

    #[test]
    fn the_agent_banner_quoted_in_another_argument_is_not_the_agent() {
        let Some(mut vm) = Monitor::disk(
            r#"loglevel=8 init=/sbin/rvisor-vivid-agent example="serving on /dev/hvc1""#,
        ) else {
            return;
        };
        vm.ready();
        vm.terminate();
        vm.exited(99, ExitReason::Killed);
    }

    #[test]
    fn a_client_that_stops_reading_holds_up_no_other() {
        let Some(mut vm) = Monitor::disk(AGENT_INIT) else {
            return;
        };
        vm.ready();
        // A result of 983,040 bytes that its client does not read. The monitor binds its
        // control server with a 106,496-byte requested send buffer (212,992 bytes effective on
        // Linux after kernel doubling), so this frame exceeds the socket send buffer regardless
        // of the host's `net.core.wmem_default` and stalls the client's writer thread until
        // read (or closed after the server's two-second write timeout).
        const FILL: &str = "dd if=/dev/zero bs=65536 count=15 2>/dev/null";
        let sh = |client: &mut UnixStream, id, script: &str| {
            send_exec(client, id, &["/bin/sh", "-c", script], 10_000)
        };
        let filled = |client: &mut UnixStream, id| {
            let ResultMsg::Exited {
                exit_code: 0,
                stdout,
                ..
            } = result(client, id)
            else {
                panic!("exec {id} did not exit 0")
            };
            assert_eq!(stdout.len(), 15 * 65536);
        };
        // An exec leaves a file once every exec ahead of it on its connection has an answer queued.
        let await_file = |vm: &mut Monitor, id, file: &str| {
            let deadline = Instant::now() + CONTROL_TIMEOUT;
            loop {
                sh(&mut vm.client, id, &format!("test -e {file}"));
                if matches!(
                    result(&mut vm.client, id),
                    ResultMsg::Exited { exit_code: 0, .. }
                ) {
                    return;
                }
                assert!(Instant::now() < deadline, "{file} never appeared");
            }
        };

        let mut stalled = UnixStream::connect(&vm.socket).unwrap();
        sh(&mut stalled, 10, FILL);
        sh(&mut stalled, 11, "echo 1 >/first");
        await_file(&mut vm, 20, "/first");
        let snapshot = WardenSnapshot {
            epoch: PlacementEpoch(3),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        };
        send_msg(&mut stalled, 12, &Msg::Snapshot(snapshot));
        sh(&mut stalled, 13, "echo 1 >/second");
        // The supervisor took the Snapshot, unread answers ahead of its refusal or not, before
        // the exec behind it ran.
        await_file(&mut vm, 21, "/second");
        filled(&mut stalled, 10);
        assert_eq!(result(&mut stalled, 11), exited(0, b"", b""));
        let (hdr, msg) = recv_msg(&mut stalled, CONTROL_TIMEOUT);
        let refusal = Msg::Error {
            code: -95,
            message: "Snapshot is not supported by rvisor-vivid-monitor".into(),
        };
        assert_eq!((hdr.correlation_id, msg), (12, refusal));
        assert_eq!(result(&mut stalled, 13), exited(0, b"", b""));

        // A peer that never reads must actually stall on the 983,040-byte frame against the
        // monitor's fixed send buffer and be closed by the server's two-second write timeout
        // without delaying the healthy client. On Linux, `write_all` takes two `SO_SNDTIMEO`
        // intervals to error after a partial write (the first `write` queues `SO_SNDBUF`, waits
        // one timeout, and returns the short count; the second waits one timeout and fails).
        let mut abandoned = UnixStream::connect(&vm.socket).unwrap();
        sh(&mut abandoned, 30, FILL);
        sh(&mut abandoned, 31, "echo 1 >/fourth");
        await_file(&mut vm, 23, "/fourth");
        let stall_deadline = Instant::now() + std::time::Duration::from_millis(5500);
        while Instant::now() < stall_deadline {
            sh(&mut vm.client, 24, "true");
            assert_eq!(result(&mut vm.client, 24), exited(0, b"", b""));
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        abandoned
            .set_read_timeout(Some(CONTROL_TIMEOUT))
            .expect("set abandoned read timeout");
        let mut partial = Vec::new();
        std::io::Read::read_to_end(&mut abandoned, &mut partial)
            .expect("abandoned peer should see EOF after write timeout");
        assert!(
            partial.len() < 15 * 65536,
            "abandoned client received {} bytes (>= {}), so the 983,040-byte frame did not stall",
            partial.len(),
            15 * 65536
        );
        drop(abandoned);

        sh(&mut stalled, 14, FILL);
        sh(&mut stalled, 15, "echo 1 >/third");
        await_file(&mut vm, 22, "/third");
        vm.terminate();
        let (_, msg) = recv_msg(&mut vm.client, CONTROL_TIMEOUT);
        assert!(matches!(msg, Msg::Exited(_)), "{msg:?}");
        // `Exited` reached the other client with answers for this one unread, and this one's
        // frames are whole up to its own `Exited`.
        while !matches!(recv_msg(&mut stalled, CONTROL_TIMEOUT).1, Msg::Exited(_)) {}
        drop(stalled);
        vm.ended();
    }

    #[test]
    fn execs_in_order_on_the_requesting_connection() {
        let Some(mut vm) = Monitor::disk(AGENT_INIT) else {
            return;
        };
        vm.ready();
        assert_dir_entries(vm.dir.path(), &["rootfs.ext4", "warden.sock"]);
        send_exec(&mut vm.client, 9, &["/bin/echo", "hello"], 5000);
        send_exec(
            &mut vm.client,
            4,
            &["/bin/sh", "-c", "echo problem >&2; exit 23"],
            5000,
        );
        assert_eq!(result(&mut vm.client, 9), exited(0, b"hello\n", b""));
        assert_eq!(result(&mut vm.client, 4), exited(23, b"", b"problem\n"));
        let mut other = UnixStream::connect(&vm.socket).unwrap();
        send_exec(
            &mut other,
            9,
            &[
                "/bin/grep",
                "-q",
                "rvisor.agent=/dev/hvc1 .*-- init-argument",
                "/proc/cmdline",
            ],
            5000,
        );
        assert_eq!(result(&mut other, 9), exited(0, b"", b""));
        vm.terminate();
        vm.exited(99, ExitReason::Killed);
    }

    #[test]
    fn guest_timeout_then_another_exec() {
        let Some(mut vm) = Monitor::disk(AGENT_INIT) else {
            return;
        };
        vm.ready();
        send_exec(&mut vm.client, 2, &["/bin/sleep", "20"], 75);
        assert_eq!(
            result(&mut vm.client, 2),
            ResultMsg::Failed {
                code: -110,
                message: "sandbox exec: timed out".into(),
            }
        );
        send_exec(&mut vm.client, 3, &["/bin/echo", "again"], 5000);
        assert_eq!(result(&mut vm.client, 3), exited(0, b"again\n", b""));
        vm.terminate();
        vm.exited(99, ExitReason::Killed);
    }

    #[test]
    fn an_exec_that_expires_in_the_queue_never_runs() {
        let Some(mut vm) = Monitor::disk(AGENT_INIT) else {
            return;
        };
        vm.ready();
        send_exec(&mut vm.client, 2, &["/bin/sleep", "3"], 6000);
        send_exec(&mut vm.client, 3, &["/bin/touch", "/expired"], 100);
        assert_eq!(
            result(&mut vm.client, 3),
            ResultMsg::Failed {
                code: -110,
                message: "guest agent exec result timed out".into(),
            }
        );
        assert_eq!(result(&mut vm.client, 2), exited(0, b"", b""));
        send_exec(
            &mut vm.client,
            4,
            &["/bin/test", "!", "-e", "/expired"],
            5000,
        );
        assert_eq!(result(&mut vm.client, 4), exited(0, b"", b""));
        vm.terminate();
        vm.exited(99, ExitReason::Killed);
    }

    #[test]
    fn host_deadline_then_a_late_reply_and_another_exec() {
        // The kernel protects PID 1 from SIGSTOP. Start the real agent as its child so
        // an exec can stop the agent's own timeout handler while its host keeps running.
        let Some(mut vm) = Monitor::disk(
            r#"init=/bin/sh -- -c "mount -t devtmpfs devtmpfs /dev; mount -t proc proc /proc; /sbin/rvisor-vivid-agent --channel /dev/hvc1 & wait""#,
        ) else {
            return;
        };
        vm.ready();
        send_exec(
            &mut vm.client,
            7,
            &[
                "/bin/sh",
                "-c",
                "kill -STOP $PPID; sleep 4; kill -CONT $PPID; exit 19",
            ],
            300,
        );
        send_exec(&mut vm.client, 8, &["/bin/echo", "after"], 10_000);
        assert_eq!(
            result(&mut vm.client, 7),
            ResultMsg::Failed {
                code: -110,
                message: "guest agent exec result timed out".into(),
            }
        );
        assert_eq!(result(&mut vm.client, 8), exited(0, b"after\n", b""));
        vm.terminate();
        vm.exited(99, ExitReason::Killed);
    }

    fn interrupted(guest_reboot: bool) {
        let Some(mut vm) = Monitor::disk(AGENT_INIT) else {
            return;
        };
        vm.ready();
        let root = vm.dir.path().join("rootfs.ext4");
        let marker = format!(
            "RVISOR-EXEC-STARTED-{}-{}",
            std::process::id(),
            vm.dir.path().file_name().unwrap().to_string_lossy()
        );
        if !guest_reboot {
            assert!(!file_contains_bytes(&root, marker.as_bytes()));
        }
        let cmd = if guest_reboot {
            "sleep 0.3; reboot -f; sleep 60".to_string()
        } else {
            format!("echo {marker} > /exec-started; sync; sleep 60")
        };
        send_exec(&mut vm.client, 2, &["/bin/sh", "-c", &cmd], 60_000);
        send_exec(&mut vm.client, 3, &["/bin/true"], 60_000);
        let mut other = UnixStream::connect(&vm.socket).unwrap();
        send_msg(&mut other, 8, &Msg::QueryStatus);
        assert_eq!(
            recv_msg(&mut other, CONTROL_TIMEOUT).1,
            Msg::Status(rvisor_protocol::WardenStatus::Running)
        );
        if !guest_reboot {
            let deadline = Instant::now() + CONTROL_TIMEOUT;
            while !file_contains_bytes(&root, marker.as_bytes()) {
                assert!(Instant::now() < deadline, "first exec never started");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            vm.terminate();
        }
        for id in [2, 3] {
            assert!(matches!(
                result(&mut vm.client, id),
                ResultMsg::Failed { .. }
            ));
        }
        if guest_reboot {
            vm.exited(0, ExitReason::Exited);
        } else {
            vm.exited(99, ExitReason::Killed);
        }
    }

    #[test]
    fn terminate_fails_running_and_queued_exec() {
        interrupted(false);
    }

    #[test]
    fn guest_reboot_fails_running_and_queued_exec() {
        interrupted(true);
    }

    #[test]
    fn an_exec_admitted_behind_terminate_is_failed_before_exited() {
        let Some(mut vm) = Monitor::disk(AGENT_INIT) else {
            return;
        };
        vm.ready();
        // One write: the server either admits the Exec before `close_admission` (so it fails
        // before `Exited`) or refuses it with `INVALID_STATE` once admission is closed.
        let mut frames = Msg::Terminate(WardenTerminate { grace_ms: 0 })
            .encode_frame(99)
            .unwrap();
        let exec = Msg::Exec(WardenExec {
            argv: vec!["/bin/true".into()],
            env: vec![],
            workdir: None,
            timeout_ms: 5000,
        });
        frames.extend(exec.encode_frame(5).unwrap());
        vm.client.write_all(&frames).unwrap();
        let (hdr, msg) = recv_msg(&mut vm.client, CONTROL_TIMEOUT);
        if matches!(msg, Msg::Exited(_)) {
            // The server's reader fell behind `close_admission` and `notify_exited` wrote first.
            let (late, refusal) = recv_msg(&mut vm.client, CONTROL_TIMEOUT);
            let Msg::Error { code, .. } = refusal else {
                panic!("an admitted exec was answered after Exited: {refusal:?}")
            };
            assert_eq!((late.correlation_id, code), (5, error_codes::INVALID_STATE));
            eprintln!("exec behind terminate was not admitted: order not exercised");
            vm.ended();
            return;
        }
        assert_eq!(hdr.correlation_id, 5, "{msg:?}");
        match msg {
            Msg::ExecResult(ResultMsg::Failed { code: -5, .. }) => {}
            Msg::Error {
                code: error_codes::INVALID_STATE,
                ..
            } => {
                eprintln!("exec behind terminate was refused after close_admission");
            }
            other => panic!("unexpected reply for exec behind terminate: {other:?}"),
        }
        vm.exited(99, ExitReason::Killed);
    }

    #[test]
    fn terminate_and_lease_fence_while_waiting_for_hello() {
        let Some((kernel, fixture)) = kvm_and_fixture() else {
            return;
        };
        for terminate in [true, false] {
            let dir = TempDir::new("stop-at-boot");
            let root = copy_rootfs_into(&fixture, dir.path());
            let mut vm = Monitor::start_with_lease(
                dir,
                &kernel,
                &[
                    "--root-disk",
                    root.to_str().unwrap(),
                    "--agent",
                    "--cmdline",
                    "init=/bin/sh",
                ],
                if terminate { 120_000 } else { 300 },
            );
            if terminate {
                vm.terminate();
                vm.exited(99, ExitReason::Killed);
            } else {
                vm.exited(0, ExitReason::Failed);
            }
        }
    }

    #[test]
    fn guest_reboots_before_hello() {
        let Some(mut vm) = Monitor::disk("init=/sbin/vivid-init vivid.exit=reboot") else {
            return;
        };
        failed_start(&mut vm, "VIVID-FIXTURE-READY");
    }

    fn failed_start(vm: &mut Monitor, console: &str) {
        let (hdr, msg) = recv_msg(&mut vm.client, BOOT_EXIT_TIMEOUT);
        assert_eq!(hdr.correlation_id, 1);
        let Msg::Error { code, message } = msg else {
            panic!("expected failed start, got {msg:?}")
        };
        assert_eq!(
            code,
            rvisor_vivid::monitor::error_codes::RUNTIME_INIT_FAILED
        );
        assert!(
            message.contains("guest agent did not answer") && message.contains(console),
            "{message}"
        );
        vm.ended();
        assert!(!vm.journal.exists());
    }

    #[test]
    fn no_hello_within_the_timeout_fails_the_start() {
        let Some((kernel, fixture)) = kvm_and_fixture() else {
            return;
        };
        let dir = TempDir::new("no-hello");
        let root = copy_rootfs_into(&fixture, dir.path());
        let mut vm = Monitor::start(
            dir,
            &kernel,
            &[
                "--root-disk",
                root.to_str().unwrap(),
                "--agent",
                "--cmdline",
                "init=/bin/sh",
                "--agent-timeout-ms=300",
            ],
        );
        // However far the guest has booted by then.
        failed_start(&mut vm, "");
    }

    #[test]
    fn a_banner_without_an_agent_is_not_ready_and_an_early_exec_is_refused() {
        // PID 1 prints the agent's banner without starting an agent, and ends the guest a
        // second later: with that line on the console there must be no Ready without a
        // protocol reply. The guest sets the pace, not a timeout. Formatting the banner with
        // printf keeps the literal substring out of the kernel's command-line echo.
        let Some(mut vm) = Monitor::disk(
            r#"panic=0 init=/bin/sh -- -c "mount -t devtmpfs devtmpfs /dev; printf '%s %s\n' serving 'on /dev/hvc1' >&2; sleep 1; reboot -f; exec sleep 60""#,
        ) else {
            return;
        };
        send_exec(&mut vm.client, 2, &["/bin/true"], 5000);
        let (hdr, msg) = recv_msg(&mut vm.client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 2);
        assert!(
            matches!(
                msg,
                Msg::Error {
                    code: error_codes::INVALID_STATE,
                    ..
                }
            ),
            "{msg:?}"
        );
        failed_start(&mut vm, "serving on /dev/hvc1");
    }

    fn file_contains_bytes(path: &Path, needle: &[u8]) -> bool {
        assert!(!needle.is_empty());
        let mut file = fs::File::open(path).unwrap();
        let chunk_size = (1 << 20).max(needle.len());
        let overlap = needle.len() - 1;
        let mut buf = vec![0u8; overlap + chunk_size];
        let mut carry = 0;
        loop {
            let n = file.read(&mut buf[carry..]).unwrap();
            if n == 0 {
                return false;
            }
            let total = carry + n;
            if buf[..total].windows(needle.len()).any(|w| w == needle) {
                return true;
            }
            carry = overlap.min(total);
            buf.copy_within(total - carry..total, 0);
        }
    }

    fn debugfs_tool() -> Option<PathBuf> {
        if let Some(tool) = std::env::var_os("RVISOR_VIVID_DEBUGFS") {
            return Some(tool.into());
        }
        ["/usr/sbin/debugfs", "/sbin/debugfs", "/usr/bin/debugfs"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
    }

    fn debugfs(tool: &Path, image: &Path, command: &str) -> Vec<u8> {
        let out = Command::new(tool)
            .args(["-R", command])
            .arg(image)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    #[test]
    fn overlay_monitors_share_only_the_lower() {
        let Some((kernel, root)) = kvm_and_fixture() else {
            return;
        };
        let initrd = kernel.with_file_name("initrd.cpio");
        if !initrd.is_file() {
            assert!(
                std::env::var_os("RVISOR_VIVID_FIXTURE").is_none(),
                "named fixture lacks initrd.cpio"
            );
            eprintln!("skipping Vivid monitor test: no initrd.cpio");
            return;
        }
        let tool = debugfs_tool();
        let busybox = match (std::env::var_os("RVISOR_VIVID_BUSYBOX"), &tool) {
            (Some(path), _) => fs::read(path).expect("read RVISOR_VIVID_BUSYBOX"),
            (None, Some(tool)) => debugfs(tool, &root, "cat /bin/busybox"),
            (None, None) => {
                eprintln!(
                    "skipping Vivid monitor test: no debugfs found (set RVISOR_VIVID_DEBUGFS or RVISOR_VIVID_BUSYBOX)"
                );
                return;
            }
        };
        let dir = TempDir::new("lower");
        let lower = dir.path().join("lower.erofs");
        assert!(busybox.starts_with(b"\x7fELF"));
        let store = MemoryStore::new();
        let image = ingest_single_binary(
            &store,
            "/busybox",
            &busybox,
            Default::default(),
            &Default::default(),
        )
        .unwrap();
        build_root_lower(&store, &image.image_id, &lower).unwrap();
        let start = || {
            let job = TempDir::new("upper");
            let upper = job.path().join("upper.ext4");
            build_root_upper(64 << 20, &upper).unwrap();
            Monitor::start(
                job,
                &kernel,
                &[
                    "--agent",
                    "--lower-disk",
                    lower.to_str().unwrap(),
                    "--upper-disk",
                    upper.to_str().unwrap(),
                    "--initrd",
                    initrd.to_str().unwrap(),
                ],
            )
        };
        let mut first = start();
        let mut second = start();
        for vm in [&mut first, &mut second] {
            vm.ready();
            send_exec(
                &mut vm.client,
                4,
                &[
                    "/busybox",
                    "grep",
                    "-q",
                    "^overlay / overlay ",
                    "/proc/1/mounts",
                ],
                5000,
            );
            assert_eq!(result(&mut vm.client, 4), exited(0, b"", b""));
        }
        send_exec(
            &mut first.client,
            5,
            &[
                "/busybox",
                "sh",
                "-c",
                "echo private > /written && /busybox sync",
            ],
            5000,
        );
        assert_eq!(result(&mut first.client, 5), exited(0, b"", b""));
        send_exec(
            &mut second.client,
            6,
            &["/busybox", "test", "!", "-e", "/written"],
            5000,
        );
        assert_eq!(result(&mut second.client, 6), exited(0, b"", b""));
        first.terminate();
        first.exited(99, ExitReason::Killed);
        second.terminate();
        second.exited(99, ExitReason::Killed);
        let first_upper = first.dir.path().join("upper.ext4");
        if let Some(tool) = &tool {
            assert_eq!(
                debugfs(tool, &first_upper, "cat /upper/written"),
                b"private\n"
            );
        } else {
            let mut reopened = Monitor::start(
                TempDir::new("reopen"),
                &kernel,
                &[
                    "--agent",
                    "--lower-disk",
                    lower.to_str().unwrap(),
                    "--upper-disk",
                    first_upper.to_str().unwrap(),
                    "--initrd",
                    initrd.to_str().unwrap(),
                ],
            );
            reopened.ready();
            send_exec(
                &mut reopened.client,
                7,
                &["/busybox", "cat", "/written"],
                5000,
            );
            assert_eq!(
                result(&mut reopened.client, 7),
                exited(0, b"private\n", b"")
            );
            reopened.terminate();
            reopened.exited(99, ExitReason::Killed);
        }
    }
}
