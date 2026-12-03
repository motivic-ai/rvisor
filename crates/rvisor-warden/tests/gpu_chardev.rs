#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! GPU device files through the real `rvisor-warden` binary. Each warden gets its own
//! broker process (this test binary re-executed):
//!
//! - NVIDIA: a stand-in broker, `BrokerServer` from `rvisor-warden-gpuio` with only the
//!   final `ioctl(2)` replaced by [`standin_driver`] through `FnExecutor`; its nodes are
//!   FIFOs in a fresh temp dir. It answers the card table and startup UUID check.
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

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    Attempt, ExitReason, FrameHeader, HostArch, JobId, PlacementEpoch, SnapshotMode, SnapshotParts,
    SpawnMode, WardenControlMessage, WardenSnapshot, WardenStartColdBoot, WardenStartFromManifest,
    WardenTerminate,
};
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::dxg::{DXG_DEVICE_PATH, probe_host_adapters};
use rvisor_warden_gpu::passthrough::BrokerTransport;
use rvisor_warden_gpuio::{BrokerServer, FnExecutor, parse_cli_args, run_broker_cli};
use rvisor_warden_snapshot::{
    SavedClocks, SnapshotManifest, SnapshotMode as ManifestSnapshotMode,
    SnapshotParts as ManifestSnapshotParts,
};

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

fn standin_root_ioctl(request: u64, block: &mut [u8], uuid: &str) -> Result<i32, i32> {
    use rvisor_warden_gpuio::nv_query as rm;

    let iowr = |nr, size| rm::linux_iowr(rm::NV_IOCTL_MAGIC, nr, size);
    if request == iowr(rm::NV_ESC_RM_ALLOC, rm::NVOS64_SIZE)
        && block[..] == rm::encode_nvos64_alloc(0, 0, 0, rm::NV01_ROOT_CLIENT, 0, 0)
    {
        block[8..12].copy_from_slice(&1u32.to_le_bytes());
    } else if request == iowr(rm::NV_ESC_RM_CONTROL, rm::NVOS54_SIZE)
        && block.len() == 64 + rm::GPU_UUID_PARAMS_SIZE
        && block[8..12] == rm::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID.to_le_bytes()
        && block[64..] == rm::encode_gpu_uuid_req(0x300, rm::UuidFormat::Binary)
    {
        let uuid = rvisor_warden_gpu::inventory::parse_gpu_uuid(uuid).unwrap();
        let params = &mut block[64..];
        params[8..24].copy_from_slice(uuid.as_bytes());
        params[264..].copy_from_slice(&16u32.to_le_bytes());
    } else if request != iowr(rm::NV_ESC_RM_FREE, rm::NVOS00_SIZE)
        || block[..] != rm::encode_nvos00_free(1, 1, 1)
    {
        return Err(ENOTTY);
    }
    Ok(0)
}

