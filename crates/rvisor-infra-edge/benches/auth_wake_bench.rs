#![forbid(unsafe_code)]

//! Where a server's token check sits (Issue #210): a `ServiceRouter` that is always up,
//! against a replica woken only to refuse a stranger.
//!
//! `cargo bench -p rvisor-infra-edge --bench auth_wake_bench`
//!
//! Each trial, in one run:
//! 1. Router always up: this binary re-executes itself as two children, an empty process and a
//!    `ServiceRouter` (default service auth, zero replicas, a scale-from-zero hook that counts
//!    calls). It refuses unauthenticated requests on new TLS 1.3 + H2 connections and on one warm
//!    H2 connection, checks the hook was never called, then measures both children idle.
//! 2. Refused wake: release `rvisor-warden --run` of a hand-built static guest that writes one
//!    byte and exits, per platform: time to that byte, time to exit, CPU, PSS x time from spawn
//!    to reap (sampled every 1 ms in separate runs), and peak RSS / PSS of a held guest.
//!
//! `AUTH_WAKE_IDLE_SECS` shortens the idle window for development runs (default 60).
//! `RVISOR_WARDEN_BIN` skips the `cargo build --release -p rvisor-warden` step.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::Request;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2 as h2_client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::client::ClientConfig;
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, ReplicaWakeup, ScaleFromZeroConfig, ScaleFromZeroCoordinator, ServicePool,
    WakeDemand, WakeupError,
};
use rvisor_infra_edge::service_router::{ServiceRouter, ServiceRouterConfig, ServiceTlsConfig};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

#[path = "support/tls.rs"]
mod tls;

use tls::{BENCH_SNI_HOST, BenchTlsMaterial};

const TRIALS: usize = 3;
const WARMUP_CONNS: usize = 100;
const NEW_CONNS: usize = 1_000;
const WARM_REQS: usize = 20_000;
const WAKES: usize = 100;
const HOLD_WAKES: usize = 5;
const HOLD_MS: u64 = 300;
const MEM_WAKES: usize = 30;
const MEM_SAMPLE_EVERY: Duration = Duration::from_millis(1);
const SETTLE: Duration = Duration::from_secs(2);
const CONTROL_HOLD: Duration = Duration::from_millis(200);
const USER_HZ: f64 = 100.0;
const TOKEN: &[u8] = b"auth-wake-bench-token";
const GUEST_MARKER: u8 = b'R';
const PLATFORMS: [&str; 2] = ["systrap", "kvm"];

const CHILD_ENV: &str = "RVISOR_AUTH_WAKE_CHILD";
const CERT_ENV: &str = "RVISOR_AUTH_WAKE_CERT";
const KEY_ENV: &str = "RVISOR_AUTH_WAKE_KEY";

type BenchResult<T> = Result<T, String>;

// ===========================================================================
// Child processes: the router under test and an empty process of the same binary
// ===========================================================================

#[derive(Default)]
struct CountingWakeup {
    calls: AtomicU64,
}

