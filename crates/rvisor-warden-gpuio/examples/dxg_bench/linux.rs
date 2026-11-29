//! Live `/dev/dxg` hardware benchmark comparing direct in-process `ioctl(2)`
//! against cross-process `rvisor-warden-gpuio` broker execution over:
//!   1. Direct in-process `/dev/dxg` `ioctl`
//!   2. Cross-process `rvisor-warden-gpuio` broker via SHM futex ring + fixed arena
//!   3. Cross-process `rvisor-warden-gpuio` broker via UDS control + fixed arena
//!
//! Measures `n=2000` warm calls (across 3 repeated rounds to report spread on
//! virtualized WSL2 kernels) of `LX_DXQUERYADAPTERINFO` (nested `__u64` user
//! pointer relocated into the fixed-address arena) and
//! `LX_DXQUERYVIDEOMEMORYINFO` (flat 56-byte struct) against the exact same
//! live GPU adapter in a single run.
//!
//! Run with:
//! `cargo run --release -p rvisor-warden-gpuio --example dxg_bench`

use std::ffi::CString;
use std::fs;
use std::hint::black_box;
use std::io::{BufRead, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_warden_gpuio::BrokerClient;

const DXG_PATH: &str = "/dev/dxg";
const WARMUP_ITERS: usize = 200;
const BENCH_ITERS: usize = 2_000;
const ROUNDS: usize = 3;

const D3DKMT_ADAPTERS_MAX: usize = 64;
const ADAPTER_INFO_LEN: usize = 20;
const ENUM_ADAPTERS3_LEN: usize = 24;
const OPEN_ADAPTER_LEN: usize = 12;
const CLOSE_ADAPTER_LEN: usize = 4;
const QUERY_ADAPTER_INFO_LEN: usize = 24;
const QUERY_VIDEO_MEM_INFO_LEN: usize = 56;
const NESTED_OFFSET: usize = 64;

const LX_DXOPENADAPTERFROMLUID: u64 = 0xc00c_4701;
const LX_DXQUERYADAPTERINFO: u64 = 0xc018_4709;
const LX_DXQUERYVIDEOMEMORYINFO: u64 = 0xc038_470a;
const LX_DXCLOSEADAPTER: u64 = 0xc004_4715;
const LX_DXENUMADAPTERS3: u64 = 0xc018_473e;

const KMTQAITYPE_DRIVERVERSION: u32 = 13;
const KMTQAITYPE_ADAPTERTYPE: u32 = 15;
const FILTER_INCLUDE_ALL: u64 = 0x3;

const BENCH_ARENA_BASE: u64 = 0x0000_3700_0000_0000;
const BENCH_ARENA_SIZE: usize = 4 * 1024 * 1024;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-gpuio-{label}-{}-{id}", std::process::id()));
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
        let socket_path = dir.join("dxg-bench.sock");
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

#[derive(Copy, Clone, Debug)]
struct Stats {
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    mean_us: f64,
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
    let mean_us = (sum as f64 / n as f64) / 1000.0;
    Stats {
        p50_us: pct(0.50),
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        mean_us,
        ops_per_sec: n as f64 / elapsed_secs,
    }
}

fn median_f64(mut vals: Vec<f64>) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    vals[vals.len() / 2]
}

