#![forbid(unsafe_code)]

//! Reproducible 3-node Raft heavy-write RSS & compaction benchmark (`RingAppend 1024 B B=64 16c`,
//! 1 GiB ring budget, 5 s per trial, 3 trials) tracking per-node `/proc/<pid>/status` `VmHWM` /
//! `VmRSS`, throughput, p50/p99 latency, and `NotLeader` redirect count.
//!
//! Run with:
//! `cargo bench -p rvisor-infra-data --bench raft_rss`

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::{CreateOrOpenReq, DataClient, DataError, ObjectKind};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-data-rss-bench-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn pid(&self) -> Option<u32> {
        self.0.as_ref().map(Child::id)
    }

    fn is_running(&mut self) -> bool {
        self.0
            .as_mut()
            .is_some_and(|c| c.try_wait().ok().flatten().is_none())
    }

    fn kill(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

struct BenchNode {
    id: u64,
    child: ChildGuard,
    client_addr: String,
}

struct BenchCluster {
    nodes: Vec<BenchNode>,
    _temp_dir: TempDirGuard,
}

impl BenchCluster {
    fn start(label: &str, durability: &str) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let dir = temp_dir.path();
        let file = |id: u64, kind: &str| dir.join(format!("node-{id}.{kind}"));
        let ids = [1u64, 2, 3];
        let mut children = Vec::new();
        for &id in &ids {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-data"));
            cmd.arg("--node-id")
                .arg(id.to_string())
                .arg("--state-dir")
                .arg(dir.join(format!("state-{id}")))
                .arg("--durability")
                .arg(durability)
                .arg("--region")
                .arg("us-east")
                .arg("--addr-file")
                .arg(file(id, "addr"))
                .arg("--raft-addr-file")
                .arg(file(id, "raft"));
            for &peer in ids.iter().filter(|&&p| p != id) {
                cmd.arg("--raft-peer").arg(format!(
                    "{peer}=@{},@{}",
                    file(peer, "raft").display(),
                    file(peer, "addr").display()
                ));
            }
            let stderr_path = file(id, "stderr");
            let stderr = fs::File::create(&stderr_path).expect("create stderr log");
            let child = cmd
                .stdout(Stdio::null())
                .stderr(stderr)
                .spawn()
                .expect("spawn rvisor-infra-data --node-id");
            children.push((ChildGuard(Some(child)), stderr_path));
        }

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut nodes = Vec::new();
        for (id, (mut child, stderr_path)) in ids.into_iter().zip(children) {
            let client_addr = loop {
                if let Ok(s) = fs::read_to_string(file(id, "addr"))
                    && !s.trim().is_empty()
                {
                    break s.trim().to_owned();
                }
                assert!(
                    child.is_running() && Instant::now() < deadline,
                    "node {id} did not publish its addr file: {}",
                    fs::read_to_string(&stderr_path).unwrap_or_default()
                );
                thread::sleep(Duration::from_millis(10));
            };
            nodes.push(BenchNode {
                id,
                child,
                client_addr,
            });
        }
        Self {
            nodes,
            _temp_dir: temp_dir,
        }
    }

    fn addrs(&self) -> Vec<String> {
        self.nodes.iter().map(|n| n.client_addr.clone()).collect()
    }

    fn sample_mem_mib(&self) -> Vec<(u64, f64, f64)> {
        self.nodes
            .iter()
            .map(|n| {
                let (hwm_kib, rss_kib) = n.child.pid().map_or((0, 0), read_proc_mem_kib);
                (n.id, hwm_kib as f64 / 1024.0, rss_kib as f64 / 1024.0)
            })
            .collect()
    }
}

/// Parse `VmHWM` and `VmRSS` (in KiB) from `/proc/<pid>/status` on Linux.
fn read_proc_mem_kib(pid: u32) -> (u64, u64) {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return (0, 0);
    };
    let mut hwm = 0u64;
    let mut rss = 0u64;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        }
    }
    (hwm, rss)
}

fn percentile(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct / 100.0).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

struct TrialResult {
    batches_per_sec: f64,
    msgs_per_sec: f64,
    mib_per_sec: f64,
    p50_us: u64,
    p99_us: u64,
    redirects: u64,
    errors: u64,
    max_vmhwm_mib: f64,
    max_vmrss_mib: f64,
    node_mem: Vec<(u64, f64, f64)>,
}