impl ReplicaWakeup for CountingWakeup {
    fn ensure_replica(&self, _service_id: &str, _demand: WakeDemand) -> Result<(), WakeupError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

fn router_child() -> BenchResult<()> {
    let cert = hex_decode(&env::var(CERT_ENV).map_err(|e| e.to_string())?)?;
    let key = hex_decode(&env::var(KEY_ENV).map_err(|e| e.to_string())?)?;
    let service_id = "auth-wake".to_owned();
    let pool = Arc::new(ServicePool::new(
        service_id.clone(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    let wakeup = Arc::new(CountingWakeup::default());
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: CONTROL_HOLD,
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
    ));
    let config = ServiceRouterConfig {
        service_id,
        tenant_id: 1,
        worker_threads: 1,
        tls: Some(
            ServiceTlsConfig::local_der(vec![cert], key).with_service_domain("apps.rvisor.test"),
        ),
        scale_from_zero: Some((coord, Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>)),
        ..ServiceRouterConfig::default()
    }
    .with_default_service_auth(vec![TOKEN.to_vec()]);
    if !config.auth.requires_auth() {
        return Err("DEFAULT_SERVICE_AUTH_REQUIRED is false: nothing to refuse".to_owned());
    }
    let router = ServiceRouter::start(config, pool).map_err(|e| e.to_string())?;

    let mut out = io::stdout().lock();
    writeln!(out, "READY {}", router.local_addr()).map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    for line in io::stdin().lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim() == "stats" {
            let s = router.signals();
            writeln!(
                out,
                "STATS wakeups={} rejected_auth={} rejected_503={} total_requests={} held_total={} held_served={} held_timed_out={} held_rejected={} held_wake_failed={} held_abandoned={}",
                wakeup.calls.load(Ordering::Acquire),
                s.rejected_auth,
                s.rejected_503,
                s.total_requests,
                s.held_total,
                s.held_served,
                s.held_timed_out,
                s.held_rejected,
                s.held_wake_failed,
                s.held_abandoned
            )
            .map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn empty_child() -> BenchResult<()> {
    println!("READY");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let _ = io::stdin().lock().read_to_end(&mut Vec::new());
    Ok(())
}

struct ChildProc {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    ready_line: String,
}

impl ChildProc {
    fn spawn(mode: &str, tls: &BenchTlsMaterial) -> BenchResult<Self> {
        let exe = env::current_exe().map_err(|e| e.to_string())?;
        let mut child = Command::new(exe)
            .env(CHILD_ENV, mode)
            .env(CERT_ENV, hex_encode(&tls.leaf_cert_der))
            .env(KEY_ENV, hex_encode(&tls.key_pkcs8_der))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("spawn {mode} child: {e}"))?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().ok_or("child stdout")?);
        let mut proc = Self {
            child,
            stdin,
            stdout,
            ready_line: String::new(),
        };
        proc.ready_line = proc.read_line()?;
        if !proc.ready_line.starts_with("READY") {
            return Err(format!("{mode} child: {}", proc.ready_line));
        }
        Ok(proc)
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn read_line(&mut self) -> BenchResult<String> {
        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("child closed stdout".to_owned());
        }
        Ok(line.trim().to_owned())
    }

    fn stats(&mut self) -> BenchResult<RouterStats> {
        let stdin = self.stdin.as_mut().ok_or("child stdin closed")?;
        stdin.write_all(b"stats\n").map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())?;
        let line = self.read_line()?;
        let field = |name: &str| -> BenchResult<u64> {
            line.split_whitespace()
                .find_map(|t| t.strip_prefix(name)?.strip_prefix('='))
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| format!("missing {name} in {line:?}"))
        };
        Ok(RouterStats {
            wakeups: field("wakeups")?,
            rejected_auth: field("rejected_auth")?,
        })
    }
}

impl Drop for ChildProc {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct RouterStats {
    wakeups: u64,
    rejected_auth: u64,
}

// ===========================================================================
// /proc sampling
// ===========================================================================

#[derive(Clone, Default)]
struct ProcSample {
    tids: Vec<u32>,
    cpu_ns: u64,
    ctx_switches: u64,
    threads: u64,
    fds: u64,
    rss_kib: u64,
    hwm_kib: u64,
    pss_kib: u64,
    procs: u64,
}

fn status_kib(status: &str, key: &str) -> u64 {
    status
        .lines()
        .find_map(|l| l.strip_prefix(key)?.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

fn sample_pid(pid: u32) -> ProcSample {
    let mut s = ProcSample {
        procs: 1,
        ..ProcSample::default()
    };
    if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
        for task in tasks.flatten() {
            s.threads += 1;
            if let Some(tid) = task.file_name().to_str().and_then(|n| n.parse().ok()) {
                s.tids.push(tid);
            }
            if let Ok(sched) = fs::read_to_string(task.path().join("schedstat")) {
                s.cpu_ns += sched
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            }
            if let Ok(st) = fs::read_to_string(task.path().join("status")) {
                s.ctx_switches += status_kib(&st, "voluntary_ctxt_switches:")
                    + status_kib(&st, "nonvoluntary_ctxt_switches:");
            }
        }
    }
    s.tids.sort_unstable();
    s.fds = fs::read_dir(format!("/proc/{pid}/fd")).map_or(0, |d| d.count() as u64);
    if let Ok(st) = fs::read_to_string(format!("/proc/{pid}/status")) {
        s.rss_kib = status_kib(&st, "VmRSS:");
        s.hwm_kib = status_kib(&st, "VmHWM:");
    }
    if let Ok(roll) = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
        s.pss_kib = status_kib(&roll, "Pss:");
    }
    s
}

fn descendants(root: u32) -> Vec<u32> {
    let mut tree = vec![root];
    let mut i = 0;
    while i < tree.len() {
        let pid = tree[i];
        if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
            for task in tasks.flatten() {
                if let Ok(kids) = fs::read_to_string(task.path().join("children")) {
                    tree.extend(
                        kids.split_whitespace()
                            .filter_map(|k| k.parse::<u32>().ok()),
                    );
                }
            }
        }
        i += 1;
    }
    tree
}

fn tree_pss_kib(root: u32) -> u64 {
    descendants(root)
        .iter()
        .filter_map(|pid| fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok())
        .map(|roll| status_kib(&roll, "Pss:"))
        .sum()
}

