#![forbid(unsafe_code)]

//! End-to-end live RTX 5090 `/dev/dxg` proxy benchmark (`#![forbid(unsafe_code)]`).
//!
//! Measures full end-to-end latency through:
//!   untrusted `AtomicGuestMemory` -> `DxgProxy` (copy-in, handle validation,
//!   nested `__u64` pointer relocation, copy-out with broker-VA restoration) ->
//!   `GpuioBrokerTransport` (SHM futex ring + fixed-address `SharedArena`) ->
//!   live `rvisor-warden-gpuio` child broker process -> host `/dev/dxg` driver.
//!
//! Measures `n=2000` warm calls across 3 repeated rounds for both
//! `LX_DXQUERYADAPTERINFO` (`_KMTQAITYPE_ADAPTERTYPE`, nested user pointer) and
//! `LX_DXQUERYVIDEOMEMORYINFO` (flat 56-byte struct).
//!
//! Run with:
//! `cargo run --release -p rvisor-warden-gpu --example bench_dxg_proxy`

use std::fs;
use std::hint::black_box;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::dxg::{
    D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL, D3dkmtAdapterType, D3dkmtCloseAdapter, D3dkmtHandle,
    D3dkmtOpenAdapterFromLuid, D3dkmtQueryAdapterInfo, D3dkmtQueryVideoMemoryInfo, DXG_DEVICE_PATH,
    DxgProxy, KMTQAITYPE_ADAPTERTYPE, LX_DXCLOSEADAPTER, LX_DXOPENADAPTERFROMLUID,
    LX_DXQUERYADAPTERINFO, LX_DXQUERYVIDEOMEMORYINFO, probe_host_adapters,
};
use rvisor_warden_gpu::passthrough::{AtomicGuestMemory, BrokerTransport, GuestMemory};

const WARMUP_ITERS: usize = 200;
const BENCH_ITERS: usize = 2_000;
const ROUNDS: usize = 3;
const BENCH_ARENA_BASE: u64 = 0x0000_3800_0000_0000;
const BENCH_ARENA_SIZE: usize = 4 * 1024 * 1024;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-gpu-proxy-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct BrokerChild {
    child: Option<Child>,
    socket_path: PathBuf,
}

