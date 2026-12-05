use std::fs::{self, OpenOptions, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, BlobId, ExitReason, JobId, PROTOCOL_VERSION, PlacementEpoch, RuntimeControlMessage,
    RuntimeExec, RuntimeExecResult, RuntimeSnapshot, RuntimeStartFromManifest, RuntimeStatus,
    RuntimeTerminate, SnapshotMode, SnapshotParts, SpawnMode,
};
use rvisor_vivid::monitor::error_codes;
use rvisor_warden_control::{ExitJournal, error_codes as control_error_codes};

#[cfg(target_arch = "aarch64")]
use rvisor_vivid::arm64::layout::{MAX_VCPUS, MIN_RAM_BYTES};
#[cfg(target_arch = "x86_64")]
use rvisor_vivid::x86_64::{boot::MAX_VCPUS, layout::MIN_RAM_BYTES};

use crate::helpers::*;
use crate::lifecycle::newc_entry;

#[test]
fn monitor_start_failure_missing_kernel_and_unreadable_root_disk() {
    // Case A: nonexistent kernel path.
    {
        let dir = temp_dir("fail-missing-kernel");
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
            &RuntimeControlMessage::StartColdBoot(sample_cold_boot(401, 60_000)),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 40);
        match msg {
            RuntimeControlMessage::Error { code, message } => {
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
        let dir = temp_dir("fail-unreadable-disk");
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
            &RuntimeControlMessage::StartColdBoot(sample_cold_boot(402, 60_000)),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 41);
        match msg {
            RuntimeControlMessage::Error { code, message } => {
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
        let dir = temp_dir("missing-overlay-disk");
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
            &RuntimeControlMessage::StartColdBoot(sample_cold_boot(403, 60_000)),
        );
        let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
        assert_eq!(hdr.correlation_id, 42);
        let RuntimeControlMessage::Error { code, message } = msg else {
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
    let dir = temp_dir("refusals");
    let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
    let (mut child, sock_path, journal_path) =
        spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

    let mut client =
        connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);

    send_msg(
        &mut client,
        1,
        &RuntimeControlMessage::Hello {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    );
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    let RuntimeControlMessage::HelloAck {
        negotiated_protocol_version: wire_ver,
    } = msg
    else {
        panic!("expected HelloAck, got {msg:?}");
    };
    assert!(wire_ver >= PROTOCOL_VERSION);

    // StartFromManifest while Idle without --blob-dir fails cleanly and leaves monitor Idle.
    let manifest_start = RuntimeStartFromManifest {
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
        &RuntimeControlMessage::StartFromManifest(manifest_start),
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 2);
    match msg {
        RuntimeControlMessage::Error { code, message } => {
            assert_eq!(code, error_codes::SNAPSHOT_FAILED);
            assert!(message.contains("--blob-dir"), "msg: {message}");
        }
        other => panic!("expected Error for StartFromManifest, got {other:?}"),
    }

    send_msg(&mut client, 3, &RuntimeControlMessage::QueryStatus);
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Status(RuntimeStatus::Idle));

    // StartColdBoot with lease_deadline_ms == 0 is refused and leaves monitor Idle.
    let zero_lease = sample_cold_boot(500, 0);
    send_msg(
        &mut client,
        30,
        &RuntimeControlMessage::StartColdBoot(zero_lease),
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 30);
    match msg {
        RuntimeControlMessage::Error { code, message } => {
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
        &RuntimeControlMessage::StartColdBoot(unresolved_spec),
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 31);
    match msg {
        RuntimeControlMessage::Error { code, message } => {
            assert_eq!(code, error_codes::EOPNOTSUPP);
            assert!(message.contains("spec_blob"), "msg: {message}");
        }
        other => panic!("expected Error for unresolved spec_blob, got {other:?}"),
    }

    send_msg(&mut client, 32, &RuntimeControlMessage::QueryStatus);
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Status(RuntimeStatus::Idle));

    // Now start via StartColdBoot.
    let start = sample_cold_boot(501, 60_000);
    send_msg(&mut client, 4, &RuntimeControlMessage::StartColdBoot(start));
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Ready);

    // ConsoleResize is ignored without affecting the running machine.
    send_msg_versioned(
        &mut client,
        wire_ver,
        5,
        &RuntimeControlMessage::ConsoleResize { rows: 24, cols: 80 },
    );

    // Exec is answered with ExecResult::Failed(-EOPNOTSUPP) naming Exec.
    send_msg_versioned(
        &mut client,
        wire_ver,
        6,
        &RuntimeControlMessage::Exec(RuntimeExec {
            argv: vec![String::from("/bin/true")],
            env: Vec::new(),
            workdir: None,
            timeout_ms: 5_000,
        }),
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 6);
    match msg {
        RuntimeControlMessage::ExecResult(RuntimeExecResult::Failed { code, message }) => {
            assert_eq!(code, error_codes::EOPNOTSUPP);
            assert!(message.contains("Exec"), "msg: {message}");
        }
        other => panic!("expected ExecResult::Failed, got {other:?}"),
    }

    // Snapshot without --blob-dir is answered with Error(SNAPSHOT_FAILED) without ending machine.
    send_msg_versioned(
        &mut client,
        wire_ver,
        7,
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(3),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 7);
    match msg {
        RuntimeControlMessage::Error { code, message } => {
            assert_eq!(code, error_codes::SNAPSHOT_FAILED);
            assert!(message.contains("--blob-dir"), "msg: {message}");
        }
        other => panic!("expected Error for Snapshot, got {other:?}"),
    }

    // StartFromManifest while Running is rejected by WardenControlServer without ending machine.
    send_msg_versioned(
        &mut client,
        wire_ver,
        8,
        &RuntimeControlMessage::StartFromManifest(manifest_start),
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 8);
    assert!(matches!(
        msg,
        RuntimeControlMessage::Error {
            code: control_error_codes::INVALID_STATE,
            ..
        }
    ));

    // Machine is still running and Terminate afterwards works cleanly.
    send_msg(&mut client, 9, &RuntimeControlMessage::QueryStatus);
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Status(RuntimeStatus::Running));

    send_msg(
        &mut client,
        10,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 500 }),
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 10);
    let RuntimeControlMessage::Exited(record) = msg else {
        panic!("expected Exited after Terminate, got {msg:?}");
    };
    assert_eq!(record.reason, ExitReason::Killed);
    assert_eq!(record.exit_code, 9);
    assert_eq!(
        ExitJournal::read_file(&journal_path).expect("journal"),
        record
    );
    drop(client);

    let (status, stdout, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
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
    let dir = temp_dir("cli-bad");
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
                "--blob-dir=",
            ],
            "--blob-dir",
        ),
        (
            &[
                "--control-socket",
                s,
                "--exit-journal",
                j,
                "--kernel",
                k,
                "--pager-socket=",
            ],
            "--pager-socket",
        ),
        (
            &[
                "--control-socket",
                s,
                "--exit-journal",
                j,
                "--kernel",
                k,
                "--unknown-flag",
                "/tmp",
            ],
            "--unknown-flag",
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
    let dir = temp_dir("reconnect");
    let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
    let (mut child, sock_path, journal_path) =
        spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

    let mut client1 =
        connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
    let start = sample_cold_boot(707, 60_000);
    send_msg(
        &mut client1,
        1,
        &RuntimeControlMessage::StartColdBoot(start),
    );
    let (_, msg) = recv_msg(&mut client1, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Ready);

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
    send_msg(&mut client2, 2, &RuntimeControlMessage::QueryStatus);
    let (hdr, msg) = recv_msg(&mut client2, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 2);
    assert_eq!(msg, RuntimeControlMessage::Status(RuntimeStatus::Running));

    send_msg(
        &mut client2,
        3,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 500 }),
    );
    let (hdr, msg) = recv_msg(&mut client2, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 3);
    let RuntimeControlMessage::Exited(record) = msg else {
        panic!("expected Exited after reconnect Terminate, got {msg:?}");
    };
    assert_eq!(record.reason, ExitReason::Killed);
    assert_eq!(record.exit_code, 9);
    assert_eq!(
        ExitJournal::read_file(&journal_path).expect("journal"),
        record
    );
    drop(client2);

    let (status, stdout, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
    assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
}