/// Run time and context switches between two samples of one process; fails if its thread set changed,
/// since `schedstat` only covers threads alive at sample time.
fn delta(a: &ProcSample, b: &ProcSample) -> BenchResult<(u64, u64)> {
    if a.tids != b.tids {
        return Err(format!(
            "router thread set changed: {:?} -> {:?}",
            a.tids, b.tids
        ));
    }
    let cpu = b
        .cpu_ns
        .checked_sub(a.cpu_ns)
        .ok_or("cpu time went backwards")?;
    let ctx = b
        .ctx_switches
        .checked_sub(a.ctx_switches)
        .ok_or("context switches went backwards")?;
    Ok((cpu, ctx))
}

fn sample_tree(root: u32) -> ProcSample {
    let mut total = ProcSample::default();
    for pid in descendants(root) {
        let s = sample_pid(pid);
        total.cpu_ns += s.cpu_ns;
        total.ctx_switches += s.ctx_switches;
        total.threads += s.threads;
        total.fds += s.fds;
        total.rss_kib += s.rss_kib;
        total.hwm_kib += s.hwm_kib;
        total.pss_kib += s.pss_kib;
        total.procs += s.procs;
    }
    total
}

/// CPU time of reaped children of this process (`cutime + cstime`), in nanoseconds.
fn reaped_children_cpu_ns() -> BenchResult<u64> {
    let stat = fs::read_to_string("/proc/self/stat").map_err(|e| e.to_string())?;
    let rest = &stat[stat.rfind(')').ok_or("bad /proc/self/stat")? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks: u64 = f[13].parse::<u64>().map_err(|e| e.to_string())?
        + f[14].parse::<u64>().map_err(|e| e.to_string())?;
    Ok((ticks as f64 * 1e9 / USER_HZ) as u64)
}

// ===========================================================================
// Router refusals (client side)
// ===========================================================================

type H2Sender = h2_client::SendRequest<Full<Bytes>>;

async fn connect_h2(
    addr: SocketAddr,
    tls: &BenchTlsMaterial,
    cfg: &Arc<ClientConfig>,
) -> BenchResult<(H2Sender, tokio::task::JoinHandle<()>)> {
    let tcp = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    let _ = tcp.set_nodelay(true);
    let stream = TlsConnector::from(Arc::clone(cfg))
        .connect(tls.server_name.clone(), tcp)
        .await
        .map_err(|e| format!("tls: {e}"))?;
    let (sender, conn) = h2_client::Builder::new(TokioExecutor::new())
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|e| format!("h2: {e}"))?;
    let handle = tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok((sender, handle))
}

async fn request(sender: &mut H2Sender, token: Option<&[u8]>) -> BenchResult<u16> {
    sender.ready().await.map_err(|e| e.to_string())?;
    let mut rb = Request::builder().uri(format!("https://{BENCH_SNI_HOST}/"));
    if let Some(t) = token {
        rb = rb.header(
            "authorization",
            format!("Bearer {}", String::from_utf8_lossy(t)),
        );
    }
    let req = rb
        .body(Full::new(Bytes::new()))
        .map_err(|e| e.to_string())?;
    let resp = sender.send_request(req).await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    resp.into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?;
    Ok(status)
}

async fn refuse_on_new_conn(
    addr: SocketAddr,
    tls: &BenchTlsMaterial,
    cfg: &Arc<ClientConfig>,
) -> BenchResult<f64> {
    let t0 = Instant::now();
    let (mut sender, handle) = connect_h2(addr, tls, cfg).await?;
    let status = request(&mut sender, None).await?;
    let us = t0.elapsed().as_secs_f64() * 1e6;
    drop(sender);
    handle.abort();
    if status != 401 {
        return Err(format!("expected 401 on new connection, got {status}"));
    }
    Ok(us)
}

// ===========================================================================
// Refused wake: rvisor-warden cold boot + teardown of a static guest
// ===========================================================================

