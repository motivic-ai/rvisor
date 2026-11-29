#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! GPU device files through the real `rvisor-warden` binary. Each warden gets its own
//! broker process (this test binary re-executed):
//!
//! - NVIDIA: a stand-in broker, `BrokerServer` from `rvisor-warden-gpuio` with only the
//!   final `ioctl(2)` replaced by [`standin_driver`] through `FnExecutor`; its nodes are
//!   FIFOs in a fresh temp dir. It answers `NV_ESC_CARD_INFO` in the driver's layout and
//!   nothing else; no other driver behaviour is exercised.
//! - `/dev/dxg`: the real broker CLI on the live device; skipped with a `SKIP` line on
//!   stdout when absent, a failure under `RVISOR_REQUIRE_DXG=1`.
//! - No GPU flags: `/dev` holds no GPU node.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, BlobId, FrameHeader, JobId, PlacementEpoch, SpawnMode, WardenControlMessage,
    WardenStartFromManifest, WardenTerminate,
};
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::dxg::{DXG_DEVICE_PATH, probe_host_adapters};
use rvisor_warden_gpu::passthrough::BrokerTransport;
use rvisor_warden_gpuio::{BrokerServer, FnExecutor, parse_cli_args, run_broker_cli};

const TIMEOUT: Duration = Duration::from_secs(60);
const BROKER_ENV: &str = "RVISOR_WARDEN_GPU_BROKER";
const ARG_SEP: char = '\x1f';
const DRIVER: &str = "580.196.11";
const UUID: &str = "GPU-0a0b0c0d-0e0f-1011-1213-141516171819";
const ENOTTY: i32 = 25;

/// Stand-in host: two GPUs, minors 3 and 5, RM ids `0x300` and `0x500`.
const STANDIN_GPUS: [(u32, u32, u16); 2] = [(3, 0x300, 0x2B85), (5, 0x500, 0x1111)];
const CARD_INFO_SIZE: usize = 72;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn wait_timeout(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().expect("child running");
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                self.0 = None;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "child timed out after {timeout:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Re-exec target: a broker on `$RVISOR_WARDEN_GPU_BROKER_ARGS`, real or stand-in.
#[test]
fn subproc_gpu_broker() {
    let Ok(kind) = std::env::var(BROKER_ENV) else {
        return;
    };
    let args = std::env::var(format!("{BROKER_ENV}_ARGS")).unwrap();
    let args: Vec<&str> = args.split(ARG_SEP).collect();
    if kind == "real" {
        std::process::exit(run_broker_cli(args));
    }
    let opts = parse_cli_args(args).unwrap().unwrap();
    let server =
        BrokerServer::bind_with_executor(opts.config, Arc::new(FnExecutor(standin_driver)))
            .expect("bind stand-in broker");
    println!("READY stand-in");
    server.run().expect("stand-in broker run");
    std::process::exit(0);
}

/// Answers `NV_ESC_CARD_INFO` on the `nvidiactl` node in `nv_ioctl_card_info_t[32]`
/// (72 B entries) for [`STANDIN_GPUS`]; everything else is `ENOTTY`.
fn standin_driver(fd: i32, request: u64, block: &mut [u8]) -> Result<i32, i32> {
    let node = fs::read_link(format!("/proc/self/fd/{fd}")).map_err(|_| ENOTTY)?;
    let card_info = (3 << 30) | ((32 * CARD_INFO_SIZE as u64) << 16) | (0x46 << 8) | 0xC8;
    if !node.ends_with("nvidiactl") || request != card_info || block.len() != 32 * CARD_INFO_SIZE {
        return Err(ENOTTY);
    }
    block.fill(0);
    for (slot, (minor, gpu_id, device)) in STANDIN_GPUS.into_iter().enumerate() {
        let e = &mut block[slot * CARD_INFO_SIZE..][..CARD_INFO_SIZE];
        e[0] = 1;
        e[8] = minor as u8;
        e[12..14].copy_from_slice(&0x10DEu16.to_le_bytes());
        e[14..16].copy_from_slice(&device.to_le_bytes());
        e[16..20].copy_from_slice(&gpu_id.to_le_bytes());
        e[20..22].copy_from_slice(&(40 + minor as u16).to_le_bytes());
        e[48..56].copy_from_slice(&(32u64 << 30).to_le_bytes());
        e[56..60].copy_from_slice(&minor.to_le_bytes());
        e[60..65].copy_from_slice(b"nvhst");
    }
    Ok(0)
}

/// A broker child that printed `READY`; killed and reaped on drop.
struct Broker {
    child: ChildGuard,
    socket: PathBuf,
}

impl Broker {
    fn spawn(kind: &str, socket: PathBuf, allow: &Path) -> Self {
        let args = [
            "--socket",
            socket.to_str().unwrap(),
            "--arena-size",
            "4194304",
            "--workers",
            "2",
            "--allow-prefix",
            allow.to_str().unwrap(),
        ]
        .join(&ARG_SEP.to_string());
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "subproc_gpu_broker", "--nocapture", "--quiet"])
            .env(BROKER_ENV, kind)
            .env(format!("{BROKER_ENV}_ARGS"), args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn broker");
        let mut child = ChildGuard(Some(child));
        let stdout = child.0.as_mut().unwrap().stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.starts_with("READY") {
                    let _ = tx.send(());
                }
            }
        });
        rx.recv_timeout(TIMEOUT)
            .expect("broker never printed READY");
        Self { child, socket }
    }

    /// The broker exits by itself once its last warden detached.
    fn wait_exit(mut self) -> ExitStatus {
        self.child.wait_timeout(Duration::from_secs(10))
    }
}

