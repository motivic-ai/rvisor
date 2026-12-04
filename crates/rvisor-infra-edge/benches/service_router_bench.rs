#![forbid(unsafe_code)]

//! Committed Production Benchmark for `ServiceRouter` (`crates/rvisor-infra-edge/src/service_router.rs`).
//!
//! Single command (3 back-to-back trials, `--release`, 1 worker thread):
//!   `cargo bench -p rvisor-infra-edge --bench service_router_bench`
//!
//! Measures back-to-back on the same machine in the same process over real TCP + real TLS 1.3
//! (`ring`) + real HTTP/2:
//! 1. Direct TLS 1.3 + HTTP/2 baseline (8 replicas)
//! 2. Production `ServiceRouter` (`worker_threads = 1`, TLS 1.3 `ring` + HTTP/2, `LeastInFlight`):
//!    - Warm H2 p50 / p99 and added warm p50 vs Direct
//!    - New TLS 1.3 + H2 connections/sec per core (16 concurrent clients)
//!    - Multiplexed HTTP/2 requests/sec per core (16 H2 conns x 16 streams = 256 in-flight)
//!    - 8-replica heterogeneous load skew (`1 H2 conn` & `8 skewed conns`, 85.7% 0.2 ms + 14.3%
//!      5.0 ms, 4 slots/replica, 32 in-flight): Pass-through (`ProxyTierServer`) vs `ServiceRouter`
//!    - `50 ms` scale-from-zero per-request hold p50 / p99 TTFB
//! 3. Same-run `HAProxy 2.8` (`haproxy:2.8-alpine`, `nbthread 1`) comparator when Docker is
//!    runnable on this host (skipped cleanly with explicit reason otherwise).
//!
//! Remote TLS 1.3 Signer comparison mode (local in-process key vs `TlsKeySource::RemoteSigner`
//! backed by `AsyncRemoteSignerPool` -> real `rvisor-infra-api` `POST /v1/internal/ingress/sign`):
//!   `cargo bench -p rvisor-infra-edge --bench service_router_bench -- remote-signer`
//!   (or `RVISOR_BENCH_MODE=remote-signer` / `RVISOR_BENCH_REMOTE_SIGNER=1`).
//!
//! External 2-host real-NIC mode:
//!   `RVISOR_BENCH_API_ADDR=10.0.1.20:8080 RVISOR_BENCH_API_TOKEN=<token> \
//!    cargo bench -p rvisor-infra-edge --bench service_router_bench -- remote-signer`
//!   Optional env vars: `RVISOR_BENCH_HOSTNAME`, `RVISOR_BENCH_TENANT_ID`, `RVISOR_BENCH_CERT_ID`,
//!   `RVISOR_BENCH_SIGNER_WORKERS`, `RVISOR_BENCH_TRIALS`, `RVISOR_BENCH_CLIENT_CONCURRENCY`,
//!   `RVISOR_BENCH_CONNS_PER_TRIAL`, `RVISOR_BENCH_ROUTER_THREADS`, `RVISOR_BENCH_CERT_PEM`,
//!   `RVISOR_BENCH_CA_CERT_PEM`, `RVISOR_BENCH_TLS_VERIFY_INSECURE`, `RVISOR_INFRA_API_BIN`.

use std::convert::Infallible;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::net::{
    SocketAddr, TcpListener as StdTcpListener, TcpStream as StdTcpStream, ToSocketAddrs,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderName, HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http2 as h2_client;
use hyper::server::conn::http2 as h2_server;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::client::ClientConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use rvisor_infra_edge::api_client::{
    ApiClientConfig, AsyncRemoteSignerConfig, AsyncRemoteSignerPool, HttpCertFetchClient,
    HttpRemoteSignBackend, RemoteSignBackend, base64_decode, base64_encode,
};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, DomainConfig, ExposureMode, InMemoryIngressDirectory, NoopReplicaWakeup,
    ProxyTierConfig, ProxyTierServer, ReplicaWakeup, ScaleFromZeroConfig, ScaleFromZeroCoordinator,
    ServicePool, ServiceSpec, WakeDemand, WakeupError,
};
use rvisor_infra_edge::service_router::{
    ServiceRouter, ServiceRouterConfig, ServiceTlsConfig, TlsKeySource,
};
use rvisor_infra_edge::sni_proxy::{PROXY_V2_SIGNATURE, ProxyV2Header};
use rvisor_protocol::JobId;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio_rustls::{TlsAcceptor, TlsConnector};

#[path = "support/tls.rs"]
mod tls;

use tls::{BENCH_SNI_HOST, BenchTlsMaterial};

const REPLICA_CONCURRENCY_SLOTS: usize = 4;
const HAPROXY_IMAGE: &str = "haproxy:2.8-alpine";
const TRIALS: usize = 3;

static HAPROXY_SEQ: AtomicU64 = AtomicU64::new(1);

// ===========================================================================
// Backend Replica Cluster (Direct TLS+H2, PROXY v2+TLS+H2, Cleartext h2c)
// ===========================================================================

#[derive(Copy, Clone, Eq, PartialEq)]
enum ReplicaMode {
    DirectTlsH2,
    ProxyV2TlsH2,
    CleartextH2c,
}

struct ReplicaStats {
    id: usize,
    requests: AtomicU64,
    client_ip_verified: AtomicU64,
}

impl ReplicaStats {
    fn new(id: usize) -> Self {
        Self {
            id,
            requests: AtomicU64::new(0),
            client_ip_verified: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.requests.store(0, Ordering::Relaxed);
        self.client_ip_verified.store(0, Ordering::Relaxed);
    }
}

struct ReplicaCluster {
    addrs: Vec<SocketAddr>,
    stats: Vec<Arc<ReplicaStats>>,
    shutdown_tx: watch::Sender<bool>,
}

impl ReplicaCluster {
    async fn spawn(count: usize, mode: ReplicaMode, tls: &BenchTlsMaterial) -> io::Result<Self> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let acceptor = match mode {
            ReplicaMode::DirectTlsH2 | ReplicaMode::ProxyV2TlsH2 => {
                Some(TlsAcceptor::from(tls.server_config_h2()))
            }
            ReplicaMode::CleartextH2c => None,
        };

        let mut addrs = Vec::with_capacity(count);
        let mut stats = Vec::with_capacity(count);

        for id in 0..count {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let st = Arc::new(ReplicaStats::new(id));
            let sem = Arc::new(Semaphore::new(REPLICA_CONCURRENCY_SLOTS));
            let rx = shutdown_rx.clone();
            let acc_bg = acceptor.clone();
            let st_bg = Arc::clone(&st);

            tokio::spawn(async move {
                loop {
                    let accepted =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    if *rx.borrow() {
                        break;
                    }
                    let Ok(Ok((mut stream, peer_addr))) = accepted else {
                        continue;
                    };
                    let _ = stream.set_nodelay(true);
                    let st_c = Arc::clone(&st_bg);
                    let sem_c = Arc::clone(&sem);
                    let acc_c = acc_bg.clone();
                    tokio::spawn(async move {
                        match mode {
                            ReplicaMode::DirectTlsH2 => {
                                let Some(acc) = acc_c else { return };
                                let Ok(tls_s) = acc.accept(stream).await else {
                                    return;
                                };
                                serve_h2_backend(
                                    TokioIo::new(tls_s),
                                    peer_addr.ip().to_string(),
                                    false,
                                    st_c,
                                    sem_c,
                                )
                                .await;
                            }
                            ReplicaMode::ProxyV2TlsH2 => {
                                let Ok(hdr) = read_proxy_v2_header(&mut stream).await else {
                                    return;
                                };
                                let client_ip = hdr.src_addr.unwrap_or(peer_addr).ip().to_string();
                                let Some(acc) = acc_c else { return };
                                let Ok(tls_s) = acc.accept(stream).await else {
                                    return;
                                };
                                serve_h2_backend(
                                    TokioIo::new(tls_s),
                                    client_ip,
                                    false,
                                    st_c,
                                    sem_c,
                                )
                                .await;
                            }
                            ReplicaMode::CleartextH2c => {
                                serve_h2_backend(
                                    TokioIo::new(stream),
                                    peer_addr.ip().to_string(),
                                    true,
                                    st_c,
                                    sem_c,
                                )
                                .await;
                            }
                        }
                    });
                }
            });

            addrs.push(addr);
            stats.push(st);
        }

        Ok(Self {
            addrs,
            stats,
            shutdown_tx,
        })
    }

    fn reset_stats(&self) {
        for s in &self.stats {
            s.reset();
        }
    }

    fn request_counts(&self) -> Vec<u64> {
        self.stats
            .iter()
            .map(|s| s.requests.load(Ordering::Relaxed))
            .collect()
    }
}

impl Drop for ReplicaCluster {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn read_proxy_v2_header(stream: &mut TcpStream) -> io::Result<ProxyV2Header> {
    let mut fixed = [0u8; 16];
    stream.read_exact(&mut fixed).await?;
    if fixed[0..12] != PROXY_V2_SIGNATURE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad proxy v2"));
    }
    let payload_len = u16::from_be_bytes([fixed[14], fixed[15]]) as usize;
    let mut full = Vec::with_capacity(16 + payload_len);
    full.extend_from_slice(&fixed);
    if payload_len > 0 {
        let mut payload = vec![0u8; payload_len];
        stream.read_exact(&mut payload).await?;
        full.extend_from_slice(&payload);
    }
    ProxyV2Header::decode(&full)
        .map(|(h, _)| h)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "decode proxy v2"))
}

async fn serve_h2_backend<I>(
    io: TokioIo<I>,
    conn_ip: String,
    check_xff: bool,
    stats: Arc<ReplicaStats>,
    sem: Arc<Semaphore>,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut builder = h2_server::Builder::new(TokioExecutor::new());
    builder
        .max_concurrent_streams(1024)
        .initial_connection_window_size(4 * 1024 * 1024)
        .initial_stream_window_size(1024 * 1024);

    let svc = service_fn(move |req: Request<Incoming>| {
        let stats = Arc::clone(&stats);
        let sem = Arc::clone(&sem);
        let conn_ip = conn_ip.clone();
        async move {
            let work_us = req
                .headers()
                .get("x-work-us")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);

            let observed_ip = if check_xff {
                req.headers()
                    .get("x-forwarded-for")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.split(',').next().unwrap_or("").trim().to_owned())
                    .filter(|s| !s.is_empty())
            } else {
                Some(conn_ip)
            };

            stats.requests.fetch_add(1, Ordering::Relaxed);
            if observed_ip.is_some() {
                stats.client_ip_verified.fetch_add(1, Ordering::Relaxed);
            }

            if work_us > 0 {
                let _permit = sem.acquire().await.expect("sem");
                tokio::time::sleep(Duration::from_micros(work_us)).await;
            }

            let mut resp = Response::new(Full::new(Bytes::from_static(b"ok")));
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut().insert(
                HeaderName::from_static("x-replica-id"),
                HeaderValue::from(stats.id as u64),
            );
            if let Some(ip) = observed_ip
                && let Ok(hv) = HeaderValue::from_str(&ip)
            {
                resp.headers_mut()
                    .insert(HeaderName::from_static("x-client-ip"), hv);
            }
            Ok::<_, Infallible>(resp)
        }
    });

    let _ = builder.serve_connection(io, svc).await;
}

