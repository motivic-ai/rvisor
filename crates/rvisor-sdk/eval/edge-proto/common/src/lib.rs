//! Shared workload state, exact TCP wire-byte counting proxy, ephemeral TLS cert
//! generation, and latency/CPU statistics used identically across all three arms
//! (`baseline-http-json`, `cand-grpc`, `cand-rvisor-rpc`).

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Bearer token checked by all three servers on authenticated RPCs.
pub const EVAL_AUTH_TOKEN: &str = "rvisor-eval-secret-token";
/// Default hard maximum message size (1 MiB) enforced by all candidates.
pub const DEFAULT_MAX_MSG_BYTES: usize = 1024 * 1024;
/// Number of pre-seeded sandboxes so `Get` and `List(1/10/100)` work deterministically.
pub const PRESEEDED_SANDBOXES: u64 = 100;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackendSandbox {
    pub job_shard: u16,
    pub job_seq: u64,
    pub state: u8,
    pub tier: u8,
    pub preemption: u8,
    pub worker_id: u64,
    pub attempt: u32,
    pub epoch: u64,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub exit_code: i32,
    pub exit_count: u64,
    pub name: String,
}

/// Deterministic in-memory mock control-plane state shared by all three servers so
/// every arm executes identical business logic per RPC.
pub struct MockBackend {
    inner: Mutex<BackendInner>,
}

struct BackendInner {
    next_seq: u64,
    by_req_id: HashMap<[u8; 16], u64>,
    sandboxes: HashMap<u64, BackendSandbox>,
    ordered_seqs: Vec<u64>,
    cancelled_streams: u64,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBackend {
    pub fn new() -> Self {
        let mut sandboxes = HashMap::with_capacity(256);
        let mut ordered_seqs = Vec::with_capacity(256);
        for seq in 1..=PRESEEDED_SANDBOXES {
            let sb = BackendSandbox {
                job_shard: 0,
                job_seq: seq,
                state: 1, // Running
                tier: if seq % 3 == 0 { 1 } else { 0 },
                preemption: (seq % 3) as u8,
                worker_id: 1 + (seq % 4),
                attempt: 1,
                epoch: 1,
                cpu_millis: 500,
                memory_mib: 256,
                exit_code: 0,
                exit_count: 0,
                name: format!("sandbox-{seq:03}"),
            };
            sandboxes.insert(seq, sb);
            ordered_seqs.push(seq);
        }
        Self {
            inner: Mutex::new(BackendInner {
                next_seq: PRESEEDED_SANDBOXES + 1,
                by_req_id: HashMap::new(),
                sandboxes,
                ordered_seqs,
                cancelled_streams: 0,
            }),
        }
    }

    pub fn verify_auth(token: Option<&str>) -> bool {
        match token {
            Some(t) => t == EVAL_AUTH_TOKEN || t == format!("Bearer {EVAL_AUTH_TOKEN}"),
            None => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &self,
        request_id: [u8; 16],
        tier: u8,
        preemption: u8,
        cpu_millis: u32,
        memory_mib: u32,
        name: String,
    ) -> (BackendSandbox, bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&seq) = g.by_req_id.get(&request_id)
            && let Some(sb) = g.sandboxes.get(&seq)
        {
            return (sb.clone(), true);
        }
        let seq = g.next_seq;
        g.next_seq += 1;
        let sb = BackendSandbox {
            job_shard: 0,
            job_seq: seq,
            state: 1,
            tier,
            preemption,
            worker_id: 1,
            attempt: 1,
            epoch: 1,
            cpu_millis,
            memory_mib,
            exit_code: 0,
            exit_count: 0,
            name,
        };
        // Keep map bounded during high-throughput benchmarks so memory stays O(1).
        if g.by_req_id.len() > 4096 {
            g.by_req_id.clear();
        }
        g.by_req_id.insert(request_id, seq);
        if seq <= PRESEEDED_SANDBOXES + 256 {
            g.sandboxes.insert(seq, sb.clone());
            g.ordered_seqs.push(seq);
        }
        (sb, false)
    }

    pub fn get(&self, job_seq: u64) -> Option<BackendSandbox> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.sandboxes.get(&job_seq).cloned()
    }