fn guest_elf() -> &'static Path {
    static ELF: OnceLock<(TempDir, PathBuf)> = OnceLock::new();
    &ELF.get_or_init(|| {
        let tmp = TempDir::new("rvisor-warden-gpu-probe-build");
        let out = tmp.0.join("gpu_probe");
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guests/gpu_probe.rs");
        let child = Command::new("rustc")
            .args(["--edition=2024", "--target", "x86_64-unknown-linux-musl"])
            .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
            .args(["-C", "relocation-model=static", "-O", "-o"])
            .arg(&out)
            .arg(&src)
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn rustc for the GPU probe guest");
        let status = ChildGuard(Some(child)).wait_timeout(Duration::from_secs(120));
        assert!(
            status.success(),
            "rustc failed building the probe: {status}"
        );
        (tmp, out)
    })
    .1
}

/// Run the probe in `mode` under `rvisor-warden --run` with `gpu_args`.
fn run_warden(gpu_args: &[&str], mode: &str) -> (ExitStatus, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
    cmd.args(gpu_args)
        .arg("--run")
        .arg(guest_elf())
        .args(["--", mode])
        .env_remove("RVISOR_PLATFORM")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut guard = ChildGuard(Some(cmd.spawn().expect("spawn rvisor-warden")));
    let child = guard.0.as_mut().unwrap();
    let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let out = thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let err = thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let status = guard.wait_timeout(TIMEOUT);
    (status, out.join().unwrap(), err.join().unwrap())
}

/// `<tmp>/dev` with FIFO stand-ins (pollable, unlike regular files) for every node.
fn standin_dev(tmp: &TempDir) -> PathBuf {
    let dev = tmp.0.join("dev");
    fs::create_dir_all(&dev).unwrap();
    for name in ["nvidiactl", "nvidia-uvm", "nvidia3", "nvidia5"] {
        let status = Command::new("mkfifo").arg(dev.join(name)).status().unwrap();
        assert!(status.success(), "mkfifo {name}");
    }
    dev
}

fn nvidia_gpu(minor: u32) -> String {
    format!(
        "minor={minor},id={:#x},uuid={UUID},pci=0000:{minor:02x}:00.0,pci-id=10de:2b85",
        minor << 8
    )
}