// ===========================================================================
// Optional HAProxy 2.8 Yardstick Comparator (`haproxy:2.8-alpine`, `nbthread 1`)
// ===========================================================================

fn probe_haproxy_version() -> Result<String, String> {
    let out = Command::new("docker")
        .args(["run", "--rm", HAPROXY_IMAGE, "haproxy", "-v"])
        .output()
        .map_err(|e| format!("failed to execute docker: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "docker haproxy probe failed (exit {:?}): {}",
            out.status.code(),
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(stdout
        .lines()
        .next()
        .unwrap_or("HAProxy 2.8")
        .trim()
        .to_owned())
}

struct HaproxyInstance {
    listen_addr: SocketAddr,
    container_name: String,
    temp_dir: PathBuf,
    child: Option<Child>,
}

impl HaproxyInstance {
    fn start_l7_h2(backends: &[SocketAddr], tls: &BenchTlsMaterial) -> Result<Self, String> {
        let seq = HAPROXY_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let container_name = format!("rvisor-svc-router-bench-haproxy-{pid}-{seq}");
        let temp_dir =
            std::env::temp_dir().join(format!("rvisor-svc-router-bench-haproxy-{pid}-{seq}"));
        fs::create_dir_all(&temp_dir).map_err(|e| format!("create temp dir: {e}"))?;
        let _ = fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o755));

        let l = StdTcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("allocate ephemeral port: {e}"))?;
        let listen_addr = l.local_addr().map_err(|e| format!("local_addr: {e}"))?;
        drop(l);

        let cert_path = temp_dir.join("cert.pem");
        fs::write(&cert_path, &tls.combined_pem).map_err(|e| format!("write cert.pem: {e}"))?;
        let _ = fs::set_permissions(&cert_path, fs::Permissions::from_mode(0o644));

        let mut cfg = format!(
            "global\n  nbthread 1\n  maxconn 16384\n\
             ssl-default-bind-options ssl-min-ver TLSv1.3 no-tls-tickets\n\
             defaults\n  mode http\n  timeout connect 5s\n  timeout client 60s\n  timeout server 60s\n  timeout http-keep-alive 60s\n\
             frontend ft_h2\n  bind {listen_addr} ssl crt /usr/local/etc/haproxy/cert.pem alpn h2,http/1.1\n  \
             option forwardfor\n  \
             http-request set-header Forwarded \"for=%[src]\"\n  \
             default_backend bk_h2\n\
             backend bk_h2\n  mode http\n  balance leastconn\n  http-reuse always\n"
        );
        for (i, addr) in backends.iter().enumerate() {
            let _ = writeln!(cfg, "  server r{i} {addr} proto h2 maxconn 256");
        }
        let cfg_path = temp_dir.join("haproxy.cfg");
        fs::write(&cfg_path, &cfg).map_err(|e| format!("write haproxy.cfg: {e}"))?;
        let _ = fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o644));

        let mount = format!("{}:/usr/local/etc/haproxy:ro", temp_dir.display());
        let child = Command::new("docker")
            .args([
                "run",
                "--rm",
                "--name",
                &container_name,
                "--network",
                "host",
                "-v",
                &mount,
                HAPROXY_IMAGE,
                "haproxy",
                "-f",
                "/usr/local/etc/haproxy/haproxy.cfg",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn docker haproxy: {e}"))?;

        let mut inst = Self {
            listen_addr,
            container_name,
            temp_dir,
            child: Some(child),
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(ref mut ch) = inst.child
                && let Ok(Some(status)) = ch.try_wait()
            {
                let mut err_msg = String::new();
                if let Some(mut se) = ch.stderr.take() {
                    let _ = io::Read::read_to_string(&mut se, &mut err_msg);
                }
                return Err(format!(
                    "haproxy exited prematurely ({status}): {}",
                    err_msg.trim()
                ));
            }
            if StdTcpStream::connect_timeout(&listen_addr, Duration::from_millis(50)).is_ok() {
                thread::sleep(Duration::from_millis(30));
                return Ok(inst);
            }
            thread::sleep(Duration::from_millis(25));
        }

        Err(format!("timed out waiting for haproxy on {listen_addr}"))
    }

    fn addr(&self) -> SocketAddr {
        self.listen_addr
    }
}

impl Drop for HaproxyInstance {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.container_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(mut ch) = self.child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

// ===========================================================================
// Benchmark Primitives (Warm H2, New Conns/s, Mux Reqs/s, Skew, Scale-From-Zero)
// ===========================================================================

#[derive(Clone, Copy, Debug)]
struct LatencyStats {
    p50_us: f64,
    p99_us: f64,
}

fn summarize_us(samples: &mut [f64]) -> LatencyStats {
    if samples.is_empty() {
        return LatencyStats {
            p50_us: 0.0,
            p99_us: 0.0,
        };
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let p99_idx = ((n as f64) * 0.99).ceil() as usize;
    LatencyStats {
        p50_us: samples[n / 2],
        p99_us: samples[p99_idx.saturating_sub(1).min(n - 1)],
    }
}

async fn connect_h2_tls(
    addr: SocketAddr,
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
) -> io::Result<(
    h2_client::SendRequest<Full<Bytes>>,
    tokio::task::JoinHandle<()>,
)> {
    let tcp = TcpStream::connect(addr).await?;
    let _ = tcp.set_nodelay(true);
    let connector = TlsConnector::from(client_cfg);
    let tls_stream = connector
        .connect(tls.server_name.clone(), tcp)
        .await
        .map_err(|e| io::Error::other(format!("tls connect {addr}: {e}")))?;

    let mut builder = h2_client::Builder::new(TokioExecutor::new());
    builder
        .initial_connection_window_size(4 * 1024 * 1024)
        .initial_stream_window_size(1024 * 1024);

    let (sender, conn) = builder
        .handshake(TokioIo::new(tls_stream))
        .await
        .map_err(|e| io::Error::other(format!("h2 handshake {addr}: {e}")))?;
    let handle = tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok((sender, handle))
}

async fn send_one_h2(
    sender: &mut h2_client::SendRequest<Full<Bytes>>,
    work_us: u64,
) -> io::Result<u16> {
    sender
        .ready()
        .await
        .map_err(|e| io::Error::other(format!("h2 ready: {e}")))?;
    let mut rb = Request::builder().uri(format!("https://{BENCH_SNI_HOST}/infer"));
    if work_us > 0 {
        rb = rb.header("x-work-us", work_us.to_string());
    }
    let req = rb
        .body(Full::new(Bytes::new()))
        .map_err(|e| io::Error::other(format!("build req: {e}")))?;
    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| io::Error::other(format!("h2 send: {e}")))?;
    let status = resp.status().as_u16();
    let _ = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| io::Error::other(format!("h2 body: {e}")))?;
    Ok(status)
}

async fn bench_warm_latency(
    addr: SocketAddr,
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
    warmup: usize,
    iters: usize,
) -> io::Result<LatencyStats> {
    let (mut sender, handle) = connect_h2_tls(addr, tls, client_cfg).await?;
    for _ in 0..warmup {
        assert_eq!(send_one_h2(&mut sender, 0).await?, 200);
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        assert_eq!(send_one_h2(&mut sender, 0).await?, 200);
        samples.push(t0.elapsed().as_nanos() as f64 / 1_000.0);
    }
    drop(sender);
    handle.abort();
    Ok(summarize_us(&mut samples))
}

async fn bench_conns_per_sec(
    addr: SocketAddr,
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
    concurrency: usize,
    duration: Duration,
) -> io::Result<(f64, LatencyStats)> {
    for _ in 0..8 {
        let (mut s, h) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        let _ = send_one_h2(&mut s, 0).await?;
        drop(s);
        h.abort();
    }
    let deadline = Instant::now() + duration;
    let start = Instant::now();
    let mut tasks = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let tls_c = tls.clone();
        let cfg_c = Arc::clone(&client_cfg);
        tasks.push(tokio::spawn(async move {
            let mut lats = Vec::with_capacity(512);
            while Instant::now() < deadline {
                let t0 = Instant::now();
                let Ok((mut s, h)) = connect_h2_tls(addr, &tls_c, Arc::clone(&cfg_c)).await else {
                    break;
                };
                if let Ok(200) = send_one_h2(&mut s, 0).await {
                    lats.push(t0.elapsed().as_nanos() as f64 / 1_000.0);
                }
                drop(s);
                h.abort();
            }
            lats
        }));
    }
    let mut all = Vec::new();
    for t in tasks {
        if let Ok(mut v) = t.await {
            all.append(&mut v);
        }
    }
    let cps = (all.len() as f64) / start.elapsed().as_secs_f64().max(1e-6);
    Ok((cps, summarize_us(&mut all)))
}

async fn bench_reqs_per_sec(
    addr: SocketAddr,
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
    num_conns: usize,
    streams_per_conn: usize,
    duration: Duration,
) -> io::Result<(f64, LatencyStats)> {
    let mut senders = Vec::with_capacity(num_conns);
    let mut handles = Vec::with_capacity(num_conns);
    for _ in 0..num_conns {
        let (mut s, h) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        assert_eq!(send_one_h2(&mut s, 0).await?, 200);
        senders.push(s);
        handles.push(h);
    }

    let deadline = Instant::now() + duration;
    let start = Instant::now();
    let mut tasks = Vec::with_capacity(num_conns * streams_per_conn);
    for s in &senders {
        for _ in 0..streams_per_conn {
            let mut sender = s.clone();
            tasks.push(tokio::spawn(async move {
                let mut lats = Vec::with_capacity(2048);
                while Instant::now() < deadline {
                    let t0 = Instant::now();
                    match send_one_h2(&mut sender, 0).await {
                        Ok(200) => lats.push(t0.elapsed().as_nanos() as f64 / 1_000.0),
                        _ => break,
                    }
                }
                lats
            }));
        }
    }
    let mut all = Vec::new();
    for t in tasks {
        if let Ok(mut v) = t.await {
            all.append(&mut v);
        }
    }
    let rps = (all.len() as f64) / start.elapsed().as_secs_f64().max(1e-6);
    drop(senders);
    for h in handles {
        h.abort();
    }
    Ok((rps, summarize_us(&mut all)))
}

