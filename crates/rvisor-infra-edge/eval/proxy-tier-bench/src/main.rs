#![forbid(unsafe_code)]

//! Issue #101 Same-Run Empirical Evaluation & Comparator Benchmark Harness.
//!
//! Measures back-to-back in a single invocation over real TCP + real TLS 1.3 + real HTTP/2:
//! - Direct TLS 1.3 + HTTP/2 baseline
//! - Candidate (a): Shared SNI Pass-Through Proxy (PROXY v2, per-connection balancing)
//! - Candidate (b): Shared L7 Proxy terminating TLS 1.3 (local key & remote loopback TCP signer)
//! - Candidate (c): Shared SNI Pass-Through -> Per-Service Tenant Router (two-hop, zero cross-tenant plaintext)
//! - Yardstick: Off-the-shelf HAProxy 2.8 (TCP SNI pass-through & L7 TLS 1.3 + HTTP/2), when Docker is available
//!
//! Four required dimensions:
//! 1. Added per-request latency (warm H2 keep-alive & new TLS 1.3 handshakes incl. remote signer)
//! 2. Throughput per core (single-worker proxy core: conns/s and req/s)
//! 3. Load skew across 8 replicas under 1, 2, 4, and 8 long-lived multiplexed HTTP/2 connections
//! 4. Scale-from-zero hold comparison (proxy ClientHello hold vs switch SYN packet hold + timeout)

use std::env;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::Request;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2 as h2_client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio_rustls::TlsConnector;

use proxy_tier_bench::backend::{ReplicaCluster, ReplicaMode};
use proxy_tier_bench::bench_s0::run_scale_from_zero_bench;
use proxy_tier_bench::haproxy::{HaproxyInstance, HaproxyMode, probe_haproxy_version};
use proxy_tier_bench::proxies::{CandidateCStack, spawn_shared_l7_proxy, spawn_sni_passthrough};
use proxy_tier_bench::tls::{BENCH_SNI_HOST, RemoteSignerServer, TlsMaterial};

struct BenchConfig {
    skip_haproxy: bool,
    quick: bool,
}

impl BenchConfig {
    fn from_args() -> Self {
        let args: Vec<String> = env::args().skip(1).collect();
        Self {
            skip_haproxy: args.iter().any(|a| a == "--skip-haproxy"),
            quick: args.iter().any(|a| a == "--quick"),
        }
    }
}

struct LatencyStats {
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    mean_us: f64,
}

fn summarize_us(samples: &mut [f64]) -> LatencyStats {
    if samples.is_empty() {
        return LatencyStats {
            p50_us: 0.0,
            p95_us: 0.0,
            p99_us: 0.0,
            mean_us: 0.0,
        };
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let pct = |p: f64| -> f64 {
        let idx = ((n as f64) * p).ceil() as usize;
        samples[idx.saturating_sub(1).min(n - 1)]
    };
    let mean = samples.iter().sum::<f64>() / (n as f64);
    LatencyStats {
        p50_us: samples[n / 2],
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        mean_us: mean,
    }
}

async fn connect_h2_tls(
    addr: SocketAddr,
    tls: &TlsMaterial,
    client_cfg: Arc<rustls::ClientConfig>,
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
        .map_err(|e| io::Error::other(format!("tls connect to {addr}: {e}")))?;

    let mut builder = h2_client::Builder::new(TokioExecutor::new());
    builder
        .initial_connection_window_size(4 * 1024 * 1024)
        .initial_stream_window_size(1024 * 1024);

    let (sender, conn) = builder
        .handshake(TokioIo::new(tls_stream))
        .await
        .map_err(|e| io::Error::other(format!("h2 handshake to {addr}: {e}")))?;

    let handle = tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok((sender, handle))
}

async fn send_one_h2(
    sender: &mut h2_client::SendRequest<Full<Bytes>>,
    work_us: u64,
) -> io::Result<(u16, bool)> {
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
    let has_ip = resp.headers().get("x-client-ip").is_some();
    let _ = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| io::Error::other(format!("h2 body: {e}")))?;
    Ok((status, has_ip))
}

