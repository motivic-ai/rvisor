//! Three-column Python SDK data benchmark:
//! native Linux | `runsc --platform=systrap` | `rvisor-warden --platform=systrap` | `rvisor worker-relay`.
//!
//! Runs the exact same staged Ubuntu `/usr/bin/python3` rootfs and the exact same Python SDK
//! workload script (`/app/bench_guest.py`) against a fresh `rvisor-infra-data` `DataServer` (or
//! `WorkerDataDaemon` for the worker-relay column) per run, rotating column order every trial.
//!
//! Run with:
//! `cargo build --release -p rvisor-warden && cargo bench -p rvisor-warden-data --bench python_data_3col`

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
#[path = "../tests/support/python_rootfs.rs"]
mod python_rootfs;

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("python_data_3col requires Linux");
}

#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("__data-server") {
        bench::serve_data(&args[2]);
        return;
    }
    if args.get(1).map(String::as_str) == Some("__worker-data-server") {
        bench::serve_worker_relay(&args[2]);
        return;
    }
    bench::run();
}

#[cfg(target_os = "linux")]
mod bench {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use rvisor_infra_data::{DataServer, DataService, ListenEndpoint};
    use rvisor_worker_data::{WorkerDataConfig, WorkerDataDaemon};

    use crate::python_rootfs::{
        ChildGuard, StagedPythonRootfs, find_warden_bin, run_bounded, run_bounded_with, temp_dir,
    };

    const DEFAULT_TRIALS: usize = 3;
    const RUN_TIMEOUT: Duration = Duration::from_secs(120);
    const RUNSC_FLAGS: [&str; 4] = [
        "--rootless",
        "--network=none",
        "--ignore-cgroups",
        "--platform=systrap",
    ];

    const METRICS: &[(&str, &str, &str)] = &[
        ("dict_put", "ops_per_s", "Dict put (ops/s)"),
        ("dict_put", "p50_us", "Dict put p50 (us)"),
        ("dict_put", "p99_us", "Dict put p99 (us)"),
        ("dict_get", "ops_per_s", "Dict get (ops/s)"),
        ("dict_get", "p50_us", "Dict get p50 (us)"),
        ("dict_get", "p99_us", "Dict get p99 (us)"),
        ("ring_append", "msgs_per_s", "Ring append B=64 (msgs/s)"),
        ("queue_pga", "msgs_per_s", "Queue put+get+ack (msgs/s)"),
        ("counter_add", "ops_per_s", "Counter add (ops/s)"),
        ("counter_add", "p50_us", "Counter add p50 (us)"),
        ("counter_add", "p99_us", "Counter add p99 (us)"),
        ("lock_acq_rel", "ops_per_s", "Lock acq+rel (ops/s)"),
        ("lock_acq_rel", "p50_us", "Lock acq+rel p50 (us)"),
        ("lock_acq_rel", "p99_us", "Lock acq+rel p99 (us)"),
    ];