#[derive(Clone, Debug)]
struct SkewResult {
    max_over_mean: f64,
    idle_replicas: usize,
    p50_ms: f64,
    p99_ms: f64,
    counts: Vec<u64>,
}

async fn bench_skew(
    addr: SocketAddr,
    cluster: &ReplicaCluster,
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
    num_conns: usize,
    skewed: bool,
    total_requests: usize,
) -> io::Result<SkewResult> {
    cluster.reset_stats();
    let mut senders = Vec::with_capacity(num_conns);
    let mut handles = Vec::with_capacity(num_conns);
    for _ in 0..num_conns {
        let (s, h) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        senders.push(s);
        handles.push(h);
    }

    let mut schedule = Vec::with_capacity(total_requests);
    if skewed && num_conns == 8 {
        let weights: [i64; 8] = [35, 25, 7, 7, 7, 7, 6, 6];
        let total_w: i64 = weights.iter().sum();
        let mut current = [0i64; 8];
        for _ in 0..total_requests {
            let mut best = 0usize;
            for i in 0..8 {
                current[i] += weights[i];
                if current[i] > current[best] {
                    best = i;
                }
            }
            current[best] -= total_w;
            schedule.push(best);
        }
    } else {
        for i in 0..total_requests {
            schedule.push(i % num_conns);
        }
    }

    let sem = Arc::new(Semaphore::new(32));
    let seq = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::with_capacity(total_requests);
    for c_idx in schedule {
        let permit = sem.clone().acquire_owned().await.unwrap();
        let mut sender = senders[c_idx].clone();
        let i = seq.fetch_add(1, Ordering::Relaxed);
        let work_us = if i.is_multiple_of(7) { 5_000 } else { 200 };
        tasks.push(tokio::spawn(async move {
            let _p = permit;
            let t0 = Instant::now();
            match send_one_h2(&mut sender, work_us).await {
                Ok(200) => Some(t0.elapsed().as_secs_f64() * 1_000.0),
                _ => None,
            }
        }));
    }

    let mut lats_ms = Vec::with_capacity(total_requests);
    for t in tasks {
        if let Ok(Some(ms)) = t.await {
            lats_ms.push(ms);
        }
    }
    drop(senders);
    for h in handles {
        h.abort();
    }

    let counts = cluster.request_counts();
    let sum: u64 = counts.iter().sum();
    let mean = (sum as f64) / (counts.len().max(1) as f64);
    let max_c = counts.iter().copied().max().unwrap_or(0);
    let idle = counts.iter().filter(|&&c| c == 0).count();
    lats_ms.sort_by(|a, b| a.total_cmp(b));
    let p50_ms = lats_ms.get(lats_ms.len() / 2).copied().unwrap_or(0.0);
    let p99_idx = ((lats_ms.len() as f64) * 0.99).ceil() as usize;
    let p99_ms = lats_ms
        .get(
            p99_idx
                .saturating_sub(1)
                .min(lats_ms.len().saturating_sub(1)),
        )
        .copied()
        .unwrap_or(0.0);

    Ok(SkewResult {
        max_over_mean: if mean > 0.0 {
            (max_c as f64) / mean
        } else {
            0.0
        },
        idle_replicas: idle,
        p50_ms,
        p99_ms,
        counts,
    })
}

struct BenchDelayedWakeup {
    cold_start: Duration,
    pool: Arc<ServicePool>,
    replica_id: JobId,
    replica_addr: SocketAddr,
    coord: Mutex<Option<Arc<ScaleFromZeroCoordinator>>>,
}

impl ReplicaWakeup for BenchDelayedWakeup {
    fn ensure_replica(&self, service_id: &str, _demand: WakeDemand) -> Result<(), WakeupError> {
        thread::sleep(self.cold_start);
        self.pool.add_replica(self.replica_id, self.replica_addr);
        if let Some(c) = self.coord.lock().unwrap().as_ref() {
            c.notify_replica_ready(service_id);
        }
        Ok(())
    }
}

async fn bench_scale_from_zero_50ms(
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
    backend_addr: SocketAddr,
    samples: usize,
) -> io::Result<(f64, f64)> {
    let mut ttfbs_ms = Vec::with_capacity(samples);
    for s_idx in 0..samples {
        let pool = Arc::new(ServicePool::new(
            format!("bench-s0-{s_idx}"),
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(BenchDelayedWakeup {
            cold_start: Duration::from_millis(50),
            pool: Arc::clone(&pool),
            replica_id: JobId::new(1, 1),
            replica_addr: backend_addr,
            coord: Mutex::new(None),
        });
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(2),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: format!("bench-s0-{s_idx}"),
                tenant_id: 1,
                worker_threads: 1,
                tls: Some(
                    ServiceTlsConfig::local_der(
                        vec![tls.leaf_cert_der.clone()],
                        tls.key_pkcs8_der.clone(),
                    )
                    .with_service_domain("apps.rvisor.test"),
                ),
                upstream_h2_prior_knowledge: true,
                scale_from_zero: Some((coord, wakeup as Arc<dyn ReplicaWakeup>)),
                ..ServiceRouterConfig::default()
            },
            pool,
        )?;

        let t0 = Instant::now();
        let (mut sender, h) =
            connect_h2_tls(router.local_addr(), tls, Arc::clone(&client_cfg)).await?;
        assert_eq!(send_one_h2(&mut sender, 0).await?, 200);
        ttfbs_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);

        drop(sender);
        h.abort();
        let _ = router
            .drain_and_shutdown_async(Duration::from_millis(200))
            .await;
    }

    ttfbs_ms.sort_by(|a, b| a.total_cmp(b));
    let p50 = ttfbs_ms[ttfbs_ms.len() / 2];
    let p99_idx = ((ttfbs_ms.len() as f64) * 0.99).ceil() as usize;
    let p99 = ttfbs_ms[p99_idx.saturating_sub(1).min(ttfbs_ms.len() - 1)];
    Ok((p50, p99))
}

#[derive(Clone)]
struct TrialMetrics {
    direct_warm: LatencyStats,
    router_warm: LatencyStats,
    haproxy_warm: Option<LatencyStats>,
    direct_cps: f64,
    router_cps: f64,
    haproxy_cps: Option<f64>,
    direct_rps: f64,
    router_rps: f64,
    haproxy_rps: Option<f64>,
    skew_1c_passthrough: SkewResult,
    skew_1c_router: SkewResult,
    skew_1c_haproxy: Option<SkewResult>,
    skew_8s_passthrough: SkewResult,
    skew_8s_router: SkewResult,
    skew_8s_haproxy: Option<SkewResult>,
    s0_50ms_p50: f64,
    s0_50ms_p99: f64,
}

fn med_min_max(vals: &[f64]) -> (f64, f64, f64) {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    (s[s.len() / 2], s[0], s[s.len() - 1])
}

