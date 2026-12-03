//! The guest agent (`rvisor-vivid-agent`, from `rvisor-guest`) served over the agent channel of a
//! booted Linux guest. Disk boots need `--vivid-agent`, and the cpio boot needs `--vivid-initrd`.

#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::MemoryStore;
use rvisor_guest::agent::{Client, ClientError};
use rvisor_image::{build_root_lower, build_root_upper, ingest_single_binary};
use rvisor_protocol::{LifecycleEvent, WardenExec, WardenExecResult};
#[cfg(target_arch = "aarch64")]
use rvisor_vivid::arm64::{
    Arm64Machine as Machine, ConsoleConfig, ExtraDevices, MachineConfig, MachineExit,
};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
#[cfg(target_arch = "x86_64")]
use rvisor_vivid::x86_64::{
    ConsoleConfig, ExtraDevices, MachineConfig, MachineExit, X86_64Machine as Machine,
};

#[cfg(target_arch = "aarch64")]
const FIXTURE: (&str, &str) = ("arm64-vivid", "Image");
#[cfg(target_arch = "x86_64")]
const FIXTURE: (&str, &str) = ("x86_64-vivid", "vmlinux");

#[cfg(target_arch = "aarch64")]
const WAIT: Duration = Duration::from_secs(300); // arm64 EL2 emulation
#[cfg(target_arch = "x86_64")]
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
        timeout_ms: WAIT.as_millis() as u64 / 2,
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

fn fixture() -> Option<PathBuf> {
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
    Some(
        std::env::var_os("RVISOR_VIVID_FIXTURE")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../target/fixtures")
                    .join(FIXTURE.0)
            }),
    )
}

fn boot(cmdline: &str) -> Option<(TempDir, Machine, UnixStream)> {
    let fixture = fixture()?;
    let named = std::env::var_os("RVISOR_VIVID_FIXTURE");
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
    let (machine, socket) = start(&fixture, cmdline, None, block(&image, false), Vec::new());
    Some((tmp, machine, socket))
}

fn block(path: &Path, read_only: bool) -> Block<Box<dyn BlockBackend>> {
    let disk = OpenOptions::new()
        .read(true)
        .write(!read_only)
        .open(path)
        .unwrap();
    let backend: Box<dyn BlockBackend> = Box::new(FileBlockBackend::new(disk).unwrap());
    Block::new(backend, read_only, 256).unwrap()
}