    pub fn list(&self, limit: usize) -> Vec<BackendSandbox> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cap = limit.min(g.ordered_seqs.len());
        let mut out = Vec::with_capacity(cap);
        for &seq in g.ordered_seqs.iter().take(cap) {
            if let Some(sb) = g.sandboxes.get(&seq) {
                out.push(sb.clone());
            }
        }
        out
    }

    pub fn terminate(&self, job_seq: u64) -> Option<(u8, i32)> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.sandboxes.contains_key(&job_seq) || job_seq > PRESEEDED_SANDBOXES {
            Some((0, 0)) // Delivered, exit_code=0
        } else {
            None
        }
    }

    pub fn record_cancellation(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.cancelled_streams += 1;
    }

    pub fn cancelled_count(&self) -> u64 {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.cancelled_streams
    }
}

/// Transparent loopback TCP proxy counting exact bytes on the wire in both directions.
pub struct WireByteProxy {
    listen_addr: SocketAddr,
    c2s: Arc<AtomicU64>,
    s2c: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WireByteProxy {
    pub fn start(upstream: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let listen_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let c2s = Arc::new(AtomicU64::new(0));
        let s2c = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let c2s_c = Arc::clone(&c2s);
        let s2c_c = Arc::clone(&s2c);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let _ = client.set_nonblocking(false);
                        let _ = client.set_nodelay(true);
                        let Ok(server) = TcpStream::connect(upstream) else {
                            continue;
                        };
                        let _ = server.set_nodelay(true);
                        let Ok(mut c_rd) = client.try_clone() else {
                            continue;
                        };
                        let Ok(mut s_wr) = server.try_clone() else {
                            continue;
                        };
                        let mut s_rd = server;
                        let mut c_wr = client;
                        let c2s_t = Arc::clone(&c2s_c);
                        let s2c_t = Arc::clone(&s2c_c);
                        let h1 = thread::spawn(move || {
                            let mut buf = [0u8; 16384];
                            while let Ok(n) = c_rd.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                c2s_t.fetch_add(n as u64, Ordering::Relaxed);
                                if s_wr.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                            let _ = s_wr.shutdown(Shutdown::Write);
                        });
                        let h2 = thread::spawn(move || {
                            let mut buf = [0u8; 16384];
                            while let Ok(n) = s_rd.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                s2c_t.fetch_add(n as u64, Ordering::Relaxed);
                                if c_wr.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                            let _ = c_wr.shutdown(Shutdown::Write);
                        });
                        conns.push(h1);
                        conns.push(h2);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for h in conns {
                let _ = h.join();
            }
        });