#[test]
fn nvidia_card_info_reaches_a_standin_broker_through_the_warden() {
    let tmp = TempDir::new("rvisor-warden-gpu-nvidia");
    let dev = standin_dev(&tmp);
    let broker = Broker::spawn("standin", tmp.0.join("gpuio.sock"), &dev);
    let gpu = nvidia_gpu(3);
    let (status, out, err) = run_warden(
        &[
            "--gpu-broker",
            broker.socket.to_str().unwrap(),
            "--nvidia-driver",
            DRIVER,
            "--nvidia-gpu",
            &gpu,
            "--nvidia-dev-dir",
            dev.to_str().unwrap(),
        ],
        "nvidia",
    );
    assert!(
        status.success(),
        "warden {status}\nstdout:\n{out}\nstderr:\n{err}"
    );
    // Host minor 3 only, renumbered to slot, minor and GPU id 0; the driver's PCI and
    // memory fields; interrupt line and device name zeroed; host minor 5 absent.
    let want = "card0 valid=1 pci=0000:03:00.0 id=10de:2b85 gpu_id=0x10000 irq=0 minor=0 fb_size=0x800000000";
    assert!(out.lines().any(|l| l == want), "stdout:\n{out}");
    assert!(out.lines().any(|l| l == "rest_nonzero=0"), "stdout:\n{out}");
    let words = out
        .lines()
        .find_map(|l| l.strip_prefix("card_words="))
        .unwrap();
    assert!(
        !words.split(',').any(|w| w == "300" || w == "500"),
        "host GPU id leaked: {words}"
    );
    assert!(out.lines().any(|l| l == "done"), "stdout:\n{out}");
    assert!(
        broker.wait_exit().success(),
        "warden must detach from its broker"
    );
}

#[test]
fn gpu_start_fails_cleanly_when_the_broker_cannot_serve_the_gpu_set() {
    let tmp = TempDir::new("rvisor-warden-gpu-refuse");
    let dev = standin_dev(&tmp);
    let dev_dir = dev.to_str().unwrap();

    let broker = Broker::spawn("standin", tmp.0.join("gpuio.sock"), &dev);
    let gpu = nvidia_gpu(7);
    let socket = broker.socket.to_str().unwrap();
    let flags = [
        "--gpu-broker",
        socket,
        "--nvidia-driver",
        DRIVER,
        "--nvidia-gpu",
        &gpu,
        "--nvidia-dev-dir",
        dev_dir,
    ];
    let (status, out, err) = run_warden(&flags, "nvidia");
    assert_eq!(status.code(), Some(1), "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        err.contains("GPU setup failed") && err.contains("nvidia7"),
        "{err}"
    );
    assert!(out.is_empty(), "the guest must not start: {out}");
    assert!(broker.wait_exit().success());

    let absent = tmp.0.join("absent.sock");
    let gpu = nvidia_gpu(3);
    let flags = [
        "--gpu-broker",
        absent.to_str().unwrap(),
        "--nvidia-driver",
        DRIVER,
        "--nvidia-gpu",
        &gpu,
        "--nvidia-dev-dir",
        dev_dir,
    ];
    let (status, out, err) = run_warden(&flags, "nvidia");
    assert_eq!(status.code(), Some(1), "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("cannot attach to GPU broker"), "{err}");
    assert!(out.is_empty(), "the guest must not start: {out}");
}

#[test]
fn sandbox_without_gpu_flags_has_no_gpu_device_files() {
    let (status, out, err) = run_warden(&[], "none");
    assert!(
        status.success(),
        "warden {status}\nstdout:\n{out}\nstderr:\n{err}"
    );
    let dev = out
        .lines()
        .find_map(|l| l.strip_prefix("dev="))
        .expect("dev listing");
    assert!(
        !dev.split(',')
            .any(|n| n.starts_with("nvidia") || n == "dxg"),
        "/dev: {dev}"
    );
    assert!(out.lines().any(|l| l == "done"), "stdout:\n{out}");
}

/// The discrete adapter (else the largest VRAM budget), from a throwaway broker.
fn pick_dxg_luid(tmp: &TempDir) -> String {
    let broker = Broker::spawn("real", tmp.0.join("probe.sock"), Path::new(DXG_DEVICE_PATH));
    let transport = GpuioBrokerTransport::attach_active(&broker.socket).unwrap();
    let fd = transport.open_device(DXG_DEVICE_PATH, 2).unwrap();
    let adapters = probe_host_adapters(&transport, fd).unwrap();
    transport.close_fd(fd).unwrap();
    transport.detach().unwrap();
    assert!(broker.wait_exit().success());
    let best = adapters
        .iter()
        .find(|a| a.adapter_type.hybrid_discrete())
        .or_else(|| adapters.iter().max_by_key(|a| a.local_vram_budget))
        .expect("a /dev/dxg adapter");
    format!("{:08x}:{:08x}", best.luid.b, best.luid.a)
}

#[test]
fn dxg_query_adapter_info_reaches_the_live_device_through_the_warden() {
    if !Path::new(DXG_DEVICE_PATH).exists() {
        assert!(
            std::env::var_os("RVISOR_REQUIRE_DXG").is_none_or(|v| v != "1"),
            "RVISOR_REQUIRE_DXG=1 but {DXG_DEVICE_PATH} is absent"
        );
        println!(
            "SKIP dxg_query_adapter_info_reaches_the_live_device_through_the_warden: {DXG_DEVICE_PATH} absent"
        );
        return;
    }
    let tmp = TempDir::new("rvisor-warden-gpu-dxg");
    let luid = pick_dxg_luid(&tmp);

    let broker = Broker::spawn("real", tmp.0.join("gpuio.sock"), Path::new(DXG_DEVICE_PATH));
    let socket = broker.socket.to_str().unwrap();
    let (status, out, err) = run_warden(&["--gpu-broker", socket, "--dxg-adapter", &luid], "dxg");
    assert!(
        status.success(),
        "warden {status}\nstdout:\n{out}\nstderr:\n{err}"
    );
    let line = out
        .lines()
        .find(|l| l.starts_with("dxg "))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(
        line.starts_with(&format!("dxg adapters=1 luid={luid} type=")),
        "{line}"
    );
    assert!(broker.wait_exit().success());

    let broker = Broker::spawn(
        "real",
        tmp.0.join("gpuio2.sock"),
        Path::new(DXG_DEVICE_PATH),
    );
    let socket = broker.socket.to_str().unwrap();
    let (status, out, err) = run_warden(
        &["--gpu-broker", socket, "--dxg-adapter", "7fff:7fff"],
        "dxg",
    );
    assert_eq!(status.code(), Some(1), "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("is not on this host"), "{err}");
    assert!(out.is_empty(), "the guest must not start: {out}");
    assert!(broker.wait_exit().success());
}

fn read_frame(stream: &mut UnixStream) -> WardenControlMessage {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr).expect("read frame header");
    let len = FrameHeader::decode(&hdr)
        .expect("decode header")
        .payload_len as usize;
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + len, 0);
    stream
        .read_exact(&mut full[FrameHeader::WIRE_LEN..])
        .expect("read frame payload");
    WardenControlMessage::decode_frame(&full)
        .expect("decode frame")
        .1
}