/// Answers the card table and root-client UUID check on the control node.
fn standin_driver(fd: i32, request: u64, block: &mut [u8]) -> Result<i32, i32> {
    let node = fs::read_link(format!("/proc/self/fd/{fd}")).map_err(|_| ENOTTY)?;
    let card_info = (3 << 30) | ((32 * CARD_INFO_SIZE as u64) << 16) | (0x46 << 8) | 0xC8;
    if !node.ends_with("nvidiactl") {
        return Err(ENOTTY);
    }
    if request != card_info {
        return standin_root_ioctl(request, block, UUID);
    }
    if block.len() != 32 * CARD_INFO_SIZE {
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

/// Built once per test process into `CARGO_TARGET_TMPDIR`, which cargo keeps under `target/`.
fn guest_elf() -> &'static Path {
    static ELF: OnceLock<PathBuf> = OnceLock::new();
    ELF.get_or_init(|| {
        static BUILD_SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let out = dir.join("gpu_probe");
        let seq = BUILD_SEQ.fetch_add(1, Ordering::Relaxed);
        let build_dir = TempDir(dir.join(format!("gpu_probe_build.{}.{seq}", std::process::id())));
        fs::create_dir_all(&build_dir.0).expect("create probe build dir");
        let partial = build_dir.0.join("gpu_probe");
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guests/gpu_probe.rs");
        let child = Command::new("rustc")
            .args(["--edition=2024", "--target", "x86_64-unknown-linux-musl"])
            .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
            .args(["-C", "relocation-model=static", "-O", "-o"])
            .arg(&partial)
            .arg(&src)
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn rustc for the GPU probe guest");
        let status = ChildGuard(Some(child)).wait_timeout(Duration::from_secs(120));
        assert!(
            status.success(),
            "rustc failed building the probe: {status}"
        );
        if let Err(err) = fs::rename(&partial, &out)
            && err.kind() != std::io::ErrorKind::AlreadyExists
        {
            panic!("install the probe: {err}");
        }
        out
    })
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

fn nvidia_flags<'a>(socket: &'a str, gpu: &'a str, dev: &'a str) -> [&'a str; 8] {
    [
        "--gpu-broker",
        socket,
        "--nvidia-driver",
        DRIVER,
        "--nvidia-gpu",
        gpu,
        "--nvidia-dev-dir",
        dev,
    ]
}

fn assert_start_refused(status: ExitStatus, out: &str, err: &str, want: &str) {
    assert_eq!(status.code(), Some(125), "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        err.contains("GPU setup failed") && err.contains(want),
        "want {want:?} in:\n{err}"
    );
    assert!(
        !out.lines().any(|l| l == "start"),
        "the guest must not start: {out}"
    );
}

#[test]
fn gpu_start_fails_cleanly_when_the_broker_cannot_serve_the_gpu_set() {
    let cases = [
        ("minor=5,id=0x500,uuid={UUID},pci=0000:05:00.0", "nvidia5"),
        (
            "minor=3,id=0x500,uuid={UUID},pci=0000:03:00.0",
            "lists no card with minor 3, id 0x500",
        ),
        (
            "minor=3,id=0x300,uuid={UUID},pci=0000:04:00.0",
            "lists no card with minor 3",
        ),
        (
            "minor=3,id=0x300,uuid={UUID},pci=0000:03:00.0,pci-id=10de:1111",
            "pci-id 10de:1111",
        ),
    ];
    for (spec, want) in cases {
        let tmp = TempDir::new("rvisor-warden-gpu-refuse");
        let dev = standin_dev(&tmp);
        fs::remove_file(dev.join("nvidia5")).unwrap();
        let broker = Broker::spawn("standin", tmp.0.join("gpuio.sock"), &dev);
        let gpu = spec.replace("{UUID}", UUID);
        let flags = nvidia_flags(broker.socket.to_str().unwrap(), &gpu, dev.to_str().unwrap());
        let (status, out, err) = run_warden(&flags, "nvidia");
        assert_start_refused(status, &out, &err, want);
        assert!(broker.wait_exit().success());
    }

    let tmp = TempDir::new("rvisor-warden-gpu-refuse");
    let absent = tmp.0.join("absent.sock");
    let gpu = nvidia_gpu(3);
    let flags = nvidia_flags(absent.to_str().unwrap(), &gpu, "/dev");
    let (status, out, err) = run_warden(&flags, "nvidia");
    assert_start_refused(status, &out, &err, "cannot attach to GPU broker");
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
    assert_start_refused(status, &out, &err, "is not on this host");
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

/// `rvisor-warden --control-socket` in `tmp` with `gpu_args`; guest stdout lines on the channel.
fn control_warden(
    tmp: &TempDir,
    gpu_args: &[&str],
) -> (ChildGuard, UnixStream, mpsc::Receiver<String>) {
    let sock = tmp.0.join("w.sock");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
    cmd.arg("--control-socket")
        .arg(&sock)
        .arg("--blob-dir")
        .arg(tmp.0.join("blobs"))
        .arg("--exit-journal")
        .arg(tmp.0.join("exit.journal"))
        .args(gpu_args)
        .env_remove("RVISOR_PLATFORM")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut guard = ChildGuard(Some(cmd.spawn().expect("spawn warden")));
    let stdout = guard.0.as_mut().unwrap().stdout.take().unwrap();
    let (tx, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let conn = loop {
        match UnixStream::connect(&sock) {
            Ok(s) => break s,
            Err(e) => {
                assert!(Instant::now() < deadline, "control socket never bound: {e}");
                thread::sleep(Duration::from_millis(20));
            }
        }
    };
    conn.set_read_timeout(Some(TIMEOUT)).unwrap();
    (guard, conn, lines)
}

/// Guest stdout lines up to and including `want`.
fn lines_until(lines: &mpsc::Receiver<String>, want: &str) -> Vec<String> {
    let mut seen = Vec::new();
    loop {
        match lines.recv_timeout(TIMEOUT) {
            Ok(line) => {
                let done = line == want;
                seen.push(line);
                if done {
                    return seen;
                }
            }
            Err(e) => panic!("guest never printed `{want}` ({e}); got {seen:?}"),
        }
    }
}

#[test]
fn control_socket_boots_refuses_snapshot_and_terminates_a_gpu_sandbox() {
    let tmp = TempDir::new("rvisor-warden-gpu-control");
    let dev = standin_dev(&tmp);
    let broker = Broker::spawn("standin", tmp.0.join("gpuio.sock"), &dev);
    let store = LocalDirStore::open(tmp.0.join("blobs")).unwrap();
    let (image, _) = store.put_data(&fs::read(guest_elf()).unwrap()).unwrap();
    let (spec_blob, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv: vec!["/gpu_probe".into(), "nvidia-hold".into()],
            env: vec![],
            tty: false,
            options: Default::default(),
        })
        .unwrap();
    let gpu = nvidia_gpu(3);
    let flags = nvidia_flags(broker.socket.to_str().unwrap(), &gpu, dev.to_str().unwrap());
    let (mut guard, mut conn, lines) = control_warden(&tmp, &flags);

    let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        job_id: JobId::new(4, 2),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob,
        lease_deadline_ms: 60_000,
    });
    conn.write_all(&start.encode_frame(1).unwrap()).unwrap();
    assert_eq!(read_frame(&mut conn), WardenControlMessage::Ready);
    let out = lines_until(&lines, "held");
    assert!(
        out.iter()
            .any(|l| l.starts_with("card0 valid=1 ") && l.contains("gpu_id=0x10000")),
        "the cold-booted guest must see its GPU: {out:?}"
    );

    let snapshot = WardenControlMessage::Snapshot(WardenSnapshot {
        epoch: PlacementEpoch(1),
        mode: SnapshotMode::Fork,
        parts: SnapshotParts::FS_AND_MEMORY,
    });
    conn.write_all(&snapshot.encode_frame(2).unwrap()).unwrap();
    match read_frame(&mut conn) {
        WardenControlMessage::Error { message, .. } => assert!(
            message.contains("snapshots of sandboxes with GPUs require SnapshotParts::GPU"),
            "{message}"
        ),
        other => panic!("the snapshot must be refused, got {other:?}"),
    }

    let snapshot_gpu_no_mem = WardenControlMessage::Snapshot(WardenSnapshot {
        epoch: PlacementEpoch(1),
        mode: SnapshotMode::Fork,
        parts: SnapshotParts(SnapshotParts::FILESYSTEM.0 | SnapshotParts::GPU.0),
    });
    assert!(
        snapshot_gpu_no_mem.encode_frame(3).is_err(),
        "wire protocol must reject SnapshotParts::GPU without SnapshotParts::MEMORY"
    );

    let snapshot_gpu_no_fs = WardenControlMessage::Snapshot(WardenSnapshot {
        epoch: PlacementEpoch(1),
        mode: SnapshotMode::Fork,
        parts: SnapshotParts(SnapshotParts::MEMORY.0 | SnapshotParts::GPU.0),
    });
    assert!(
        snapshot_gpu_no_fs.encode_frame(3).is_err(),
        "wire protocol must reject SnapshotParts::GPU without SnapshotParts::FILESYSTEM"
    );

    let snapshot_all = WardenControlMessage::Snapshot(WardenSnapshot {
        epoch: PlacementEpoch(1),
        mode: SnapshotMode::Fork,
        parts: SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
    });
    conn.write_all(&snapshot_all.encode_frame(4).unwrap())
        .unwrap();
    match read_frame(&mut conn) {
        WardenControlMessage::Error { message, .. } => assert!(
            message.contains("rvisor-gpu-checkpoint") && message.contains("missing"),
            "{message}"
        ),
        other => panic!("live GPU snapshot without guest helper must be refused, got {other:?}"),
    }

    let kill = WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 });
    conn.write_all(&kill.encode_frame(5).unwrap()).unwrap();
    let exit = loop {
        if let WardenControlMessage::Exited(rec) = read_frame(&mut conn) {
            break rec.reason;
        }
    };
    assert_eq!(exit, ExitReason::Killed);
    drop(conn);
    assert!(guard.wait_timeout(Duration::from_secs(10)).success());
    assert!(
        broker.wait_exit().success(),
        "the warden must detach when it ends"
    );
}

