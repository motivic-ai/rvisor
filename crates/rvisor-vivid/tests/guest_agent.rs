//! The guest agent (`rvisor-vivid-agent`, from `rvisor-guest`) served over the agent channel of a
//! booted x86-64 Linux guest. Needs a fixture built with `--vivid-agent`.

#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_guest::agent::{Client, ClientError};
use rvisor_protocol::{LifecycleEvent, WardenExec, WardenExecResult};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};

const WAIT: Duration = Duration::from_secs(20);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-guest-agent-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn command(argv: &[&str]) -> WardenExec {
    WardenExec {
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        env: Vec::new(),
        workdir: None,
        timeout_ms: 10_000,
    }
}

fn exited(code: i32, stdout: &[u8], stderr: &[u8]) -> WardenExecResult {
    WardenExecResult::Exited {
        exit_code: code,
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
    }
}

fn all_bytes<R: Read, W: Write>(client: &mut Client<R, W>) {
    // Exec takes string arguments. Vary their wire lengths so even the request
    // contains every byte value, then decode the octal arguments onto cat's stdin.
    let mut req = command(&[
        "/bin/sh",
        "-c",
        r#"for arg do printf '%b' "${arg#*:}"; done | /bin/cat"#,
        "sh",
    ]);
    for byte in 0..=255 {
        req.argv.push(format!("{}:\\0{byte:03o}", "x".repeat(byte)));
    }
    let bytes: Vec<_> = (0..=255).collect();
    assert_eq!(client.exec(req).unwrap(), exited(0, &bytes, b""));
}

fn boot(cmdline: &str) -> Option<(TempDir, X86_64Machine, UnixStream)> {
    match OpenOptions::new().read(true).write(true).open("/dev/kvm") {
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            eprintln!("skipping guest agent test: /dev/kvm: {err}");
            return None;
        }
        result => drop(result.expect("open /dev/kvm")),
    }
    let named = std::env::var_os("RVISOR_VIVID_FIXTURE").map(PathBuf::from);
    let fixture = named.clone().unwrap_or_else(|| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid")
    });
    let manifest = match fs::read_to_string(fixture.join("MANIFEST")) {
        Err(err) if err.kind() == io::ErrorKind::NotFound && named.is_none() => {
            eprintln!("skipping guest agent test: no fixture has been built");
            return None;
        }
        result => result.expect("read fixture MANIFEST"),
    };
    if !manifest
        .lines()
        .any(|line| line.starts_with("vivid_agent_sha256="))
    {
        // Only the default location may skip: a fixture named on purpose is one to test.
        assert!(named.is_none(), "{} has no agent", fixture.display());
        eprintln!("skipping guest agent test: fixture has no agent");
        return None;
    }

    let tmp = TempDir::new();
    let image = tmp.0.join("rootfs.ext4");
    fs::copy(fixture.join("rootfs.ext4"), &image).unwrap();
    let disk = OpenOptions::new()
        .read(true)
        .write(true)
        .open(image)
        .unwrap();
    let backend = Box::new(FileBlockBackend::new(disk).unwrap()) as Box<dyn BlockBackend>;
    let config = MachineConfig {
        ram_bytes: 256 << 20,
        vcpus: 1,
        initrd: None,
        extra_cmdline: cmdline.into(),
        console: ConsoleConfig {
            output_capacity: 64 << 10,
            input_capacity: 4096,
            input_queue_size: rvisor_vivid::console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(Block::new(backend, false, 256).unwrap()),
        output_capacity: 64 << 10,
        agent_channel: Some(Default::default()),
        extra: Default::default(),
    };
    let mut kernel = File::open(fixture.join("vmlinux")).unwrap();
    let prepared = X86_64Machine::build(config, &mut kernel).unwrap();
    let socket = prepared.take_agent_channel().unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    socket.set_write_timeout(Some(WAIT)).unwrap();
    Some((tmp, prepared.start().unwrap(), socket))
}

fn hello(machine: &X86_64Machine, socket: UnixStream) -> Client<UnixStream, UnixStream> {
    assert!(
        machine.wait_console(
            b"serving on /dev/hvc1",
            Instant::now() + Duration::from_secs(60)
        ),
        "{}",
        String::from_utf8_lossy(&machine.console_output().snapshot())
    );
    Client::hello(socket.try_clone().unwrap(), socket).unwrap()
}