async fn run_one_trial(
    trial: usize,
    tls: &BenchTlsMaterial,
    client_cfg: &Arc<ClientConfig>,
    haproxy_enabled: bool,
) -> Result<TrialMetrics, Box<dyn std::error::Error>> {
    println!("=== TRIAL {trial}/{TRIALS} ===");

    let direct_cluster = ReplicaCluster::spawn(8, ReplicaMode::DirectTlsH2, tls).await?;
    let passthrough_cluster = ReplicaCluster::spawn(8, ReplicaMode::ProxyV2TlsH2, tls).await?;
    let h2c_cluster = ReplicaCluster::spawn(8, ReplicaMode::CleartextH2c, tls).await?;

    // Production ServiceRouter (worker_threads = 1, TLS 1.3 ring + H2, LeastInFlight) -> 8 h2c replicas.
    let router_pool = Arc::new(ServicePool::new(
        "bench-svc-router".into(),
        1,
        BalancingPolicy::LeastInFlight,
        false,
    ));
    for (i, addr) in h2c_cluster.addrs.iter().enumerate() {
        router_pool.add_replica(JobId::new(1, (i as u64) + 1), *addr);
    }
    let mut service_router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "bench-svc-router".into(),
            tenant_id: 1,
            worker_threads: 1,
            tls: Some(
                ServiceTlsConfig::local_der(
                    vec![tls.leaf_cert_der.clone()],
                    tls.key_pkcs8_der.clone(),
                )
                .with_service_domain("apps.rvisor.test"),
            ),
            upstream_h2_prior_knowledge: true,
            ..ServiceRouterConfig::default()
        },
        router_pool,
    )?;

    // Production ProxyTierServer (SNI pass-through -> 8 ProxyV2TlsH2 replicas) for skew comparison.
    let domains = DomainConfig::new("apps.rvisor.test", "api.rvisor.test", "console.rvisor.test")?;
    let dir = Arc::new(InMemoryIngressDirectory::new(domains));
    let edge_pool = dir.register_service(ServiceSpec {
        service_id: "bench-pt".into(),
        tenant_id: 1,
        exposure: ExposureMode::SharedProxy,
        wildcard_hostname: Some(BENCH_SNI_HOST.into()),
        public_ipv6: None,
        policy: BalancingPolicy::LeastInFlight,
        scale_from_zero: false,
    })?;
    for (i, addr) in passthrough_cluster.addrs.iter().enumerate() {
        edge_pool.add_replica(JobId::new(2, (i as u64) + 1), *addr);
    }
    let s0_noop = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig::default(),
        Arc::new(NoopReplicaWakeup),
    ));
    let mut passthrough_proxy = ProxyTierServer::start(ProxyTierConfig::default(), dir, s0_noop)?;

    // Optional same-run HAProxy 2.8 comparator (nbthread 1, TLS 1.3 + H2 -> 8 h2c replicas).
    let haproxy = if haproxy_enabled {
        match HaproxyInstance::start_l7_h2(&h2c_cluster.addrs, tls) {
            Ok(inst) => Some(inst),
            Err(err) => {
                eprintln!("WARN: HAProxy failed to start in trial {trial}: {err}");
                None
            }
        }
    } else {
        None
    };

    // 1. Warm H2 latency (N=2,000)
    let direct_warm = bench_warm_latency(
        direct_cluster.addrs[0],
        tls,
        Arc::clone(client_cfg),
        50,
        2_000,
    )
    .await?;
    let router_warm = bench_warm_latency(
        service_router.local_addr(),
        tls,
        Arc::clone(client_cfg),
        50,
        2_000,
    )
    .await?;
    let haproxy_warm = if let Some(ref hp) = haproxy {
        Some(bench_warm_latency(hp.addr(), tls, Arc::clone(client_cfg), 50, 2_000).await?)
    } else {
        None
    };

    println!(
        "  warm_h2_us: direct=({:.1} p50, {:.1} p99) service_router=({:.1} p50, {:.1} p99, added={:+.1} us){}",
        direct_warm.p50_us,
        direct_warm.p99_us,
        router_warm.p50_us,
        router_warm.p99_us,
        router_warm.p50_us - direct_warm.p50_us,
        haproxy_warm
            .map(|h| format!(
                " haproxy28=({:.1} p50, {:.1} p99, added={:+.1} us)",
                h.p50_us,
                h.p99_us,
                h.p50_us - direct_warm.p50_us
            ))
            .unwrap_or_default()
    );

    // 2. New TLS 1.3 + H2 conns/s/core (16 concurrent clients, 1.0s)
    let (direct_cps, _) = bench_conns_per_sec(
        direct_cluster.addrs[0],
        tls,
        Arc::clone(client_cfg),
        16,
        Duration::from_secs(1),
    )
    .await?;
    let (router_cps, _) = bench_conns_per_sec(
        service_router.local_addr(),
        tls,
        Arc::clone(client_cfg),
        16,
        Duration::from_secs(1),
    )
    .await?;
    let haproxy_cps = if let Some(ref hp) = haproxy {
        Some(
            bench_conns_per_sec(
                hp.addr(),
                tls,
                Arc::clone(client_cfg),
                16,
                Duration::from_secs(1),
            )
            .await?
            .0,
        )
    } else {
        None
    };

    println!(
        "  new_tls13_h2_cps_per_core: direct={:.1} service_router={:.1}{}",
        direct_cps,
        router_cps,
        haproxy_cps
            .map(|c| format!(" haproxy28={c:.1}"))
            .unwrap_or_default()
    );

    // 3. Multiplexed H2 reqs/s/core (16 conns x 16 streams = 256 in-flight, 1.5s)
    let (direct_rps, _) = bench_reqs_per_sec(
        direct_cluster.addrs[0],
        tls,
        Arc::clone(client_cfg),
        16,
        16,
        Duration::from_millis(1_500),
    )
    .await?;
    let (router_rps, _) = bench_reqs_per_sec(
        service_router.local_addr(),
        tls,
        Arc::clone(client_cfg),
        16,
        16,
        Duration::from_millis(1_500),
    )
    .await?;
    let haproxy_rps = if let Some(ref hp) = haproxy {
        Some(
            bench_reqs_per_sec(
                hp.addr(),
                tls,
                Arc::clone(client_cfg),
                16,
                16,
                Duration::from_millis(1_500),
            )
            .await?
            .0,
        )
    } else {
        None
    };

    println!(
        "  mux_h2_rps_per_core: direct={:.1} service_router={:.1}{}",
        direct_rps,
        router_rps,
        haproxy_rps
            .map(|r| format!(" haproxy28={r:.1}"))
            .unwrap_or_default()
    );

    // 4. 8-Replica Heterogeneous Load Skew (85.7% 0.2ms + 14.3% 5.0ms, 4 slots/replica, 32 in-flight, N=1,200)
    let skew_1c_passthrough = bench_skew(
        passthrough_proxy.local_addr(),
        &passthrough_cluster,
        tls,
        Arc::clone(client_cfg),
        1,
        false,
        1_200,
    )
    .await?;
    let skew_1c_router = bench_skew(
        service_router.local_addr(),
        &h2c_cluster,
        tls,
        Arc::clone(client_cfg),
        1,
        false,
        1_200,
    )
    .await?;
    let skew_1c_haproxy = if let Some(ref hp) = haproxy {
        Some(
            bench_skew(
                hp.addr(),
                &h2c_cluster,
                tls,
                Arc::clone(client_cfg),
                1,
                false,
                1_200,
            )
            .await?,
        )
    } else {
        None
    };

    let skew_8s_passthrough = bench_skew(
        passthrough_proxy.local_addr(),
        &passthrough_cluster,
        tls,
        Arc::clone(client_cfg),
        8,
        true,
        1_200,
    )
    .await?;
    let skew_8s_router = bench_skew(
        service_router.local_addr(),
        &h2c_cluster,
        tls,
        Arc::clone(client_cfg),
        8,
        true,
        1_200,
    )
    .await?;
    let skew_8s_haproxy = if let Some(ref hp) = haproxy {
        Some(
            bench_skew(
                hp.addr(),
                &h2c_cluster,
                tls,
                Arc::clone(client_cfg),
                8,
                true,
                1_200,
            )
            .await?,
        )
    } else {
        None
    };

    println!(
        "  skew_1_h2_conn: passthrough=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms, dist={:?}) service_router=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms, dist={:?}){}",
        skew_1c_passthrough.max_over_mean,
        skew_1c_passthrough.idle_replicas,
        skew_1c_passthrough.p50_ms,
        skew_1c_passthrough.p99_ms,
        skew_1c_passthrough.counts,
        skew_1c_router.max_over_mean,
        skew_1c_router.idle_replicas,
        skew_1c_router.p50_ms,
        skew_1c_router.p99_ms,
        skew_1c_router.counts,
        skew_1c_haproxy
            .as_ref()
            .map(|h| format!(
                " haproxy28=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms)",
                h.max_over_mean, h.idle_replicas, h.p50_ms, h.p99_ms
            ))
            .unwrap_or_default()
    );
    println!(
        "  skew_8_skewed_conns: passthrough=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms, dist={:?}) service_router=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms, dist={:?}){}",
        skew_8s_passthrough.max_over_mean,
        skew_8s_passthrough.idle_replicas,
        skew_8s_passthrough.p50_ms,
        skew_8s_passthrough.p99_ms,
        skew_8s_passthrough.counts,
        skew_8s_router.max_over_mean,
        skew_8s_router.idle_replicas,
        skew_8s_router.p50_ms,
        skew_8s_router.p99_ms,
        skew_8s_router.counts,
        skew_8s_haproxy
            .as_ref()
            .map(|h| format!(
                " haproxy28=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms)",
                h.max_over_mean, h.idle_replicas, h.p50_ms, h.p99_ms
            ))
            .unwrap_or_default()
    );

    // 5. 50 ms Scale-From-Zero Hold p50 / p99 TTFB (7 cold-start samples per trial)
    let (s0_50ms_p50, s0_50ms_p99) =
        bench_scale_from_zero_50ms(tls, Arc::clone(client_cfg), h2c_cluster.addrs[0], 7).await?;
    println!(
        "  scale_from_zero_50ms_ttfb_ms: service_router=(p50={:.2}ms, p99={:.2}ms, overhead={:+.2}ms)",
        s0_50ms_p50,
        s0_50ms_p99,
        (s0_50ms_p50 - 50.0).max(0.0)
    );
    println!();

    let _ = passthrough_proxy.begin_node_drain(Duration::from_millis(300));
    let _ = service_router
        .drain_and_shutdown_async(Duration::from_millis(300))
        .await;
    drop(haproxy);

    Ok(TrialMetrics {
        direct_warm,
        router_warm,
        haproxy_warm,
        direct_cps,
        router_cps,
        haproxy_cps,
        direct_rps,
        router_rps,
        haproxy_rps,
        skew_1c_passthrough,
        skew_1c_router,
        skew_1c_haproxy,
        skew_8s_passthrough,
        skew_8s_router,
        skew_8s_haproxy,
        s0_50ms_p50,
        s0_50ms_p99,
    })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if is_remote_signer_mode() {
        return run_remote_signer_bench();
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()?;

    let tls = BenchTlsMaterial::generate();
    let client_cfg = tls.client_config_h2();
    let haproxy_version = match probe_haproxy_version() {
        Ok(v) => Some(v),
        Err(reason) => {
            eprintln!("WARN: skipping HAProxy 2.8 comparator: {reason}");
            None
        }
    };

    println!("# Production ServiceRouter Benchmark (3 Back-to-Back Trials, 1 Worker Thread)");
    println!("tls_provider=rustls-ring protocol=TLS1.3+HTTP/2 replicas=8 worker_threads=1");
    match &haproxy_version {
        Some(v) => println!("haproxy_comparator=\"{v}\" (nbthread 1)"),
        None => println!("haproxy_comparator=SKIPPED"),
    }
    println!();

    let mut trials = Vec::with_capacity(TRIALS);
    for t in 1..=TRIALS {
        let m = rt.block_on(run_one_trial(
            t,
            &tls,
            &client_cfg,
            haproxy_version.is_some(),
        ))?;
        trials.push(m);
    }

    // Print 3-trial median [min-max] summary table.
    let fmt_mmm = |vals: &[f64], unit: &str| -> String {
        let (med, min, max) = med_min_max(vals);
        format!("{med:.1} [{min:.1}–{max:.1}] {unit}")
    };
    let fmt_mmm2 = |vals: &[f64], unit: &str| -> String {
        let (med, min, max) = med_min_max(vals);
        format!("{med:.2} [{min:.2}–{max:.2}] {unit}")
    };

    let d_p50: Vec<f64> = trials.iter().map(|t| t.direct_warm.p50_us).collect();
    let d_p99: Vec<f64> = trials.iter().map(|t| t.direct_warm.p99_us).collect();
    let r_p50: Vec<f64> = trials.iter().map(|t| t.router_warm.p50_us).collect();
    let r_p99: Vec<f64> = trials.iter().map(|t| t.router_warm.p99_us).collect();
    let r_add: Vec<f64> = trials
        .iter()
        .map(|t| t.router_warm.p50_us - t.direct_warm.p50_us)
        .collect();
    let d_cps: Vec<f64> = trials.iter().map(|t| t.direct_cps).collect();
    let r_cps: Vec<f64> = trials.iter().map(|t| t.router_cps).collect();
    let d_rps: Vec<f64> = trials.iter().map(|t| t.direct_rps).collect();
    let r_rps: Vec<f64> = trials.iter().map(|t| t.router_rps).collect();

    let s1_pt_mm: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_1c_passthrough.max_over_mean)
        .collect();
    let s1_pt_p99: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_1c_passthrough.p99_ms)
        .collect();
    let s1_sr_mm: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_1c_router.max_over_mean)
        .collect();
    let s1_sr_p99: Vec<f64> = trials.iter().map(|t| t.skew_1c_router.p99_ms).collect();

    let s8_pt_mm: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_8s_passthrough.max_over_mean)
        .collect();
    let s8_pt_p99: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_8s_passthrough.p99_ms)
        .collect();
    let s8_sr_mm: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_8s_router.max_over_mean)
        .collect();
    let s8_sr_p99: Vec<f64> = trials.iter().map(|t| t.skew_8s_router.p99_ms).collect();

    let s0_p50: Vec<f64> = trials.iter().map(|t| t.s0_50ms_p50).collect();
    let s0_p99: Vec<f64> = trials.iter().map(|t| t.s0_50ms_p99).collect();

    let hp_p50: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.haproxy_warm.map(|w| w.p50_us))
        .collect();
    let hp_p99: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.haproxy_warm.map(|w| w.p99_us))
        .collect();
    let hp_add: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.haproxy_warm.map(|w| w.p50_us - t.direct_warm.p50_us))
        .collect();
    let hp_cps: Vec<f64> = trials.iter().filter_map(|t| t.haproxy_cps).collect();
    let hp_rps: Vec<f64> = trials.iter().filter_map(|t| t.haproxy_rps).collect();
    let hp_s1_mm: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.skew_1c_haproxy.as_ref().map(|s| s.max_over_mean))
        .collect();
    let hp_s1_p99: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.skew_1c_haproxy.as_ref().map(|s| s.p99_ms))
        .collect();
    let hp_s8_mm: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.skew_8s_haproxy.as_ref().map(|s| s.max_over_mean))
        .collect();
    let hp_s8_p99: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.skew_8s_haproxy.as_ref().map(|s| s.p99_ms))
        .collect();

    println!("## 3-Trial Summary (Median [Min–Max])");
    println!(
        "| Metric | Direct TLS 1.3 + H2 | Production ServiceRouter (1c) | HAProxy 2.8 (nbthread 1) |"
    );
    println!("|---|---:|---:|---:|");
    println!(
        "| Warm H2 p50 | {} | {} | {} |",
        fmt_mmm(&d_p50, "us"),
        fmt_mmm(&r_p50, "us"),
        if hp_p50.is_empty() {
            "SKIPPED".into()
        } else {
            fmt_mmm(&hp_p50, "us")
        }
    );
    println!(
        "| Warm H2 p99 | {} | {} | {} |",
        fmt_mmm(&d_p99, "us"),
        fmt_mmm(&r_p99, "us"),
        if hp_p99.is_empty() {
            "SKIPPED".into()
        } else {
            fmt_mmm(&hp_p99, "us")
        }
    );
    println!(
        "| Added Warm p50 vs Direct | +0.0 us | {} | {} |",
        fmt_mmm(&r_add, "us"),
        if hp_add.is_empty() {
            "SKIPPED".into()
        } else {
            fmt_mmm(&hp_add, "us")
        }
    );
    println!(
        "| New TLS 1.3+H2 conns/s/core | {} | {} | {} |",
        fmt_mmm(&d_cps, "conns/s"),
        fmt_mmm(&r_cps, "conns/s"),
        if hp_cps.is_empty() {
            "SKIPPED".into()
        } else {
            fmt_mmm(&hp_cps, "conns/s")
        }
    );
    println!(
        "| Mux H2 reqs/s/core (256 in-flight) | {} | {} | {} |",
        fmt_mmm(&d_rps, "reqs/s"),
        fmt_mmm(&r_rps, "reqs/s"),
        if hp_rps.is_empty() {
            "SKIPPED".into()
        } else {
            fmt_mmm(&hp_rps, "reqs/s")
        }
    );
    println!(
        "| Skew 1 H2 conn (max/mean; p99) | pass-through: {}; {} | {}; {} | {} |",
        fmt_mmm2(&s1_pt_mm, "x"),
        fmt_mmm2(&s1_pt_p99, "ms"),
        fmt_mmm2(&s1_sr_mm, "x"),
        fmt_mmm2(&s1_sr_p99, "ms"),
        if hp_s1_mm.is_empty() {
            "SKIPPED".into()
        } else {
            format!(
                "{}; {}",
                fmt_mmm2(&hp_s1_mm, "x"),
                fmt_mmm2(&hp_s1_p99, "ms")
            )
        }
    );
    println!(
        "| Skew 8 skewed conns (max/mean; p99) | pass-through: {}; {} | {}; {} | {} |",
        fmt_mmm2(&s8_pt_mm, "x"),
        fmt_mmm2(&s8_pt_p99, "ms"),
        fmt_mmm2(&s8_sr_mm, "x"),
        fmt_mmm2(&s8_sr_p99, "ms"),
        if hp_s8_mm.is_empty() {
            "SKIPPED".into()
        } else {
            format!(
                "{}; {}",
                fmt_mmm2(&hp_s8_mm, "x"),
                fmt_mmm2(&hp_s8_p99, "ms")
            )
        }
    );
    println!(
        "| 50 ms Scale-From-Zero Hold TTFB (p50; p99) | N/A | {}; {} | N/A |",
        fmt_mmm2(&s0_p50, "ms"),
        fmt_mmm2(&s0_p99, "ms")
    );

    Ok(())
}

