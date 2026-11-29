#![forbid(unsafe_code)]

//! Same-run loopback benchmark of the `rvisor-sdk` sandbox lifecycle calls over HTTP/1.1
//! keep-alive vs `RVRP` v2 against one real `rvisor-infra-api --rpc-listen` process.
//!
//! Arms (identical server, interleaved per workload):
//! - `http`: `Client` with only an `http://` URL (pooled keep-alive).
//! - `rvrp`: `Client` with an `rvrp://` URL (SDK default: pooled blocking `SyncClientConn`).
//! - `rvrp-mux`: raw `rvisor_rpc::ClientConn` (one multiplexed connection + I/O thread), the
//!   transport the SDK uses for TLS; included to justify the plaintext default.
//!
//! ```sh
//! cargo build --release --bin rvisor-infra-api && \
//!   cargo run --release -p rvisor-sdk --example bench_rpc -- [--iters 20000] [--create-iters 800] [--threads 16]
//! ```

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_rpc::edge::{EdgeServiceClient, GetSandboxRequest};
use rvisor_rpc::{CallOptions, ClientConn, ClientConnectConfig};
use rvisor_sdk::{Client, ClientConfig, CreateSandboxRequest, JobId};

const API_KEY: &str = "rvk_bench_rpc_key";

struct Api {
    child: Child,
    http: String,
    rpc: SocketAddr,
    dir: PathBuf,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start_api() -> Api {
    let exe = std::env::current_exe().unwrap();
    let bin = exe
        .ancestors()
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n == "release" || n == "debug")
        })
        .map(|p| p.join("rvisor-infra-api"))
        .filter(|p| p.is_file())
        .expect("build first: cargo build --release --bin rvisor-infra-api");
    let dir = std::env::temp_dir().join(format!("rvisor-bench-rpc-{}", std::process::id()));
    let mut child = Command::new(bin)
        .args(["--listen", "127.0.0.1:0", "--rpc-listen", "127.0.0.1:0"])
        .arg("--state-dir")
        .arg(dir.join("state"))
        .args(["--api-key", API_KEY])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-infra-api");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let (mut http, mut rpc) = (None, None);
    while http.is_none() || rpc.is_none() {
        let line = lines.next().expect("api exited").unwrap();
        if let Some(a) = line.strip_prefix("listening=") {
            http = Some(format!("http://{a}"));
        } else if let Some(a) = line.strip_prefix("rpc_listen=") {
            rpc = Some(a.parse().unwrap());
        }
    }
    Api {
        child,
        http: http.unwrap(),
        rpc: rpc.unwrap(),
        dir,
    }
}

struct Stats {
    rps: f64,
    p50: f64,
    p95: f64,
    p99: f64,
    mean: f64,
}

fn summarize(mut ns: Vec<u64>, total: Duration) -> Stats {
    ns.sort_unstable();
    let us = |q: f64| ns[((ns.len() - 1) as f64 * q) as usize] as f64 / 1000.0;
    Stats {
        rps: ns.len() as f64 / total.as_secs_f64(),
        p50: us(0.50),
        p95: us(0.95),
        p99: us(0.99),
        mean: ns.iter().sum::<u64>() as f64 / ns.len() as f64 / 1000.0,
    }
}

fn spread<F>(threads: usize, per: usize, op: &Arc<F>) -> Vec<u64>
where
    F: Fn() + Send + Sync + 'static,
{
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let op = Arc::clone(op);
            thread::spawn(move || {
                (0..per)
                    .map(|_| {
                        let s = Instant::now();
                        op();
                        s.elapsed().as_nanos() as u64
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect()
}

/// Run `op` `iters` times split across `threads` threads, after a warm-up on the same
/// thread count so every pooled connection exists before timing starts.
fn run<F>(threads: usize, iters: usize, op: F) -> Stats
where
    F: Fn() + Send + Sync + 'static,
{
    let op = Arc::new(op);
    spread(threads, 50, &op);
    let t0 = Instant::now();
    let ns = spread(threads, iters / threads, &op);
    summarize(ns, t0.elapsed())
}

fn row(workload: &str, arm: &str, s: &Stats) {
    println!(
        "{workload:<22} | {arm:<9} | {:>9.0} req/s | mean {:>7.1} us | p50 {:>7.1} us | p95 {:>7.1} us | p99 {:>7.1} us",
        s.rps, s.mean, s.p50, s.p95, s.p99
    );
}

fn arg(name: &str, default: usize) -> usize {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map_or(default, |v| v.parse().expect("numeric flag"))
}

fn main() {
    let iters = arg("--iters", 20000);
    let threads = arg("--threads", 16);
    let api = start_api();
    let http = Arc::new(Client::new(ClientConfig::new(&api.http).with_api_key(API_KEY)).unwrap());
    let rvrp = Arc::new(
        Client::new(ClientConfig::new(format!("rvrp://{}", api.rpc)).with_api_key(API_KEY))
            .unwrap(),
    );
    let mux = Arc::new(EdgeServiceClient::new(
        ClientConn::connect(api.rpc, ClientConnectConfig::default()).unwrap(),
    ));
    let opts = Arc::new(CallOptions::with_auth(API_KEY));

    let id: JobId = rvrp
        .create_sandbox(&CreateSandboxRequest::new().with_wait_ready(false))
        .unwrap()
        .job_id;
    let get = GetSandboxRequest {
        job_shard: id.shard,
        job_seq: id.sequence,
    };
    let create = CreateSandboxRequest::new().with_wait_ready(false);

    println!(
        "iters={iters} threads={threads} server=rvisor-infra-api (state-dir backend, api key)"
    );
    for (workload, n) in [("GetSandbox", 1), ("GetSandbox", threads)] {
        let label = format!("{n}T {workload}");
        let c = Arc::clone(&http);
        row(
            &label,
            "http",
            &run(n, iters, move || {
                c.get_sandbox(id).unwrap();
            }),
        );
        let c = Arc::clone(&rvrp);
        row(
            &label,
            "rvrp",
            &run(n, iters, move || {
                c.get_sandbox(id).unwrap();
            }),
        );
        let (m, o, g) = (Arc::clone(&mux), Arc::clone(&opts), get.clone());
        row(
            &label,
            "rvrp-mux",
            &run(n, iters, move || {
                m.get_sandbox(&g, &o).unwrap();
            }),
        );
    }
    let create_iters = arg("--create-iters", 800);
    for n in [1, threads] {
        let label = format!("{n}T CreateSandbox");
        let (c, r) = (Arc::clone(&http), create.clone());
        row(
            &label,
            "http",
            &run(n, create_iters, move || {
                c.create_sandbox(&r).unwrap();
            }),
        );
        let (c, r) = (Arc::clone(&rvrp), create.clone());
        row(
            &label,
            "rvrp",
            &run(n, create_iters, move || {
                c.create_sandbox(&r).unwrap();
            }),
        );
    }
}