fn open_direct_dxg() -> OwnedFd {
    let cpath = CString::new(DXG_PATH).unwrap();
    // SAFETY: `cpath` is valid NUL-terminated string; `O_RDWR | O_CLOEXEC` opens `/dev/dxg`.
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC, 0) };
    assert!(
        fd >= 0,
        "failed to open {DXG_PATH}: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `fd >= 0` is newly opened and owned by this function.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// Executes a raw `/dev/dxg` ioctl against `fd` and asserts it succeeds (`>= 0`).
///
/// # Safety
///
/// `arg` must point to a valid, writable byte buffer whose size and layout
/// match the Linux kernel ABI for `request` (Linux `copy_from_user` /
/// `copy_to_user` operates on byte buffers). Any nested user pointers
/// embedded inside `*arg` must remain valid, writable (where written by the
/// kernel), and free of aliasing/provenance invalidation across the syscall
/// (and across loop iterations if reused).
unsafe fn direct_ioctl(fd: &OwnedFd, request: u64, arg: *mut libc::c_void) -> i32 {
    // SAFETY: Caller upholds all pointer validity, alignment, ABI, and
    // provenance invariants for `request`; `request as libc::Ioctl` matches
    // Linux glibc (`c_ulong`) and musl (`c_int`) signatures.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), request as libc::Ioctl, arg) };
    assert!(
        rc >= 0,
        "direct ioctl 0x{request:08x} failed: {}",
        std::io::Error::last_os_error()
    );
    rc
}

#[derive(Copy, Clone, Debug)]
struct DiscoveredAdapter {
    luid_a: u32,
    luid_b: u32,
    adapter_type: u32,
    driver_version: u32,
    vram_budget: u64,
}

fn discover_best_adapter_direct(fd: &OwnedFd) -> DiscoveredAdapter {
    let mut infos = [0u8; D3DKMT_ADAPTERS_MAX * ADAPTER_INFO_LEN];
    let mut ea = [0u8; ENUM_ADAPTERS3_LEN];
    ea[0..8].copy_from_slice(&FILTER_INCLUDE_ALL.to_le_bytes());
    ea[8..12].copy_from_slice(&(D3DKMT_ADAPTERS_MAX as u32).to_le_bytes());
    ea[16..24].copy_from_slice(&(infos.as_mut_ptr() as usize as u64).to_le_bytes());
    // SAFETY: `ea` is a valid 24-byte `d3dkmt_enumadapters3` struct whose `adapters`
    // pointer targets `infos` with capacity `D3DKMT_ADAPTERS_MAX` entries.
    unsafe { direct_ioctl(fd, LX_DXENUMADAPTERS3, ea.as_mut_ptr().cast()) };

    let count =
        (u32::from_le_bytes(ea[8..12].try_into().unwrap()) as usize).min(D3DKMT_ADAPTERS_MAX);
    assert!(count > 0, "no /dev/dxg adapters discovered");

    let mut discovered = Vec::with_capacity(count);
    let mut handles = Vec::with_capacity(count);
    for i in 0..count {
        let base = i * ADAPTER_INFO_LEN;
        let handle = u32::from_le_bytes(infos[base..base + 4].try_into().unwrap());
        let luid_a = u32::from_le_bytes(infos[base + 4..base + 8].try_into().unwrap());
        let luid_b = u32::from_le_bytes(infos[base + 8..base + 12].try_into().unwrap());
        handles.push(handle);

        let at = std::cell::UnsafeCell::new(0u32);
        let at_ptr = at.get();
        let mut qai = [0u8; QUERY_ADAPTER_INFO_LEN];
        qai[0..4].copy_from_slice(&handle.to_le_bytes());
        qai[4..8].copy_from_slice(&KMTQAITYPE_ADAPTERTYPE.to_le_bytes());
        qai[8..16].copy_from_slice(&(at_ptr as usize as u64).to_le_bytes());
        qai[16..20].copy_from_slice(&4u32.to_le_bytes());
        // SAFETY: `qai` is a valid 24-byte `d3dkmt_queryadapterinfo` struct and `at_ptr`
        // points to a live 4-byte `UnsafeCell<u32>`.
        unsafe { direct_ioctl(fd, LX_DXQUERYADAPTERINFO, qai.as_mut_ptr().cast()) };
        // SAFETY: `at_ptr` is aligned, initialized, and written by the completed ioctl.
        let adapter_type = unsafe { std::ptr::read_volatile(at_ptr) };

        let drv = std::cell::UnsafeCell::new(0u32);
        let drv_ptr = drv.get();
        let mut qai_drv = [0u8; QUERY_ADAPTER_INFO_LEN];
        qai_drv[0..4].copy_from_slice(&handle.to_le_bytes());
        qai_drv[4..8].copy_from_slice(&KMTQAITYPE_DRIVERVERSION.to_le_bytes());
        qai_drv[8..16].copy_from_slice(&(drv_ptr as usize as u64).to_le_bytes());
        qai_drv[16..20].copy_from_slice(&4u32.to_le_bytes());
        // SAFETY: `qai_drv` is a valid 24-byte `d3dkmt_queryadapterinfo` struct and `drv_ptr`
        // points to a live 4-byte `UnsafeCell<u32>`.
        unsafe { direct_ioctl(fd, LX_DXQUERYADAPTERINFO, qai_drv.as_mut_ptr().cast()) };
        // SAFETY: `drv_ptr` is aligned, initialized, and written by the completed ioctl.
        let driver_version = unsafe { std::ptr::read_volatile(drv_ptr) };

        let mut qvmi = [0u8; QUERY_VIDEO_MEM_INFO_LEN];
        qvmi[8..12].copy_from_slice(&handle.to_le_bytes());
        // SAFETY: `qvmi` is a valid flat 56-byte `d3dkmt_queryvideomemoryinfo` struct.
        unsafe { direct_ioctl(fd, LX_DXQUERYVIDEOMEMORYINFO, qvmi.as_mut_ptr().cast()) };
        let budget = u64::from_le_bytes(qvmi[16..24].try_into().unwrap());

        discovered.push(DiscoveredAdapter {
            luid_a,
            luid_b,
            adapter_type,
            driver_version,
            vram_budget: budget,
        });
    }

    for h in handles {
        let mut ca = h.to_le_bytes();
        // SAFETY: `ca` is a valid 4-byte `d3dkmt_closeadapter` struct.
        unsafe { direct_ioctl(fd, LX_DXCLOSEADAPTER, ca.as_mut_ptr().cast()) };
    }

    // Prefer discrete GPU (`hybrid_discrete` = bit 4), fallback to max local VRAM.
    *discovered
        .iter()
        .find(|a| (a.adapter_type & (1 << 4)) != 0)
        .unwrap_or_else(|| {
            discovered
                .iter()
                .max_by_key(|a| a.vram_budget)
                .expect("at least one adapter")
        })
}

fn open_adapter_direct(fd: &OwnedFd, luid_a: u32, luid_b: u32) -> u32 {
    let mut oa = [0u8; OPEN_ADAPTER_LEN];
    oa[0..4].copy_from_slice(&luid_a.to_le_bytes());
    oa[4..8].copy_from_slice(&luid_b.to_le_bytes());
    // SAFETY: `oa` is a valid 12-byte `d3dkmt_openadapterfromluid` struct.
    unsafe { direct_ioctl(fd, LX_DXOPENADAPTERFROMLUID, oa.as_mut_ptr().cast()) };
    let handle = u32::from_le_bytes(oa[8..12].try_into().unwrap());
    assert_ne!(handle, 0);
    handle
}

fn close_adapter_direct(fd: &OwnedFd, handle: u32) {
    let mut ca = handle.to_le_bytes();
    // SAFETY: `ca` is a valid 4-byte `d3dkmt_closeadapter` struct.
    unsafe { direct_ioctl(fd, LX_DXCLOSEADAPTER, ca.as_mut_ptr().cast()) };
}

fn open_adapter_broker(
    client: &BrokerClient,
    bfd: rvisor_warden_gpuio::BrokerFd,
    luid_a: u32,
    luid_b: u32,
) -> u32 {
    let mut lease = client.arena().alloc(OPEN_ADAPTER_LEN).unwrap();
    let mut oa = [0u8; OPEN_ADAPTER_LEN];
    oa[0..4].copy_from_slice(&luid_a.to_le_bytes());
    oa[4..8].copy_from_slice(&luid_b.to_le_bytes());
    lease.write(0, &oa).unwrap();
    let res = client
        .ioctl_with_lease(bfd, LX_DXOPENADAPTERFROMLUID, &lease)
        .unwrap();
    assert_eq!(res.ret, 0);
    let handle = lease.read_u32(8).unwrap();
    assert_ne!(handle, 0);
    handle
}

fn close_adapter_broker(client: &BrokerClient, bfd: rvisor_warden_gpuio::BrokerFd, handle: u32) {
    let mut lease = client.arena().alloc(CLOSE_ADAPTER_LEN).unwrap();
    lease.write(0, &handle.to_le_bytes()).unwrap();
    let res = client
        .ioctl_with_lease(bfd, LX_DXCLOSEADAPTER, &lease)
        .unwrap();
    assert_eq!(res.ret, 0);
}

fn bench_direct_query_adapter_info(fd: &OwnedFd, handle: u32) -> Stats {
    let at = std::cell::UnsafeCell::new(0u32);
    let at_ptr = at.get();
    let mut qai = [0u8; QUERY_ADAPTER_INFO_LEN];
    qai[0..4].copy_from_slice(&handle.to_le_bytes());
    qai[4..8].copy_from_slice(&KMTQAITYPE_ADAPTERTYPE.to_le_bytes());
    qai[8..16].copy_from_slice(&(at_ptr as usize as u64).to_le_bytes());
    qai[16..20].copy_from_slice(&4u32.to_le_bytes());

    for _ in 0..WARMUP_ITERS {
        // SAFETY: `qai` holds a valid 24-byte `d3dkmt_queryadapterinfo` struct and
        // `at_ptr` points to a live `UnsafeCell<u32>` whose interior-mutability
        // provenance remains valid across loop iterations (never accessed via `&at`).
        unsafe { direct_ioctl(fd, LX_DXQUERYADAPTERINFO, qai.as_mut_ptr().cast()) };
        // SAFETY: `at_ptr` is aligned, initialized, and written by the completed ioctl;
        // volatile read via `at_ptr` avoids Stacked Borrows invalidation.
        let val = unsafe { std::ptr::read_volatile(at_ptr) };
        black_box(val);
    }

    let mut samples = Vec::with_capacity(BENCH_ITERS);
    let t_all = Instant::now();
    for _ in 0..BENCH_ITERS {
        let t0 = Instant::now();
        // SAFETY: Same invariants as the warmup loop above; `at` and `qai` stay live.
        unsafe { direct_ioctl(fd, LX_DXQUERYADAPTERINFO, qai.as_mut_ptr().cast()) };
        let dt = t0.elapsed().as_nanos() as u64;
        // SAFETY: `at_ptr` is aligned, initialized, and written by the completed ioctl.
        let val = unsafe { std::ptr::read_volatile(at_ptr) };
        assert_ne!(black_box(val), 0);
        samples.push(dt);
    }
    compute_stats(samples, t_all.elapsed().as_secs_f64())
}

fn bench_direct_query_vram(fd: &OwnedFd, handle: u32) -> Stats {
    let mut qvmi = [0u8; QUERY_VIDEO_MEM_INFO_LEN];
    qvmi[8..12].copy_from_slice(&handle.to_le_bytes());

    for _ in 0..WARMUP_ITERS {
        // SAFETY: `qvmi` is a valid flat 56-byte `d3dkmt_queryvideomemoryinfo` struct.
        unsafe { direct_ioctl(fd, LX_DXQUERYVIDEOMEMORYINFO, qvmi.as_mut_ptr().cast()) };
        black_box(u64::from_le_bytes(qvmi[16..24].try_into().unwrap()));
    }

    let mut samples = Vec::with_capacity(BENCH_ITERS);
    let t_all = Instant::now();
    for _ in 0..BENCH_ITERS {
        let t0 = Instant::now();
        // SAFETY: `qvmi` is a valid flat 56-byte `d3dkmt_queryvideomemoryinfo` struct.
        unsafe { direct_ioctl(fd, LX_DXQUERYVIDEOMEMORYINFO, qvmi.as_mut_ptr().cast()) };
        let dt = t0.elapsed().as_nanos() as u64;
        let budget = u64::from_le_bytes(qvmi[16..24].try_into().unwrap());
        assert!(black_box(budget) > 0);
        samples.push(dt);
    }
    compute_stats(samples, t_all.elapsed().as_secs_f64())
}

fn bench_broker_query_adapter_info(
    client: &BrokerClient,
    bfd: rvisor_warden_gpuio::BrokerFd,
    handle: u32,
    use_uds: bool,
) -> Stats {
    let total_len = NESTED_OFFSET + 4;
    let mut lease = client.arena().alloc(total_len).unwrap();
    let nested_va = lease.broker_va_at(NESTED_OFFSET).unwrap();

    let mut qai = [0u8; QUERY_ADAPTER_INFO_LEN];
    qai[0..4].copy_from_slice(&handle.to_le_bytes());
    qai[4..8].copy_from_slice(&KMTQAITYPE_ADAPTERTYPE.to_le_bytes());
    qai[8..16].copy_from_slice(&nested_va.to_le_bytes());
    qai[16..20].copy_from_slice(&4u32.to_le_bytes());
    lease.write(0, &qai).unwrap();
    lease.write(NESTED_OFFSET, &0u32.to_le_bytes()).unwrap();

    let call = |l: &rvisor_warden_gpuio::ArenaLease<'_>| {
        let res = if use_uds {
            client.ioctl_via_uds(
                bfd,
                LX_DXQUERYADAPTERINFO,
                l.offset() as u64,
                total_len as u32,
            )
        } else {
            client.ioctl_with_lease(bfd, LX_DXQUERYADAPTERINFO, l)
        }
        .unwrap();
        assert_eq!(res.ret, 0);
    };

    for _ in 0..WARMUP_ITERS {
        call(&lease);
        black_box(lease.read_u32(NESTED_OFFSET).unwrap());
    }

    let mut samples = Vec::with_capacity(BENCH_ITERS);
    let t_all = Instant::now();
    for _ in 0..BENCH_ITERS {
        let t0 = Instant::now();
        call(&lease);
        let at = lease.read_u32(NESTED_OFFSET).unwrap();
        let dt = t0.elapsed().as_nanos() as u64;
        assert_ne!(black_box(at), 0);
        samples.push(dt);
    }
    compute_stats(samples, t_all.elapsed().as_secs_f64())
}