/// Static x86-64 ELF: `write(1, "R", 1); nanosleep(&{hold}, 0); exit_group(0)`.
fn guest_elf_x86_64(hold_ms: u64) -> Vec<u8> {
    const BASE: u64 = 0x40_0000;
    const CODE: usize = 64 + 56;
    const TS: usize = CODE + 56;
    const MSG: usize = TS + 16;
    let rel =
        |next_ip: usize, target: usize| ((target as i64 - next_ip as i64) as i32).to_le_bytes();

    let mut code = Vec::new();
    code.extend_from_slice(&[0xb8, 1, 0, 0, 0]); // mov eax, SYS_write
    code.extend_from_slice(&[0xbf, 1, 0, 0, 0]); // mov edi, 1
    code.extend_from_slice(&[0x48, 0x8d, 0x35]); // lea rsi, [rip + msg]
    code.extend_from_slice(&rel(CODE + 17, MSG));
    code.extend_from_slice(&[0xba, 1, 0, 0, 0]); // mov edx, 1
    code.extend_from_slice(&[0x0f, 0x05]);
    code.extend_from_slice(&[0xb8, 35, 0, 0, 0]); // mov eax, SYS_nanosleep
    code.extend_from_slice(&[0x48, 0x8d, 0x3d]); // lea rdi, [rip + ts]
    code.extend_from_slice(&rel(CODE + 36, TS));
    code.extend_from_slice(&[0x31, 0xf6]); // xor esi, esi
    code.extend_from_slice(&[0x0f, 0x05]);
    code.extend_from_slice(&[0xb8, 231, 0, 0, 0]); // mov eax, SYS_exit_group
    code.extend_from_slice(&[0x31, 0xff]); // xor edi, edi
    code.extend_from_slice(&[0x0f, 0x05]);
    assert_eq!(code.len(), 49);

    let len = MSG + 1;
    let mut img = Vec::with_capacity(len);
    img.extend_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    img.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    img.extend_from_slice(&0x3eu16.to_le_bytes()); // EM_X86_64
    img.extend_from_slice(&1u32.to_le_bytes());
    img.extend_from_slice(&(BASE + CODE as u64).to_le_bytes());
    img.extend_from_slice(&64u64.to_le_bytes()); // e_phoff
    img.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    img.extend_from_slice(&0u32.to_le_bytes());
    img.extend_from_slice(&64u16.to_le_bytes());
    img.extend_from_slice(&56u16.to_le_bytes());
    img.extend_from_slice(&1u16.to_le_bytes());
    img.extend_from_slice(&[0; 6]);
    img.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    img.extend_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    img.extend_from_slice(&0u64.to_le_bytes());
    img.extend_from_slice(&BASE.to_le_bytes());
    img.extend_from_slice(&BASE.to_le_bytes());
    img.extend_from_slice(&(len as u64).to_le_bytes());
    img.extend_from_slice(&(len as u64).to_le_bytes());
    img.extend_from_slice(&0x1000u64.to_le_bytes());
    assert_eq!(img.len(), CODE);
    img.extend_from_slice(&code);
    img.resize(TS, 0);
    img.extend_from_slice(&(hold_ms / 1000).to_le_bytes());
    img.extend_from_slice(&((hold_ms % 1000) * 1_000_000).to_le_bytes());
    img.push(GUEST_MARKER);
    img
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> BenchResult<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("auth-wake-bench-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_exec(path: &Path, bytes: &[u8]) -> BenchResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, bytes).map_err(|e| e.to_string())?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
}

fn warden_bin() -> BenchResult<PathBuf> {
    if let Ok(p) = env::var("RVISOR_WARDEN_BIN") {
        return Ok(PathBuf::from(p));
    }
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
    let out = Command::new(cargo)
        .args([
            "build",
            "--release",
            "-p",
            "rvisor-warden",
            "--bin",
            "rvisor-warden",
            "--message-format=json",
        ])
        .arg("--manifest-path")
        .arg(&manifest)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cargo build rvisor-warden: {e}"))?;
    if !out.status.success() {
        return Err(format!("cargo build rvisor-warden: {}", out.status));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let bin = stdout
        .lines()
        .filter_map(|l| l.split("\"executable\":\"").nth(1)?.split('"').next())
        .map(PathBuf::from)
        .find(|p| p.file_name().is_some_and(|n| n == "rvisor-warden"))
        .ok_or("cargo reported no rvisor-warden executable")?;
    Ok(bin)
}

struct WardenRun {
    child: Child,
    stdout: ChildStdout,
}

impl WardenRun {
    fn spawn(warden: &Path, platform: &str, guest: &Path) -> BenchResult<(Self, Instant)> {
        let t0 = Instant::now();
        let mut child = Command::new(warden)
            .env("RVISOR_PLATFORM", platform)
            .arg("--run")
            .arg(guest)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn warden: {e}"))?;
        let stdout = child.stdout.take().ok_or("warden stdout")?;
        Ok((Self { child, stdout }, t0))
    }

    fn wait_marker(&mut self) -> BenchResult<()> {
        let mut b = [0u8; 1];
        loop {
            match self.stdout.read(&mut b) {
                Ok(0) => return Err(self.failure()),
                Ok(_) if b[0] == GUEST_MARKER => return Ok(()),
                Ok(_) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    fn failure(&mut self) -> String {
        let status = self.child.wait().map(|s| s.to_string()).unwrap_or_default();
        let mut err = String::new();
        if let Some(mut e) = self.child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        format!(
            "warden exited ({status}) before guest marker: {}",
            err.trim()
        )
    }

    fn wait_success(&mut self) -> BenchResult<()> {
        let status = self.child.wait().map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("warden exited with {status}"))
        }
    }
}

impl Drop for WardenRun {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct WakeCost {
    first_byte_ms: Vec<f64>,
    exit_ms: Vec<f64>,
    cpu_ms_per_wake: f64,
    pss_kib_s: Vec<f64>,
    pss_samples: Vec<f64>,
    peak_rss_kib: u64,
    peak_pss_kib: u64,
    peak_procs: u64,
    peak_threads: u64,
}

fn measure_wake(
    warden: &Path,
    platform: &str,
    exit_guest: &Path,
    hold_guest: &Path,
) -> BenchResult<WakeCost> {
    let mut first_byte_ms = Vec::with_capacity(WAKES);
    let mut exit_ms = Vec::with_capacity(WAKES);
    let cpu0 = reaped_children_cpu_ns()?;
    for _ in 0..WAKES {
        let (mut run, t0) = WardenRun::spawn(warden, platform, exit_guest)?;
        run.wait_marker()?;
        first_byte_ms.push(t0.elapsed().as_secs_f64() * 1e3);
        run.wait_success()?;
        exit_ms.push(t0.elapsed().as_secs_f64() * 1e3);
    }
    let cpu = reaped_children_cpu_ns()?
        .checked_sub(cpu0)
        .ok_or("reaped child cpu went backwards")?;
    let cpu_ms_per_wake = cpu as f64 / 1e6 / WAKES as f64;

    let mut pss_kib_s = Vec::with_capacity(MEM_WAKES);
    let mut pss_samples = Vec::with_capacity(MEM_WAKES);
    for _ in 0..MEM_WAKES {
        let (mut run, t0) = WardenRun::spawn(warden, platform, exit_guest)?;
        let pid = run.child.id();
        let (mut area, mut last_t, mut last_pss, mut n) = (0.0, 0.0, 0.0, 0u32);
        loop {
            let done = !matches!(run.child.try_wait(), Ok(None));
            let pss = if done { 0.0 } else { tree_pss_kib(pid) as f64 };
            let t = t0.elapsed().as_secs_f64();
            area += (pss + last_pss) / 2.0 * (t - last_t);
            (last_t, last_pss) = (t, pss);
            if done {
                break;
            }
            n += 1;
            thread::sleep(MEM_SAMPLE_EVERY);
        }
        run.wait_success()?;
        pss_kib_s.push(area);
        pss_samples.push(f64::from(n));
    }

    let (mut peak_rss_kib, mut peak_pss_kib, mut peak_procs, mut peak_threads) = (0, 0, 0, 0);
    for _ in 0..HOLD_WAKES {
        let (mut run, _) = WardenRun::spawn(warden, platform, hold_guest)?;
        run.wait_marker()?;
        let pid = run.child.id();
        while let Ok(None) = run.child.try_wait() {
            let s = sample_tree(pid);
            peak_rss_kib = peak_rss_kib.max(s.hwm_kib.max(s.rss_kib));
            peak_pss_kib = peak_pss_kib.max(s.pss_kib);
            peak_procs = peak_procs.max(s.procs);
            peak_threads = peak_threads.max(s.threads);
            thread::sleep(Duration::from_millis(10));
        }
        run.wait_success()?;
    }
    Ok(WakeCost {
        first_byte_ms,
        exit_ms,
        cpu_ms_per_wake,
        pss_kib_s,
        pss_samples,
        peak_rss_kib,
        peak_pss_kib,
        peak_procs,
        peak_threads,
    })
}

// ===========================================================================
// Trial
// ===========================================================================

struct IdleCost {
    cpu_us_per_min: f64,
    ctx_per_min: f64,
    end: ProcSample,
}

fn idle_cost(a: &ProcSample, b: ProcSample, secs: f64) -> BenchResult<IdleCost> {
    let per_min = 60.0 / secs;
    let (cpu, ctx) = delta(a, &b)?;
    Ok(IdleCost {
        cpu_us_per_min: cpu as f64 / 1e3 * per_min,
        ctx_per_min: ctx as f64 * per_min,
        end: b,
    })
}

struct Trial {
    pristine_empty: ProcSample,
    pristine_router: ProcSample,
    idle_empty: IdleCost,
    idle_router: IdleCost,
    new_conn_us: Vec<f64>,
    new_conn_router_cpu_us: f64,
    warm_us: Vec<f64>,
    warm_router_cpu_us: f64,
    refused: u64,
    wakeups_after_refusals: u64,
    control_status: u16,
    wakeups_after_control: u64,
    wakes: Vec<(&'static str, Result<WakeCost, String>)>,
}

fn run_trial(
    tls: &BenchTlsMaterial,
    client_cfg: &Arc<ClientConfig>,
    idle_secs: u64,
    warden: &Result<(PathBuf, TempDir), String>,
) -> BenchResult<Trial> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    let empty = ChildProc::spawn("empty", tls)?;
    let mut router = ChildProc::spawn("router", tls)?;
    let addr: SocketAddr = router
        .ready_line
        .strip_prefix("READY ")
        .and_then(|a| a.parse().ok())
        .ok_or_else(|| format!("bad router ready line {:?}", router.ready_line))?;
    let rpid = router.pid();
    thread::sleep(SETTLE);
    let pristine_empty = sample_pid(empty.pid());
    let pristine_router = sample_pid(rpid);

    let (new_conn_us, new_conn_router_cpu_us, warm_us, warm_router_cpu_us) =
        rt.block_on(async {
            for _ in 0..WARMUP_CONNS {
                refuse_on_new_conn(addr, tls, client_cfg).await?;
            }
            let mut new_conn_us = Vec::with_capacity(NEW_CONNS);
            let c0 = sample_pid(rpid);
            for _ in 0..NEW_CONNS {
                new_conn_us.push(refuse_on_new_conn(addr, tls, client_cfg).await?);
            }
            let new_cpu = delta(&c0, &sample_pid(rpid))?.0 as f64 / 1e3 / NEW_CONNS as f64;

            let (mut sender, handle) = connect_h2(addr, tls, client_cfg).await?;
            for _ in 0..WARMUP_CONNS {
                request(&mut sender, None).await?;
            }
            let mut warm_us = Vec::with_capacity(WARM_REQS);
            let c0 = sample_pid(rpid);
            for _ in 0..WARM_REQS {
                let t0 = Instant::now();
                let status = request(&mut sender, None).await?;
                warm_us.push(t0.elapsed().as_secs_f64() * 1e6);
                if status != 401 {
                    return Err(format!("expected 401 on warm connection, got {status}"));
                }
            }
            let warm_cpu = delta(&c0, &sample_pid(rpid))?.0 as f64 / 1e3 / WARM_REQS as f64;
            drop(sender);
            handle.abort();
            Ok::<_, String>((new_conn_us, new_cpu, warm_us, warm_cpu))
        })?;
    let refused = (2 * WARMUP_CONNS + NEW_CONNS + WARM_REQS) as u64;
    let after_refusals = router.stats()?;
    if after_refusals.rejected_auth != refused {
        return Err(format!(
            "router counted {} refusals, client sent {refused}",
            after_refusals.rejected_auth
        ));
    }

    thread::sleep(SETTLE);
    let (e0, r0, t0) = (sample_pid(empty.pid()), sample_pid(rpid), Instant::now());
    thread::sleep(Duration::from_secs(idle_secs));
    let (e1, r1, secs) = (
        sample_pid(empty.pid()),
        sample_pid(rpid),
        t0.elapsed().as_secs_f64(),
    );
    let idle_empty = idle_cost(&e0, e1, secs)?;
    let idle_router = idle_cost(&r0, r1, secs)?;

    let control_status = rt.block_on(async {
        let (mut sender, handle) = connect_h2(addr, tls, client_cfg).await?;
        let status = request(&mut sender, Some(TOKEN)).await;
        drop(sender);
        handle.abort();
        status
    })?;
    let after_control = router.stats()?;
    drop(router);
    drop(empty);

    let mut wakes = Vec::new();
    for platform in PLATFORMS {
        let cost = match warden {
            Ok((bin, dir)) => measure_wake(
                bin,
                platform,
                &dir.0.join("guest-exit"),
                &dir.0.join("guest-hold"),
            ),
            Err(reason) => Err(reason.clone()),
        };
        wakes.push((platform, cost));
    }

    Ok(Trial {
        pristine_empty,
        pristine_router,
        idle_empty,
        idle_router,
        new_conn_us,
        new_conn_router_cpu_us,
        warm_us,
        warm_router_cpu_us,
        refused,
        wakeups_after_refusals: after_refusals.wakeups,
        control_status,
        wakeups_after_control: after_control.wakeups,
        wakes,
    })
}

// ===========================================================================
// Reporting
// ===========================================================================

fn pct(samples: &[f64], p: f64) -> f64 {
    let mut v = samples.to_vec();
    v.sort_by(f64::total_cmp);
    let idx = ((v.len() as f64) * p / 100.0).ceil() as usize;
    v[idx.saturating_sub(1).min(v.len() - 1)]
}

fn spread(vals: &[f64]) -> String {
    let mut v = vals.to_vec();
    v.sort_by(f64::total_cmp);
    format!("{:.2} [{:.2}-{:.2}]", v[v.len() / 2], v[0], v[v.len() - 1])
}

fn print_sample(label: &str, s: &ProcSample) {
    println!(
        "  {label:<26} rss={} KiB pss={} KiB hwm={} KiB threads={} fds={}",
        s.rss_kib, s.pss_kib, s.hwm_kib, s.threads, s.fds
    );
}

fn print_trial(i: usize, t: &Trial, idle_secs: u64) {
    println!("## Trial {}", i + 1);
    println!("router always up (auth on, 0 replicas, 1 worker thread):");
    print_sample("empty process, pristine", &t.pristine_empty);
    print_sample("router process, pristine", &t.pristine_router);
    print_sample("empty process, idle end", &t.idle_empty.end);
    print_sample("router process, idle end", &t.idle_router.end);
    println!(
        "  idle {idle_secs} s: empty cpu={:.1} us/min ctx={:.1}/min | router cpu={:.1} us/min ctx={:.1}/min",
        t.idle_empty.cpu_us_per_min,
        t.idle_empty.ctx_per_min,
        t.idle_router.cpu_us_per_min,
        t.idle_router.ctx_per_min
    );
    println!(
        "  refuse on new TLS 1.3 + H2 conn (N={NEW_CONNS}): p50={:.1} us p99={:.1} us router_cpu={:.1} us/refusal",
        pct(&t.new_conn_us, 50.0),
        pct(&t.new_conn_us, 99.0),
        t.new_conn_router_cpu_us
    );
    println!(
        "  refuse on warm H2 conn (N={WARM_REQS}): p50={:.1} us p99={:.1} us router_cpu={:.2} us/refusal",
        pct(&t.warm_us, 50.0),
        pct(&t.warm_us, 99.0),
        t.warm_router_cpu_us
    );
    println!(
        "  scale-from-zero hook calls: {} after {} refusals; authorized control request -> {} and {} call(s)",
        t.wakeups_after_refusals, t.refused, t.control_status, t.wakeups_after_control
    );
    for (platform, cost) in &t.wakes {
        match cost {
            Ok(w) => println!(
                "refused wake, rvisor-warden --run ({platform}, N={WAKES}): first_guest_byte p50={:.2} ms p99={:.2} ms | exit p50={:.2} ms p99={:.2} ms | cpu={:.2} ms/wake | pss x time spawn->reap (N={MEM_WAKES}) p50={:.2} KiB*s p99={:.2} KiB*s samples p50={} | peak (N={HOLD_WAKES} held) rss={} KiB pss={} KiB procs={} threads={}",
                pct(&w.first_byte_ms, 50.0),
                pct(&w.first_byte_ms, 99.0),
                pct(&w.exit_ms, 50.0),
                pct(&w.exit_ms, 99.0),
                w.cpu_ms_per_wake,
                pct(&w.pss_kib_s, 50.0),
                pct(&w.pss_kib_s, 99.0),
                pct(&w.pss_samples, 50.0),
                w.peak_rss_kib,
                w.peak_pss_kib,
                w.peak_procs,
                w.peak_threads
            ),
            Err(reason) => println!("refused wake ({platform}): not measured: {reason}"),
        }
    }
    println!();
}

fn print_summary(trials: &[Trial]) {
    let col = |f: &dyn Fn(&Trial) -> f64| spread(&trials.iter().map(f).collect::<Vec<_>>());
    println!("## Summary over {} trials: median [min-max]", trials.len());
    println!(
        "router idle cpu (us/min):            {}",
        col(&|t| t.idle_router.cpu_us_per_min)
    );
    println!(
        "empty process idle cpu (us/min):     {}",
        col(&|t| t.idle_empty.cpu_us_per_min)
    );
    println!(
        "router idle wakeups (ctx/min):       {}",
        col(&|t| t.idle_router.ctx_per_min)
    );
    println!(
        "router pss idle end (KiB):           {}",
        col(&|t| t.idle_router.end.pss_kib as f64)
    );
    println!(
        "router rss idle end (KiB):           {}",
        col(&|t| t.idle_router.end.rss_kib as f64)
    );
    println!(
        "empty pss idle end (KiB):            {}",
        col(&|t| t.idle_empty.end.pss_kib as f64)
    );
    println!(
        "router threads / fds:                {} / {}",
        col(&|t| t.idle_router.end.threads as f64),
        col(&|t| t.idle_router.end.fds as f64)
    );
    println!(
        "refuse new conn p50 (us):            {}",
        col(&|t| pct(&t.new_conn_us, 50.0))
    );
    println!(
        "refuse new conn p99 (us):            {}",
        col(&|t| pct(&t.new_conn_us, 99.0))
    );
    println!(
        "refuse new conn router cpu (us):     {}",
        col(&|t| t.new_conn_router_cpu_us)
    );
    println!(
        "refuse warm h2 p50 (us):             {}",
        col(&|t| pct(&t.warm_us, 50.0))
    );
    println!(
        "refuse warm h2 p99 (us):             {}",
        col(&|t| pct(&t.warm_us, 99.0))
    );
    println!(
        "refuse warm h2 router cpu (us):      {}",
        col(&|t| t.warm_router_cpu_us)
    );
    let hook: u64 = trials.iter().map(|t| t.wakeups_after_refusals).sum();
    let refused: u64 = trials.iter().map(|t| t.refused).sum();
    println!("scale-from-zero hook calls on refusals: {hook} over {refused} refused requests");

    println!(
        "router pss minus empty pss (KiB):    {}",
        col(&|t| t.idle_router.end.pss_kib as f64 - t.idle_empty.end.pss_kib as f64)
    );

    for platform in PLATFORMS {
        let pairs: Vec<(&Trial, &WakeCost)> = trials
            .iter()
            .filter_map(|t| {
                let w = t
                    .wakes
                    .iter()
                    .find(|(p, _)| *p == platform)?
                    .1
                    .as_ref()
                    .ok()?;
                Some((t, w))
            })
            .collect();
        if pairs.len() != trials.len() {
            println!("wake {platform}: not measured in every trial");
            continue;
        }
        let wcol = |f: &dyn Fn(&Trial, &WakeCost) -> f64| {
            spread(&pairs.iter().map(|(t, w)| f(t, w)).collect::<Vec<_>>())
        };
        println!(
            "wake {platform:<8} first guest byte p50 (ms): {}",
            wcol(&|_, w| pct(&w.first_byte_ms, 50.0))
        );
        println!(
            "wake {platform:<8} exit p50 (ms):             {}",
            wcol(&|_, w| pct(&w.exit_ms, 50.0))
        );
        println!(
            "wake {platform:<8} cpu per wake (ms):         {}",
            wcol(&|_, w| w.cpu_ms_per_wake)
        );
        println!(
            "wake {platform:<8} peak pss (KiB):            {}",
            wcol(&|_, w| w.peak_pss_kib as f64)
        );
        println!(
            "wake {platform:<8} peak rss (KiB):            {}",
            wcol(&|_, w| w.peak_rss_kib as f64)
        );
        println!(
            "break-even {platform} cpu (refused conns/min) = router idle cpu/min / (wake cpu - router refusal cpu): {}",
            wcol(&|t, w| t.idle_router.cpu_us_per_min
                / (w.cpu_ms_per_wake * 1e3 - t.new_conn_router_cpu_us))
        );
        println!(
            "wake {platform:<8} pss x time p50 (KiB*s):    {}",
            wcol(&|_, w| pct(&w.pss_kib_s, 50.0))
        );
        println!(
            "break-even {platform} memory (refused conns/min) = router pss x 60 s / wake pss x time p50: {}",
            wcol(&|t, w| t.idle_router.end.pss_kib as f64 * 60.0 / pct(&w.pss_kib_s, 50.0))
        );
        println!(
            "break-even {platform} memory, router pss minus empty pss: {}",
            wcol(
                &|t, w| (t.idle_router.end.pss_kib as f64 - t.idle_empty.end.pss_kib as f64) * 60.0
                    / pct(&w.pss_kib_s, 50.0)
            )
        );
    }
}

// ===========================================================================
// main
// ===========================================================================

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hex_decode(s: &str) -> BenchResult<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(s.get(i..i + 2).ok_or("odd hex")?, 16).map_err(|e| e.to_string())
        })
        .collect()
}

fn prepare_warden() -> Result<(PathBuf, TempDir), String> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err("the guest ELF builder is x86-64 Linux only".to_owned());
    }
    let bin = warden_bin()?;
    let dir = TempDir::new()?;
    write_exec(&dir.0.join("guest-exit"), &guest_elf_x86_64(0))?;
    write_exec(&dir.0.join("guest-hold"), &guest_elf_x86_64(HOLD_MS))?;
    Ok((bin, dir))
}

