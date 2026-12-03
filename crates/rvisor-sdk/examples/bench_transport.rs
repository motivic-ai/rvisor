#![forbid(unsafe_code)]

//! Reproducible loopback benchmark comparing HTTP/1.1 keep-alive connection reuse
//! vs fresh TCP connection per request for `rvisor-sdk`.
//!
//! Uses a blocking `TcpListener::accept` loop backed by a pre-spawned worker thread
//! pool and pre-encoded single-write responses so neither mode suffers artificial
//! accept-polling sleep or per-connection server thread-creation bias.
//!
//! Run in release mode:
//! ```sh
//! cargo run --release -p rvisor-sdk --example bench_transport
//! ```

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_sdk::{Client, ClientConfig, CreateSandboxRequest, JobTier};

const CREATE_JSON: &str = r#"{"job_id":"job-0000000000000001","state":"running","worker_id":1,"attempt":1,"epoch":1,"control_endpoint":"sim://worker-1/0:1","tier":"on-demand","preemption_outcome":"move"}"#;
const HEALTH_JSON: &str = r#"{"status":"ok"}"#;
const NOT_FOUND_JSON: &str = r#"{"error":"not_found"}"#;

struct PrebuiltResponses {
    health_ka: Vec<u8>,
    health_close: Vec<u8>,
    create_ka: Vec<u8>,
    create_close: Vec<u8>,
    not_found: Vec<u8>,
}

impl PrebuiltResponses {
    fn new() -> Self {
        let make = |status: &str, conn: &str, body: &str| -> Vec<u8> {
            format!(
                "{status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        };
        Self {
            health_ka: make("HTTP/1.1 200 OK", "keep-alive", HEALTH_JSON),
            health_close: make("HTTP/1.1 200 OK", "close", HEALTH_JSON),
            create_ka: make("HTTP/1.1 201 Created", "keep-alive", CREATE_JSON),
            create_close: make("HTTP/1.1 201 Created", "close", CREATE_JSON),
            not_found: make("HTTP/1.1 404 Not Found", "close", NOT_FOUND_JSON),
        }
    }
}

struct ConnQueue {
    queue: Mutex<VecDeque<TcpStream>>,
    cvar: Condvar,
}

struct BenchServer {
    addr: SocketAddr,
    accepted_connections: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    queue: Arc<ConnQueue>,
    accept_handle: Option<JoinHandle<()>>,
    worker_handles: Vec<JoinHandle<()>>,
}

impl BenchServer {
    fn start(worker_threads: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("local_addr");

        let accepted_connections = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(ConnQueue {
            queue: Mutex::new(VecDeque::new()),
            cvar: Condvar::new(),
        });

        let responses = Arc::new(PrebuiltResponses::new());
        let mut worker_handles = Vec::with_capacity(worker_threads);
        for _ in 0..worker_threads {
            let q = Arc::clone(&queue);
            let stop = Arc::clone(&shutdown);
            let resps = Arc::clone(&responses);
            worker_handles.push(thread::spawn(move || {
                loop {
                    let stream = {
                        let mut guard = q.queue.lock().unwrap();
                        while guard.is_empty() && !stop.load(Ordering::Acquire) {
                            guard = q.cvar.wait(guard).unwrap();
                        }
                        if stop.load(Ordering::Acquire) && guard.is_empty() {
                            return;
                        }
                        guard.pop_front()
                    };
                    if let Some(s) = stream {
                        serve_connection(s, &stop, &resps);
                    }
                }
            }));
        }

        let acc = Arc::clone(&accepted_connections);
        let stop = Arc::clone(&shutdown);
        let q = Arc::clone(&queue);
        let accept_handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                match incoming {
                    Ok(stream) => {
                        acc.fetch_add(1, Ordering::Relaxed);
                        let mut guard = q.queue.lock().unwrap();
                        guard.push_back(stream);
                        q.cvar.notify_one();
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            accepted_connections,
            shutdown,
            queue,
            accept_handle: Some(accept_handle),
            worker_handles,
        }
    }

    fn reset_accepted(&self) -> u64 {
        self.accepted_connections.swap(0, Ordering::SeqCst)
    }
}

impl Drop for BenchServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        self.queue.cvar.notify_all();
        if let Some(h) = self.accept_handle.take() {
            let _ = h.join();
        }
        for h in self.worker_handles.drain(..) {
            let _ = h.join();
        }
    }
}

fn serve_connection(stream: TcpStream, shutdown: &AtomicBool, resps: &PrebuiltResponses) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut reader = BufReader::with_capacity(8192, stream);
    let mut line = String::with_capacity(128);
    let mut body_buf = Vec::new();