fn bench_broker_query_vram(
    client: &BrokerClient,
    bfd: rvisor_warden_gpuio::BrokerFd,
    handle: u32,
    use_uds: bool,
) -> Stats {
    let mut lease = client.arena().alloc(QUERY_VIDEO_MEM_INFO_LEN).unwrap();
    let mut qvmi = [0u8; QUERY_VIDEO_MEM_INFO_LEN];
    qvmi[8..12].copy_from_slice(&handle.to_le_bytes());
    lease.write(0, &qvmi).unwrap();

    let call = |l: &rvisor_warden_gpuio::ArenaLease<'_>| {
        let res = if use_uds {
            client.ioctl_via_uds(
                bfd,
                LX_DXQUERYVIDEOMEMORYINFO,
                l.offset() as u64,
                QUERY_VIDEO_MEM_INFO_LEN as u32,
            )
        } else {
            client.ioctl_with_lease(bfd, LX_DXQUERYVIDEOMEMORYINFO, l)
        }
        .unwrap();
        assert_eq!(res.ret, 0);
    };

    for _ in 0..WARMUP_ITERS {
        call(&lease);
        black_box(lease.read_u64(16).unwrap());
    }

    let mut samples = Vec::with_capacity(BENCH_ITERS);
    let t_all = Instant::now();
    for _ in 0..BENCH_ITERS {
        let t0 = Instant::now();
        call(&lease);
        let budget = lease.read_u64(16).unwrap();
        let dt = t0.elapsed().as_nanos() as u64;
        assert!(black_box(budget) > 0);
        samples.push(dt);
    }
    compute_stats(samples, t_all.elapsed().as_secs_f64())
}