#[test]
fn control_socket_refuses_restore_and_clone_of_a_gpu_sandbox() {
    let tmp = TempDir::new("rvisor-warden-gpu-manifest");
    let sock = tmp.0.join("w.sock");
    let broker = tmp.0.join("absent.sock");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
    cmd.arg("--control-socket")
        .arg(&sock)
        .arg("--blob-dir")
        .arg(tmp.0.join("blobs"))
        .arg("--exit-journal")
        .arg(tmp.0.join("exit.journal"))
        .arg("--gpu-broker")
        .arg(&broker)
        .args(["--dxg-adapter", "0:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut guard = ChildGuard(Some(cmd.spawn().expect("spawn warden")));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut conn = loop {
        match UnixStream::connect(&sock) {
            Ok(s) => break s,
            Err(e) => {
                assert!(Instant::now() < deadline, "control socket never bound: {e}");
                thread::sleep(Duration::from_millis(20));
            }
        }
    };
    conn.set_read_timeout(Some(TIMEOUT)).unwrap();
    for mode in [SpawnMode::Resume, SpawnMode::Clone] {
        let start = WardenControlMessage::StartFromManifest(WardenStartFromManifest {
            job_id: JobId::new(1, 2),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            manifest: BlobId::ZERO,
            spec_blob: BlobId::ZERO,
            mode,
            lease_deadline_ms: 60_000,
        });
        conn.write_all(&start.encode_frame(1).unwrap()).unwrap();
        match read_frame(&mut conn) {
            WardenControlMessage::Error { message, .. } => {
                assert!(
                    message.contains("with GPUs are not supported yet"),
                    "{message}"
                )
            }
            other => panic!("{mode:?} must be refused, got {other:?}"),
        }
    }
    let kill = WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 });
    conn.write_all(&kill.encode_frame(2).unwrap()).unwrap();
    assert!(guard.wait_timeout(Duration::from_secs(10)).success());
}