    const BENCH_GUEST_SCRIPT: &str = r#"import os
import sys
import time

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

endpoint_arg = sys.argv[1]
tag = sys.argv[2]
mode = sys.argv[3]  # "all" or "relay"

if endpoint_arg == "auto":
    os.environ.pop("RVISOR_DATA_URL", None)
    data_url = None
else:
    os.environ["RVISOR_DATA_URL"] = endpoint_arg
    data_url = endpoint_arg

from rvisor import Counter, Dict, Lock, Queue, Ring
from rvisor.data_client import resolve_data_url

resolved = resolve_data_url(data_url)
if endpoint_arg == "auto":
    assert resolved == "file:///run/rvisor/data", f"expected chardev, got {resolved!r}"

NS = "py-bench"
PAYLOAD = b"x" * 64

DICT_WARMUP = 50
DICT_ITERS = 500
RING_WARMUP = 20
RING_BATCHES = 200
RING_BATCH = 64
QUEUE_WARMUP = 10
QUEUE_ROUNDS = 100
QUEUE_BATCH = 32
COUNTER_WARMUP = 50
COUNTER_ITERS = 500
LOCK_WARMUP = 20
LOCK_ITERS = 200


def pct_us(sorted_ns, pct):
    idx = min(len(sorted_ns) - 1, int(len(sorted_ns) * pct))
    return sorted_ns[idx] / 1000.0


def bench_latency(name, warmup, iters, fn):
    for i in range(warmup):
        fn(i)
    samples = [0] * iters
    t_total0 = time.perf_counter_ns()
    for i in range(iters):
        t0 = time.perf_counter_ns()
        fn(warmup + i)
        samples[i] = time.perf_counter_ns() - t0
    elapsed_s = (time.perf_counter_ns() - t_total0) / 1e9
    samples.sort()
    ops_s = iters / elapsed_s if elapsed_s > 0 else 0.0
    print(
        f"{name} ops_per_s={ops_s:.2f} p50_us={pct_us(samples, 0.50):.2f} "
        f"p99_us={pct_us(samples, 0.99):.2f}"
    )


# 1. Ring append (batch=64) - supported on both DataServer and WorkerDataDaemon
ring = Ring(f"{tag}-ring", namespace=NS, capacity=65536, codec="bytes", data_url=data_url)
ring_batch = [PAYLOAD] * RING_BATCH
for _ in range(RING_WARMUP):
    ring.append_many(ring_batch)
t0 = time.perf_counter_ns()
for _ in range(RING_BATCHES):
    ring.append_many(ring_batch)
elapsed_s = (time.perf_counter_ns() - t0) / 1e9
ring_msgs = RING_BATCHES * RING_BATCH
print(f"ring_append msgs_per_s={ring_msgs / elapsed_s:.2f}")

# 2. Queue put+get+ack (batch=32) - supported on both DataServer and WorkerDataDaemon
queue = Queue(f"{tag}-queue", namespace=NS, capacity=65536, codec="bytes", data_url=data_url)
q_batch = [PAYLOAD] * QUEUE_BATCH
for _ in range(QUEUE_WARMUP):
    queue.put_many(q_batch)
    msgs = queue.get_many(QUEUE_BATCH, timeout=0.0)
    queue.ack(*msgs)
t0 = time.perf_counter_ns()
for _ in range(QUEUE_ROUNDS):
    queue.put_many(q_batch)
    msgs = queue.get_many(QUEUE_BATCH, timeout=0.0)
    assert len(msgs) == QUEUE_BATCH, f"expected {QUEUE_BATCH} msgs, got {len(msgs)}"
    queue.ack(*msgs)
elapsed_s = (time.perf_counter_ns() - t0) / 1e9
q_msgs = QUEUE_ROUNDS * QUEUE_BATCH
print(f"queue_pga msgs_per_s={q_msgs / elapsed_s:.2f}")

if mode == "all":
    # 3. Dict put & get
    d = Dict(f"{tag}-dict", namespace=NS, codec="bytes", data_url=data_url)
    keys = [f"k{i:06d}".encode("ascii") for i in range(DICT_WARMUP + DICT_ITERS)]
    bench_latency("dict_put", DICT_WARMUP, DICT_ITERS, lambda i: d.put(keys[i], PAYLOAD))
    bench_latency("dict_get", DICT_WARMUP, DICT_ITERS, lambda i: d.get(keys[i]))

    # 4. Counter add
    c = Counter(f"{tag}-counter", namespace=NS, data_url=data_url)
    bench_latency("counter_add", COUNTER_WARMUP, COUNTER_ITERS, lambda _i: c.add(1))

    # 5. Lock acquire + release
    lk = Lock(f"{tag}-lock", namespace=NS, ttl=10.0, data_url=data_url)

    def _acq_rel(_i):
        h = lk.acquire(timeout=2.0)
        h.release()

    bench_latency("lock_acq_rel", LOCK_WARMUP, LOCK_ITERS, _acq_rel)

print(f"PYTHON_BENCH_OK mode={mode} endpoint={resolved}", flush=True)
"#;

    /// In-memory `DataServer` helper process; exits on stdin EOF.
    pub fn serve_data(sock: &str) {
        let server = DataServer::bind(
            ListenEndpoint::Unix(PathBuf::from(sock)),
            Arc::new(DataService::in_memory()),
        )
        .expect("bind data server");
        std::thread::spawn(move || {
            let _ = server.serve_forever();
        });
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
        std::process::exit(0);
    }