pub(crate) fn run() {
    if std::env::args().nth(1).as_deref() == Some("--broker-child") {
        let code = rvisor_warden_gpuio::run_broker_cli(std::env::args().skip(2));
        std::process::exit(code);
    }

    if !Path::new(DXG_PATH).exists() {
        eprintln!("{DXG_PATH} is not present on this host; skipping live /dev/dxg benchmark.");
        return;
    }

    let direct_fd = open_direct_dxg();
    let adapter_meta = discover_best_adapter_direct(&direct_fd);
    let direct_adapter = open_adapter_direct(&direct_fd, adapter_meta.luid_a, adapter_meta.luid_b);

    let dir = TempDir::new("dxg-bench");
    let mut broker_child = BrokerChild::spawn(&dir);
    let client = BrokerClient::connect(&broker_child.socket_path).expect("connect broker");
    let broker_dxg_fd = client
        .open_device(DXG_PATH, libc::O_RDWR)
        .expect("broker open /dev/dxg");
    let broker_adapter = open_adapter_broker(
        &client,
        broker_dxg_fd,
        adapter_meta.luid_a,
        adapter_meta.luid_b,
    );

    println!("=== rvisor-warden-gpuio Live /dev/dxg Direct vs Broker Benchmark ===");
    println!(
        "Target adapter: LUID=0x{:08x}:0x{:08x} type=0x{:x} wddm={} local_vram_budget={} MiB",
        adapter_meta.luid_b,
        adapter_meta.luid_a,
        adapter_meta.adapter_type,
        adapter_meta.driver_version,
        adapter_meta.vram_budget >> 20
    );
    println!(
        "Config: n={BENCH_ITERS} warm calls/round, warmup={WARMUP_ITERS}, rounds={ROUNDS}, arena_base={BENCH_ARENA_BASE:#x}\n"
    );

    let mut qai_direct_rounds = Vec::with_capacity(ROUNDS);
    let mut qai_shm_rounds = Vec::with_capacity(ROUNDS);
    let mut qai_uds_rounds = Vec::with_capacity(ROUNDS);
    let mut vram_direct_rounds = Vec::with_capacity(ROUNDS);
    let mut vram_shm_rounds = Vec::with_capacity(ROUNDS);
    let mut vram_uds_rounds = Vec::with_capacity(ROUNDS);

    for round in 1..=ROUNDS {
        let qai_direct = bench_direct_query_adapter_info(&direct_fd, direct_adapter);
        let qai_shm =
            bench_broker_query_adapter_info(&client, broker_dxg_fd, broker_adapter, false);
        let qai_uds = bench_broker_query_adapter_info(&client, broker_dxg_fd, broker_adapter, true);

        let vram_direct = bench_direct_query_vram(&direct_fd, direct_adapter);
        let vram_shm = bench_broker_query_vram(&client, broker_dxg_fd, broker_adapter, false);
        let vram_uds = bench_broker_query_vram(&client, broker_dxg_fd, broker_adapter, true);

        println!("--- Round {round}/{ROUNDS} (n={BENCH_ITERS}) ---");
        println!(
            "{:<26} | {:<18} | {:>9} | {:>9} | {:>9} | {:>9} | {:>10}",
            "Ioctl", "Transport", "p50 (us)", "p95 (us)", "p99 (us)", "mean (us)", "ops/s"
        );
        for (ioctl, label, s) in [
            ("LX_DXQUERYADAPTERINFO", "direct_ioctl", qai_direct),
            ("LX_DXQUERYADAPTERINFO", "broker_shm_ring", qai_shm),
            ("LX_DXQUERYADAPTERINFO", "broker_uds_arena", qai_uds),
            ("LX_DXQUERYVIDEOMEMORYINFO", "direct_ioctl", vram_direct),
            ("LX_DXQUERYVIDEOMEMORYINFO", "broker_shm_ring", vram_shm),
            ("LX_DXQUERYVIDEOMEMORYINFO", "broker_uds_arena", vram_uds),
        ] {
            println!(
                "{:<26} | {:<18} | {:>9.2} | {:>9.2} | {:>9.2} | {:>9.2} | {:>10.0}",
                ioctl, label, s.p50_us, s.p95_us, s.p99_us, s.mean_us, s.ops_per_sec
            );
        }
        println!();

        qai_direct_rounds.push(qai_direct);
        qai_shm_rounds.push(qai_shm);
        qai_uds_rounds.push(qai_uds);
        vram_direct_rounds.push(vram_direct);
        vram_shm_rounds.push(vram_shm);
        vram_uds_rounds.push(vram_uds);
    }

    println!("=== Summary (Median across {ROUNDS} rounds, n={BENCH_ITERS} warm calls each) ===");
    println!(
        "{:<26} | {:<18} | {:>9} | {:>15} | {:>9} | {:>9} | {:>11}",
        "Ioctl", "Transport", "p50 (us)", "p50 spread (us)", "p95 (us)", "p99 (us)", "Delta p50"
    );
    let summarize = |ioctl: &str, label: &str, rounds: &[Stats], base_p50: f64| {
        let p50s: Vec<f64> = rounds.iter().map(|r| r.p50_us).collect();
        let p95s: Vec<f64> = rounds.iter().map(|r| r.p95_us).collect();
        let p99s: Vec<f64> = rounds.iter().map(|r| r.p99_us).collect();
        let med_p50 = median_f64(p50s.clone());
        let min_p50 = p50s.iter().copied().fold(f64::INFINITY, f64::min);
        let max_p50 = p50s.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let med_p95 = median_f64(p95s);
        let med_p99 = median_f64(p99s);
        let delta = med_p50 - base_p50;
        let delta_str = if (delta).abs() < 0.005 {
            "baseline".to_owned()
        } else {
            format!("{:+.2} us", delta)
        };
        println!(
            "{:<26} | {:<18} | {:>9.2} | {:>6.2}..{:<7.2} | {:>9.2} | {:>9.2} | {:>11}",
            ioctl, label, med_p50, min_p50, max_p50, med_p95, med_p99, delta_str
        );
    };

    let qai_base = median_f64(qai_direct_rounds.iter().map(|r| r.p50_us).collect());
    summarize(
        "LX_DXQUERYADAPTERINFO",
        "direct_ioctl",
        &qai_direct_rounds,
        qai_base,
    );
    summarize(
        "LX_DXQUERYADAPTERINFO",
        "broker_shm_ring",
        &qai_shm_rounds,
        qai_base,
    );
    summarize(
        "LX_DXQUERYADAPTERINFO",
        "broker_uds_arena",
        &qai_uds_rounds,
        qai_base,
    );

    let vram_base = median_f64(vram_direct_rounds.iter().map(|r| r.p50_us).collect());
    summarize(
        "LX_DXQUERYVIDEOMEMORYINFO",
        "direct_ioctl",
        &vram_direct_rounds,
        vram_base,
    );
    summarize(
        "LX_DXQUERYVIDEOMEMORYINFO",
        "broker_shm_ring",
        &vram_shm_rounds,
        vram_base,
    );
    summarize(
        "LX_DXQUERYVIDEOMEMORYINFO",
        "broker_uds_arena",
        &vram_uds_rounds,
        vram_base,
    );

    close_adapter_broker(&client, broker_dxg_fd, broker_adapter);
    client.close_fd(broker_dxg_fd).unwrap();
    client.detach().unwrap();
    broker_child.wait_clean_exit();

    close_adapter_direct(&direct_fd, direct_adapter);
    drop(direct_fd);
}