#[test]
fn guest_agent_serves_on_the_second_console() {
    let Some((_tmp, mut machine, socket)) = boot("init=/sbin/vivid-init rvisor.agent=/dev/hvc1")
    else {
        return;
    };
    let mut client = hello(&machine, socket);
    assert_eq!(
        client.exec(command(&["/bin/echo", "hello"])).unwrap(),
        exited(0, b"hello\n", b"")
    );
    assert_eq!(
        client
            .exec(command(&[
                "/bin/sh",
                "-c",
                "printf out; printf err >&2; exit 7"
            ]))
            .unwrap(),
        exited(7, b"out", b"err")
    );
    all_bytes(&mut client);

    // The agent frees an exec's slot after writing its result, so a quiesce sent at once can
    // still be refused for it.
    let deadline = Instant::now() + WAIT;
    loop {
        match client.quiesce(1, Duration::from_secs(10)) {
            Ok(()) => break,
            Err(ClientError::Refused { message, .. })
                if message.contains("an exec is running") && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("quiesce: {err}"),
        }
    }
    assert!(
        matches!(
            client.exec(command(&["/bin/true"])),
            Err(ClientError::Refused { ref message, .. }) if message.contains("quiesced")
        ),
        "a quiesced agent ran an exec"
    );
    client.release(1).unwrap();
    let guest_time = |client: &mut Client<_, _>| {
        let result = client.exec(command(&["/bin/date", "+%s"])).unwrap();
        let WardenExecResult::Exited {
            exit_code: 0,
            stdout,
            stderr,
        } = result
        else {
            panic!("date failed: {result:?}");
        };
        assert!(stderr.is_empty());
        String::from_utf8(stdout)
            .unwrap()
            .trim()
            .parse::<u64>()
            .unwrap()
    };
    let before = guest_time(&mut client);
    let day = 86_400;
    let host = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let target = host + day;
    let start = Instant::now();
    client
        .notify(LifecycleEvent::Resumed, 2, target * 1_000_000_000)
        .unwrap();
    let after = guest_time(&mut client);
    assert!(
        before < target - 3600,
        "guest started at {before}, target {target}"
    );
    assert!(
        (target..=target + start.elapsed().as_secs() + 1).contains(&after),
        "guest clock {after}, requested {target}"
    );
    assert_eq!(
        client
            .exec(command(&["/bin/cat", "/run/rvisor/events"]))
            .unwrap(),
        exited(0, b"cloned 0\nresumed 1\n", b"")
    );
    assert_eq!(machine.stop(), MachineExit::Stopped);
}

#[test]
fn pid_one_mounts_its_root_and_reaps_orphans() {
    let Some((_tmp, mut machine, socket)) =
        boot("init=/sbin/rvisor-vivid-agent rvisor.agent=/dev/hvc1")
    else {
        return;
    };
    let mut client = hello(&machine, socket);
    let mounts = r#"set -e
        test "$(/bin/busybox readlink /proc/1/exe)" = /sbin/rvisor-vivid-agent
        for pair in '/proc proc' '/sys sysfs' '/dev devtmpfs' '/run tmpfs'; do
            set -- $pair
            grep -q " $1 $2 " /proc/mounts
        done
        exit 19"#;
    assert_eq!(
        client.exec(command(&["/bin/sh", "-c", mounts])).unwrap(),
        exited(19, b"", b"")
    );

    // Keep the adopted child alive until the second exec has checked its parent.
    let spawn =
        r#"(while [ ! -e /run/release ]; do sleep 0.1; done) </dev/null >/dev/null 2>&1 & echo $!"#;
    let result = client.exec(command(&["/bin/sh", "-c", spawn])).unwrap();
    let WardenExecResult::Exited {
        exit_code: 0,
        stdout,
        stderr,
    } = result
    else {
        panic!("could not start child: {result:?}")
    };
    assert!(stderr.is_empty());
    let pid: u32 = std::str::from_utf8(&stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let check = r#"set -e
        grep -q '^PPid:[[:space:]]*1$' "/proc/$1/status"
        touch /run/release
        for i in $(/bin/busybox seq 50); do
            [ -d "/proc/$1" ] || exit 0
            sleep 0.1
        done
        cat "/proc/$1/status"
        exit 1"#;
    assert_eq!(
        client
            .exec(command(&["/bin/sh", "-c", check, "sh", &pid.to_string()]))
            .unwrap(),
        exited(0, b"", b"")
    );
    assert_eq!(machine.stop(), MachineExit::Stopped);
}

#[test]
fn pid_one_serves_with_kernel_supplied_arguments() {
    let Some((_tmp, mut machine, socket)) = boot(
        "init=/sbin/rvisor-vivid-agent rvisor.agent=/dev/hvc1 -- maintenance rvisor.agent=/dev/missing",
    ) else {
        return;
    };
    let mut client = hello(&machine, socket);
    assert_eq!(
        client.exec(command(&["/bin/true"])).unwrap(),
        exited(0, b"", b"")
    );
    assert_eq!(machine.stop(), MachineExit::Stopped);
}

#[test]
fn pid_one_reports_the_failed_mount_and_halts() {
    let Some((_tmp, mut machine, _socket)) = boot(
        "console=ttyS0 console=hvc0 init=/sbin/rvisor-vivid-agent rvisor.lower=/dev/does-not-exist rvisor.upper=/dev/vda",
    ) else {
        return;
    };
    assert!(
        machine.wait_serial(b"System halted", Instant::now() + WAIT),
        "{}",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );
    let output = machine.console_output().snapshot();
    let console = String::from_utf8_lossy(&output);
    assert_eq!(
        console
            .lines()
            .filter(|line| line.starts_with("rvisor-init:"))
            .collect::<Vec<_>>(),
        ["rvisor-init: mount lower: /dev/does-not-exist: No such file or directory (os error 2)"],
        "{console}"
    );
    // Without ACPI this kernel halts in the guest. Only the embedder ends the machine.
    assert_eq!(
        machine.wait_exit(Instant::now() + Duration::from_millis(250)),
        None
    );
    assert_eq!(machine.stop(), MachineExit::Stopped);
}