#[test]
fn monitor_lease_fence_expiry_ends_machine() {
    let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
        return;
    };
    let dir = temp_dir("lease-expiry");
    let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
    let (mut child, sock_path, journal_path) =
        spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

    let mut client =
        connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
    let start = sample_cold_boot(808, 300);
    send_msg(&mut client, 1, &RuntimeControlMessage::StartColdBoot(start));
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Ready);

    // Do not renew the 300ms lease; wait for the monitor to fence itself.
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    let RuntimeControlMessage::Exited(record) = msg else {
        panic!("expected Exited on lease expiry, got {msg:?}");
    };
    let on_disk = ExitJournal::read_file(&journal_path)
        .expect("exit journal must exist before Exited is sent");
    assert_eq!(on_disk, record);
    assert_eq!(record.job_id, start.job_id);
    assert_eq!(record.reason, ExitReason::Failed);
    assert_eq!(record.exit_code, -1);
    drop(client);

    let (status, stdout, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
    assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
}

#[test]
fn monitor_renewed_lease_outlives_its_first_deadline() {
    let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
        return;
    };
    let dir = temp_dir("lease-renew");
    let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
    let (mut child, sock_path, _journal_path) =
        spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

    let mut client =
        connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
    send_msg(
        &mut client,
        1,
        &RuntimeControlMessage::StartColdBoot(sample_cold_boot(909, 3_000)),
    );
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Ready);

    send_msg_versioned(
        &mut client,
        PROTOCOL_VERSION,
        2,
        &RuntimeControlMessage::RenewLease {
            lease_deadline_ms: 60_000,
        },
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 2);
    assert_eq!(msg, RuntimeControlMessage::RenewLeaseAck);

    // Past the first deadline of 3 s.
    thread::sleep(Duration::from_millis(4_000));
    send_msg(&mut client, 3, &RuntimeControlMessage::QueryStatus);
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Status(RuntimeStatus::Running));

    send_msg(
        &mut client,
        4,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
    );
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    let RuntimeControlMessage::Exited(record) = msg else {
        panic!("expected Exited after Terminate, got {msg:?}");
    };
    assert_eq!(record.reason, ExitReason::Killed);
    drop(client);

    let (status, _, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
}