#[test]
fn control_socket_refuses_restore_and_clone_of_a_gpu_sandbox() {
    let tmp = TempDir::new("rvisor-warden-gpu-manifest");
    let store = LocalDirStore::open(tmp.0.join("blobs")).unwrap();
    let non_gpu_manifest = SnapshotManifest {
        format_version: 3,
        schema_epoch: 1,
        min_build: 1,
        arch: HostArch::X86_64,
        job_id: JobId::new(1, 2),
        parts: ManifestSnapshotParts::MEMORY,
        mode: ManifestSnapshotMode::Full,
        durable: true,
        family_id: 1,
        parent_manifest: None,
        sandbox_epoch: 1,
        saved_clocks: SavedClocks::default(),
        table_entries: Vec::new(),
        memory_tree_root: None,
        memory_spaces: Vec::new(),
        file_contents: Vec::new(),
        fs_roots: Vec::new(),
        gpu_meta: None,
        transient_secrets: None,
        live_tasks: Vec::new(),
        guest_cpu: None,
        guestfs_state: None,
        volume_mounts: Vec::new(),
    };
    let (manifest_id, _) = non_gpu_manifest.commit(&store).unwrap();

    let broker = tmp.0.join("absent.sock");
    let flags = [
        "--gpu-broker",
        broker.to_str().unwrap(),
        "--dxg-adapter",
        "0:1",
    ];
    let (mut guard, mut conn, _lines) = control_warden(&tmp, &flags);
    for (seq, (mode, job_id)) in [
        (SpawnMode::Resume, JobId::new(1, 2)),
        (SpawnMode::Clone, JobId::new(1, 3)),
    ]
    .into_iter()
    .enumerate()
    {
        let start = WardenControlMessage::StartFromManifest(WardenStartFromManifest {
            job_id,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            manifest: manifest_id,
            spec_blob: rvisor_protocol::BlobId::ZERO,
            mode,
            lease_deadline_ms: 60_000,
        });
        conn.write_all(&start.encode_frame((seq + 1) as u64).unwrap())
            .unwrap();
        match read_frame(&mut conn) {
            WardenControlMessage::Error { message, .. } => {
                assert!(
                    message.contains("manifest has no GPU snapshot metadata for a GPU sandbox"),
                    "{message}"
                )
            }
            other => panic!("{mode:?} must be refused, got {other:?}"),
        }
    }
    let kill = WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 });
    conn.write_all(&kill.encode_frame(3).unwrap()).unwrap();
    assert!(guard.wait_timeout(Duration::from_secs(10)).success());
}