fn start(
    fixture: &Path,
    cmdline: &str,
    initrd: Option<Vec<u8>>,
    root_disk: Block<Box<dyn BlockBackend>>,
    disks: Vec<Block<Box<dyn BlockBackend>>>,
) -> (Machine, UnixStream) {
    let config = MachineConfig {
        ram_bytes: 256 << 20,
        vcpus: 1,
        initrd,
        extra_cmdline: cmdline.into(),
        console: ConsoleConfig {
            output_capacity: 64 << 10,
            input_capacity: 4096,
            input_queue_size: rvisor_vivid::console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(root_disk),
        output_capacity: 64 << 10,
        agent_channel: Some(Default::default()),
        extra: ExtraDevices {
            disks,
            ..Default::default()
        },
    };
    let mut kernel = File::open(fixture.join(FIXTURE.1)).unwrap();
    let prepared = Machine::build(config, &mut kernel).unwrap();
    let socket = prepared.take_agent_channel().unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    socket.set_write_timeout(Some(WAIT)).unwrap();
    (prepared.start().unwrap(), socket)
}

fn hello(machine: &Machine, socket: UnixStream) -> Client<UnixStream, UnixStream> {
    assert!(
        machine.wait_console(b"serving on /dev/hvc1", Instant::now() + 3 * WAIT),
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
        match client.quiesce(1, WAIT / 2) {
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
    #[cfg(target_arch = "x86_64")]
    assert!(
        machine.wait_serial(b"System halted", Instant::now() + WAIT),
        "{}",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );
    // PSCI gives an arm64 guest a power-off the monitor sees.
    #[cfg(target_arch = "aarch64")]
    assert_eq!(
        machine.wait_exit(Instant::now() + WAIT),
        Some(MachineExit::PowerOff),
        "{}",
        String::from_utf8_lossy(&machine.console_output().snapshot())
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
    // Without ACPI the x86-64 kernel halts in the guest. Only the embedder ends the machine.
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(
            machine.wait_exit(Instant::now() + Duration::from_millis(250)),
            None
        );
        assert_eq!(machine.stop(), MachineExit::Stopped);
    }
}

fn find_debugfs() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RVISOR_VIVID_DEBUGFS") {
        return Some(PathBuf::from(path));
    }
    ["/usr/sbin/debugfs", "/sbin/debugfs", "/usr/bin/debugfs"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

fn debugfs(tool: &Path, image: &Path, request: &str) -> Vec<u8> {
    let output = Command::new(tool)
        .args(["-R", request])
        .arg(image)
        .output()
        .expect("run debugfs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn guest_agent_switches_from_initrd_to_overlay_root() {
    let Some(fixture) = fixture() else { return };
    let named = std::env::var_os("RVISOR_VIVID_FIXTURE").is_some();
    for name in [FIXTURE.1, "initrd.cpio"] {
        if !fixture.join(name).try_exists().unwrap() {
            assert!(!named, "the named fixture has no {name}");
            eprintln!("skipping guest agent test: fixture has no {name}");
            return;
        }
    }
    let tool = find_debugfs();
    let busybox = match (std::env::var_os("RVISOR_VIVID_BUSYBOX"), &tool) {
        (Some(path), _) => fs::read(path).expect("read RVISOR_VIVID_BUSYBOX"),
        (None, Some(tool)) => debugfs(tool, &fixture.join("rootfs.ext4"), "cat /bin/busybox"),
        (None, None) => {
            eprintln!(
                "skipping guest agent test: no debugfs found (set RVISOR_VIVID_DEBUGFS or RVISOR_VIVID_BUSYBOX)"
            );
            return;
        }
    };
    let initrd = fs::read(fixture.join("initrd.cpio")).unwrap();
    let tmp = TempDir::new();
    let lower = tmp.0.join("lower.erofs");
    let upper = tmp.0.join("upper.ext4");
    assert!(
        busybox.starts_with(b"\x7fELF"),
        "fixture has no BusyBox binary"
    );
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
    build_root_upper(64 << 20, &upper).unwrap();
    let before = fs::read(&lower).unwrap();

    let (mut machine, socket) = start(
        &fixture,
        "rvisor.lower=/dev/vda rvisor.upper=/dev/vdb",
        Some(initrd),
        block(&lower, true),
        vec![block(&upper, false)],
    );
    assert!(
        machine.wait_console(b"Run /init as init process", Instant::now() + WAIT),
        "kernel did not start /init: {}",
        String::from_utf8_lossy(&machine.console_output().snapshot()),
    );
    let mut client = hello(&machine, socket);
    let mut exec = |args: &[&str]| client.exec(command(args)).unwrap();
    assert_eq!(
        exec(&[
            "/busybox",
            "grep",
            "-q",
            "^overlay / overlay ",
            "/proc/1/mounts"
        ]),
        exited(0, b"", b""),
        "PID 1 must have the overlay as its root",
    );
    assert_eq!(
        exec(&["/busybox", "echo", "from lower"]),
        exited(0, b"from lower\n", b"")
    );
    assert_eq!(
        exec(&["/busybox", "cat", "/sys/block/vda/ro"]),
        exited(0, b"1\n", b""),
        "the lower must be attached read-only",
    );
    assert_eq!(
        exec(&[
            "/busybox",
            "sh",
            "-c",
            "echo from-upper > /written && /busybox sync"
        ]),
        exited(0, b"", b"")
    );
    assert_eq!(
        exec(&["/busybox", "cat", "/written"]),
        exited(0, b"from-upper\n", b"")
    );
    // The upper device mounted a second time: what the overlay wrote is on it, BusyBox is not.
    assert_eq!(
        exec(&[
            "/busybox",
            "sh",
            "-c",
            "/busybox mkdir /run/disk && /busybox mount -t ext4 /dev/vdb /run/disk && \
             /busybox cat /run/disk/upper/written && /busybox ls /run/disk/upper"
        ]),
        exited(0, b"from-upper\nwritten\n", b"")
    );
    assert_eq!(machine.stop(), MachineExit::Stopped);
    assert!(before == fs::read(&lower).unwrap(), "EROFS lower changed");
    let Some(tool) = tool else {
        eprintln!(
            "cpio /init served from the overlay root; lower exec and ext4 write verified in the guest, and no debugfs to read the upper's file on the host"
        );
        return;
    };
    assert_eq!(
        debugfs(&tool, &upper, "cat /upper/written"),
        b"from-upper\n",
        "write must reach the ext4 upper"
    );
    let entries = String::from_utf8(debugfs(&tool, &upper, "ls /upper")).unwrap();
    assert!(
        entries.split_whitespace().any(|name| name == "written"),
        "{entries}"
    );
    assert!(
        !entries.split_whitespace().any(|name| name == "busybox"),
        "BusyBox must exist only on the lower: {entries}"
    );
    eprintln!("cpio /init served from the overlay root; lower exec and ext4 write verified");
}