// ===========================================================================
// Remote TLS 1.3 Signer Mode (`-- remote-signer` / `RVISOR_BENCH_MODE=remote-signer`)
// ===========================================================================

const REMOTE_SIGNER_ADMIN_TOKEN: &str = "rvisor-bench-remote-signer-admin";
const REMOTE_SIGNER_TOKEN: &str = "rvisor-bench-remote-signer-token";
const REMOTE_SIGNER_APPS_DOMAIN: &str = "apps.rvisor.test";
const REMOTE_SIGNER_DEFAULT_CONNS: usize = 400;
const REMOTE_SIGNER_DEFAULT_CONCURRENCY: usize = 16;

static REMOTE_API_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_remote_signer_mode() -> bool {
    if std::env::args()
        .skip(1)
        .any(|a| a == "remote-signer" || a == "--remote-signer")
    {
        return true;
    }
    if let Ok(mode) = std::env::var("RVISOR_BENCH_MODE")
        && mode.trim().eq_ignore_ascii_case("remote-signer")
    {
        return true;
    }
    if let Ok(flag) = std::env::var("RVISOR_BENCH_REMOTE_SIGNER") {
        let v = flag.trim();
        if v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes") {
            return true;
        }
    }
    false
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn env_bool(key: &str) -> bool {
    env_non_empty(key).is_some_and(|v| {
        v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    })
}

fn env_usize(key: &str, default: usize) -> Result<usize, String> {
    match env_non_empty(key) {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| format!("invalid {key}=`{raw}` (expected positive integer)")),
        None => Ok(default),
    }
}

fn env_u64(key: &str, default: u64) -> Result<u64, String> {
    match env_non_empty(key) {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| format!("invalid {key}=`{raw}` (expected unsigned integer)")),
        None => Ok(default),
    }
}

fn parse_worker_list() -> Result<Vec<usize>, String> {
    match env_non_empty("RVISOR_BENCH_SIGNER_WORKERS") {
        Some(raw) => {
            let mut out = Vec::new();
            for part in raw.split(',') {
                let p = part.trim();
                if p.is_empty() {
                    continue;
                }
                let n = p.parse::<usize>().map_err(|_| {
                    format!("invalid RVISOR_BENCH_SIGNER_WORKERS entry `{p}` in `{raw}`")
                })?;
                if n == 0 {
                    return Err("RVISOR_BENCH_SIGNER_WORKERS entries must be >= 1".to_owned());
                }
                out.push(n);
            }
            if out.is_empty() {
                return Err("RVISOR_BENCH_SIGNER_WORKERS must list at least one count".to_owned());
            }
            Ok(out)
        }
        None => Ok(vec![4, 16]),
    }
}

struct RemoteSignerBenchConfig {
    external_api_addr: Option<SocketAddr>,
    api_token: Option<String>,
    hostnames_override: Option<Vec<String>>,
    tenant_id: u64,
    cert_id: u64,
    signer_workers: Vec<usize>,
    trials: usize,
    client_concurrency: usize,
    conns_per_trial: usize,
    router_threads: usize,
    cert_pem_override: Option<String>,
    ca_cert_pem_override: Option<String>,
    tls_verify_insecure: bool,
}

impl RemoteSignerBenchConfig {
    fn from_env() -> Result<Self, String> {
        let external_api_addr = match env_non_empty("RVISOR_BENCH_API_ADDR") {
            Some(raw) => {
                let addr = raw
                    .to_socket_addrs()
                    .map_err(|e| format!("resolve RVISOR_BENCH_API_ADDR `{raw}`: {e}"))?
                    .next()
                    .ok_or_else(|| format!("RVISOR_BENCH_API_ADDR `{raw}` resolved to no addr"))?;
                Some(addr)
            }
            None => None,
        };
        let api_token = env_non_empty("RVISOR_BENCH_API_TOKEN");
        if external_api_addr.is_some() && api_token.is_none() {
            return Err(
                "RVISOR_BENCH_API_TOKEN must be set when RVISOR_BENCH_API_ADDR is set".to_owned(),
            );
        }

        let hostnames_override = env_non_empty("RVISOR_BENCH_HOSTNAME").map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        });
        if let Some(ref hs) = hostnames_override
            && hs.is_empty()
        {
            return Err("RVISOR_BENCH_HOSTNAME must not be empty".to_owned());
        }

        let tenant_id = env_u64("RVISOR_BENCH_TENANT_ID", 0)?;
        let cert_id = env_u64("RVISOR_BENCH_CERT_ID", 1)?;
        let signer_workers = parse_worker_list()?;
        let trials = env_usize("RVISOR_BENCH_TRIALS", TRIALS)?.max(1);
        let client_concurrency = env_usize(
            "RVISOR_BENCH_CLIENT_CONCURRENCY",
            REMOTE_SIGNER_DEFAULT_CONCURRENCY,
        )?
        .max(1);
        let conns_per_trial =
            env_usize("RVISOR_BENCH_CONNS_PER_TRIAL", REMOTE_SIGNER_DEFAULT_CONNS)?.max(1);
        let router_threads = env_usize("RVISOR_BENCH_ROUTER_THREADS", 1)?.max(1);
        let cert_pem_override = env_non_empty("RVISOR_BENCH_CERT_PEM");
        let ca_cert_pem_override = env_non_empty("RVISOR_BENCH_CA_CERT_PEM");
        let tls_verify_insecure = env_bool("RVISOR_BENCH_TLS_VERIFY_INSECURE");

        Ok(Self {
            external_api_addr,
            api_token,
            hostnames_override,
            tenant_id,
            cert_id,
            signer_workers,
            trials,
            client_concurrency,
            conns_per_trial,
            router_threads,
            cert_pem_override,
            ca_cert_pem_override,
            tls_verify_insecure,
        })
    }
}

struct RemoteSignerTempDir(PathBuf);