    /// Worker-local `WorkerDataDaemon` helper process; exits on stdin EOF.
    pub fn serve_worker_relay(sock: &str) {
        let daemon =
            WorkerDataDaemon::new(WorkerDataConfig::default()).expect("create WorkerDataDaemon");
        let handle = daemon
            .start_unix(PathBuf::from(sock))
            .expect("start WorkerDataDaemon");
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
        handle.shutdown();
        std::process::exit(0);
    }

    fn spawn_helper(mode: &str, sock: &Path) -> ChildGuard {
        let _ = fs::remove_file(sock);
        let child = Command::new(std::env::current_exe().expect("current_exe"))
            .arg(mode)
            .arg(sock)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn helper server process");
        let guard = ChildGuard(Some(child));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sock.exists() || UnixStream::connect(sock).is_err() {
            assert!(Instant::now() < deadline, "{mode} server did not come up");
            std::thread::sleep(Duration::from_millis(10));
        }
        guard
    }

    fn runsc_bin() -> PathBuf {
        std::env::var_os("RUNSC").map_or_else(|| PathBuf::from("runsc"), PathBuf::from)
    }

    fn runsc_delete_all(runsc: &Path, root_flag: &str) {
        let make_cmd = || {
            let mut c = Command::new(runsc);
            c.arg(root_flag).args(RUNSC_FLAGS);
            c
        };
        let ids = run_bounded(make_cmd().args(["list", "-quiet"]), Duration::from_secs(10))
            .unwrap_or_default();
        for id in ids.split_whitespace() {
            let _ = run_bounded(
                make_cmd().args(["delete", "-force", id]),
                Duration::from_secs(30),
            );
        }
    }

    type Sample = BTreeMap<(String, String), f64>;

    fn parse(out: &str) -> Result<Sample, String> {
        if !out.contains("PYTHON_BENCH_OK") {
            return Err(format!("guest did not finish:\n{out}"));
        }
        let mut s = Sample::new();
        for line in out.lines() {
            let mut toks = line.split_whitespace();
            let Some(name) = toks.next() else { continue };
            for tok in toks {
                if let Some((k, v)) = tok.split_once('=')
                    && let Ok(v) = v.parse::<f64>()
                {
                    s.insert((name.to_string(), k.to_string()), v);
                }
            }
        }
        Ok(s)
    }

    struct Column {
        label: String,
        samples: Vec<Sample>,
        error: Option<String>,
    }

    fn fmt_trial_line(label: &str, trial: usize, s: &Sample) -> String {
        let mut line = format!("  trial {trial} | {label:<26}");
        for (op, metric, title) in METRICS {
            if let Some(v) = s.get(&(op.to_string(), metric.to_string())) {
                line.push_str(&format!(" | {title}={v:.1}"));
            }
        }
        line
    }

