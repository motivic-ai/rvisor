//! End-to-end KVM boot test for the Vivid VNC + Chromium CDP desktop guest fixture.
//!
//! Requires `/dev/kvm`, the x86-64 Vivid kernel (`vmlinux`), and `rootfs-desktop.ext4`
//! built via `cargo xtask fixtures --arch x86_64 --vivid --vivid-desktop`.

#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rvisor_protocol::vivid_agent::Client;
use rvisor_protocol::{RuntimeExec, RuntimeExecResult};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::x86_64::{
    ConsoleConfig, ExtraDevices, MachineConfig, MachineExit, X86_64Machine,
};
use tempfile::TempDir;

const SOCKET_TIMEOUT: Duration = Duration::from_secs(60);
const BOOT_WAIT: Duration = Duration::from_secs(60);
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

struct DesktopFixtures {
    kernel: PathBuf,
    rootfs: PathBuf,
}

fn locate_fixtures() -> Option<DesktopFixtures> {
    match OpenOptions::new().read(true).write(true).open("/dev/kvm") {
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            eprintln!("skipping desktop fixture test: /dev/kvm: {err}");
            return None;
        }
        result => drop(result.expect("open /dev/kvm")),
    }

    let kernel_named = std::env::var_os("RVISOR_VIVID_FIXTURE");
    let kernel_dir = kernel_named.as_ref().map(PathBuf::from).unwrap_or_else(|| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid")
    });
    let kernel = kernel_dir.join("vmlinux");
    if !kernel.is_file() {
        assert!(
            kernel_named.is_none(),
            "RVISOR_VIVID_FIXTURE is set but {} does not exist",
            kernel.display()
        );
        eprintln!(
            "skipping desktop fixture test: missing kernel at {}",
            kernel.display()
        );
        return None;
    }

    let desktop_named = std::env::var_os("RVISOR_VIVID_DESKTOP_FIXTURE");
    let desktop_dir = desktop_named
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid-desktop")
        });
    let rootfs = desktop_dir.join("rootfs-desktop.ext4");
    if !rootfs.is_file() {
        assert!(
            desktop_named.is_none(),
            "RVISOR_VIVID_DESKTOP_FIXTURE is set but {} does not exist",
            rootfs.display()
        );
        eprintln!(
            "skipping desktop fixture test: missing desktop rootfs at {} (run `cargo xtask fixtures --arch x86_64 --vivid --vivid-desktop`)",
            rootfs.display()
        );
        return None;
    }

    Some(DesktopFixtures { kernel, rootfs })
}

fn open_rw_block(path: &Path) -> Block<Box<dyn BlockBackend>> {
    let disk = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open desktop rootfs copy");
    let backend: Box<dyn BlockBackend> = Box::new(FileBlockBackend::new(disk).unwrap());
    Block::new(backend, false, 256).unwrap()
}