fn run_trial(trial: usize, durability: &str, duration: Duration) -> TrialResult {
    const CLIENTS: usize = 16;
    const BATCH_SIZE: usize = 64;
    const ITEM_BYTES: usize = 1024;
    const RING_MAX_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB
    const RING_CAPACITY: u64 = 2_000_000;

    let cluster = BenchCluster::start(&format!("t{trial}-{durability}"), durability);
    let addrs = cluster.addrs();

    // Find initial leader and create the shared 1 GiB ring.
    let (leader_addr, ring_id) = {
        let mut idx = 0usize;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut req = CreateOrOpenReq::named(ObjectKind::Ring, "bench", "heavy-ring");
        req.max_bytes = RING_MAX_BYTES;
        req.capacity = RING_CAPACITY;
        loop {
            assert!(Instant::now() < deadline, "no leader elected within 30s");
            let addr = addrs[idx % addrs.len()].clone();
            if let Ok(mut c) = DataClient::connect_str(&addr) {
                let _ =
                    c.set_timeouts(Some(Duration::from_secs(10)), Some(Duration::from_secs(10)));
                match c.create_or_open(&req) {
                    Ok(resp) => break (addr, resp.object_id),
                    Err(DataError::NotLeader { leader_addr, .. })
                        if !leader_addr.is_empty() && addrs.contains(&leader_addr) =>
                    {
                        if let Some(p) = addrs.iter().position(|a| *a == leader_addr) {
                            idx = p;
                        } else {
                            idx += 1;
                        }
                    }
                    Err(_) => {
                        idx += 1;
                        thread::sleep(Duration::from_millis(25));
                    }
                }
            } else {
                idx += 1;
                thread::sleep(Duration::from_millis(25));
            }
        }
    };

    let barrier = Arc::new(Barrier::new(CLIENTS + 1));
    let measure = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let mut handles = Vec::with_capacity(CLIENTS);
    for _ in 0..CLIENTS {
        let addrs = addrs.clone();
        let initial_target = leader_addr.clone();
        let barrier = Arc::clone(&barrier);
        let measure = Arc::clone(&measure);
        let stop = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let payload = vec![b'a'; ITEM_BYTES];
            let batch: Vec<&[u8]> = vec![payload.as_slice(); BATCH_SIZE];
            let mut target = initial_target;
            let mut conn: Option<DataClient> = None;
            let mut lats = Vec::with_capacity(4096);
            let mut batches = 0u64;
            let mut redirects = 0u64;
            let mut errors = 0u64;

            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                if conn.is_none() {
                    match DataClient::connect_str(&target) {
                        Ok(c) => {
                            let _ = c.set_timeouts(
                                Some(Duration::from_secs(10)),
                                Some(Duration::from_secs(10)),
                            );
                            conn = Some(c);
                        }
                        Err(_) => {
                            let pos = addrs.iter().position(|a| *a == target).unwrap_or(0);
                            target = addrs[(pos + 1) % addrs.len()].clone();
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                    }
                }
                let recording = measure.load(Ordering::Relaxed);
                let t0 = Instant::now();
                let res = conn
                    .as_mut()
                    .unwrap()
                    .ring_append_batch(ring_id, &batch, true);
                match res {
                    Ok(_) => {
                        if recording {
                            batches += 1;
                            lats.push(t0.elapsed().as_micros() as u64);
                        }
                    }
                    Err(DataError::NotLeader { leader_addr, .. }) => {
                        if recording {
                            redirects += 1;
                        }
                        conn = None;
                        if !leader_addr.is_empty() && addrs.contains(&leader_addr) {
                            target = leader_addr;
                        } else {
                            let pos = addrs.iter().position(|a| *a == target).unwrap_or(0);
                            target = addrs[(pos + 1) % addrs.len()].clone();
                        }
                    }
                    Err(_) => {
                        if recording {
                            errors += 1;
                        }
                        conn = None;
                        let pos = addrs.iter().position(|a| *a == target).unwrap_or(0);
                        target = addrs[(pos + 1) % addrs.len()].clone();
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
            (batches, redirects, errors, lats)
        }));
    }

    barrier.wait();
    thread::sleep(Duration::from_millis(200)); // warm-up
    measure.store(true, Ordering::Release);
    let t_start = Instant::now();
    thread::sleep(duration);
    stop.store(true, Ordering::Release);
    let elapsed = t_start.elapsed().as_secs_f64();

    let mut total_batches = 0u64;
    let mut total_redirects = 0u64;
    let mut total_errors = 0u64;
    let mut all_lats = Vec::new();
    for h in handles {
        let (b, r, e, l) = h.join().expect("client thread");
        total_batches += b;
        total_redirects += r;
        total_errors += e;
        all_lats.extend(l);
    }
    all_lats.sort_unstable();

    let node_mem = cluster.sample_mem_mib();
    let max_vmhwm_mib = node_mem
        .iter()
        .map(|&(_, hwm, _)| hwm)
        .fold(0.0f64, f64::max);
    let max_vmrss_mib = node_mem
        .iter()
        .map(|&(_, _, rss)| rss)
        .fold(0.0f64, f64::max);

    let batches_per_sec = total_batches as f64 / elapsed;
    let msgs_per_sec = (total_batches * BATCH_SIZE as u64) as f64 / elapsed;
    let mib_per_sec =
        (total_batches * (BATCH_SIZE * ITEM_BYTES) as u64) as f64 / (1024.0 * 1024.0) / elapsed;

    TrialResult {
        batches_per_sec,
        msgs_per_sec,
        mib_per_sec,
        p50_us: percentile(&all_lats, 50.0),
        p99_us: percentile(&all_lats, 99.0),
        redirects: total_redirects,
        errors: total_errors,
        max_vmhwm_mib,
        max_vmrss_mib,
        node_mem,
    }
}