async fn bench_warm_latency(
    addr: SocketAddr,
    tls: &TlsMaterial,
    client_cfg: Arc<rustls::ClientConfig>,
    warmup: usize,
    iters: usize,
) -> io::Result<(LatencyStats, usize)> {
    let (mut sender, handle) = connect_h2_tls(addr, tls, client_cfg).await?;
    for _ in 0..warmup {
        let (st, _) = send_one_h2(&mut sender, 0).await?;
        assert_eq!(st, 200);
    }

    let mut samples = Vec::with_capacity(iters);
    let mut ip_ok = 0usize;
    for _ in 0..iters {
        let t0 = Instant::now();
        let (st, has_ip) = send_one_h2(&mut sender, 0).await?;
        assert_eq!(st, 200);
        if has_ip {
            ip_ok += 1;
        }
        samples.push(t0.elapsed().as_nanos() as f64 / 1_000.0);
    }
    drop(sender);
    handle.abort();
    Ok((summarize_us(&mut samples), ip_ok))
}

async fn bench_new_conn_latency(
    addr: SocketAddr,
    tls: &TlsMaterial,
    client_cfg: Arc<rustls::ClientConfig>,
    warmup: usize,
    iters: usize,
) -> io::Result<LatencyStats> {
    for _ in 0..warmup {
        let (mut sender, handle) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        let (st, _) = send_one_h2(&mut sender, 0).await?;
        assert_eq!(st, 200);
        drop(sender);
        handle.abort();
    }

    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let (mut sender, handle) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        let (st, _) = send_one_h2(&mut sender, 0).await?;
        assert_eq!(st, 200);
        samples.push(t0.elapsed().as_nanos() as f64 / 1_000.0);
        drop(sender);
        handle.abort();
    }
    Ok(summarize_us(&mut samples))
}

async fn bench_conns_per_sec(
    addr: SocketAddr,
    tls: &TlsMaterial,
    client_cfg: Arc<rustls::ClientConfig>,
    concurrency: usize,
    duration: Duration,
) -> io::Result<(f64, usize, LatencyStats)> {
    // Brief warmup
    for _ in 0..8 {
        let (mut sender, h) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        let _ = send_one_h2(&mut sender, 0).await?;
        drop(sender);
        h.abort();
    }

    let deadline = Instant::now() + duration;
    let start = Instant::now();
    let mut tasks = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let tls_c = tls.clone();
        let cfg_c = Arc::clone(&client_cfg);
        tasks.push(tokio::spawn(async move {
            let mut local_lats = Vec::with_capacity(512);
            while Instant::now() < deadline {
                let t0 = Instant::now();
                let Ok((mut sender, h)) = connect_h2_tls(addr, &tls_c, Arc::clone(&cfg_c)).await
                else {
                    break;
                };
                if let Ok((200, _)) = send_one_h2(&mut sender, 0).await {
                    local_lats.push(t0.elapsed().as_nanos() as f64 / 1_000.0);
                }
                drop(sender);
                h.abort();
            }
            local_lats
        }));
    }

    let mut all_lats = Vec::new();
    for t in tasks {
        if let Ok(mut v) = t.await {
            all_lats.append(&mut v);
        }
    }
    let elapsed = start.elapsed().as_secs_f64().max(1e-6);
    let total = all_lats.len();
    let cps = (total as f64) / elapsed;
    Ok((cps, total, summarize_us(&mut all_lats)))
}