impl RemoteSignerTempDir {
    fn new() -> io::Result<Self> {
        let seq = REMOTE_API_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-svc-router-remote-signer-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for RemoteSignerTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct LocalApiProcess {
    public_addr: SocketAddr,
    internal_addr: SocketAddr,
    child: Option<Child>,
    _temp_dir: RemoteSignerTempDir,
}

impl LocalApiProcess {
    fn spawn() -> Result<Self, String> {
        let bin = find_rvisor_infra_api_bin()?;
        let temp_dir =
            RemoteSignerTempDir::new().map_err(|e| format!("create bench temp dir: {e}"))?;
        let state_dir = temp_dir.0.join("state");
        let addr_file = temp_dir.0.join("api.addr");
        let internal_addr_file = temp_dir.0.join("api.internal.addr");

        let child = Command::new(&bin)
            .args([
                "--listen",
                "127.0.0.1:0",
                "--internal-listen",
                "127.0.0.1:0",
                "--state-dir",
            ])
            .arg(&state_dir)
            .arg("--addr-file")
            .arg(&addr_file)
            .arg("--internal-addr-file")
            .arg(&internal_addr_file)
            .args([
                "--api-key",
                REMOTE_SIGNER_ADMIN_TOKEN,
                "--ingress-signer-token",
                REMOTE_SIGNER_TOKEN,
                "--apps-domain",
                REMOTE_SIGNER_APPS_DOMAIN,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn `{}`: {e}", bin.display()))?;

        let mut proc = Self {
            public_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            internal_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            child: Some(child),
            _temp_dir: temp_dir,
        };

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(raw_pub) = fs::read_to_string(&addr_file)
                && let Ok(parsed_pub) = raw_pub.trim().parse::<SocketAddr>()
                && let Ok(raw_int) = fs::read_to_string(&internal_addr_file)
                && let Ok(parsed_int) = raw_int.trim().parse::<SocketAddr>()
            {
                proc.public_addr = parsed_pub;
                proc.internal_addr = parsed_int;
                return Ok(proc);
            }
            if let Some(ref mut ch) = proc.child
                && let Ok(Some(status)) = ch.try_wait()
            {
                let mut err_msg = String::new();
                if let Some(mut se) = ch.stderr.take() {
                    let _ = se.read_to_string(&mut err_msg);
                }
                return Err(format!(
                    "rvisor-infra-api exited prematurely ({status}): {}",
                    err_msg.trim()
                ));
            }
            if Instant::now() >= deadline {
                return Err("timed out waiting for rvisor-infra-api --addr-file".to_owned());
            }
            thread::sleep(Duration::from_millis(15));
        }
    }
}

impl Drop for LocalApiProcess {
    fn drop(&mut self) {
        if let Some(mut ch) = self.child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }
}

fn find_rvisor_infra_api_bin() -> Result<PathBuf, String> {
    if let Some(explicit) = env_non_empty("RVISOR_INFRA_API_BIN") {
        let p = PathBuf::from(&explicit);
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!(
            "RVISOR_INFRA_API_BIN=`{explicit}` does not exist or is not a file"
        ));
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| "failed to locate workspace root from CARGO_MANIFEST_DIR".to_owned())?;
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let bin_name = format!("rvisor-infra-api{}", std::env::consts::EXE_SUFFIX);

    let prefer_release = std::env::current_exe().ok().is_none_or(|p| {
        p.ancestors()
            .any(|a| a.file_name().and_then(|n| n.to_str()) == Some("release"))
    });

    let candidates = if prefer_release {
        [
            target.join("release").join(&bin_name),
            target.join("debug").join(&bin_name),
        ]
    } else {
        [
            target.join("debug").join(&bin_name),
            target.join("release").join(&bin_name),
        ]
    };

    for cand in &candidates {
        if cand.is_file() {
            return Ok(cand.clone());
        }
    }

    Err(format!(
        "rvisor-infra-api binary not found (checked {} and {}); build it with `cargo build --release -p rvisor-infra-api` or set RVISOR_INFRA_API_BIN",
        candidates[0].display(),
        candidates[1].display()
    ))
}

fn raw_api_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    bearer: &str,
    body: &str,
) -> Result<(u16, String), String> {
    let mut s = StdTcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
    let req = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Authorization: Bearer {bearer}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes())
        .map_err(|e| format!("write {method} {path}: {e}"))?;
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP response from {addr} on {path}: {text}"))?;
    Ok((status, resp_body.to_owned()))
}

fn extract_json_string(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = body.find(&needle)? + needle.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn escape_json_str(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn encode_cert_pem(der: &[u8]) -> String {
    let b64 = base64_encode(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).expect("ascii b64"));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

fn decode_pem_certificates(pem: &str) -> Result<Vec<Vec<u8>>, String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut certs = Vec::new();
    let mut rest = pem;
    while let Some(start) = rest.find(BEGIN) {
        let after_begin = &rest[start + BEGIN.len()..];
        let Some(end) = after_begin.find(END) else {
            return Err("unterminated CERTIFICATE PEM block".to_owned());
        };
        let b64: String = after_begin[..end].split_ascii_whitespace().collect();
        let der = base64_decode(&b64).map_err(|e| format!("decode CERTIFICATE PEM base64: {e}"))?;
        certs.push(der);
        rest = &after_begin[end + END.len()..];
    }
    if certs.is_empty() {
        return Err("no CERTIFICATE PEM blocks found".to_owned());
    }
    Ok(certs)
}

fn load_pem_arg(raw: &str) -> Result<String, String> {
    if raw.contains("-----BEGIN ") {
        return Ok(raw.to_owned());
    }
    fs::read_to_string(raw).map_err(|e| format!("read PEM file `{raw}`: {e}"))
}

#[derive(Debug)]
struct InsecureBenchCertVerifier {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for InsecureBenchCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        // Always cryptographically verify the TLS 1.3 CertificateVerify signature produced by
        // the remote signer, even when skipping CA chain trust.
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn build_remote_bench_client_config(
    trust_ders: &[Vec<u8>],
    insecure: bool,
) -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = if insecure {
        let verifier = Arc::new(InsecureBenchCertVerifier {
            provider: Arc::clone(&provider),
        });
        ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| format!("tls 1.3 client config: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth()
    } else {
        let mut roots = RootCertStore::empty();
        for der in trust_ders {
            roots
                .add(CertificateDer::from(der.clone()))
                .map_err(|e| format!("add root cert: {e}"))?;
        }
        ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| format!("tls 1.3 client config: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth()
    };
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    cfg.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(cfg))
}

#[derive(Clone, Copy, Debug)]
struct RemoteSignerLatencyStats {
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
}

fn summarize_ms(samples: &mut [f64]) -> RemoteSignerLatencyStats {
    if samples.is_empty() {
        return RemoteSignerLatencyStats {
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
        };
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let pct = |q: f64| -> f64 {
        let idx = ((n as f64) * q).ceil() as usize;
        samples[idx.saturating_sub(1).min(n - 1)]
    };
    RemoteSignerLatencyStats {
        p50_ms: samples[n / 2],
        p95_ms: pct(0.95),
        p99_ms: pct(0.99),
    }
}

async fn connect_h2_tls_host(
    addr: SocketAddr,
    server_name: ServerName<'static>,
    client_cfg: Arc<ClientConfig>,
) -> io::Result<(
    h2_client::SendRequest<Full<Bytes>>,
    tokio::task::JoinHandle<()>,
)> {
    let tcp = TcpStream::connect(addr).await?;
    let _ = tcp.set_nodelay(true);
    let connector = TlsConnector::from(client_cfg);
    let tls_stream = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| io::Error::other(format!("tls connect {addr}: {e}")))?;

    let mut builder = h2_client::Builder::new(TokioExecutor::new());
    builder
        .initial_connection_window_size(4 * 1024 * 1024)
        .initial_stream_window_size(1024 * 1024);

    let (sender, conn) = builder
        .handshake(TokioIo::new(tls_stream))
        .await
        .map_err(|e| io::Error::other(format!("h2 handshake {addr}: {e}")))?;
    let handle = tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok((sender, handle))
}

async fn send_one_h2_host(
    sender: &mut h2_client::SendRequest<Full<Bytes>>,
    host: &str,
) -> io::Result<u16> {
    sender
        .ready()
        .await
        .map_err(|e| io::Error::other(format!("h2 ready: {e}")))?;
    let req = Request::builder()
        .uri(format!("https://{host}/infer"))
        .body(Full::new(Bytes::new()))
        .map_err(|e| io::Error::other(format!("build req: {e}")))?;
    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| io::Error::other(format!("h2 send: {e}")))?;
    let status = resp.status().as_u16();
    let _ = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| io::Error::other(format!("h2 body: {e}")))?;
    Ok(status)
}

#[derive(Clone, Debug)]
struct FixedConnsOutcome {
    cps: f64,
    latency: RemoteSignerLatencyStats,
    completed: usize,
    client_errors: usize,
    first_error: Option<String>,
}