impl BrokerChild {
    fn spawn(dir: &TempDir) -> Self {
        let socket_path = dir.join("dxg-proxy-bench.sock");
        let exe = std::env::current_exe().expect("current_exe");

        let child = Command::new(exe)
            .args([
                "--broker-child",
                "--socket",
                socket_path.to_str().unwrap(),
                "--arena-base",
                &format!("{BENCH_ARENA_BASE:#x}"),
                "--arena-size",
                &BENCH_ARENA_SIZE.to_string(),
                "--workers",
                "4",
                "--allow-prefix",
                DXG_PATH,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn broker child");

        // Wrap in `BrokerChild` immediately so any panic while reading READY reaps the child.
        let mut guard = Self {
            child: Some(child),
            socket_path,
        };

        let stdout = guard
            .child
            .as_mut()
            .expect("child present")
            .stdout
            .take()
            .expect("stdout pipe");
        let mut reader = BufReader::new(stdout);
        let mut ready = String::new();
        reader.read_line(&mut ready).expect("read READY line");
        assert!(
            ready.starts_with("READY "),
            "expected READY line from broker child, got: `{ready}`"
        );

        guard
    }

    fn wait_clean_exit(&mut self) {
        let child = self.child.as_mut().expect("child present");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                self.child = None;
                assert!(status.success(), "broker child exited abnormally: {status}");
                return;
            }
            assert!(Instant::now() < deadline, "broker child did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for BrokerChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

const DXG_PATH: &str = DXG_DEVICE_PATH;

#[derive(Copy, Clone, Debug)]
struct Stats {
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    min_us: f64,
    mean_us: f64,
    max_us: f64,
    ops_per_sec: f64,
}

fn compute_stats(mut samples_ns: Vec<u64>, elapsed_secs: f64) -> Stats {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let pct = |p: f64| -> f64 {
        let idx = ((n as f64 * p) as usize).min(n.saturating_sub(1));
        samples_ns[idx] as f64 / 1000.0
    };
    let sum: u128 = samples_ns.iter().map(|&v| u128::from(v)).sum();
    Stats {
        p50_us: pct(0.50),
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        min_us: samples_ns[0] as f64 / 1000.0,
        mean_us: (sum as f64 / n as f64) / 1000.0,
        max_us: samples_ns[n - 1] as f64 / 1000.0,
        ops_per_sec: n as f64 / elapsed_secs,
    }
}

fn median_f64(mut vals: Vec<f64>) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    vals[vals.len() / 2]
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--broker-child") {
        let code = rvisor_warden_gpuio::run_broker_cli(std::env::args().skip(2));
        std::process::exit(code);
    }

    if !Path::new(DXG_PATH).exists() {
        eprintln!("{DXG_PATH} is not present on this host; skipping live DxgProxy benchmark.");
        return;
    }

    let dir = TempDir::new("dxg-proxy-bench");
    let mut broker_child = BrokerChild::spawn(&dir);
    let transport =
        GpuioBrokerTransport::attach_active(&broker_child.socket_path).expect("attach active");

    let probe_fd = transport.open_device(DXG_PATH, 2).expect("open probe fd");
    let adapters = probe_host_adapters(&transport, probe_fd).expect("probe host adapters");
    transport.close_fd(probe_fd).expect("close probe fd");
    assert!(
        !adapters.is_empty(),
        "expected at least one /dev/dxg adapter"
    );

    let best = adapters
        .iter()
        .find(|a| a.adapter_type.hybrid_discrete())
        .unwrap_or_else(|| {
            adapters
                .iter()
                .max_by_key(|a| a.local_vram_budget)
                .expect("at least one adapter")
        });

    let proxy = DxgProxy::new(transport, vec![best.luid]);
    proxy.open().expect("DxgProxy open /dev/dxg");

    let mem = AtomicGuestMemory::new(0x10_0000, 16 * 1024);
    let open_req = D3dkmtOpenAdapterFromLuid {
        adapter_luid: best.luid,
        adapter_handle: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x10_0000, &open_req.to_bytes()).unwrap();
    assert_eq!(
        proxy
            .ioctl(LX_DXOPENADAPTERFROMLUID, 0x10_0000, &mem)
            .unwrap(),
        0
    );
    let mut open_raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
    mem.read_bytes(0x10_0000, &mut open_raw).unwrap();
    let adapter = D3dkmtOpenAdapterFromLuid::from_bytes(&open_raw)
        .unwrap()
        .adapter_handle;
    assert!(!adapter.is_null());

    // Pre-populate guest request blocks.
    let qai_addr = 0x10_0100u64;
    let qai_nested_addr = 0x10_0200u64;
    let qai_req = D3dkmtQueryAdapterInfo {
        adapter,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: qai_nested_addr,
        private_data_size: D3dkmtAdapterType::WIRE_LEN as u32,
        _pad: 0,
    };
    mem.write_bytes(qai_addr, &qai_req.to_bytes()).unwrap();

    let qvmi_addr = 0x10_0300u64;
    let qvmi_req = D3dkmtQueryVideoMemoryInfo {
        process: 0,
        adapter,
        memory_segment_group: D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL,
        ..Default::default()
    };
    mem.write_bytes(qvmi_addr, &qvmi_req.to_bytes()).unwrap();

    println!("=== rvisor-warden-gpu End-to-End DxgProxy + GpuioBrokerTransport Benchmark ===");
    println!(
        "Target adapter: {} type=0x{:x} wddm={:?} local_vram_budget={} MiB (host adapters={})",
        best.luid,
        best.adapter_type.value,
        best.driver_version,
        best.local_vram_budget >> 20,
        adapters.len()
    );
    println!(
        "Config: n={BENCH_ITERS} warm calls/round, warmup={WARMUP_ITERS}, rounds={ROUNDS}, safe=#![forbid(unsafe_code)]\n"
    );

    let mut qai_rounds = Vec::with_capacity(ROUNDS);
    let mut vram_rounds = Vec::with_capacity(ROUNDS);

    for round in 1..=ROUNDS {
        // Warmup + measure LX_DXQUERYADAPTERINFO (nested pointer relocation).
        let mut at_raw = [0u8; 4];
        for _ in 0..WARMUP_ITERS {
            assert_eq!(
                proxy.ioctl(LX_DXQUERYADAPTERINFO, qai_addr, &mem).unwrap(),
                0
            );
            mem.read_bytes(qai_nested_addr, &mut at_raw).unwrap();
            black_box(at_raw);
        }
        let mut qai_samples = Vec::with_capacity(BENCH_ITERS);
        let t_qai = Instant::now();
        for _ in 0..BENCH_ITERS {
            let t0 = Instant::now();
            let rc = proxy.ioctl(LX_DXQUERYADAPTERINFO, qai_addr, &mem).unwrap();
            let dt = t0.elapsed().as_nanos() as u64;
            assert_eq!(rc, 0);
            qai_samples.push(dt);
        }
        let qai_stats = compute_stats(qai_samples, t_qai.elapsed().as_secs_f64());
        mem.read_bytes(qai_nested_addr, &mut at_raw).unwrap();
        assert!(
            D3dkmtAdapterType::from_bytes(&at_raw)
                .unwrap()
                .render_supported()
        );

        // Warmup + measure LX_DXQUERYVIDEOMEMORYINFO (flat 56-byte struct).
        let mut qvmi_raw = [0u8; D3dkmtQueryVideoMemoryInfo::WIRE_LEN];
        for _ in 0..WARMUP_ITERS {
            assert_eq!(
                proxy
                    .ioctl(LX_DXQUERYVIDEOMEMORYINFO, qvmi_addr, &mem)
                    .unwrap(),
                0
            );
            mem.read_bytes(qvmi_addr, &mut qvmi_raw).unwrap();
            black_box(qvmi_raw);
        }
        let mut vram_samples = Vec::with_capacity(BENCH_ITERS);
        let t_vram = Instant::now();
        for _ in 0..BENCH_ITERS {
            let t0 = Instant::now();
            let rc = proxy
                .ioctl(LX_DXQUERYVIDEOMEMORYINFO, qvmi_addr, &mem)
                .unwrap();
            let dt = t0.elapsed().as_nanos() as u64;
            assert_eq!(rc, 0);
            vram_samples.push(dt);
        }
        let vram_stats = compute_stats(vram_samples, t_vram.elapsed().as_secs_f64());
        mem.read_bytes(qvmi_addr, &mut qvmi_raw).unwrap();
        assert!(
            D3dkmtQueryVideoMemoryInfo::from_bytes(&qvmi_raw)
                .unwrap()
                .budget
                > 1024 * 1024 * 1024
        );

        println!("--- Round {round}/{ROUNDS} (n={BENCH_ITERS}) ---");
        println!(
            "{:<26} | {:>9} | {:>9} | {:>9} | {:>9} | {:>9} | {:>9} | {:>10}",
            "Ioctl",
            "min (us)",
            "p50 (us)",
            "p95 (us)",
            "p99 (us)",
            "max (us)",
            "mean (us)",
            "ops/s"
        );
        for (name, s) in [
            ("LX_DXQUERYADAPTERINFO", qai_stats),
            ("LX_DXQUERYVIDEOMEMORYINFO", vram_stats),
        ] {
            println!(
                "{:<26} | {:>9.2} | {:>9.2} | {:>9.2} | {:>9.2} | {:>9.2} | {:>9.2} | {:>10.0}",
                name, s.min_us, s.p50_us, s.p95_us, s.p99_us, s.max_us, s.mean_us, s.ops_per_sec
            );
        }
        println!();

        qai_rounds.push(qai_stats);
        vram_rounds.push(vram_stats);
    }

    println!("=== Summary (Median across {ROUNDS} rounds, n={BENCH_ITERS} warm calls each) ===");
    println!(
        "{:<26} | {:>9} | {:>15} | {:>9} | {:>9} | {:>9} | {:>10}",
        "Ioctl", "p50 (us)", "p50 spread (us)", "p95 (us)", "p99 (us)", "mean (us)", "ops/s"
    );
    for (name, rounds) in [
        ("LX_DXQUERYADAPTERINFO", &qai_rounds),
        ("LX_DXQUERYVIDEOMEMORYINFO", &vram_rounds),
    ] {
        let p50s: Vec<f64> = rounds.iter().map(|r| r.p50_us).collect();
        let med_p50 = median_f64(p50s.clone());
        let min_p50 = p50s.iter().copied().fold(f64::INFINITY, f64::min);
        let max_p50 = p50s.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let med_p95 = median_f64(rounds.iter().map(|r| r.p95_us).collect());
        let med_p99 = median_f64(rounds.iter().map(|r| r.p99_us).collect());
        let med_mean = median_f64(rounds.iter().map(|r| r.mean_us).collect());
        let med_ops = median_f64(rounds.iter().map(|r| r.ops_per_sec).collect());
        println!(
            "{:<26} | {:>9.2} | {:>6.2}..{:<7.2} | {:>9.2} | {:>9.2} | {:>9.2} | {:>10.0}",
            name, med_p50, min_p50, max_p50, med_p95, med_p99, med_mean, med_ops
        );
    }

    // Verify guest pointer stayed intact (zero broker-VA leakage).
    let mut qai_out_raw = [0u8; D3dkmtQueryAdapterInfo::WIRE_LEN];
    mem.read_bytes(qai_addr, &mut qai_out_raw).unwrap();
    assert_eq!(
        D3dkmtQueryAdapterInfo::from_bytes(&qai_out_raw)
            .unwrap()
            .private_data,
        qai_nested_addr
    );

    mem.write_bytes(
        0x10_0400,
        &D3dkmtCloseAdapter {
            adapter_handle: adapter,
        }
        .to_bytes(),
    )
    .unwrap();
    assert_eq!(proxy.ioctl(LX_DXCLOSEADAPTER, 0x10_0400, &mem).unwrap(), 0);
    proxy.close().unwrap();
    proxy.into_broker().detach().unwrap();
    broker_child.wait_clean_exit();
}