    while !shutdown.load(Ordering::Relaxed) {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }

        let mut parts = line.split_whitespace();
        let is_get = parts.next() == Some("GET");
        let path = parts.next().unwrap_or("");
        let is_health = is_get && path == "/healthz";
        let is_create = !is_get && path.starts_with("/v1/sandboxes");

        let mut content_length = 0usize;
        let mut close_conn = false;
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => return,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse::<usize>().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("connection")
                            && v.to_ascii_lowercase().contains("close")
                        {
                            close_conn = true;
                        }
                    }
                }
                Err(_) => return,
            }
        }

        if content_length > 0 {
            body_buf.resize(content_length, 0);
            if reader.read_exact(&mut body_buf).is_err() {
                return;
            }
        }

        let resp: &[u8] = if is_health {
            if close_conn {
                &resps.health_close
            } else {
                &resps.health_ka
            }
        } else if is_create {
            if close_conn {
                &resps.create_close
            } else {
                &resps.create_ka
            }
        } else {
            close_conn = true;
            &resps.not_found
        };

        if reader.get_mut().write_all(resp).is_err() {
            return;
        }
        if close_conn {
            break;
        }
    }
}

struct Stats {
    total: Duration,
    req_per_sec: f64,
    mean_us: f64,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    conns: u64,
}

fn summarize(mut samples_ns: Vec<u64>, total: Duration, conns: u64) -> Stats {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let sum_ns: u128 = samples_ns.iter().map(|&x| u128::from(x)).sum();
    let mean_us = (sum_ns as f64 / n as f64) / 1000.0;
    let pct = |p: f64| -> f64 {
        let idx = (((n as f64) * p).ceil() as usize)
            .saturating_sub(1)
            .min(n - 1);
        samples_ns[idx] as f64 / 1000.0
    };
    Stats {
        total,
        req_per_sec: (n as f64) / total.as_secs_f64(),
        mean_us,
        p50_us: pct(0.50),
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        conns,
    }
}

fn bench_seq_health(server: &BenchServer, keep_alive: bool, warmup: usize, iters: usize) -> Stats {
    let url = format!("http://{}", server.addr);
    let client = Client::new(ClientConfig::new(url).with_keep_alive(keep_alive)).unwrap();
    for _ in 0..warmup {
        assert!(client.health().unwrap().is_ok());
    }
    server.reset_accepted();
    let mut samples = Vec::with_capacity(iters);
    let start = Instant::now();
    for _ in 0..iters {
        let t0 = Instant::now();
        let h = client.health().unwrap();
        let dt = t0.elapsed().as_nanos() as u64;
        assert!(h.is_ok());
        samples.push(dt);
    }
    let total = start.elapsed();
    let conns = server.reset_accepted();
    summarize(samples, total, conns)
}

fn bench_seq_create(server: &BenchServer, keep_alive: bool, warmup: usize, iters: usize) -> Stats {
    let url = format!("http://{}", server.addr);
    let client = Client::new(ClientConfig::new(url).with_keep_alive(keep_alive)).unwrap();
    let req = CreateSandboxRequest::new()
        .with_request_id([0x42; 16])
        .with_image("demo/spinloop:latest")
        .with_tier(JobTier::OnDemand)
        .with_cpu_millis(1000)
        .with_memory_mib(256);

    for _ in 0..warmup {
        assert_eq!(client.create_sandbox(&req).unwrap().job_id.sequence, 1);
    }
    server.reset_accepted();
    let mut samples = Vec::with_capacity(iters);
    let start = Instant::now();
    for _ in 0..iters {
        let t0 = Instant::now();
        let sb = client.create_sandbox(&req).unwrap();
        let dt = t0.elapsed().as_nanos() as u64;
        assert_eq!(sb.job_id.sequence, 1);
        samples.push(dt);
    }
    let total = start.elapsed();
    let conns = server.reset_accepted();
    summarize(samples, total, conns)
}