async fn bench_fixed_conns_tls13_h2(
    addr: SocketAddr,
    hostnames: &[String],
    client_cfg: Arc<ClientConfig>,
    concurrency: usize,
    total_conns: usize,
) -> Result<FixedConnsOutcome, String> {
    let server_names: Vec<ServerName<'static>> = hostnames
        .iter()
        .map(|h| {
            ServerName::try_from(h.clone()).map_err(|e| format!("invalid SNI hostname `{h}`: {e}"))
        })
        .collect::<Result<_, _>>()?;

    // Brief untimed warmup.
    let warmup_n = 4usize.min(total_conns);
    for i in 0..warmup_n {
        let h_idx = i % hostnames.len();
        let (mut s, h) =
            connect_h2_tls_host(addr, server_names[h_idx].clone(), Arc::clone(&client_cfg))
                .await
                .map_err(|e| format!("warmup connect failed: {e}"))?;
        let status = send_one_h2_host(&mut s, &hostnames[h_idx])
            .await
            .map_err(|e| format!("warmup request failed: {e}"))?;
        if status != 200 {
            return Err(format!("warmup returned HTTP {status}"));
        }
        drop(s);
        h.abort();
    }

    let next_idx = Arc::new(AtomicUsize::new(0));
    let hosts_arc = Arc::new(hostnames.to_vec());
    let names_arc = Arc::new(server_names);
    let err_count = Arc::new(AtomicUsize::new(0));
    let first_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let start = Instant::now();
    let mut tasks = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let next_c = Arc::clone(&next_idx);
        let hosts_c = Arc::clone(&hosts_arc);
        let names_c = Arc::clone(&names_arc);
        let cfg_c = Arc::clone(&client_cfg);
        let errs_c = Arc::clone(&err_count);
        let first_err_c = Arc::clone(&first_err);
        tasks.push(tokio::spawn(async move {
            let mut lats_ms = Vec::with_capacity(total_conns.div_ceil(concurrency));
            loop {
                let idx = next_c.fetch_add(1, Ordering::Relaxed);
                if idx >= total_conns {
                    break;
                }
                let h_idx = idx % hosts_c.len();
                let t0 = Instant::now();
                match connect_h2_tls_host(addr, names_c[h_idx].clone(), Arc::clone(&cfg_c)).await {
                    Ok((mut s, h)) => {
                        match send_one_h2_host(&mut s, &hosts_c[h_idx]).await {
                            Ok(200) => {
                                lats_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
                            }
                            Ok(st) => {
                                errs_c.fetch_add(1, Ordering::Relaxed);
                                let mut g = first_err_c.lock().unwrap();
                                if g.is_none() {
                                    *g = Some(format!("unexpected HTTP status {st}"));
                                }
                            }
                            Err(e) => {
                                errs_c.fetch_add(1, Ordering::Relaxed);
                                let mut g = first_err_c.lock().unwrap();
                                if g.is_none() {
                                    *g = Some(e.to_string());
                                }
                            }
                        }
                        drop(s);
                        h.abort();
                    }
                    Err(e) => {
                        errs_c.fetch_add(1, Ordering::Relaxed);
                        let mut g = first_err_c.lock().unwrap();
                        if g.is_none() {
                            *g = Some(e.to_string());
                        }
                    }
                }
            }
            lats_ms
        }));
    }

    let mut all_lats = Vec::with_capacity(total_conns);
    for t in tasks {
        if let Ok(mut v) = t.await {
            all_lats.append(&mut v);
        }
    }
    let elapsed = start.elapsed().as_secs_f64().max(1e-6);
    let completed = all_lats.len();
    let cps = (completed as f64) / elapsed;
    let latency = summarize_ms(&mut all_lats);
    let client_errors = err_count.load(Ordering::Relaxed);
    let first_error = first_err.lock().unwrap().clone();

    Ok(FixedConnsOutcome {
        cps,
        latency,
        completed,
        client_errors,
        first_error,
    })
}