fn bench_3node_raft_ring_append_rss_and_compaction() {
    let durability =
        std::env::var("RVISOR_RSS_BENCH_DURABILITY").unwrap_or_else(|_| "fdatasync".into());
    let secs: u64 = std::env::var("RVISOR_RSS_BENCH_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let trials: usize = std::env::var("RVISOR_RSS_BENCH_TRIALS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);

    println!(
        "=== 3-node Raft RingAppend 1024 B B=64 16c (1 GiB ring budget, durability={durability}, {secs}s x {trials} trials) ==="
    );
    let mut results = Vec::with_capacity(trials);
    for trial in 1..=trials {
        let r = run_trial(trial, &durability, Duration::from_secs(secs));
        let nodes_str: Vec<String> = r
            .node_mem
            .iter()
            .map(|(id, hwm, rss)| format!("n{id}:{hwm:.1}/{rss:.1}"))
            .collect();
        println!(
            "trial={trial} batches/s={:.1} msgs/s={:.0} mib/s={:.1} p50_us={} p99_us={} redirects={} errors={} max_vmhwm_mib={:.1} max_vmrss_mib={:.1} nodes(hwm/rss)=[{}]",
            r.batches_per_sec,
            r.msgs_per_sec,
            r.mib_per_sec,
            r.p50_us,
            r.p99_us,
            r.redirects,
            r.errors,
            r.max_vmhwm_mib,
            r.max_vmrss_mib,
            nodes_str.join(", ")
        );
        results.push(r);
    }

    let min_mib_s = results
        .iter()
        .map(|r| r.mib_per_sec)
        .fold(f64::INFINITY, f64::min);
    let max_mib_s = results.iter().map(|r| r.mib_per_sec).fold(0.0f64, f64::max);
    let min_p99 = results.iter().map(|r| r.p99_us).min().unwrap_or(0);
    let max_p99 = results.iter().map(|r| r.p99_us).max().unwrap_or(0);
    let total_redirects: u64 = results.iter().map(|r| r.redirects).sum();
    let total_errors: u64 = results.iter().map(|r| r.errors).sum();
    let min_hwm = results
        .iter()
        .map(|r| r.max_vmhwm_mib)
        .fold(f64::INFINITY, f64::min);
    let max_hwm = results
        .iter()
        .map(|r| r.max_vmhwm_mib)
        .fold(0.0f64, f64::max);
    println!(
        "SUMMARY: mib/s={min_mib_s:.1}-{max_mib_s:.1} p99_us={min_p99}-{max_p99} redirects={total_redirects} errors={total_errors} max_vmhwm_mib={min_hwm:.1}-{max_hwm:.1}"
    );
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();
    match args.as_slice() {
        [] => bench_3node_raft_ring_append_rss_and_compaction(),
        [case] if case == "bench_3node_raft_ring_append_rss_and_compaction" => {
            bench_3node_raft_ring_append_rss_and_compaction();
        }
        _ => {
            eprintln!(
                "unknown raft_rss bench argument: {}\nvalid cases: bench_3node_raft_ring_append_rss_and_compaction",
                args.join(" ")
            );
            std::process::exit(1);
        }
    }
}