    pub fn run() {
        let trials = std::env::var("RVISOR_PY_BENCH_TRIALS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_TRIALS);

        let staged =
            StagedPythonRootfs::build("rvisor-py-3col-root").expect("stage Ubuntu python3 rootfs");
        let script_host_path = staged
            .write_app_script("bench_guest.py", BENCH_GUEST_SCRIPT)
            .expect("write bench_guest.py");

        let warden_bin = find_warden_bin();
        let runsc_version = run_bounded(
            Command::new(runsc_bin()).arg("--version"),
            Duration::from_secs(10),
        )
        .map(|v| v.lines().map(str::trim).collect::<Vec<_>>().join("; "));
        let py_version_full = run_bounded(
            Command::new("/usr/bin/python3").arg("--version"),
            Duration::from_secs(10),
        )
        .map_or_else(
            |_| staged.py_version().to_string(),
            |s| s.trim().to_string(),
        );

        let state_tmp = temp_dir("rvisor-py-3col-state");

        println!(
            "=== Python SDK data primitives: native Linux | runsc | rvisor | rvisor worker-relay ==="
        );
        println!(
            "guest: stock Ubuntu /usr/bin/python3 ({py_version_full}) + rvisor Python SDK (same staged rootfs & /app/bench_guest.py in every column)"
        );
        println!(
            "server: fresh in-memory rvisor-infra-data DataServer (or WorkerDataDaemon for worker-relay) per run"
        );
        println!(
            "workload: Dict put/get (500 iters, 64B) | Ring append (200x64 msgs, 64B) | Queue put+get+ack (100x32 msgs, 64B) | Counter add (500 iters) | Lock acq+rel (200 iters)"
        );
        match &runsc_version {
            Ok(v) => println!("runsc: {} ({v})", runsc_bin().display()),
            Err(e) => println!("runsc: unavailable ({e})"),
        }
        match &warden_bin {
            Some(p) => {
                let display = p
                    .strip_prefix(crate::python_rootfs::workspace_root())
                    .unwrap_or(p);
                println!("warden: {}", display.display());
            }
            None => {
                println!("warden: unavailable (run `cargo build --release -p rvisor-warden` first)")
            }
        }
        println!("host load average at start: {}", loadavg());
        println!();

        let labels = [
            "native Linux",
            "runsc --platform=systrap",
            "rvisor --platform=systrap",
            "rvisor worker-relay",
        ];
        let mut cols: Vec<Column> = labels
            .iter()
            .map(|l| Column {
                label: (*l).to_string(),
                samples: Vec::new(),
                error: None,
            })
            .collect();

        let n = cols.len();
        let seed = order_seed();
        let base = shuffled(n, seed);
        println!("order seed: {seed} (set RVISOR_PY_BENCH_SEED to repeat it)");

        for trial in 1..=trials {
            let order: Vec<usize> = (0..n).map(|k| base[(k + trial - 1) % n]).collect();
            println!(
                "trial {trial} order: {}",
                order
                    .iter()
                    .map(|&i| cols[i].label.as_str())
                    .collect::<Vec<_>>()
                    .join(" -> ")
            );
            for i in order {
                let col = &mut cols[i];
                if col.error.is_some() {
                    continue;
                }
                let tag = format!("t{trial}-c{i}");
                let sock_name = format!("{tag}.sock");
                // Place socket inside staged rootfs `/tmp/` so `runsc do -root <staged>` can open it.
                let sock_in_root = staged.root().join("tmp").join(&sock_name);
                let sock_guest_url = format!("unix:///tmp/{sock_name}");
                let sock_host_url = format!("unix://{}", sock_in_root.display());

                let (server_guard, res) = match i {
                    0 => {
                        let srv = spawn_helper("__data-server", &sock_in_root);
                        let r = run_bounded(
                            Command::new("/usr/bin/python3")
                                .args(["-I", "-B"])
                                .arg(&script_host_path)
                                .args([&sock_host_url, &tag, "all"]),
                            RUN_TIMEOUT,
                        )
                        .and_then(|o| parse(&o));
                        (Some(srv), r)
                    }
                    1 => match &runsc_version {
                        Ok(_) => {
                            let srv = spawn_helper("__data-server", &sock_in_root);
                            let runsc = runsc_bin();
                            let state_dir = state_tmp.path().join(format!("runsc-{tag}"));
                            let root_flag = format!("--root={}", state_dir.display());
                            let r = run_bounded_with(
                                Command::new(&runsc)
                                    .arg(&root_flag)
                                    .args(RUNSC_FLAGS)
                                    .args(["--host-uds=open", "do", "-quiet", "-root"])
                                    .arg(staged.root())
                                    .args([
                                        "-cwd",
                                        "/",
                                        "/usr/bin/python3",
                                        "-I",
                                        "-B",
                                        "/app/bench_guest.py",
                                        &sock_guest_url,
                                        &tag,
                                        "all",
                                    ]),
                                RUN_TIMEOUT,
                                || runsc_delete_all(&runsc, &root_flag),
                            )
                            .and_then(|o| parse(&o));
                            (Some(srv), r)
                        }
                        Err(e) => (None, Err(format!("runsc unavailable: {e}"))),
                    },
                    2 => match &warden_bin {
                        Some(warden) => {
                            let srv = spawn_helper("__data-server", &sock_in_root);
                            let r = run_bounded(
                                Command::new(warden)
                                    .args(["--platform", "systrap", "--rootfs"])
                                    .arg(staged.root())
                                    .arg("--data-socket")
                                    .arg(&sock_in_root)
                                    .args([
                                        "--data-namespace",
                                        "py-bench",
                                        "--run",
                                        "/usr/bin/python3",
                                        "--",
                                        "-I",
                                        "-B",
                                        "/app/bench_guest.py",
                                        "auto",
                                        &tag,
                                        "all",
                                    ]),
                                RUN_TIMEOUT,
                            )
                            .and_then(|o| parse(&o));
                            (Some(srv), r)
                        }
                        None => (
                            None,
                            Err("rvisor-warden binary not found; build with --release".into()),
                        ),
                    },
                    _ => match &warden_bin {
                        Some(warden) => {
                            let srv = spawn_helper("__worker-data-server", &sock_in_root);
                            let r = run_bounded(
                                Command::new(warden)
                                    .args(["--platform", "systrap", "--rootfs"])
                                    .arg(staged.root())
                                    .arg("--data-worker-socket")
                                    .arg(&sock_in_root)
                                    .args([
                                        "--job-id",
                                        "job-0000000000000001",
                                        "--data-namespace",
                                        "py-bench",
                                        "--run",
                                        "/usr/bin/python3",
                                        "--",
                                        "-I",
                                        "-B",
                                        "/app/bench_guest.py",
                                        "auto",
                                        &tag,
                                        "relay",
                                    ]),
                                RUN_TIMEOUT,
                            )
                            .and_then(|o| parse(&o));
                            (Some(srv), r)
                        }
                        None => (
                            None,
                            Err("rvisor-warden binary not found; build with --release".into()),
                        ),
                    },
                };
                drop(server_guard);
                let _ = fs::remove_file(&sock_in_root);

                match res {
                    Ok(s) => {
                        println!("{}", fmt_trial_line(&col.label, trial, &s));
                        col.samples.push(s);
                    }
                    Err(e) => {
                        println!("  trial {trial} | {:<26} | unavailable: {e}", col.label);
                        col.error = Some(e.lines().next().unwrap_or("").to_string());
                    }
                }
            }
            println!();
        }

        println!("=== Summary: median [min-max] over {trials} trials ===");
        let mut header = format!("| {:<28} |", "metric");
        for col in &cols {
            header.push_str(&format!(" {} |", col.label));
        }
        println!("{header}");
        println!("|{}", "---|".repeat(cols.len() + 1));
        for (op, metric, title) in METRICS {
            let mut row = format!("| {title:<28} |");
            for col in &cols {
                let mut v: Vec<f64> = col
                    .samples
                    .iter()
                    .filter_map(|s| s.get(&(op.to_string(), metric.to_string())))
                    .copied()
                    .collect();
                if v.is_empty() {
                    row.push_str(" — |");
                    continue;
                }
                v.sort_by(f64::total_cmp);
                row.push_str(&format!(
                    " {:.1} [{:.1}-{:.1}] |",
                    v[v.len() / 2],
                    v[0],
                    v[v.len() - 1]
                ));
            }
            println!("{row}");
        }
        println!(
            "Note: rvisor worker-relay (WorkerRelayDataFile over rvisor-ring shared memory) serves Ring and Queue; Dict/Counter/Lock are regional-only."
        );
        for col in &cols {
            if let Some(e) = &col.error {
                println!("{}: empty ({e})", col.label);
            }
        }
        println!("host load average at end: {}", loadavg());
    }

    fn order_seed() -> u64 {
        std::env::var("RVISOR_PY_BENCH_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(1, |d| d.as_nanos() as u64)
            })
    }

    fn shuffled(n: usize, seed: u64) -> Vec<usize> {
        let mut x = seed | 1;
        let mut v: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.swap(i, (x % (i as u64 + 1)) as usize);
        }
        v
    }

    fn loadavg() -> String {
        fs::read_to_string("/proc/loadavg").map_or_else(|e| e.to_string(), |s| s.trim().to_string())
    }
}