fn setup_local_api_certs_and_routes(
    public_addr: SocketAddr,
    internal_addr: SocketAddr,
    tls: &BenchTlsMaterial,
    conns_per_trial: usize,
) -> Result<(Vec<String>, Vec<Vec<u8>>), String> {
    // Register platform wildcard cert (server-assigned cert_id=1, tenant_id=0) covering `*.apps.rvisor.test`.
    let cert_chain_pem = format!(
        "{}{}",
        encode_cert_pem(&tls.leaf_cert_der),
        encode_cert_pem(&tls.ca_cert_der)
    );
    let cert_body = format!(
        r#"{{"cert_chain_pem":"{}","private_key":"{}"}}"#,
        escape_json_str(&cert_chain_pem),
        base64_encode(&tls.key_pkcs8_der)
    );
    let (status, body) = raw_api_http(
        internal_addr,
        "POST",
        "/internal/v1/ingress/wildcard-certs",
        REMOTE_SIGNER_ADMIN_TOKEN,
        &cert_body,
    )?;
    if status != 201 {
        return Err(format!("register wildcard cert failed ({status}): {body}"));
    }

    // Spread routes across multiple tenants under the shared platform wildcard cert so each
    // tenant stays below `rvisor-infra-api`'s per-tenant signing rate limit (100/s, burst 20)
    // and we measure the real cross-process RPC throughput with 0 signer errors.
    let num_tenants = (conns_per_trial / 10).clamp(16, 128);
    let mut hostnames = Vec::with_capacity(num_tenants);
    for tid in 1..=(num_tenants as u64) {
        let tenant_body =
            format!(r#"{{"tenant_id":{tid},"name":"bench-signer-{tid}","issue_key":true}}"#);
        let (st, resp) = raw_api_http(
            internal_addr,
            "POST",
            "/internal/v1/tenants",
            REMOTE_SIGNER_ADMIN_TOKEN,
            &tenant_body,
        )?;
        if st != 201 {
            return Err(format!("create tenant {tid} failed ({st}): {resp}"));
        }
        let tenant_key = extract_json_string(&resp, "api_key")
            .ok_or_else(|| format!("missing api_key for tenant {tid}: {resp}"))?;

        let host = format!("t{tid}.{REMOTE_SIGNER_APPS_DOMAIN}");
        let route_body = format!(
            r#"{{"hostname":"{host}","target":{{"kind":"replica_pool","service_id":"bench-svc-{tid}","auth":"public"}}}}"#
        );
        let (rst, rresp) = raw_api_http(
            public_addr,
            "POST",
            "/v1/ingress/routes",
            &tenant_key,
            &route_body,
        )?;
        if rst != 201 {
            return Err(format!("register route `{host}` failed ({rst}): {rresp}"));
        }
        hostnames.push(host);
    }

    // Exercise `POST /internal/v1/ingress/certs/fetch` via `HttpCertFetchClient` to retrieve
    // the cert chain from the live `rvisor-infra-api` process.
    let fetch_client = HttpCertFetchClient::new(
        ApiClientConfig::new(internal_addr).with_ingress_signer_token(REMOTE_SIGNER_TOKEN),
    );
    let fetched = fetch_client
        .fetch_cert(&hostnames[0], 0, 1)
        .map_err(|e| format!("fetch cert from local rvisor-infra-api: {e}"))?;
    let cert_chain_der = decode_pem_certificates(&fetched.cert_chain_pem)?;
    Ok((hostnames, cert_chain_der))
}

#[derive(Clone, Debug)]
struct RemoteSignerRowResult {
    cps: f64,
    latency: RemoteSignerLatencyStats,
    completed: usize,
    client_errors: usize,
    signer_completed: u64,
    signer_errors: u64,
}

fn run_remote_signer_bench() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = RemoteSignerBenchConfig::from_env().map_err(io::Error::other)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()?;

    let local_generated_tls = BenchTlsMaterial::generate();

    // Resolve peer configuration: either external 2-host `rvisor-infra-api` or self-contained
    // local cross-process `rvisor-infra-api` child process.
    let _local_api_guard: Option<LocalApiProcess>;
    let api_addr: SocketAddr;
    let api_token: String;
    let peer_mode_label: &'static str;
    let hostnames: Vec<String>;
    let remote_cert_chain_der: Vec<Vec<u8>>;
    let local_cert_chain_der: Vec<Vec<u8>>;
    let local_key_der: Vec<u8>;
    let local_client_cfg: Arc<ClientConfig>;
    let remote_client_cfg: Arc<ClientConfig>;

    if let Some(ext_addr) = cfg.external_api_addr {
        peer_mode_label = "external-peer";
        _local_api_guard = None;
        api_addr = ext_addr;
        api_token = cfg.api_token.clone().expect("validated above");
        hostnames = cfg
            .hostnames_override
            .clone()
            .unwrap_or_else(|| vec![BENCH_SNI_HOST.to_owned()]);

        if let Some(ref pem_arg) = cfg.cert_pem_override {
            let pem = load_pem_arg(pem_arg).map_err(io::Error::other)?;
            remote_cert_chain_der = decode_pem_certificates(&pem).map_err(io::Error::other)?;
            // Row A baseline uses local generated ECDSA P-256 key when external private key is not fetched.
            local_cert_chain_der = vec![local_generated_tls.leaf_cert_der.clone()];
            local_key_der = local_generated_tls.key_pkcs8_der.clone();
            local_client_cfg = build_remote_bench_client_config(
                std::slice::from_ref(&local_generated_tls.ca_cert_der),
                true,
            )
            .map_err(io::Error::other)?;
        } else {
            let fetch_client = HttpCertFetchClient::new(
                ApiClientConfig::new(api_addr).with_ingress_signer_token(api_token.clone()),
            );
            let fetched = fetch_client
                .fetch_cert(&hostnames[0], cfg.tenant_id, cfg.cert_id)
                .map_err(|e| {
                    io::Error::other(format!(
                        "fetch cert ({}, tenant_id={}, cert_id={}) from {api_addr}: {e}",
                        hostnames[0], cfg.tenant_id, cfg.cert_id
                    ))
                })?;
            remote_cert_chain_der =
                decode_pem_certificates(&fetched.cert_chain_pem).map_err(io::Error::other)?;
            local_cert_chain_der = remote_cert_chain_der.clone();
            local_key_der = fetched.into_private_key_bytes();
            let trust_ders = if let Some(ref ca_arg) = cfg.ca_cert_pem_override {
                let pem = load_pem_arg(ca_arg).map_err(io::Error::other)?;
                decode_pem_certificates(&pem).map_err(io::Error::other)?
            } else {
                remote_cert_chain_der.clone()
            };
            local_client_cfg =
                build_remote_bench_client_config(&trust_ders, cfg.tls_verify_insecure)
                    .map_err(io::Error::other)?;
        }

        let trust_ders = if let Some(ref ca_arg) = cfg.ca_cert_pem_override {
            let pem = load_pem_arg(ca_arg).map_err(io::Error::other)?;
            decode_pem_certificates(&pem).map_err(io::Error::other)?
        } else {
            remote_cert_chain_der.clone()
        };
        remote_client_cfg = build_remote_bench_client_config(&trust_ders, cfg.tls_verify_insecure)
            .map_err(io::Error::other)?;
    } else {
        peer_mode_label = "local-cross-process";
        let api_proc = LocalApiProcess::spawn().map_err(io::Error::other)?;
        api_addr = api_proc.internal_addr;
        api_token = REMOTE_SIGNER_TOKEN.to_owned();
        let (local_hosts, fetched_chain_der) = setup_local_api_certs_and_routes(
            api_proc.public_addr,
            api_proc.internal_addr,
            &local_generated_tls,
            cfg.conns_per_trial,
        )
        .map_err(io::Error::other)?;
        _local_api_guard = Some(api_proc);
        hostnames = local_hosts;
        remote_cert_chain_der = fetched_chain_der;
        local_cert_chain_der = remote_cert_chain_der.clone();
        local_key_der = local_generated_tls.key_pkcs8_der.clone();
        let shared_client_cfg = build_remote_bench_client_config(
            std::slice::from_ref(&local_generated_tls.ca_cert_der),
            cfg.tls_verify_insecure,
        )
        .map_err(io::Error::other)?;
        local_client_cfg = Arc::clone(&shared_client_cfg);
        remote_client_cfg = shared_client_cfg;
    }

    println!(
        "# ServiceRouter Remote TLS 1.3 Signer Benchmark ({} Back-to-Back Trials)",
        cfg.trials
    );
    println!(
        "mode={peer_mode_label} api_addr={api_addr} hosts={} tenant_id={} cert_id={} router_threads={} client_concurrency={} conns_per_trial={} signer_workers={:?}",
        hostnames.len(),
        cfg.tenant_id,
        cfg.cert_id,
        cfg.router_threads,
        cfg.client_concurrency,
        cfg.conns_per_trial,
        cfg.signer_workers,
    );
    println!();

    let mut local_trials: Vec<RemoteSignerRowResult> = Vec::with_capacity(cfg.trials);
    let mut remote_trials_by_w: Vec<(usize, Vec<RemoteSignerRowResult>)> = cfg
        .signer_workers
        .iter()
        .map(|&w| (w, Vec::with_capacity(cfg.trials)))
        .collect();

    for trial in 1..=cfg.trials {
        println!("=== TRIAL {trial}/{} ===", cfg.trials);

        let (local_res, remote_results) = rt.block_on(async {
            let h2c_cluster =
                ReplicaCluster::spawn(8, ReplicaMode::CleartextH2c, &local_generated_tls)
                    .await
                    .map_err(|e| format!("spawn h2c cluster: {e}"))?;

            // Row A: ServiceRouter with local in-process key.
            let local_pool = Arc::new(ServicePool::new(
                "bench-remote-signer-local".into(),
                1,
                BalancingPolicy::LeastInFlight,
                false,
            ));
            for (i, addr) in h2c_cluster.addrs.iter().enumerate() {
                local_pool.add_replica(JobId::new(10, (i as u64) + 1), *addr);
            }
            let mut local_router = ServiceRouter::start(
                ServiceRouterConfig {
                    service_id: "bench-remote-signer-local".into(),
                    tenant_id: 1,
                    worker_threads: cfg.router_threads,
                    tls: Some(
                        ServiceTlsConfig::local_der(
                            local_cert_chain_der.clone(),
                            local_key_der.clone(),
                        )
                        .with_service_domain(REMOTE_SIGNER_APPS_DOMAIN),
                    ),
                    upstream_h2_prior_knowledge: true,
                    ..ServiceRouterConfig::default()
                },
                local_pool,
            )
            .map_err(|e| format!("start local-key ServiceRouter: {e}"))?;

            let local_out = bench_fixed_conns_tls13_h2(
                local_router.local_addr(),
                &hostnames,
                Arc::clone(&local_client_cfg),
                cfg.client_concurrency,
                cfg.conns_per_trial,
            )
            .await?;
            let _ = local_router
                .drain_and_shutdown_async(Duration::from_millis(300))
                .await;

            if let Some(ref err) = local_out.first_error {
                eprintln!("WARN: trial {trial} local-key client error: {err}");
            }
            let local_row = RemoteSignerRowResult {
                cps: local_out.cps,
                latency: local_out.latency,
                completed: local_out.completed,
                client_errors: local_out.client_errors,
                signer_completed: 0,
                signer_errors: 0,
            };

            // Row B: ServiceRouter with TlsKeySource::RemoteSigner for each worker count.
            let mut remote_rows = Vec::with_capacity(cfg.signer_workers.len());
            for &workers in &cfg.signer_workers {
                let backend = Arc::new(HttpRemoteSignBackend::new(
                    ApiClientConfig::new(api_addr).with_ingress_signer_token(api_token.clone()),
                )) as Arc<dyn RemoteSignBackend>;
                let signer_pool = Arc::new(
                    AsyncRemoteSignerPool::start(
                        AsyncRemoteSignerConfig {
                            worker_threads: workers,
                            max_queue_depth: (cfg.client_concurrency * 4).max(256),
                            per_tenant_rate_per_sec: 0.0,
                            per_tenant_burst: 1_000,
                        },
                        backend,
                    )
                    .map_err(|e| format!("start AsyncRemoteSignerPool(workers={workers}): {e}"))?,
                );

                let mut tls_cfg = ServiceTlsConfig::remote_signer(
                    remote_cert_chain_der.clone(),
                    Arc::clone(&signer_pool),
                    cfg.tenant_id,
                    hostnames[0].clone(),
                    cfg.cert_id,
                );
                if hostnames.len() > 1 {
                    for host in &hostnames {
                        tls_cfg = tls_cfg.with_custom_domain_cert(
                            host.clone(),
                            TlsKeySource::RemoteSigner {
                                cert_chain_der: remote_cert_chain_der.clone(),
                                signer_pool: Arc::clone(&signer_pool),
                                tenant_id: cfg.tenant_id,
                                hostname: host.clone(),
                                cert_id: cfg.cert_id,
                            },
                        );
                    }
                }

                let remote_pool = Arc::new(ServicePool::new(
                    format!("bench-remote-signer-w{workers}"),
                    1,
                    BalancingPolicy::LeastInFlight,
                    false,
                ));
                for (i, addr) in h2c_cluster.addrs.iter().enumerate() {
                    let shard = 20u16.saturating_add(workers.min(u16::MAX as usize) as u16);
                    remote_pool.add_replica(JobId::new(shard, (i as u64) + 1), *addr);
                }

                let mut remote_router = ServiceRouter::start(
                    ServiceRouterConfig {
                        service_id: format!("bench-remote-signer-w{workers}"),
                        tenant_id: 1,
                        worker_threads: cfg.router_threads,
                        tls: Some(tls_cfg),
                        upstream_h2_prior_knowledge: true,
                        ..ServiceRouterConfig::default()
                    },
                    remote_pool,
                )
                .map_err(|e| format!("start RemoteSigner ServiceRouter(w={workers}): {e}"))?;

                let out = bench_fixed_conns_tls13_h2(
                    remote_router.local_addr(),
                    &hostnames,
                    Arc::clone(&remote_client_cfg),
                    cfg.client_concurrency,
                    cfg.conns_per_trial,
                )
                .await?;

                let stats = signer_pool.stats();
                let signer_errors = stats.failed
                    + stats.rejected_prefix
                    + stats.rejected_rate_limited
                    + stats.rejected_queue_full;

                let _ = remote_router
                    .drain_and_shutdown_async(Duration::from_millis(300))
                    .await;
                drop(signer_pool);

                if let Some(ref err) = out.first_error {
                    eprintln!(
                        "WARN: trial {trial} remote-signer(workers={workers}) client error: {err}"
                    );
                }

                remote_rows.push((
                    workers,
                    RemoteSignerRowResult {
                        cps: out.cps,
                        latency: out.latency,
                        completed: out.completed,
                        client_errors: out.client_errors,
                        signer_completed: stats.completed,
                        signer_errors,
                    },
                ));
            }

            Ok::<_, String>((local_row, remote_rows))
        })
        .map_err(io::Error::other)?;

        println!(
            "  local_key:                  cps={:.1} p50={:.2}ms p95={:.2}ms p99={:.2}ms ok={}/{} client_errs={}",
            local_res.cps,
            local_res.latency.p50_ms,
            local_res.latency.p95_ms,
            local_res.latency.p99_ms,
            local_res.completed,
            cfg.conns_per_trial,
            local_res.client_errors,
        );
        local_trials.push(local_res);

        for (idx, (workers, res)) in remote_results.into_iter().enumerate() {
            println!(
                "  remote_signer(workers={workers:>2}):  cps={:.1} p50={:.2}ms p95={:.2}ms p99={:.2}ms ok={}/{} client_errs={} signer_ok={} signer_errs={}",
                res.cps,
                res.latency.p50_ms,
                res.latency.p95_ms,
                res.latency.p99_ms,
                res.completed,
                cfg.conns_per_trial,
                res.client_errors,
                res.signer_completed,
                res.signer_errors,
            );
            remote_trials_by_w[idx].1.push(res);
        }
        println!();
    }

    let fmt_mmm1 = |vals: &[f64], unit: &str| -> String {
        let (med, min, max) = med_min_max(vals);
        format!("{med:.1} [{min:.1}–{max:.1}] {unit}")
    };
    let fmt_mmm2 = |vals: &[f64], unit: &str| -> String {
        let (med, min, max) = med_min_max(vals);
        format!("{med:.2} [{min:.2}–{max:.2}] {unit}")
    };

    println!(
        "## {}-Trial Summary (Median [Min–Max], {peer_mode_label})",
        cfg.trials
    );
    println!(
        "| Mode | New TLS 1.3+H2 CPS | Handshake+1-req p50 | Handshake+1-req p95 | Handshake+1-req p99 | Signer Errors |"
    );
    println!("|---|---:|---:|---:|---:|---:|");

    let l_cps: Vec<f64> = local_trials.iter().map(|r| r.cps).collect();
    let l_p50: Vec<f64> = local_trials.iter().map(|r| r.latency.p50_ms).collect();
    let l_p95: Vec<f64> = local_trials.iter().map(|r| r.latency.p95_ms).collect();
    let l_p99: Vec<f64> = local_trials.iter().map(|r| r.latency.p99_ms).collect();
    println!(
        "| ServiceRouter (local key) | {} | {} | {} | {} | N/A |",
        fmt_mmm1(&l_cps, "conns/s"),
        fmt_mmm2(&l_p50, "ms"),
        fmt_mmm2(&l_p95, "ms"),
        fmt_mmm2(&l_p99, "ms"),
    );

    let mut total_signer_errors = 0u64;
    let mut total_client_errors: usize = local_trials.iter().map(|r| r.client_errors).sum();
    for (workers, rows) in &remote_trials_by_w {
        let r_cps: Vec<f64> = rows.iter().map(|r| r.cps).collect();
        let r_p50: Vec<f64> = rows.iter().map(|r| r.latency.p50_ms).collect();
        let r_p95: Vec<f64> = rows.iter().map(|r| r.latency.p95_ms).collect();
        let r_p99: Vec<f64> = rows.iter().map(|r| r.latency.p99_ms).collect();
        let errs: u64 = rows.iter().map(|r| r.signer_errors).sum();
        let c_errs: usize = rows.iter().map(|r| r.client_errors).sum();
        total_signer_errors += errs;
        total_client_errors += c_errs;
        println!(
            "| ServiceRouter (RemoteSigner, workers={workers}) | {} | {} | {} | {} | {} |",
            fmt_mmm1(&r_cps, "conns/s"),
            fmt_mmm2(&r_p50, "ms"),
            fmt_mmm2(&r_p95, "ms"),
            fmt_mmm2(&r_p99, "ms"),
            errs,
        );
    }

    if total_signer_errors > 0 || total_client_errors > 0 {
        return Err(io::Error::other(format!(
            "remote-signer bench observed errors: signer_errors={total_signer_errors}, client_errors={total_client_errors}"
        ))
        .into());
    }

    Ok(())
}