#[test]
fn monitor_terminate_while_idle_ends_the_process_without_a_journal() {
    let dir = temp_dir("idle-terminate");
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
    send_msg(&mut client, 1, &RuntimeControlMessage::QueryStatus);
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Status(RuntimeStatus::Idle));

    send_msg(
        &mut client,
        2,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
    );
    let (status, stdout, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
    assert_dir_entries(dir.path(), &[]);
}

#[test]
fn monitor_terminate_honors_grace_period_and_allows_immediate_override() {
    let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
        return;
    };
    let dir = temp_dir("terminate-grace");
    let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
    let (mut child, sock_path, journal_path) =
        spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

    let mut client =
        connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
    let start = sample_cold_boot(950, 60_000);
    send_msg(&mut client, 1, &RuntimeControlMessage::StartColdBoot(start));
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Ready);

    // Request a long grace period and verify the machine remains running during it.
    send_msg(
        &mut client,
        2,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 10_000 }),
    );
    thread::sleep(Duration::from_millis(150));
    send_msg(&mut client, 3, &RuntimeControlMessage::QueryStatus);
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 3);
    assert_eq!(msg, RuntimeControlMessage::Status(RuntimeStatus::Running));

    // A follow-up Terminate with grace_ms == 0 cuts the grace window short immediately.
    let t0 = Instant::now();
    send_msg(
        &mut client,
        4,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 4);
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "immediate Terminate override should not wait for the 10s grace window"
    );
    let RuntimeControlMessage::Exited(record) = msg else {
        panic!("expected Exited after immediate Terminate override, got {msg:?}");
    };
    assert_eq!(record.reason, ExitReason::Killed);
    assert_eq!(record.exit_code, 9);
    assert_eq!(
        ExitJournal::read_file(&journal_path).expect("journal"),
        record
    );
    drop(client);

    let (status, stdout, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
    assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
}