/// Build a minimal valid ELF64 header for x86_64 (`e_type`: `2` = ET_EXEC, `3` = ET_DYN)
/// with a distinguishing payload trailer.
fn synthetic_elf64_x86_64(e_type: u16, tag: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; 64 + tag.len()];
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&e_type.to_le_bytes());
    buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    buf[64..].copy_from_slice(tag);
    buf
}

fn read_vfs_file(
    fs: &rvisor_warden::fs_mount::SandboxFs,
    thread: &rvisor_kernel_table::RegisteredThread,
    path: &[u8],
) -> Vec<u8> {
    let fds = rvisor_kernel_fs::FdTable::new(4);
    let fd = fs
        .vfs()
        .open(
            thread,
            fs.fs_ctx(),
            &fds,
            path,
            rvisor_kernel_fs::OpenFlags::RDONLY,
            0,
        )
        .unwrap_or_else(|e| panic!("open {}: {e:?}", String::from_utf8_lossy(path)));
    let mut out = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let n = fs.vfs().read(thread, &fds, fd, &mut chunk).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
    }
    let _ = fs.vfs().close(thread, &fds, fd);
    out
}

#[test]
fn sandbox_fs_wires_mappable_gpus_and_nvidia_driver_layer_for_empty_and_rvim_image() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
    use rvisor_kernel_frames::ExtentPool;
    use rvisor_kernel_fs::StandaloneFileContentHost;
    use rvisor_kernel_table::QuiescenceDomain;
    use rvisor_kernel_task::TaskTables;
    use rvisor_warden::error::WardenError;
    use rvisor_warden::fs_mount::{RootSource, SandboxFs, SandboxFsConfig};
    use rvisor_warden::rootfs::RvimExtentImageSource;
    use rvisor_warden::runtime::ensure_host_initialized;
    use rvisor_warden_gpu::sandbox::GpuFlags;

    let _ = ensure_host_initialized();
    let tmp = TempDir::new("rvisor-warden-gpu-driver-layer");
    let dev = standin_dev(&tmp);

    // Build a validated synthetic host driver layer tree matching DRIVER.
    let layer_dir = tmp.0.join("driver-layer");
    let lib_dir = layer_dir.join("usr/lib/x86_64-linux-gnu");
    let bin_dir = layer_dir.join("usr/bin");
    fs::create_dir_all(&lib_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    let libcuda_bytes = synthetic_elf64_x86_64(3, b"host-libcuda-fresh");
    let libnvml_bytes = synthetic_elf64_x86_64(3, b"host-libnvml-fresh");
    let smi_bytes = synthetic_elf64_x86_64(2, b"host-nvidia-smi-fresh");
    let libcuda_name = format!("libcuda.so.{DRIVER}");
    let libnvml_name = format!("libnvidia-ml.so.{DRIVER}");
    fs::write(lib_dir.join(&libcuda_name), &libcuda_bytes).unwrap();
    fs::set_permissions(
        lib_dir.join(&libcuda_name),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::write(lib_dir.join(&libnvml_name), &libnvml_bytes).unwrap();
    fs::set_permissions(
        lib_dir.join(&libnvml_name),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::write(bin_dir.join("nvidia-smi"), &smi_bytes).unwrap();
    fs::set_permissions(
        bin_dir.join("nvidia-smi"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    // Build an RVIM image containing stale copies of libcuda to verify clean replacement.
    let img_root = tmp.0.join("img-root");
    let img_lib = img_root.join("usr/lib/x86_64-linux-gnu");
    fs::create_dir_all(&img_lib).unwrap();
    fs::write(img_lib.join(&libcuda_name), b"stale-image-libcuda").unwrap();
    symlink("libcuda.so.000.00.00", img_lib.join("libcuda.so.1")).unwrap();
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.0.join("blobs")).unwrap());
    let ingested = ingest_dir(
        store.as_ref(),
        &img_root,
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .unwrap();
    let rvim_source = Arc::new(RvimExtentImageSource::load(store, &ingested.image_id).unwrap());

    let gpu_spec = nvidia_gpu(3);
    let make_gpus = |sock: &Path, layer: &Path| {
        let mut flags = GpuFlags::default();
        flags
            .set("--gpu-broker", sock.to_str().unwrap().to_owned())
            .unwrap();
        flags.set("--nvidia-driver", DRIVER.to_owned()).unwrap();
        flags.set("--nvidia-gpu", gpu_spec.clone()).unwrap();
        flags
            .set("--nvidia-dev-dir", dev.to_str().unwrap().to_owned())
            .unwrap();
        flags
            .set("--nvidia-driver-layer", layer.to_str().unwrap().to_owned())
            .unwrap();
        flags.resolve().unwrap().unwrap()
    };

    let cases: [(&str, RootSource); 2] = [
        ("empty", RootSource::Empty),
        ("rvim-image", RootSource::Image(rvim_source)),
    ];

    for (label, root) in cases {
        let broker = Broker::spawn("standin", tmp.0.join(format!("gpuio-{label}.sock")), &dev);
        let gpus = make_gpus(&broker.socket, &layer_dir);

        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let pool = Arc::new(ExtentPool::new());
        let host_cache = StandaloneFileContentHost::new(Arc::clone(&pool));
        let thread = quiescence.register();

        let fs = SandboxFs::build(
            &thread,
            &tasks,
            host_cache,
            SandboxFsConfig {
                root,
                gpus: Some(gpus),
                ..SandboxFsConfig::default()
            },
        )
        .unwrap_or_else(|e| panic!("SandboxFs::build ({label}) failed: {e}"));

        // Live mappable proxy handle wired and tracked_gpu_bytes readable.
        let installed = fs.installed_gpus().expect("installed_gpus present");
        assert!(installed.nvidia_proxy().is_some());
        assert_eq!(fs.tracked_gpu_bytes(), 0);

        // GPU device nodes installed under /dev.
        for dev_node in [
            b"/dev/nvidiactl".as_slice(),
            b"/dev/nvidia0",
            b"/dev/nvidia-uvm",
        ] {
            let st = fs
                .vfs()
                .stat(&thread, fs.fs_ctx(), dev_node)
                .unwrap_or_else(|e| {
                    panic!("{label}: stat {}: {e:?}", String::from_utf8_lossy(dev_node))
                });
            assert_eq!(
                st.mode & rvisor_kernel_fs::S_IFMT,
                rvisor_kernel_fs::S_IFCHR
            );
        }

        // Driver layer files and SONAME symlinks staged with read-only executable permissions.
        let guest_libcuda = format!("/usr/lib/x86_64-linux-gnu/{libcuda_name}");
        assert_eq!(
            read_vfs_file(&fs, &thread, guest_libcuda.as_bytes()),
            libcuda_bytes,
            "{label}: libcuda content mismatch"
        );
        let lib_st = fs
            .vfs()
            .stat(&thread, fs.fs_ctx(), guest_libcuda.as_bytes())
            .unwrap();
        assert_eq!(lib_st.mode & 0o777, 0o444, "{label}: libcuda mode");

        let link1 = fs
            .vfs()
            .readlink(
                &thread,
                fs.fs_ctx(),
                b"/usr/lib/x86_64-linux-gnu/libcuda.so.1",
            )
            .unwrap();
        assert_eq!(
            link1,
            libcuda_name.as_bytes(),
            "{label}: libcuda.so.1 target"
        );

        let link0 = fs
            .vfs()
            .readlink(
                &thread,
                fs.fs_ctx(),
                b"/usr/lib/x86_64-linux-gnu/libcuda.so",
            )
            .unwrap();
        assert_eq!(link0, b"libcuda.so.1", "{label}: libcuda.so target");

        let guest_libnvml = format!("/usr/lib/x86_64-linux-gnu/{libnvml_name}");
        assert_eq!(
            read_vfs_file(&fs, &thread, guest_libnvml.as_bytes()),
            libnvml_bytes,
            "{label}: libnvidia-ml content mismatch"
        );
        let nvml_link = fs
            .vfs()
            .readlink(
                &thread,
                fs.fs_ctx(),
                b"/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
            )
            .unwrap();
        assert_eq!(
            nvml_link,
            libnvml_name.as_bytes(),
            "{label}: libnvidia-ml.so.1 target"
        );

        assert_eq!(
            read_vfs_file(&fs, &thread, b"/usr/bin/nvidia-smi"),
            smi_bytes,
            "{label}: nvidia-smi content mismatch"
        );
        let smi_st = fs
            .vfs()
            .stat(&thread, fs.fs_ctx(), b"/usr/bin/nvidia-smi")
            .unwrap();
        assert_eq!(smi_st.mode & 0o777, 0o555, "{label}: nvidia-smi mode");

        let weak_gpus = Arc::downgrade(fs.installed_gpus().expect("installed_gpus present"));
        assert!(weak_gpus.upgrade().is_some());
        fs.teardown(&thread);
        assert!(
            weak_gpus.upgrade().is_none(),
            "{label}: SandboxFs::teardown must synchronously drop installed_gpus handle"
        );
        drop(thread);
        assert!(
            broker.wait_exit().success(),
            "{label}: broker must exit after SandboxFs teardown"
        );
    }

    // Invalid driver layer (empty directory missing required libcuda) fails cleanly before broker attach.
    let empty_layer = tmp.0.join("empty-layer");
    fs::create_dir_all(&empty_layer).unwrap();
    let bad_gpus = make_gpus(&tmp.0.join("unused.sock"), &empty_layer);
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let pool = Arc::new(ExtentPool::new());
    let host_cache = StandaloneFileContentHost::new(Arc::clone(&pool));
    let thread = quiescence.register();
    let err = match SandboxFs::build(
        &thread,
        &tasks,
        host_cache,
        SandboxFsConfig {
            root: RootSource::Empty,
            gpus: Some(bad_gpus),
            ..SandboxFsConfig::default()
        },
    ) {
        Ok(_) => panic!("expected invalid driver layer to fail"),
        Err(err) => err,
    };
    assert!(
        matches!(err, WardenError::Gpu(ref msg) if msg.contains("--nvidia-driver-layer")),
        "expected WardenError::Gpu mentioning --nvidia-driver-layer, got: {err:?}"
    );
}
