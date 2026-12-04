use tempfile::TempDir;

use crate::helpers::*;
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
use rvisor_warden_control::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, ExitJournal, error_codes, read_frame};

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
        let dir = temp_dir("agent");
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
    let Some(mut vm) =
        Monitor::disk(r#"loglevel=8 init=/sbin/rvisor-vivid-agent example="serving on /dev/hvc1""#)
    else {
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
        let dir = temp_dir("stop-at-boot");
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
    let dir = temp_dir("no-hello");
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
    let dir = temp_dir("lower");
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
        let job = temp_dir("upper");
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
            temp_dir("reopen"),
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