        Ok(Self {
            listen_addr,
            c2s,
            s2c,
            stop,
            handle: Some(handle),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn reset(&self) {
        self.c2s.store(0, Ordering::SeqCst);
        self.s2c.store(0, Ordering::SeqCst);
    }

    pub fn counts(&self) -> (u64, u64) {
        (
            self.c2s.load(Ordering::SeqCst),
            self.s2c.load(Ordering::SeqCst),
        )
    }
}

impl Drop for WireByteProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Unique temporary directory cleaned automatically on drop.
pub struct TempDirGuard(PathBuf);

impl TempDirGuard {
    pub fn new(prefix: &str) -> io::Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Ephemeral localhost CA + leaf ECDSA P-256 certificate/key generated via `openssl`
/// into a fresh temp dir (never committed to git). Using a distinct CA and leaf cert
/// (`CA:FALSE` on leaf) satisfies strict `rustls-webpki`, `tonic`, `grpcio`, and Python `ssl`.
pub struct TestTlsCerts {
    pub ca_pem: Vec<u8>,
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
    pub ca_path: PathBuf,
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    _dir: TempDirGuard,
}

impl TestTlsCerts {
    pub fn generate() -> Result<Self, String> {
        let dir = TempDirGuard::new("rvisor-edge-tls")
            .map_err(|e| format!("create tls temp dir: {e}"))?;
        let ca_key = dir.path().join("ca-key.pem");
        let ca_path = dir.path().join("ca.pem");
        let key_path = dir.path().join("key.pem");
        let csr_path = dir.path().join("server.csr");
        let cert_path = dir.path().join("cert.pem");
        let ext_path = dir.path().join("leaf.ext");

        fs::write(
            &ext_path,
            "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
        )
        .map_err(|e| format!("write leaf.ext: {e}"))?;

        let run_ssl = |args: &[&str]| -> Result<(), String> {
            let out = Command::new("openssl")
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| format!("run openssl: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "openssl {:?} failed: {}",
                    args.first(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok(())
        };

        // 1. Ephemeral CA
        run_ssl(&[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-keyout",
            ca_key.to_str().unwrap(),
            "-out",
            ca_path.to_str().unwrap(),
            "-days",
            "1",
            "-nodes",
            "-subj",
            "/CN=rvisor-eval-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ])?;

        // 2. Leaf key + CSR
        run_ssl(&[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-keyout",
            key_path.to_str().unwrap(),
            "-out",
            csr_path.to_str().unwrap(),
            "-nodes",
            "-subj",
            "/CN=localhost",
        ])?;

        // 3. Sign leaf cert with CA
        run_ssl(&[
            "x509",
            "-req",
            "-in",
            csr_path.to_str().unwrap(),
            "-CA",
            ca_path.to_str().unwrap(),
            "-CAkey",
            ca_key.to_str().unwrap(),
            "-CAcreateserial",
            "-out",
            cert_path.to_str().unwrap(),
            "-days",
            "1",
            "-extfile",
            ext_path.to_str().unwrap(),
        ])?;

        let ca_pem = fs::read(&ca_path).map_err(|e| format!("read ca.pem: {e}"))?;
        let cert_pem = fs::read(&cert_path).map_err(|e| format!("read cert.pem: {e}"))?;
        let key_pem = fs::read(&key_path).map_err(|e| format!("read key.pem: {e}"))?;
        Ok(Self {
            ca_pem,
            cert_pem,
            key_pem,
            ca_path,
            cert_path,
            key_path,
            _dir: dir,
        })
    }
}

/// Read cumulative CPU time (nanoseconds) for the current process across all threads
/// via `clock_gettime(CLOCK_PROCESS_CPUTIME_ID)`.
pub fn process_cpu_ns() -> u64 {
    #[cfg(unix)]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid aligned pointer to a `libc::timespec`.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
        if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
            (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64)
        } else {
            0
        }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Computed latency, throughput, and CPU summary for one benchmark arm.
#[derive(Clone, Debug)]
pub struct BenchSummary {
    pub calls: usize,
    pub wall_sec: f64,
    pub calls_per_sec: f64,
    pub p50_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
    pub cpu_us_per_call: f64,
}

impl BenchSummary {
    pub fn from_samples(mut latencies_ns: Vec<u64>, wall: Duration, cpu_ns_delta: u64) -> Self {
        latencies_ns.sort_unstable();
        let calls = latencies_ns.len();
        let wall_sec = wall.as_secs_f64().max(1e-9);
        let pct = |p: f64| -> f64 {
            if latencies_ns.is_empty() {
                return 0.0;
            }
            let idx = ((p / 100.0) * (latencies_ns.len() - 1) as f64).round() as usize;
            latencies_ns[idx.min(latencies_ns.len() - 1)] as f64 / 1_000.0
        };
        Self {
            calls,
            wall_sec,
            calls_per_sec: calls as f64 / wall_sec,
            p50_us: pct(50.0),
            p95_us: pct(95.0),
            p99_us: pct(99.0),
            max_us: latencies_ns.last().copied().unwrap_or(0) as f64 / 1_000.0,
            cpu_us_per_call: if calls > 0 {
                (cpu_ns_delta as f64 / 1_000.0) / calls as f64
            } else {
                0.0
            },
        }
    }
}

/// Fixed-rate pacer so we measure latency & CPU at a controlled arrival rate
/// without coordinated-omission bias.
pub struct FixedRatePacer {
    start: Instant,
    interval: Duration,
    idx: u64,
}

impl FixedRatePacer {
    pub fn new(rate_per_sec: u64) -> Self {
        let interval = Duration::from_secs_f64(1.0 / (rate_per_sec.max(1) as f64));
        Self {
            start: Instant::now(),
            interval,
            idx: 0,
        }
    }

    pub fn next_scheduled(&mut self) -> Instant {
        let target = self.start + self.interval.saturating_mul(self.idx as u32);
        self.idx += 1;
        while Instant::now() < target {
            let rem = target.saturating_duration_since(Instant::now());
            if rem > Duration::from_micros(40) {
                thread::sleep(rem - Duration::from_micros(20));
            } else {
                thread::yield_now();
            }
        }
        target
    }
}