async fn bench_reqs_per_sec(
    addr: SocketAddr,
    tls: &TlsMaterial,
    client_cfg: Arc<rustls::ClientConfig>,
    num_conns: usize,
    streams_per_conn: usize,
    duration: Duration,
) -> io::Result<(f64, usize, LatencyStats)> {
    let mut senders = Vec::with_capacity(num_conns);
    let mut conn_handles = Vec::with_capacity(num_conns);
    for _ in 0..num_conns {
        let (mut s, h) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        let (st, _) = send_one_h2(&mut s, 0).await?;
        assert_eq!(st, 200);
        senders.push(s);
        conn_handles.push(h);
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
                        Ok((200, _)) => lats.push(t0.elapsed().as_nanos() as f64 / 1_000.0),
                        _ => break,
                    }
                }
                lats
            }));
        }
    }

    let mut all_lats = Vec::new();
    for t in tasks {
        if let Ok(mut v) = t.await {
            all_lats.append(&mut v);
        }
    }
    let elapsed = start.elapsed().as_secs_f64().max(1e-6);
    let total = all_lats.len();
    drop(senders);
    for h in conn_handles {
        h.abort();
    }
    let rps = (total as f64) / elapsed;
    Ok((rps, total, summarize_us(&mut all_lats)))
}

struct SkewResult {
    total_reqs: u64,
    min_reqs: u64,
    max_reqs: u64,
    max_over_mean: f64,
    idle_replicas: usize,
    cv: f64,
    p50_ms: f64,
    p99_ms: f64,
    counts: Vec<u64>,
}

struct SkewParams {
    num_conns: usize,
    skewed_client_weights: bool,
    total_requests: usize,
    max_in_flight: usize,
}