fn bench_concurrent_health(
    server: &BenchServer,
    keep_alive: bool,
    threads: usize,
    per_thread: usize,
) -> Stats {
    let url = format!("http://{}", server.addr);
    let client = Arc::new(Client::new(ClientConfig::new(url).with_keep_alive(keep_alive)).unwrap());
    let warm: Vec<_> = (0..threads)
        .map(|_| {
            let c = Arc::clone(&client);
            thread::spawn(move || {
                for _ in 0..20 {
                    assert!(c.health().unwrap().is_ok());
                }
            })
        })
        .collect();
    for h in warm {
        h.join().unwrap();
    }
    server.reset_accepted();

    let start = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let c = Arc::clone(&client);
            thread::spawn(move || {
                let mut local = Vec::with_capacity(per_thread);
                for _ in 0..per_thread {
                    let t0 = Instant::now();
                    let h = c.health().unwrap();
                    let dt = t0.elapsed().as_nanos() as u64;
                    assert!(h.is_ok());
                    local.push(dt);
                }
                local
            })
        })
        .collect();

    let mut all = Vec::with_capacity(threads * per_thread);
    for h in handles {
        all.extend(h.join().unwrap());
    }
    let total = start.elapsed();
    let conns = server.reset_accepted();
    summarize(all, total, conns)
}

fn print_row(label: &str, mode: &str, s: &Stats) {
    println!(
        "{label:<28} | {mode:<10} | {:>9.1} req/s | mean {:>6.1} us | p50 {:>6.1} us | p95 {:>6.1} us | p99 {:>6.1} us | total {:>6.1} ms | tcp_conns={}",
        s.req_per_sec,
        s.mean_us,
        s.p50_us,
        s.p95_us,
        s.p99_us,
        s.total.as_secs_f64() * 1000.0,
        s.conns,
    );
}

fn main() {
    let server = BenchServer::start(8);
    println!(
        "Loopback server bound on http://{} (8 pre-warmed worker threads, blocking accept)",
        server.addr
    );
    println!();

    let seq_iters = 5_000;
    let warmup = 200;

    let h_ka = bench_seq_health(&server, true, warmup, seq_iters);
    let h_fr = bench_seq_health(&server, false, warmup, seq_iters);
    print_row("1T GET /healthz (5000)", "keep-alive", &h_ka);
    print_row("1T GET /healthz (5000)", "fresh-tcp", &h_fr);

    let c_ka = bench_seq_create(&server, true, warmup, seq_iters);
    let c_fr = bench_seq_create(&server, false, warmup, seq_iters);
    print_row("1T POST /v1/sandboxes (5000)", "keep-alive", &c_ka);
    print_row("1T POST /v1/sandboxes (5000)", "fresh-tcp", &c_fr);

    let m_ka = bench_concurrent_health(&server, true, 4, 2_500);
    let m_fr = bench_concurrent_health(&server, false, 4, 2_500);
    print_row("4T GET /healthz (10000)", "keep-alive", &m_ka);
    print_row("4T GET /healthz (10000)", "fresh-tcp", &m_fr);

    println!();
    println!(
        "Speedups (keep-alive vs fresh-tcp): 1T health={:.2}x, 1T create={:.2}x, 4T health={:.2}x",
        h_ka.req_per_sec / h_fr.req_per_sec,
        c_ka.req_per_sec / c_fr.req_per_sec,
        m_ka.req_per_sec / m_fr.req_per_sec,
    );
}