fn boot_desktop() -> Option<(TempDir, X86_64Machine, UnixStream)> {
    let fixtures = locate_fixtures()?;
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-vivid-desktop-")
        .tempdir()
        .expect("create temp dir");
    let image_copy = tmp.path().join("rootfs-desktop.ext4");
    fs::copy(&fixtures.rootfs, &image_copy).expect("copy desktop rootfs image");

    let config = MachineConfig {
        ram_bytes: 1024 << 20,
        vcpus: 2,
        initrd: None,
        extra_cmdline: "root=/dev/vda rw init=/sbin/vivid-init rvisor.agent=/dev/hvc1".into(),
        console: ConsoleConfig {
            output_capacity: 64 << 10,
            input_capacity: 4096,
            input_queue_size: rvisor_vivid::console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(open_rw_block(&image_copy)),
        output_capacity: 64 << 10,
        agent_channel: Some(Default::default()),
        extra: ExtraDevices::default(),
    };

    let mut kernel = File::open(&fixtures.kernel).expect("open Vivid kernel");
    let prepared = X86_64Machine::build(config, &mut kernel).expect("build X86_64Machine");
    let socket = prepared
        .take_agent_channel()
        .expect("take agent channel socket");
    socket
        .set_read_timeout(Some(SOCKET_TIMEOUT))
        .expect("set socket read timeout");
    socket
        .set_write_timeout(Some(SOCKET_TIMEOUT))
        .expect("set socket write timeout");
    let machine = prepared.start().expect("start desktop VM");
    Some((tmp, machine, socket))
}

fn exec_ok(
    client: &mut Client<UnixStream, UnixStream>,
    argv: &[&str],
    timeout_secs: u64,
) -> Vec<u8> {
    let req = RuntimeExec {
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        env: Vec::new(),
        workdir: None,
        timeout_ms: timeout_secs * 1000,
    };
    let result = client.exec(req).expect("guest agent exec");
    match result {
        RuntimeExecResult::Exited {
            exit_code: 0,
            stdout,
            ..
        } => stdout,
        other => panic!("command {argv:?} failed: {other:?}"),
    }
}

#[test]
fn desktop_fixture_boots_vnc_cdp_and_controls() {
    let Some((_tmp, mut machine, socket)) = boot_desktop() else {
        return;
    };

    assert!(
        machine.wait_console(b"serving on /dev/hvc1", Instant::now() + BOOT_WAIT),
        "guest agent did not come up:\n{}",
        String::from_utf8_lossy(&machine.console_output().snapshot())
    );
    let mut client = Client::hello(socket.try_clone().unwrap(), socket).expect("agent hello");

    exec_ok(&mut client, &["/usr/local/bin/rvisor-desktop-start"], 30);

    let ready_bytes = exec_ok(
        &mut client,
        &["/usr/local/bin/rvisor-desktop-ready", "--timeout", "45"],
        60,
    );
    let ready_json = String::from_utf8(ready_bytes).expect("ready output is UTF-8");
    assert!(
        ready_json.contains("\"vnc_port\":6080"),
        "expected vnc_port 6080 in ready output: {ready_json}"
    );
    assert!(
        ready_json.contains("\"cdp_port\":9222"),
        "expected cdp_port 9222 in ready output: {ready_json}"
    );
    assert!(
        ready_json.contains("\"webSocketDebuggerUrl\""),
        "expected webSocketDebuggerUrl in ready output: {ready_json}"
    );

    let geom_bytes = exec_ok(
        &mut client,
        &["/usr/local/bin/rvisor-desktop-ctl", "geometry"],
        15,
    );
    assert_eq!(
        String::from_utf8_lossy(&geom_bytes).trim(),
        "1280 720",
        "unexpected display geometry"
    );

    exec_ok(
        &mut client,
        &["/usr/local/bin/rvisor-desktop-ctl", "click", "640", "360"],
        15,
    );
    exec_ok(
        &mut client,
        &["/usr/local/bin/rvisor-desktop-ctl", "type", "rvisor"],
        15,
    );
    exec_ok(
        &mut client,
        &["/usr/local/bin/rvisor-desktop-ctl", "press", "Return"],
        15,
    );

    exec_ok(
        &mut client,
        &[
            "/usr/local/bin/rvisor-desktop-ctl",
            "screenshot",
            "/tmp/test.png",
        ],
        15,
    );
    let png = exec_ok(&mut client, &["/bin/cat", "/tmp/test.png"], 15);
    assert!(
        png.len() > PNG_MAGIC.len() && png.starts_with(PNG_MAGIC),
        "expected valid PNG screenshot, got {} bytes",
        png.len()
    );
    let streamed_png = exec_ok(
        &mut client,
        &["/usr/local/bin/rvisor-desktop-ctl", "screenshot", "-"],
        15,
    );
    assert!(
        streamed_png.len() > PNG_MAGIC.len() && streamed_png.starts_with(PNG_MAGIC),
        "expected valid streamed PNG screenshot, got {} bytes",
        streamed_png.len()
    );

    exec_ok(
        &mut client,
        &["/usr/local/bin/rvisor-desktop-start", "--stop"],
        15,
    );
    assert_eq!(machine.stop(), MachineExit::Stopped);
}