async fn bench_skew_cell(
    addr: SocketAddr,
    cluster: &ReplicaCluster,
    tls: &TlsMaterial,
    client_cfg: Arc<rustls::ClientConfig>,
    params: &SkewParams,
) -> io::Result<SkewResult> {
    let SkewParams {
        num_conns,
        skewed_client_weights,
        total_requests,
        max_in_flight,
    } = *params;
    cluster.reset_stats();

    let mut senders = Vec::with_capacity(num_conns);
    let mut handles = Vec::with_capacity(num_conns);
    for _ in 0..num_conns {
        let (s, h) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        senders.push(s);
        handles.push(h);
    }

    // Build a deterministic INTERLEAVED schedule of requests across all `num_conns`
    // long-lived HTTP/2 connections so all connections drive traffic concurrently:
    // - Uniform: round-robin across `0..num_conns`.
    // - Skewed (`num_conns == 8`): smooth weighted round-robin with weights
    //   [35, 25, 7, 7, 7, 7, 6, 6] (sum = 100), modeling 2 heavy callers (gateway/batch)
    //   + 6 light callers active simultaneously.
    let mut schedule = Vec::with_capacity(total_requests);
    if skewed_client_weights && num_conns == 8 {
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

    let sem = Arc::new(Semaphore::new(max_in_flight));
    let global_seq = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::with_capacity(total_requests);

    for c_idx in schedule {
        let permit = sem.clone().acquire_owned().await.expect("sem");
        let mut sender = senders[c_idx].clone();
        let seq = global_seq.fetch_add(1, Ordering::Relaxed);
        // Deterministic heterogeneous inference profile:
        // ~14.3% (1 in 7) slow 5.0 ms requests, ~85.7% fast 0.2 ms requests.
        let work_us = if seq.is_multiple_of(7) { 5_000 } else { 200 };
        tasks.push(tokio::spawn(async move {
            let _p = permit;
            let t0 = Instant::now();
            let res = send_one_h2(&mut sender, work_us).await;
            let ms = t0.elapsed().as_secs_f64() * 1_000.0;
            match res {
                Ok((200, _)) => Some(ms),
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
    let n = counts.len() as f64;
    let sum: u64 = counts.iter().sum();
    let mean = (sum as f64) / n.max(1.0);
    let min_reqs = counts.iter().copied().min().unwrap_or(0);
    let max_reqs = counts.iter().copied().max().unwrap_or(0);
    let idle_replicas = counts.iter().filter(|&&c| c == 0).count();
    let variance = counts
        .iter()
        .map(|&c| {
            let d = (c as f64) - mean;
            d * d
        })
        .sum::<f64>()
        / n.max(1.0);
    let cv = if mean > 0.0 {
        variance.sqrt() / mean
    } else {
        0.0
    };
    let max_over_mean = if mean > 0.0 {
        (max_reqs as f64) / mean
    } else {
        0.0
    };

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
        total_reqs: sum,
        min_reqs,
        max_reqs,
        max_over_mean,
        idle_replicas,
        cv,
        p50_ms,
        p99_ms,
        counts,
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = BenchConfig::from_args();
    let tls = TlsMaterial::generate();
    let client_cfg = tls.client_config_h2();
    let remote_signer = RemoteSignerServer::start(&tls.key_pkcs8_der)?;

    let haproxy_version = if cfg.skip_haproxy {
        None
    } else {
        match probe_haproxy_version() {
            Ok(ver) => Some(ver),
            Err(reason) => {
                eprintln!("WARN: skipping HAProxy yardstick comparator: {reason}");
                None
            }
        }
    };

    println!("# Issue #101 Proxy-Tier Same-Run Benchmark Output");
    println!("protocol=TLS1.3+HTTP/2 replicas=8 proxy_worker_threads=1");
    match &haproxy_version {
        Some(v) => println!("haproxy_yardstick=\"{v}\""),
        None => println!("haproxy_yardstick=SKIPPED"),
    }
    println!();

    // Spawn 8 backend replicas in each backend listener mode (Direct, PROXY v2 + TLS, h2c).
    let direct_cluster = ReplicaCluster::spawn(8, ReplicaMode::DirectTlsH2, &tls).await?;
    let passthrough_cluster = ReplicaCluster::spawn(8, ReplicaMode::ProxyV2TlsH2, &tls).await?;
    let h2c_cluster = ReplicaCluster::spawn(8, ReplicaMode::CleartextH2c, &tls).await?;

    // Spawn Candidates (a), (b-local), (b-remote), (c-combined-1core), (c-split-1core-each).
    let cand_a = spawn_sni_passthrough(
        passthrough_cluster.addrs.clone(),
        BENCH_SNI_HOST.to_owned(),
        1,
    )?;
    let cand_b_local =
        spawn_shared_l7_proxy(h2c_cluster.addrs.clone(), tls.server_config_local_h2(), 1)?;
    let cand_b_remote = spawn_shared_l7_proxy(
        h2c_cluster.addrs.clone(),
        tls.server_config_remote_signer_h2(remote_signer.addr()),
        1,
    )?;
    let cand_c_combined = CandidateCStack::spawn_combined_single_core(
        h2c_cluster.addrs.clone(),
        BENCH_SNI_HOST.to_owned(),
        tls.server_config_local_h2(),
    )?;
    let cand_c_split = CandidateCStack::spawn_split(
        h2c_cluster.addrs.clone(),
        BENCH_SNI_HOST.to_owned(),
        tls.server_config_local_h2(),
        1,
        1,
    )?;
    let cand_c_remote = CandidateCStack::spawn_split(
        h2c_cluster.addrs.clone(),
        BENCH_SNI_HOST.to_owned(),
        tls.server_config_remote_signer_h2(remote_signer.addr()),
        1,
        1,
    )?;

    // Optionally spawn HAProxy TCP SNI and HAProxy L7 HTTP/2 containers (RAII cleaned up on drop).
    let haproxy_tcp = if haproxy_version.is_some() {
        Some(HaproxyInstance::start(
            HaproxyMode::TcpSniPassthrough,
            &passthrough_cluster.addrs,
            &tls,
        )?)
    } else {
        None
    };
    let haproxy_l7 = if haproxy_version.is_some() {
        Some(HaproxyInstance::start(
            HaproxyMode::L7TlsH2,
            &h2c_cluster.addrs,
            &tls,
        )?)
    } else {
        None
    };

    let warm_iters = if cfg.quick { 400 } else { 2_000 };
    let handshake_iters = if cfg.quick { 50 } else { 200 };
    let cps_dur = Duration::from_millis(if cfg.quick { 400 } else { 1_000 });
    let rps_dur = Duration::from_millis(if cfg.quick { 500 } else { 2_000 });
    let skew_reqs = if cfg.quick { 400 } else { 1_200 };
    let s0_samples = if cfg.quick { 3 } else { 10 };

    // =========================================================================
    // BENCH 1A: Warm Multiplexed HTTP/2 Request Latency
    // =========================================================================
    println!(
        "## BENCH 1A: Warm HTTP/2 Request Latency (sequential over warm TLS 1.3 + H2 conn, N={warm_iters})"
    );
    println!(
        "| Candidate | p50 (us) | Added p50 vs Direct (us) | p95 (us) | p99 (us) | Mean (us) | Client IP Verified |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|");

    let (direct_warm, direct_ip_ok) = bench_warm_latency(
        direct_cluster.addrs[0],
        &tls,
        Arc::clone(&client_cfg),
        50,
        warm_iters,
    )
    .await?;
    let base_p50 = direct_warm.p50_us;
    println!(
        "| direct-tls13-h2 | {:.1} | +0.0 | {:.1} | {:.1} | {:.1} | {}/{} |",
        direct_warm.p50_us,
        direct_warm.p95_us,
        direct_warm.p99_us,
        direct_warm.mean_us,
        direct_ip_ok,
        warm_iters
    );

    let mut warm_targets: Vec<(&str, SocketAddr)> = vec![
        ("(a) sni-passthrough", cand_a.addr()),
        ("(b) shared-l7-local", cand_b_local.addr()),
        (
            "(c) passthrough+tenant-router (split 1c+1c)",
            cand_c_split.entry_addr,
        ),
        (
            "(c) passthrough+tenant-router (combined 1c)",
            cand_c_combined.entry_addr,
        ),
    ];
    if let Some(ref hp) = haproxy_tcp {
        warm_targets.push(("yardstick: haproxy-tcp-sni", hp.addr()));
    }
    if let Some(ref hp) = haproxy_l7 {
        warm_targets.push(("yardstick: haproxy-l7-h2", hp.addr()));
    }

    for (name, addr) in warm_targets {
        let (st, ip_ok) =
            bench_warm_latency(addr, &tls, Arc::clone(&client_cfg), 50, warm_iters).await?;
        println!(
            "| {name} | {:.1} | {:+.1} | {:.1} | {:.1} | {:.1} | {}/{} |",
            st.p50_us,
            st.p50_us - base_p50,
            st.p95_us,
            st.p99_us,
            st.mean_us,
            ip_ok,
            warm_iters
        );
    }
    println!();

    // =========================================================================
    // BENCH 1B: New TLS 1.3 Connection Handshake + First HTTP/2 Request Latency
    // =========================================================================
    println!(
        "## BENCH 1B: New TLS 1.3 Connection + First HTTP/2 Request Latency (N={handshake_iters})"
    );
    println!(
        "| Candidate | p50 (us) | Added p50 vs Direct (us) | p95 (us) | p99 (us) | Mean (us) |"
    );
    println!("|---|---:|---:|---:|---:|---:|");

    let direct_hs = bench_new_conn_latency(
        direct_cluster.addrs[0],
        &tls,
        Arc::clone(&client_cfg),
        10,
        handshake_iters,
    )
    .await?;
    let base_hs = direct_hs.p50_us;
    println!(
        "| direct-tls13-h2 | {:.1} | +0.0 | {:.1} | {:.1} | {:.1} |",
        direct_hs.p50_us, direct_hs.p95_us, direct_hs.p99_us, direct_hs.mean_us
    );

    let mut hs_targets: Vec<(&str, SocketAddr)> = vec![
        ("(a) sni-passthrough", cand_a.addr()),
        ("(b) shared-l7-local", cand_b_local.addr()),
        ("(b) shared-l7-remote-signer", cand_b_remote.addr()),
        (
            "(c) passthrough+tenant-router (local key)",
            cand_c_split.entry_addr,
        ),
        (
            "(c) passthrough+tenant-router (remote signer)",
            cand_c_remote.entry_addr,
        ),
    ];
    if let Some(ref hp) = haproxy_tcp {
        hs_targets.push(("yardstick: haproxy-tcp-sni", hp.addr()));
    }
    if let Some(ref hp) = haproxy_l7 {
        hs_targets.push(("yardstick: haproxy-l7-h2", hp.addr()));
    }

    for (name, addr) in hs_targets {
        let st = bench_new_conn_latency(addr, &tls, Arc::clone(&client_cfg), 10, handshake_iters)
            .await?;
        println!(
            "| {name} | {:.1} | {:+.1} | {:.1} | {:.1} | {:.1} |",
            st.p50_us,
            st.p50_us - base_hs,
            st.p95_us,
            st.p99_us,
            st.mean_us
        );
    }
    println!(
        "remote_signer_rpcs_completed={}",
        remote_signer.sign_count()
    );
    println!();

    // =========================================================================
    // BENCH 2A: New TLS 1.3 Connections/sec Per Proxy Core (1 worker thread)
    // =========================================================================
    println!(
        "## BENCH 2A: New TLS 1.3 Connections/sec Per Core (proxy=1 core, 16 concurrent clients, {:?})",
        cps_dur
    );
    println!("| Candidate | Conns/s/core | Completed Conns | Loaded p50 (us) | Loaded p99 (us) |");
    println!("|---|---:|---:|---:|---:|");

    let mut cps_targets: Vec<(&str, SocketAddr)> = vec![
        (
            "direct-tls13-h2 (single replica ref)",
            direct_cluster.addrs[0],
        ),
        ("(a) sni-passthrough (1 core)", cand_a.addr()),
        ("(b) shared-l7-local (1 core)", cand_b_local.addr()),
        ("(b) shared-l7-remote-signer (1 core)", cand_b_remote.addr()),
        (
            "(c) passthrough+tenant-router (combined 1 core)",
            cand_c_combined.entry_addr,
        ),
        (
            "(c) passthrough+tenant-router (1c edge + 1c router)",
            cand_c_split.entry_addr,
        ),
    ];
    if let Some(ref hp) = haproxy_tcp {
        cps_targets.push(("yardstick: haproxy-tcp-sni (nbthread 1)", hp.addr()));
    }
    if let Some(ref hp) = haproxy_l7 {
        cps_targets.push(("yardstick: haproxy-l7-h2 (nbthread 1)", hp.addr()));
    }

    for (name, addr) in cps_targets {
        let (cps, total, st) =
            bench_conns_per_sec(addr, &tls, Arc::clone(&client_cfg), 16, cps_dur).await?;
        println!(
            "| {name} | {:.1} | {} | {:.1} | {:.1} |",
            cps, total, st.p50_us, st.p99_us
        );
    }
    println!();

    // =========================================================================
    // BENCH 2B: Multiplexed HTTP/2 Requests/sec Per Proxy Core (1 worker thread)
    // =========================================================================
    println!(
        "## BENCH 2B: Multiplexed HTTP/2 Requests/sec Per Core (proxy=1 core, 16 H2 conns x 16 streams = 256 in-flight, {:?})",
        rps_dur
    );
    println!("| Candidate | Reqs/s/core | Completed Reqs | Loaded p50 (us) | Loaded p99 (us) |");
    println!("|---|---:|---:|---:|---:|");

    let mut rps_targets: Vec<(&str, SocketAddr)> = vec![
        (
            "direct-tls13-h2 (single replica ref)",
            direct_cluster.addrs[0],
        ),
        ("(a) sni-passthrough (1 core)", cand_a.addr()),
        ("(b) shared-l7-local (1 core)", cand_b_local.addr()),
        (
            "(c) passthrough+tenant-router (combined 1 core)",
            cand_c_combined.entry_addr,
        ),
        (
            "(c) passthrough+tenant-router (1c edge + 1c router)",
            cand_c_split.entry_addr,
        ),
    ];
    if let Some(ref hp) = haproxy_tcp {
        rps_targets.push(("yardstick: haproxy-tcp-sni (nbthread 1)", hp.addr()));
    }
    if let Some(ref hp) = haproxy_l7 {
        rps_targets.push(("yardstick: haproxy-l7-h2 (nbthread 1)", hp.addr()));
    }

    for (name, addr) in rps_targets {
        let (rps, total, st) =
            bench_reqs_per_sec(addr, &tls, Arc::clone(&client_cfg), 16, 16, rps_dur).await?;
        println!(
            "| {name} | {:.1} | {} | {:.1} | {:.1} |",
            rps, total, st.p50_us, st.p99_us
        );
    }
    println!();

    // =========================================================================
    // BENCH 3: Load Skew Across 8 Replicas Under Few Long-Lived HTTP/2 Connections
    // =========================================================================
    println!(
        "## BENCH 3: Load Skew Across 8 Replicas (heterogeneous 85.7% 0.2ms + 14.3% 5.0ms, 4 slots/replica, 32 in-flight, N={skew_reqs})"
    );
    println!(
        "| Workload (H2 Conns) | Candidate | Max/Mean | Min..Max Reqs | Idle Replicas | CV | p50 (ms) | p99 (ms) | Per-Replica Distribution |"
    );
    println!("|---|---|---:|---|---:|---:|---:|---:|---|");

    let skew_cells: [(&str, usize, bool); 5] = [
        ("1 H2 conn", 1, false),
        ("2 H2 conns", 2, false),
        ("4 H2 conns", 4, false),
        ("8 H2 conns (uniform)", 8, false),
        ("8 H2 conns (skewed 35/25/40)", 8, true),
    ];

    for (cell_label, num_conns, skewed) in skew_cells {
        let mut skew_candidates: Vec<(&str, SocketAddr, &ReplicaCluster)> = vec![
            ("(a) sni-passthrough", cand_a.addr(), &passthrough_cluster),
            ("(b) shared-l7", cand_b_local.addr(), &h2c_cluster),
            (
                "(c) passthrough+tenant-router",
                cand_c_split.entry_addr,
                &h2c_cluster,
            ),
        ];
        if let Some(ref hp) = haproxy_tcp {
            skew_candidates.push((
                "yardstick: haproxy-tcp-sni",
                hp.addr(),
                &passthrough_cluster,
            ));
        }
        if let Some(ref hp) = haproxy_l7 {
            skew_candidates.push(("yardstick: haproxy-l7-h2", hp.addr(), &h2c_cluster));
        }

        for (cand_name, addr, cluster) in skew_candidates {
            let res = bench_skew_cell(
                addr,
                cluster,
                &tls,
                Arc::clone(&client_cfg),
                &SkewParams {
                    num_conns,
                    skewed_client_weights: skewed,
                    total_requests: skew_reqs,
                    max_in_flight: 32,
                },
            )
            .await?;
            assert_eq!(res.total_reqs as usize, skew_reqs);
            println!(
                "| {cell_label} | {cand_name} | {:.2}x | {}..{} | {} / 8 | {:.3} | {:.2} | {:.2} | {:?} |",
                res.max_over_mean,
                res.min_reqs,
                res.max_reqs,
                res.idle_replicas,
                res.cv,
                res.p50_ms,
                res.p99_ms,
                res.counts
            );
        }
    }
    println!();

    // =========================================================================
    // BENCH 4: Scale-From-Zero Hold Comparison
    // =========================================================================
    println!("## BENCH 4: Scale-From-Zero Hold Comparison (N={s0_samples}/cell)");
    println!(
        "| Mechanism | Clone Cold Start (ms) | p50 TTFB (ms) | p99 TTFB (ms) | Overhead Over Clone (ms) | TCP SYN RTO Stalls | Client-Visible Behavior |"
    );
    println!("|---|---:|---:|---:|---:|---:|---|");

    let s0_rows = run_scale_from_zero_bench(&tls, s0_samples).await?;
    for r in s0_rows {
        println!(
            "| {} | {} | {:.2} | {:.2} | {:+.2} | {} | {} |",
            r.mechanism,
            r.cold_start_ms,
            r.p50_ttfb_ms,
            r.p99_ttfb_ms,
            r.overhead_over_clone_p50_ms,
            r.tcp_syn_rto_stalls,
            r.client_visible_behavior
        );
    }

    Ok(())
}