fn main() -> Result<(), String> {
    match env::var(CHILD_ENV).as_deref() {
        Ok("router") => return router_child(),
        Ok("empty") => return empty_child(),
        _ => {}
    }
    let idle_secs: u64 = env::var("AUTH_WAKE_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let warden = prepare_warden();
    let tls = BenchTlsMaterial::generate();
    let client_cfg = tls.client_config_h2();

    println!("# Auth check placement: router always up vs refused wake (Issue #210)");
    println!(
        "trials={TRIALS} idle_secs={idle_secs} new_conns={NEW_CONNS} warm_reqs={WARM_REQS} wakes={WAKES} held_wakes={HOLD_WAKES} hold_ms={HOLD_MS}"
    );
    match &warden {
        Ok((bin, _)) => println!(
            "warden: {}",
            bin.file_name().unwrap_or_default().to_string_lossy()
        ),
        Err(reason) => println!("warden: not available: {reason}"),
    }
    println!();

    let mut trials = Vec::with_capacity(TRIALS);
    for i in 0..TRIALS {
        let t = run_trial(&tls, &client_cfg, idle_secs, &warden)?;
        print_trial(i, &t, idle_secs);
        if t.wakeups_after_refusals != 0 {
            return Err(format!(
                "a refused request called the scale-from-zero hook ({} calls)",
                t.wakeups_after_refusals
            ));
        }
        if t.control_status != 503 || t.wakeups_after_control != 1 {
            return Err(format!(
                "control: authorized request got {} with {} hook call(s), expected 503 and 1",
                t.control_status, t.wakeups_after_control
            ));
        }
        trials.push(t);
    }
    print_summary(&trials);
    Ok(())
}
