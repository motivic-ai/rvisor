#![forbid(unsafe_code)]

//! Pre-sleep spin-policy benchmark for `rvisor-worker-data` and `rvisor-warden-data` (Issue #1533).
//!
//! Measures four workloads in one invocation, interleaved by round (5 rounds in full mode):
//! - (a) Empty-ring spin duration (`RingConsumer::pop_blocking` with nothing arriving).
//! - (b) Local in-memory relay RPC (`WardenDataClient::ring_append` against an in-process
//!   `WorkerDataDaemon` over `rvisor_ring::RingPair`), symmetric across 1, 2, 8, and 32
//!   concurrent clients on separate connections plus an asymmetric client-vs-relay check.
//! - (c) Blocking `get` on the same-worker direct queue (`LocalShmQueueConsumer::pop_blocking`)
//!   with a producer pacing at 10 us, 100 us, 1 ms, and 10 ms intervals.
//! - (d) Forwarded upstream RPC (`WardenDataClient::upstream_relay`) against an in-process
//!   fixed-delay stand-in (`100 us` and `1 ms` sleep, no real `rvisor-infra-data` network).
//!
//! Run full benchmark (release):
//! ```sh
//! cargo bench -p rvisor-worker-data --bench ring_spin
//! ```
//!
//! Old defaults against new, interleaved by round (the forwarded request at four delays, with
//! two variants that tell the receive spin's effect from the client's):
//! ```sh
//! cargo bench -p rvisor-worker-data --bench ring_spin -- --compare-defaults --rounds 100
//! ```
//!
//! Run quick smoke check:
//! ```sh
//! cargo bench -p rvisor-worker-data --bench ring_spin -- --smoke
//! ```

#[allow(dead_code, unused_imports)]
#[path = "../../rvisor-warden-data/src/lib.rs"]
pub mod warden_data;

use std::fs;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_ring::{
    RingConfig, RingError, RingPair, SPIN_CLOCK_CHECK_INTERVAL, ShmRing, SpinPolicy,
};
use rvisor_worker_data::{
    DEFAULT_DATA_SPIN_BUDGET, DEFAULT_SHM_QUEUE_SPIN_ITERS, LocalShmQueueConsumer,
    LocalShmQueueProducer, UpstreamDataRelay, WorkerDataConfig, WorkerDataDaemon, WorkerDataError,
    create_local_shm_queue, default_data_ring_pair_config, default_shm_queue_ring_config,
};

use warden_data::proto::{
    MIN_WORKER_DATA_PROTO_VERSION, WORKER_DATA_PROTO_VERSION, encode_hello_into,
    encode_upstream_relay_into,
};
use warden_data::{DEFAULT_WARDEN_SPIN_BUDGET, WardenDataClient};

const FULL_ROUNDS: usize = 5;
const SMOKE_ROUNDS: usize = 1;

const ALL_POLICIES: &[(&str, SpinPolicy)] = &[
    ("iter=0", SpinPolicy::Iters(0)),
    ("iter=64", SpinPolicy::Iters(64)),
    ("iter=256", SpinPolicy::Iters(256)),
    ("iter=1024", SpinPolicy::Iters(1024)),
    ("iter=4096", SpinPolicy::Iters(4096)),
    ("iter=16384", SpinPolicy::Iters(16384)),
    ("time=5us", SpinPolicy::Duration(Duration::from_micros(5))),
    ("time=20us", SpinPolicy::Duration(Duration::from_micros(20))),
    ("time=50us", SpinPolicy::Duration(Duration::from_micros(50))),
];

const PART_A_POLICIES: &[(&str, SpinPolicy)] = &[
    ("iter=64", SpinPolicy::Iters(64)),
    ("iter=256", SpinPolicy::Iters(256)),
    ("iter=1024", SpinPolicy::Iters(1024)),
    ("iter=4096", SpinPolicy::Iters(4096)),
    ("iter=16384", SpinPolicy::Iters(16384)),
    ("time=5us", SpinPolicy::Duration(Duration::from_micros(5))),
    ("time=20us", SpinPolicy::Duration(Duration::from_micros(20))),
    ("time=50us", SpinPolicy::Duration(Duration::from_micros(50))),
];

const ASYM_PAIRS: &[(&str, SpinPolicy, SpinPolicy)] = &[
    (
        "c=1024/r=1024",
        SpinPolicy::Iters(1024),
        SpinPolicy::Iters(1024),
    ),
    ("c=1024/r=0", SpinPolicy::Iters(1024), SpinPolicy::Iters(0)),
    ("c=0/r=1024", SpinPolicy::Iters(0), SpinPolicy::Iters(1024)),
    (
        "c=20us/r=20us",
        SpinPolicy::Duration(Duration::from_micros(20)),
        SpinPolicy::Duration(Duration::from_micros(20)),
    ),
    (
        "c=20us/r=0",
        SpinPolicy::Duration(Duration::from_micros(20)),
        SpinPolicy::Iters(0),
    ),
    (
        "c=0/r=20us",
        SpinPolicy::Iters(0),
        SpinPolicy::Duration(Duration::from_micros(20)),
    ),
    (
        "c=5us/r=5us",
        SpinPolicy::Duration(Duration::from_micros(5)),
        SpinPolicy::Duration(Duration::from_micros(5)),
    ),
    (
        "c=5us/r=0",
        SpinPolicy::Duration(Duration::from_micros(5)),
        SpinPolicy::Iters(0),
    ),
];

#[derive(Clone, Copy)]
struct BenchConfig {
    smoke: bool,
    rounds: usize,
    part_a_trials: usize,
    part_b_clients: &'static [usize],
    part_b_asym_clients: &'static [usize],
    part_b_warmup: usize,
    part_c_warmup: usize,
    part_d_warmup: usize,
}

impl BenchConfig {
    fn full() -> Self {
        Self {
            smoke: false,
            rounds: FULL_ROUNDS,
            part_a_trials: 250,
            part_b_clients: &[1, 2, 8, 32],
            part_b_asym_clients: &[1, 32],
            part_b_warmup: 100,
            part_c_warmup: 5,
            part_d_warmup: 5,
        }
    }

    fn smoke() -> Self {
        Self {
            smoke: true,
            rounds: SMOKE_ROUNDS,
            part_a_trials: 5,
            part_b_clients: &[1, 2],
            part_b_asym_clients: &[1],
            part_b_warmup: 5,
            part_c_warmup: 2,
            part_d_warmup: 2,
        }
    }

    fn part_b_ops_per_client(&self, clients: usize) -> usize {
        if self.smoke {
            return 20;
        }
        match clients {
            1 => 5_000,
            2 => 2_500,
            8 => 1_500,
            _ => 1_500,
        }
    }

    fn part_c_msgs(&self, interval_us: u64) -> usize {
        if self.smoke {
            return match interval_us {
                10 => 10,
                100 => 5,
                1_000 => 3,
                _ => 2,
            };
        }
        match interval_us {
            10 => 1_500,
            100 => 400,
            1_000 => 100,
            _ => 25,
        }
    }

    fn part_d_reqs(&self, delay_us: u64) -> usize {
        if self.smoke {
            return match delay_us {
                100 => 5,
                _ => 3,
            };
        }
        match delay_us {
            100 | 250 | 500 => 300,
            _ => 60,
        }
    }
}

/// Read current thread's CPU execution time in nanoseconds after forcing a scheduler
/// `update_curr()` via `thread::yield_now()`.
///
/// Linux only updates `/proc/thread-self/sched`'s `se.sum_exec_runtime` on a tick or context
/// switch; without a yield, short non-blocking spin loops can report 0 ns.
///
/// Prefers `/proc/thread-self/sched` (`se.sum_exec_runtime`, nanosecond precision) and
/// falls back to `/proc/thread-self/stat` (`utime + stime` at 100 Hz) if unavailable.
fn current_thread_cpu_ns() -> u64 {
    #[cfg(target_os = "linux")]
    {
        thread::yield_now();
        if let Some(ns) = read_sched_exec_runtime_ns("/proc/thread-self/sched") {
            return ns;
        }
        read_stat_cpu_ns("/proc/thread-self/stat").unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Wait until all listed threads enter sleeping state (`'S'` in `/proc/self/task/<tid>/stat`),
/// up to `timeout`, so Linux flushes each thread's `se.sum_exec_runtime` before we read it.
fn wait_tids_sleeping(tids: &[u64], timeout: Duration) {
    #[cfg(target_os = "linux")]
    {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let all_sleeping = tids.iter().all(|&tid| {
                let path = format!("/proc/self/task/{tid}/stat");
                let Ok(stat) = fs::read_to_string(path) else {
                    return true;
                };
                stat.rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_ascii_whitespace().next())
                    == Some("S")
            });
            if all_sleeping {
                return;
            }
            thread::sleep(Duration::from_micros(50));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (tids, timeout);
    }
}

/// Read CPU execution time in nanoseconds for a specific thread ID in the current process.
fn tid_cpu_ns(tid: u64) -> u64 {
    #[cfg(target_os = "linux")]
    {
        let sched_path = format!("/proc/self/task/{tid}/sched");
        if let Some(ns) = read_sched_exec_runtime_ns(&sched_path) {
            return ns;
        }
        let stat_path = format!("/proc/self/task/{tid}/stat");
        read_stat_cpu_ns(&stat_path).unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = tid;
        0
    }
}

fn cpu_clock_source_label() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        if read_sched_exec_runtime_ns("/proc/thread-self/sched").is_some() {
            "/proc/self/task/*/sched (se.sum_exec_runtime, ns)"
        } else {
            "/proc/self/task/*/stat (utime+stime, 100 Hz)"
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        "unavailable (non-Linux)"
    }
}

#[cfg(target_os = "linux")]
fn read_sched_exec_runtime_ns(path: &str) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("se.sum_exec_runtime") {
            let val_str = rest.split_once(':')?.1.trim();
            let ms: f64 = val_str.parse().ok()?;
            return Some((ms * 1_000_000.0).round() as u64);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn read_stat_cpu_ns(path: &str) -> Option<u64> {
    const NS_PER_TICK: u64 = 10_000_000; // Linux USER_HZ = 100
    let stat = fs::read_to_string(path).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let mut fields = after_comm.split_ascii_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some(utime.saturating_add(stime).saturating_mul(NS_PER_TICK))
}

/// Discover all live `WorkerDataDaemon` session thread IDs in the current process.
///
/// `WorkerDataDaemon::attach_endpoint` names its session threads `"worker-data-sess"`, which
/// Linux truncates to 15 bytes (`"worker-data-ses"`) in `/proc/self/task/<tid>/comm`.
fn relay_session_tids() -> Vec<u64> {
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir("/proc/self/task") else {
            return out;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Ok(tid) = name.to_string_lossy().parse::<u64>() else {
                continue;
            };
            let comm_path = entry.path().join("comm");
            if let Ok(comm) = fs::read_to_string(comm_path)
                && comm.trim().starts_with("worker-data-ses")
            {
                out.push(tid);
            }
        }
        out.sort_unstable();
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

fn sum_tids_cpu_ns(tids: &[u64]) -> u64 {
    tids.iter().map(|&tid| tid_cpu_ns(tid)).sum()
}

fn percentile_ns(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn median_min_max(values: &[f64]) -> (f64, f64, f64) {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    (sorted[mid], sorted[0], sorted[sorted.len() - 1])
}

fn apply_policy_to_endpoint(ep: &mut rvisor_ring::RingEndpoint, policy: SpinPolicy) {
    ep.tx_mut().set_spin_policy(policy);
    ep.rx_mut().set_spin_policy(policy);
}

// ===========================================================================
// Part (a): The spin itself (empty ring, nothing arriving)
// ===========================================================================

fn run_part_a(cfg: BenchConfig) {
    let trials = cfg.part_a_trials;
    let rounds = cfg.rounds;

    println!("\n===============================================================================");
    println!(
        "=== (a) EMPTY-RING SPIN DURATION (rounds={rounds}, trials/round={trials}, clock_interval={SPIN_CLOCK_CHECK_INTERVAL}) ==="
    );
    println!("===============================================================================");

    // Monotonic clock baseline.
    const CLOCK_BATCH: u32 = 64;
    let mut clock_samples = Vec::with_capacity(trials);
    for _ in 0..trials {
        let t0 = Instant::now();
        for _ in 0..CLOCK_BATCH {
            black_box(Instant::now());
        }
        clock_samples.push(t0.elapsed().as_nanos() as u64);
    }
    clock_samples.sort_unstable();
    let clock_p50_ns = percentile_ns(&clock_samples, 0.50) as f64 / f64::from(CLOCK_BATCH);
    println!(
        "  Instant::now() cost: p50={clock_p50_ns:.2} ns/call (amortized {:.2} ns/iter at interval={SPIN_CLOCK_CHECK_INTERVAL})",
        clock_p50_ns / f64::from(SPIN_CLOCK_CHECK_INTERVAL)
    );

    let ring_cfg = RingConfig::new(64 * 1024, 4096).expect("valid ring config");
    let (_prod, mut cons) = ShmRing::create_pair(ring_cfg).expect("create ring pair");
    let mut out = Vec::with_capacity(64);

    let mut all_p50: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); PART_A_POLICIES.len()];
    let mut all_p99: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); PART_A_POLICIES.len()];
    let mut all_ns_iter: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); PART_A_POLICIES.len()];

    for round in 0..rounds {
        println!("\n--- (a) Round {}/{rounds} ---", round + 1);
        println!(
            "  {:10} | {:>6} | {:>10} | {:>10} | {:>10} | {:>10}",
            "policy", "trials", "p50_us", "p99_us", "ns/iter", "wakes"
        );

        for (p_idx, &(label, policy)) in PART_A_POLICIES.iter().enumerate() {
            cons.set_spin_policy(policy);
            // Timeout chosen so `pop_blocking` executes the complete spin loop and then returns
            // `TimedOut` immediately on the deadline check without entering `poll(2)`.
            let timeout = match policy {
                SpinPolicy::Iters(_) => Duration::from_nanos(1),
                SpinPolicy::Duration(d) => d,
            };
            let wakes_before = cons.wake_count();
            let mut samples_ns = Vec::with_capacity(trials);
            for _ in 0..trials {
                let t0 = Instant::now();
                let res = cons.pop_blocking(&mut out, Some(timeout));
                let dt = t0.elapsed().as_nanos() as u64;
                debug_assert!(matches!(res, Err(RingError::TimedOut)));
                samples_ns.push(dt);
            }
            let wakes_delta = cons.wake_count() - wakes_before;
            samples_ns.sort_unstable();
            let p50_us = percentile_ns(&samples_ns, 0.50) as f64 / 1_000.0;
            let p99_us = percentile_ns(&samples_ns, 0.99) as f64 / 1_000.0;
            let ns_per_iter = match policy {
                SpinPolicy::Iters(n) if n > 0 => (p50_us * 1_000.0) / f64::from(n),
                _ => 0.0,
            };
            let ns_iter_str = if ns_per_iter > 0.0 {
                format!("{ns_per_iter:10.2}")
            } else {
                format!("{:>10}", "-")
            };
            println!(
                "  {label:10} | {trials:6} | {p50_us:10.2} | {p99_us:10.2} | {ns_iter_str} | {wakes_delta:10}"
            );

            all_p50[p_idx].push(p50_us);
            all_p99[p_idx].push(p99_us);
            all_ns_iter[p_idx].push(ns_per_iter);
        }
    }

    println!("\n--- (a) {rounds}-Round Summary (median [min..max]) ---");
    println!(
        "  {:10} | {:>25} | {:>25} | {:>25}",
        "policy", "p50_us med [min..max]", "p99_us med [min..max]", "ns/iter med [min..max]"
    );
    for (p_idx, &(label, policy)) in PART_A_POLICIES.iter().enumerate() {
        let (p50_m, p50_lo, p50_hi) = median_min_max(&all_p50[p_idx]);
        let (p99_m, p99_lo, p99_hi) = median_min_max(&all_p99[p_idx]);
        let ns_col = match policy {
            SpinPolicy::Iters(n) if n > 0 => {
                let (nm, nlo, nhi) = median_min_max(&all_ns_iter[p_idx]);
                format!("{nm:6.2} [{nlo:6.2}..{nhi:6.2}]")
            }
            _ => format!("{:>25}", "-"),
        };
        println!(
            "  {label:10} | {p50_m:7.2} [{p50_lo:7.2}..{p50_hi:7.2}] | {p99_m:7.2} [{p99_lo:7.2}..{p99_hi:7.2}] | {ns_col:>25}"
        );
    }
}

// ===========================================================================
// Part (b): Local in-memory relay RPC (RingAppend 64 B, 1/2/8/32 clients)
// ===========================================================================

struct LocalRelaySample {
    p50_us: f64,
    p99_us: f64,
    p999_us: f64,
    req_per_sec: f64,
    client_cpu_us_per_req: f64,
    relay_cpu_us_per_req: f64,
    client_wake_frac: f64,
    relay_wake_frac: f64,
}

fn measure_local_relay_cell(
    clients: usize,
    ops_per_client: usize,
    warmup: usize,
    client_policy: SpinPolicy,
    relay_policy: SpinPolicy,
) -> LocalRelaySample {
    let daemon = WorkerDataDaemon::new(WorkerDataConfig {
        max_sessions: clients.max(64),
        max_rings: clients.max(64),
        ..WorkerDataConfig::default()
    })
    .expect("create daemon");
    let handle = daemon.start_in_process();

    let ring_cfg = default_data_ring_pair_config();
    let ready_barrier = Arc::new(Barrier::new(clients + 1));
    let go_barrier = Arc::new(Barrier::new(clients + 1));
    let done_barrier = Arc::new(Barrier::new(clients + 1));
    let close_barrier = Arc::new(Barrier::new(clients + 1));

    let mut relay_wake_counters = Vec::with_capacity(clients);
    let mut join_handles = Vec::with_capacity(clients);

    for idx in 0..clients {
        let (mut client_ep, mut server_ep) = RingPair::create(ring_cfg).expect("create ring pair");
        apply_policy_to_endpoint(&mut client_ep, client_policy);
        apply_policy_to_endpoint(&mut server_ep, relay_policy);
        let client_wakes = client_ep.rx().wake_counter();
        let server_wakes = server_ep.rx().wake_counter();
        relay_wake_counters.push(server_wakes);

        handle
            .attach_endpoint(server_ep)
            .expect("attach relay endpoint");

        let ready = Arc::clone(&ready_barrier);
        let go = Arc::clone(&go_barrier);
        let done = Arc::clone(&done_barrier);
        let close_b = Arc::clone(&close_barrier);
        let job_id = JobId::new(0, (idx as u64) + 1);

        let jh = thread::spawn(move || {
            let mut client =
                WardenDataClient::connect_endpoint(client_ep, job_id).expect("connect client");
            let ring = client
                .ring_create_or_open(&format!("spin-bench-ring-{idx}"), 4096)
                .expect("open local ring");
            let payload = [0x42u8; 64];

            // Pre-warm circular buffer slots and caches.
            for _ in 0..warmup {
                let _ = client
                    .ring_append(ring.ring_id, &payload)
                    .expect("warmup append");
            }

            let cpu0 = current_thread_cpu_ns();
            ready.wait();
            go.wait();

            let cw0 = client_wakes.load(Ordering::Relaxed);
            let mut samples_ns = Vec::with_capacity(ops_per_client);
            for _ in 0..ops_per_client {
                let t0 = Instant::now();
                let _ = client
                    .ring_append(ring.ring_id, &payload)
                    .expect("measured append");
                samples_ns.push(t0.elapsed().as_nanos() as u64);
            }
            let cw1 = client_wakes.load(Ordering::Relaxed);

            done.wait();
            let cpu1 = current_thread_cpu_ns();
            close_b.wait();
            client.close();
            (
                samples_ns,
                cpu1.saturating_sub(cpu0),
                cw1.saturating_sub(cw0),
            )
        });
        join_handles.push(jh);
    }

    // All clients finished warmup and all relay session threads are active.
    ready_barrier.wait();
    let relay_tids = relay_session_tids();
    wait_tids_sleeping(&relay_tids, Duration::from_millis(5));
    let relay_cpu0 = sum_tids_cpu_ns(&relay_tids);
    let relay_wakes0: u64 = relay_wake_counters
        .iter()
        .map(|c| c.load(Ordering::Relaxed))
        .sum();
    let wall_t0 = Instant::now();

    go_barrier.wait();
    done_barrier.wait();

    let wall_secs = wall_t0.elapsed().as_secs_f64();
    wait_tids_sleeping(&relay_tids, Duration::from_millis(5));
    let relay_cpu1 = sum_tids_cpu_ns(&relay_tids);
    let relay_wakes1: u64 = relay_wake_counters
        .iter()
        .map(|c| c.load(Ordering::Relaxed))
        .sum();
    close_barrier.wait();

    let total_ops = clients * ops_per_client;
    let mut all_samples_ns = Vec::with_capacity(total_ops);
    let mut client_cpu_ns_total = 0u64;
    let mut client_wakes_total = 0u64;
    for jh in join_handles {
        let (mut s, c_cpu, c_wakes) = jh.join().expect("join client thread");
        all_samples_ns.append(&mut s);
        client_cpu_ns_total = client_cpu_ns_total.saturating_add(c_cpu);
        client_wakes_total = client_wakes_total.saturating_add(c_wakes);
    }

    handle.shutdown();

    all_samples_ns.sort_unstable();
    let p50_us = percentile_ns(&all_samples_ns, 0.50) as f64 / 1_000.0;
    let p99_us = percentile_ns(&all_samples_ns, 0.99) as f64 / 1_000.0;
    let p999_us = percentile_ns(&all_samples_ns, 0.999) as f64 / 1_000.0;
    let req_per_sec = (total_ops as f64) / wall_secs;
    let client_cpu_us_per_req = (client_cpu_ns_total as f64 / 1_000.0) / (total_ops as f64);
    let relay_cpu_us_per_req =
        (relay_cpu1.saturating_sub(relay_cpu0) as f64 / 1_000.0) / (total_ops as f64);
    let client_wake_frac = (client_wakes_total as f64) / (total_ops as f64);
    let relay_wake_frac = (relay_wakes1.saturating_sub(relay_wakes0) as f64) / (total_ops as f64);

    LocalRelaySample {
        p50_us,
        p99_us,
        p999_us,
        req_per_sec,
        client_cpu_us_per_req,
        relay_cpu_us_per_req,
        client_wake_frac,
        relay_wake_frac,
    }
}

fn run_part_b(cfg: BenchConfig) {
    let rounds = cfg.rounds;
    let client_counts = cfg.part_b_clients;

    println!("\n===============================================================================");
    println!(
        "=== (b1) LOCAL RELAY RingAppend (64 B, SYMMETRIC CLIENT=RELAY SPIN, rounds={rounds}) ==="
    );
    println!("===============================================================================");

    let cells = client_counts.len() * ALL_POLICIES.len();
    let mut all_p50: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_p99: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_p999: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_rps: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_ccpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_rcpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_cwake: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_rwake: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];

    for round in 0..rounds {
        println!("\n--- (b1) Round {}/{rounds} ---", round + 1);
        println!(
            "  {:>4} | {:10} | {:>6} | {:>7} | {:>8} | {:>8} | {:>10} | {:>8} | {:>8} | {:>6} | {:>6}",
            "clis",
            "policy",
            "ops",
            "p50_us",
            "p99_us",
            "p999_us",
            "req/s",
            "cli_cpu",
            "rly_cpu",
            "c_wake",
            "r_wake"
        );

        for (c_idx, &clis) in client_counts.iter().enumerate() {
            let ops_each = cfg.part_b_ops_per_client(clis);
            let total_ops = clis * ops_each;
            for (p_idx, &(label, policy)) in ALL_POLICIES.iter().enumerate() {
                let s = measure_local_relay_cell(clis, ops_each, cfg.part_b_warmup, policy, policy);
                println!(
                    "  {clis:4} | {label:10} | {total_ops:6} | {:7.2} | {:8.2} | {:8.2} | {:10.0} | {:8.2} | {:8.2} | {:6.3} | {:6.3}",
                    s.p50_us,
                    s.p99_us,
                    s.p999_us,
                    s.req_per_sec,
                    s.client_cpu_us_per_req,
                    s.relay_cpu_us_per_req,
                    s.client_wake_frac,
                    s.relay_wake_frac
                );

                let cell = c_idx * ALL_POLICIES.len() + p_idx;
                all_p50[cell].push(s.p50_us);
                all_p99[cell].push(s.p99_us);
                all_p999[cell].push(s.p999_us);
                all_rps[cell].push(s.req_per_sec);
                all_ccpu[cell].push(s.client_cpu_us_per_req);
                all_rcpu[cell].push(s.relay_cpu_us_per_req);
                all_cwake[cell].push(s.client_wake_frac);
                all_rwake[cell].push(s.relay_wake_frac);
            }
        }
    }

    println!("\n--- (b1) {rounds}-Round Summary (median [min..max]) ---");
    println!(
        "  {:>4} | {:10} | {:>23} | {:>25} | {:>25} | {:>26} | {:>21} | {:>21}",
        "clis",
        "policy",
        "p50_us med [min..max]",
        "p99_us med [min..max]",
        "p999_us med [min..max]",
        "req/s med [min..max]",
        "cli_cpu [min..max]",
        "rly_cpu [min..max]"
    );
    for (c_idx, &clis) in client_counts.iter().enumerate() {
        for (p_idx, &(label, _)) in ALL_POLICIES.iter().enumerate() {
            let cell = c_idx * ALL_POLICIES.len() + p_idx;
            let (p50m, p50l, p50h) = median_min_max(&all_p50[cell]);
            let (p99m, p99l, p99h) = median_min_max(&all_p99[cell]);
            let (p999m, p999l, p999h) = median_min_max(&all_p999[cell]);
            let (rm, rl, rh) = median_min_max(&all_rps[cell]);
            let (cm, cl, ch) = median_min_max(&all_ccpu[cell]);
            let (sm, sl, sh) = median_min_max(&all_rcpu[cell]);
            println!(
                "  {clis:4} | {label:10} | {p50m:6.2} [{p50l:6.2}..{p50h:6.2}] | {p99m:7.2} [{p99l:7.2}..{p99h:7.2}] | {p999m:7.2} [{p999l:7.2}..{p999h:7.2}] | {rm:7.0} [{rl:7.0}..{rh:7.0}] | {cm:5.2} [{cl:5.2}..{ch:5.2}] | {sm:5.2} [{sl:5.2}..{sh:5.2}]"
            );
        }
    }

    // (b2) Asymmetric client vs relay spin check.
    let asym_clis = cfg.part_b_asym_clients;
    println!("\n===============================================================================");
    println!(
        "=== (b2) LOCAL RELAY RingAppend (64 B, ASYMMETRIC CLIENT VS RELAY SPIN, rounds={rounds}) ==="
    );
    println!("===============================================================================");

    let asym_cells = asym_clis.len() * ASYM_PAIRS.len();
    let mut a_p50: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); asym_cells];
    let mut a_p99: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); asym_cells];
    let mut a_rps: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); asym_cells];
    let mut a_ccpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); asym_cells];
    let mut a_rcpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); asym_cells];

    for round in 0..rounds {
        println!("\n--- (b2) Round {}/{rounds} ---", round + 1);
        println!(
            "  {:>4} | {:14} | {:>7} | {:>8} | {:>10} | {:>8} | {:>8} | {:>6} | {:>6}",
            "clis", "pair", "p50_us", "p99_us", "req/s", "cli_cpu", "rly_cpu", "c_wake", "r_wake"
        );
        for (c_idx, &clis) in asym_clis.iter().enumerate() {
            let ops_each = cfg.part_b_ops_per_client(clis);
            for (p_idx, &(label, c_pol, r_pol)) in ASYM_PAIRS.iter().enumerate() {
                let s = measure_local_relay_cell(clis, ops_each, cfg.part_b_warmup, c_pol, r_pol);
                println!(
                    "  {clis:4} | {label:14} | {:7.2} | {:8.2} | {:10.0} | {:8.2} | {:8.2} | {:6.3} | {:6.3}",
                    s.p50_us,
                    s.p99_us,
                    s.req_per_sec,
                    s.client_cpu_us_per_req,
                    s.relay_cpu_us_per_req,
                    s.client_wake_frac,
                    s.relay_wake_frac
                );
                let cell = c_idx * ASYM_PAIRS.len() + p_idx;
                a_p50[cell].push(s.p50_us);
                a_p99[cell].push(s.p99_us);
                a_rps[cell].push(s.req_per_sec);
                a_ccpu[cell].push(s.client_cpu_us_per_req);
                a_rcpu[cell].push(s.relay_cpu_us_per_req);
            }
        }
    }

    println!("\n--- (b2) {rounds}-Round Summary (median [min..max]) ---");
    println!(
        "  {:>4} | {:14} | {:>23} | {:>25} | {:>26} | {:>21} | {:>21}",
        "clis",
        "pair",
        "p50_us med [min..max]",
        "p99_us med [min..max]",
        "req/s med [min..max]",
        "cli_cpu [min..max]",
        "rly_cpu [min..max]"
    );
    for (c_idx, &clis) in asym_clis.iter().enumerate() {
        for (p_idx, &(label, _, _)) in ASYM_PAIRS.iter().enumerate() {
            let cell = c_idx * ASYM_PAIRS.len() + p_idx;
            let (p50m, p50l, p50h) = median_min_max(&a_p50[cell]);
            let (p99m, p99l, p99h) = median_min_max(&a_p99[cell]);
            let (rm, rl, rh) = median_min_max(&a_rps[cell]);
            let (cm, cl, ch) = median_min_max(&a_ccpu[cell]);
            let (sm, sl, sh) = median_min_max(&a_rcpu[cell]);
            println!(
                "  {clis:4} | {label:14} | {p50m:6.2} [{p50l:6.2}..{p50h:6.2}] | {p99m:7.2} [{p99l:7.2}..{p99h:7.2}] | {rm:7.0} [{rl:7.0}..{rh:7.0}] | {cm:5.2} [{cl:5.2}..{ch:5.2}] | {sm:5.2} [{sl:5.2}..{sh:5.2}]"
            );
        }
    }
}

// ===========================================================================
// Part (c): Blocking `get` on same-worker `LocalShmQueue` at fixed intervals
// ===========================================================================

struct ShmQueueSample {
    p50_us: f64,
    p99_us: f64,
    cons_cpu_us_per_msg: f64,
    wake_frac: f64,
}

fn pace_until(target: Instant) {
    loop {
        let now = Instant::now();
        if now >= target {
            return;
        }
        let rem = target.duration_since(now);
        // Leave a 250 us margin for Linux timer slack before spinning out the remainder.
        if rem > Duration::from_micros(250) {
            thread::sleep(rem - Duration::from_micros(250));
        } else {
            core::hint::spin_loop();
        }
    }
}

fn measure_shm_queue_cell(
    interval: Duration,
    msgs: usize,
    warmup: usize,
    consumer_policy: SpinPolicy,
) -> ShmQueueSample {
    let (mut prod_ring, mut cons_ring) =
        ShmRing::create_pair(default_shm_queue_ring_config()).expect("create shm queue ring");
    prod_ring.set_spin_policy(SpinPolicy::Iters(0));
    cons_ring.set_spin_policy(consumer_policy);
    let cons_wakes = cons_ring.wake_counter();

    let mut prod = LocalShmQueueProducer::from_producer(prod_ring);
    let mut cons = LocalShmQueueConsumer::from_consumer(cons_ring);

    let base = Instant::now();
    let total = warmup + msgs;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_prod = Arc::clone(&stop);

    let producer = thread::spawn(move || {
        let mut msg = [0u8; 64];
        for i in 0..total {
            if stop_prod.load(Ordering::Relaxed) {
                break;
            }
            if i > 0 {
                // Anchor each wait after the previous send completed so the inter-arrival gap is
                // at least `interval` even if the host stalls briefly.
                pace_until(Instant::now() + interval);
            }
            let ts_ns = base.elapsed().as_nanos() as u64;
            msg[..8].copy_from_slice(&ts_ns.to_le_bytes());
            prod.push_blocking(&msg, None).expect("shm queue push");
        }
        prod.close();
    });

    let mut out = Vec::with_capacity(64);
    for _ in 0..warmup {
        cons.pop_blocking(&mut out, None).expect("warmup pop");
    }

    let cpu0 = current_thread_cpu_ns();
    let w0 = cons_wakes.load(Ordering::Relaxed);
    let mut latencies_ns = Vec::with_capacity(msgs);
    for _ in 0..msgs {
        cons.pop_blocking(&mut out, None).expect("measured pop");
        let recv_ns = base.elapsed().as_nanos() as u64;
        let sent_ns = u64::from_le_bytes(out[..8].try_into().expect("timestamp header"));
        latencies_ns.push(recv_ns.saturating_sub(sent_ns));
    }
    let w1 = cons_wakes.load(Ordering::Relaxed);
    let cpu1 = current_thread_cpu_ns();

    stop.store(true, Ordering::Relaxed);
    cons.close();
    producer.join().expect("join shm queue producer");

    latencies_ns.sort_unstable();
    ShmQueueSample {
        p50_us: percentile_ns(&latencies_ns, 0.50) as f64 / 1_000.0,
        p99_us: percentile_ns(&latencies_ns, 0.99) as f64 / 1_000.0,
        cons_cpu_us_per_msg: (cpu1.saturating_sub(cpu0) as f64 / 1_000.0) / (msgs as f64),
        wake_frac: (w1.saturating_sub(w0) as f64) / (msgs as f64),
    }
}

fn run_part_c(cfg: BenchConfig) {
    const INTERVALS_US: &[u64] = &[10, 100, 1_000, 10_000];
    let rounds = cfg.rounds;

    println!("\n===============================================================================");
    println!(
        "=== (c) SAME-WORKER SHM QUEUE BLOCKING GET VS PRODUCER INTERVAL (rounds={rounds}) ==="
    );
    println!("===============================================================================");

    let cells = INTERVALS_US.len() * ALL_POLICIES.len();
    let mut all_p50: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_p99: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_cpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_wake: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];

    for round in 0..rounds {
        println!("\n--- (c) Round {}/{rounds} ---", round + 1);
        println!(
            "  {:>9} | {:10} | {:>5} | {:>8} | {:>8} | {:>10} | {:>9}",
            "intvl_us", "policy", "msgs", "p50_us", "p99_us", "cons_cpu", "wake_frac"
        );
        for (i_idx, &intvl_us) in INTERVALS_US.iter().enumerate() {
            let msgs = cfg.part_c_msgs(intvl_us);
            let interval = Duration::from_micros(intvl_us);
            for (p_idx, &(label, policy)) in ALL_POLICIES.iter().enumerate() {
                let s = measure_shm_queue_cell(interval, msgs, cfg.part_c_warmup, policy);
                println!(
                    "  {intvl_us:9} | {label:10} | {msgs:5} | {:8.2} | {:8.2} | {:10.2} | {:9.4}",
                    s.p50_us, s.p99_us, s.cons_cpu_us_per_msg, s.wake_frac
                );
                let cell = i_idx * ALL_POLICIES.len() + p_idx;
                all_p50[cell].push(s.p50_us);
                all_p99[cell].push(s.p99_us);
                all_cpu[cell].push(s.cons_cpu_us_per_msg);
                all_wake[cell].push(s.wake_frac);
            }
        }
    }

    println!("\n--- (c) {rounds}-Round Summary (median [min..max]) ---");
    println!(
        "  {:>9} | {:10} | {:>25} | {:>25} | {:>25} | {:>23}",
        "intvl_us",
        "policy",
        "p50_us med [min..max]",
        "p99_us med [min..max]",
        "cons_cpu med [min..max]",
        "wake med [min..max]"
    );
    for (i_idx, &intvl_us) in INTERVALS_US.iter().enumerate() {
        for (p_idx, &(label, _)) in ALL_POLICIES.iter().enumerate() {
            let cell = i_idx * ALL_POLICIES.len() + p_idx;
            let (p50m, p50l, p50h) = median_min_max(&all_p50[cell]);
            let (p99m, p99l, p99h) = median_min_max(&all_p99[cell]);
            let (cm, cl, ch) = median_min_max(&all_cpu[cell]);
            let (wm, wl, wh) = median_min_max(&all_wake[cell]);
            println!(
                "  {intvl_us:9} | {label:10} | {p50m:7.2} [{p50l:7.2}..{p50h:7.2}] | {p99m:7.2} [{p99l:7.2}..{p99h:7.2}] | {cm:7.2} [{cl:7.2}..{ch:7.2}] | {wm:.4} [{wl:.4}..{wh:.4}]"
            );
        }
    }
}

// ===========================================================================
// Part (d): Forwarded upstream RPC (in-process fixed-delay stand-in)
// ===========================================================================

/// In-process stand-in upstream relay that sleeps for a fixed `delay` to stand in for a network
/// round trip to `rvisor-infra-data` without starting a data service or burning relay CPU.
struct DelayedUpstreamStandIn {
    delay: Duration,
}

impl UpstreamDataRelay for DelayedUpstreamStandIn {
    fn forward(
        &self,
        _job_id: JobId,
        _object_id: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, WorkerDataError> {
        thread::sleep(self.delay);
        Ok(payload.to_vec())
    }
}

struct UpstreamSample {
    p50_us: f64,
    p99_us: f64,
    client_cpu_us_per_req: f64,
    relay_cpu_us_per_req: f64,
    client_wake_frac: f64,
}

fn measure_upstream_cell(
    delay: Duration,
    reqs: usize,
    warmup: usize,
    client_policy: SpinPolicy,
    use_client_default_skip: bool,
    raw_rx_policy: Option<SpinPolicy>,
) -> UpstreamSample {
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("create daemon")
        .with_upstream_relay(Arc::new(DelayedUpstreamStandIn { delay }));
    let handle = daemon.start_in_process();

    let (mut client_ep, mut server_ep) =
        RingPair::create(default_data_ring_pair_config()).expect("create ring pair");
    apply_policy_to_endpoint(&mut client_ep, client_policy);
    if let Some(rx_policy) = raw_rx_policy {
        client_ep.rx_mut().set_spin_policy(rx_policy);
    }
    apply_policy_to_endpoint(&mut server_ep, SpinPolicy::Iters(0));
    let client_wakes = client_ep.rx().wake_counter();

    handle
        .attach_endpoint(server_ep)
        .expect("attach relay endpoint");

    let payload = [0xABu8; 64];
    let timeout = Some(Duration::from_secs(10));

    if use_client_default_skip {
        let mut client = WardenDataClient::connect_endpoint(client_ep, JobId::new(0, 1))
            .expect("connect client");
        for _ in 0..warmup {
            let _ = client.upstream_relay(1, &payload).expect("warmup upstream");
        }

        let relay_tids = relay_session_tids();
        wait_tids_sleeping(&relay_tids, Duration::from_millis(5));
        let relay_cpu0 = sum_tids_cpu_ns(&relay_tids);
        let client_cpu0 = current_thread_cpu_ns();
        let cw0 = client_wakes.load(Ordering::Relaxed);

        let mut latencies_ns = Vec::with_capacity(reqs);
        for _ in 0..reqs {
            let t0 = Instant::now();
            let reply = client
                .upstream_relay(1, &payload)
                .expect("measured upstream");
            latencies_ns.push(t0.elapsed().as_nanos() as u64);
            black_box(reply.len());
        }

        let cw1 = client_wakes.load(Ordering::Relaxed);
        let client_cpu1 = current_thread_cpu_ns();
        wait_tids_sleeping(&relay_tids, Duration::from_millis(5));
        let relay_cpu1 = sum_tids_cpu_ns(&relay_tids);

        assert_eq!(client.spin_policy(), (client_policy, client_policy));
        client.close();
        handle.shutdown();

        latencies_ns.sort_unstable();
        return UpstreamSample {
            p50_us: percentile_ns(&latencies_ns, 0.50) as f64 / 1_000.0,
            p99_us: percentile_ns(&latencies_ns, 0.99) as f64 / 1_000.0,
            client_cpu_us_per_req: (client_cpu1.saturating_sub(client_cpu0) as f64 / 1_000.0)
                / (reqs as f64),
            relay_cpu_us_per_req: (relay_cpu1.saturating_sub(relay_cpu0) as f64 / 1_000.0)
                / (reqs as f64),
            client_wake_frac: (cw1.saturating_sub(cw0) as f64) / (reqs as f64),
        };
    }

    // Raw RVDR framing over `client_ep` so the 9-policy sweep exercises `client_policy` directly
    // on RX (without `WardenDataClient::upstream_relay`'s automatic RX spin-disable).
    let mut tx_buf = Vec::with_capacity(256);
    let mut rx_buf = Vec::with_capacity(256);
    encode_hello_into(
        &mut tx_buf,
        1,
        MIN_WORKER_DATA_PROTO_VERSION,
        WORKER_DATA_PROTO_VERSION,
        JobId::new(0, 1),
    )
    .expect("encode hello");
    client_ep
        .send_blocking(&tx_buf, timeout)
        .expect("send hello");
    client_ep
        .recv_blocking(&mut rx_buf, timeout)
        .expect("recv hello ack");

    let mut req_id = 2u64;
    for _ in 0..warmup {
        encode_upstream_relay_into(&mut tx_buf, WORKER_DATA_PROTO_VERSION, req_id, 1, &payload)
            .expect("encode warmup upstream");
        req_id += 1;
        client_ep
            .send_blocking(&tx_buf, timeout)
            .expect("send warmup upstream");
        client_ep
            .recv_blocking(&mut rx_buf, timeout)
            .expect("recv warmup upstream");
    }

    let relay_tids = relay_session_tids();
    wait_tids_sleeping(&relay_tids, Duration::from_millis(5));
    let relay_cpu0 = sum_tids_cpu_ns(&relay_tids);
    let client_cpu0 = current_thread_cpu_ns();
    let cw0 = client_wakes.load(Ordering::Relaxed);

    let mut latencies_ns = Vec::with_capacity(reqs);
    for _ in 0..reqs {
        encode_upstream_relay_into(&mut tx_buf, WORKER_DATA_PROTO_VERSION, req_id, 1, &payload)
            .expect("encode upstream");
        req_id += 1;
        let t0 = Instant::now();
        client_ep
            .send_blocking(&tx_buf, timeout)
            .expect("send upstream");
        client_ep
            .recv_blocking(&mut rx_buf, timeout)
            .expect("recv upstream");
        latencies_ns.push(t0.elapsed().as_nanos() as u64);
        black_box(rx_buf.len());
    }

    let cw1 = client_wakes.load(Ordering::Relaxed);
    let client_cpu1 = current_thread_cpu_ns();
    wait_tids_sleeping(&relay_tids, Duration::from_millis(5));
    let relay_cpu1 = sum_tids_cpu_ns(&relay_tids);

    client_ep.close();
    handle.shutdown();

    latencies_ns.sort_unstable();
    UpstreamSample {
        p50_us: percentile_ns(&latencies_ns, 0.50) as f64 / 1_000.0,
        p99_us: percentile_ns(&latencies_ns, 0.99) as f64 / 1_000.0,
        client_cpu_us_per_req: (client_cpu1.saturating_sub(client_cpu0) as f64 / 1_000.0)
            / (reqs as f64),
        relay_cpu_us_per_req: (relay_cpu1.saturating_sub(relay_cpu0) as f64 / 1_000.0)
            / (reqs as f64),
        client_wake_frac: (cw1.saturating_sub(cw0) as f64) / (reqs as f64),
    }
}

fn run_part_d(cfg: BenchConfig) {
    const DELAYS_US: &[u64] = &[100, 1_000];
    let rounds = cfg.rounds;

    println!("\n===============================================================================");
    println!("=== (d) FORWARDED UPSTREAM RPC (IN-PROCESS SLEEP STAND-IN, rounds={rounds}) ===");
    println!("===============================================================================");

    let cells = DELAYS_US.len() * ALL_POLICIES.len();
    let mut all_p50: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_p99: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_ccpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_rcpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];
    let mut all_cwake: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); cells];

    for round in 0..rounds {
        println!("\n--- (d) Round {}/{rounds} ---", round + 1);
        println!(
            "  {:>8} | {:10} | {:>5} | {:>9} | {:>9} | {:>9} | {:>9} | {:>8}",
            "delay_us", "policy", "reqs", "p50_us", "p99_us", "cli_cpu", "rly_cpu", "cli_wake"
        );
        for (d_idx, &delay_us) in DELAYS_US.iter().enumerate() {
            let reqs = cfg.part_d_reqs(delay_us);
            let delay = Duration::from_micros(delay_us);
            for (p_idx, &(label, policy)) in ALL_POLICIES.iter().enumerate() {
                let s = measure_upstream_cell(delay, reqs, cfg.part_d_warmup, policy, false, None);
                println!(
                    "  {delay_us:8} | {label:10} | {reqs:5} | {:9.2} | {:9.2} | {:9.2} | {:9.2} | {:8.4}",
                    s.p50_us,
                    s.p99_us,
                    s.client_cpu_us_per_req,
                    s.relay_cpu_us_per_req,
                    s.client_wake_frac
                );
                let cell = d_idx * ALL_POLICIES.len() + p_idx;
                all_p50[cell].push(s.p50_us);
                all_p99[cell].push(s.p99_us);
                all_ccpu[cell].push(s.client_cpu_us_per_req);
                all_rcpu[cell].push(s.relay_cpu_us_per_req);
                all_cwake[cell].push(s.client_wake_frac);
            }
        }
    }

    println!("\n--- (d) {rounds}-Round Summary (median [min..max]) ---");
    println!(
        "  {:>8} | {:10} | {:>27} | {:>27} | {:>25} | {:>23}",
        "delay_us",
        "policy",
        "p50_us med [min..max]",
        "p99_us med [min..max]",
        "cli_cpu med [min..max]",
        "wake med [min..max]"
    );
    for (d_idx, &delay_us) in DELAYS_US.iter().enumerate() {
        for (p_idx, &(label, _)) in ALL_POLICIES.iter().enumerate() {
            let cell = d_idx * ALL_POLICIES.len() + p_idx;
            let (p50m, p50l, p50h) = median_min_max(&all_p50[cell]);
            let (p99m, p99l, p99h) = median_min_max(&all_p99[cell]);
            let (cm, cl, ch) = median_min_max(&all_ccpu[cell]);
            let (wm, wl, wh) = median_min_max(&all_cwake[cell]);
            println!(
                "  {delay_us:8} | {label:10} | {p50m:8.2} [{p50l:8.2}..{p50h:8.2}] | {p99m:8.2} [{p99l:8.2}..{p99h:8.2}] | {cm:7.2} [{cl:7.2}..{ch:7.2}] | {wm:.4} [{wl:.4}..{wh:.4}]"
            );
        }
    }
}

/// Compare the old iteration-count defaults against the newly wired time-bounded defaults
/// (plus zero-spin RX on `WardenDataClient::upstream_relay`) across (b), (c), and (d) in one
/// interleaved multi-round run.
fn run_compare_defaults(cfg: BenchConfig) {
    let mode = if cfg.smoke { "smoke" } else { "full" };
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let rounds = cfg.rounds;
    let t0 = Instant::now();
    println!(
        "ring_spin compare-defaults ({mode}, {build}, rounds={rounds}, cpu_clock={})",
        cpu_clock_source_label()
    );

    // Sanity-verify the wired production defaults before measuring.
    let (_p, q_cons) =
        create_local_shm_queue(default_shm_queue_ring_config()).expect("create default shm queue");
    assert_eq!(
        q_cons.spin_policy(),
        SpinPolicy::Iters(DEFAULT_SHM_QUEUE_SPIN_ITERS)
    );
    assert_eq!(
        WorkerDataConfig::default().ring_spin_policy,
        SpinPolicy::Duration(DEFAULT_DATA_SPIN_BUDGET)
    );
    let new_data_policy = WorkerDataConfig::default().ring_spin_policy;
    let new_warden_policy = SpinPolicy::Duration(DEFAULT_WARDEN_SPIN_BUDGET);
    let new_queue_policy = q_cons.spin_policy();

    // --- (b) Local relay: old (1024/1024) vs new (20us/20us) ---
    let b_variants: &[(&str, SpinPolicy, SpinPolicy)] = &[
        (
            "old(1024/1024)",
            SpinPolicy::Iters(1024),
            SpinPolicy::Iters(1024),
        ),
        ("new(20us/20us)", new_warden_policy, new_data_policy),
    ];
    let clis_list = cfg.part_b_clients;
    let b_cells = clis_list.len() * b_variants.len();
    let mut b_p50: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); b_cells];
    let mut b_p99: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); b_cells];
    let mut b_p999: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); b_cells];
    let mut b_rps: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); b_cells];
    let mut b_ccpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); b_cells];
    let mut b_rcpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); b_cells];

    println!("\n===============================================================================");
    println!("=== COMPARE (b) LOCAL RELAY RingAppend: OLD DEFAULTS VS NEW DEFAULTS ===");
    println!("===============================================================================");
    for round in 0..rounds {
        println!("\n--- Compare (b) Round {}/{rounds} ---", round + 1);
        println!(
            "  {:>4} | {:14} | {:>7} | {:>8} | {:>8} | {:>10} | {:>8} | {:>8} | {:>6} | {:>6}",
            "clis",
            "variant",
            "p50_us",
            "p99_us",
            "p999_us",
            "req/s",
            "cli_cpu",
            "rly_cpu",
            "c_wake",
            "r_wake"
        );
        for (c_idx, &clis) in clis_list.iter().enumerate() {
            let ops_each = cfg.part_b_ops_per_client(clis);
            for (v_idx, &(label, c_pol, r_pol)) in b_variants.iter().enumerate() {
                let s = measure_local_relay_cell(clis, ops_each, cfg.part_b_warmup, c_pol, r_pol);
                println!(
                    "  {clis:4} | {label:14} | {:7.2} | {:8.2} | {:8.2} | {:10.0} | {:8.2} | {:8.2} | {:6.3} | {:6.3}",
                    s.p50_us,
                    s.p99_us,
                    s.p999_us,
                    s.req_per_sec,
                    s.client_cpu_us_per_req,
                    s.relay_cpu_us_per_req,
                    s.client_wake_frac,
                    s.relay_wake_frac
                );
                let cell = c_idx * b_variants.len() + v_idx;
                b_p50[cell].push(s.p50_us);
                b_p99[cell].push(s.p99_us);
                b_p999[cell].push(s.p999_us);
                b_rps[cell].push(s.req_per_sec);
                b_ccpu[cell].push(s.client_cpu_us_per_req);
                b_rcpu[cell].push(s.relay_cpu_us_per_req);
            }
        }
    }
    println!("\n--- Compare (b) {rounds}-Round Summary (median [min..max]) ---");
    println!(
        "  {:>4} | {:14} | {:>23} | {:>25} | {:>25} | {:>26} | {:>21} | {:>21}",
        "clis",
        "variant",
        "p50_us med [min..max]",
        "p99_us med [min..max]",
        "p999_us med [min..max]",
        "req/s med [min..max]",
        "cli_cpu [min..max]",
        "rly_cpu [min..max]"
    );
    for (c_idx, &clis) in clis_list.iter().enumerate() {
        for (v_idx, &(label, _, _)) in b_variants.iter().enumerate() {
            let cell = c_idx * b_variants.len() + v_idx;
            let (p50m, p50l, p50h) = median_min_max(&b_p50[cell]);
            let (p99m, p99l, p99h) = median_min_max(&b_p99[cell]);
            let (p999m, p999l, p999h) = median_min_max(&b_p999[cell]);
            let (rm, rl, rh) = median_min_max(&b_rps[cell]);
            let (cm, cl, ch) = median_min_max(&b_ccpu[cell]);
            let (sm, sl, sh) = median_min_max(&b_rcpu[cell]);
            println!(
                "  {clis:4} | {label:14} | {p50m:6.2} [{p50l:6.2}..{p50h:6.2}] | {p99m:7.2} [{p99l:7.2}..{p99h:7.2}] | {p999m:7.2} [{p999l:7.2}..{p999h:7.2}] | {rm:7.0} [{rl:7.0}..{rh:7.0}] | {cm:5.2} [{cl:5.2}..{ch:5.2}] | {sm:5.2} [{sl:5.2}..{sh:5.2}]"
            );
        }
    }

    // --- (c) ShmQueue: old (iter=4096) vs new (iter=1024) ---
    const INTERVALS_US: &[u64] = &[10, 100, 1_000, 10_000];
    let c_variants: &[(&str, SpinPolicy)] = &[
        ("old(iter=4096)", SpinPolicy::Iters(4096)),
        ("new(iter=1024)", new_queue_policy),
    ];
    let c_cells = INTERVALS_US.len() * c_variants.len();
    let mut c_p50: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); c_cells];
    let mut c_p99: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); c_cells];
    let mut c_cpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); c_cells];
    let mut c_wake: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); c_cells];

    println!("\n===============================================================================");
    println!("=== COMPARE (c) SAME-WORKER SHM QUEUE: OLD DEFAULTS VS NEW DEFAULTS ===");
    println!("===============================================================================");
    for round in 0..rounds {
        println!("\n--- Compare (c) Round {}/{rounds} ---", round + 1);
        println!(
            "  {:>9} | {:14} | {:>5} | {:>8} | {:>8} | {:>10} | {:>9}",
            "intvl_us", "variant", "msgs", "p50_us", "p99_us", "cons_cpu", "wake_frac"
        );
        for (i_idx, &intvl_us) in INTERVALS_US.iter().enumerate() {
            let msgs = cfg.part_c_msgs(intvl_us);
            let interval = Duration::from_micros(intvl_us);
            for (v_idx, &(label, policy)) in c_variants.iter().enumerate() {
                let s = measure_shm_queue_cell(interval, msgs, cfg.part_c_warmup, policy);
                println!(
                    "  {intvl_us:9} | {label:14} | {msgs:5} | {:8.2} | {:8.2} | {:10.2} | {:9.4}",
                    s.p50_us, s.p99_us, s.cons_cpu_us_per_msg, s.wake_frac
                );
                let cell = i_idx * c_variants.len() + v_idx;
                c_p50[cell].push(s.p50_us);
                c_p99[cell].push(s.p99_us);
                c_cpu[cell].push(s.cons_cpu_us_per_msg);
                c_wake[cell].push(s.wake_frac);
            }
        }
    }
    println!("\n--- Compare (c) {rounds}-Round Summary (median [min..max]) ---");
    println!(
        "  {:>9} | {:14} | {:>25} | {:>25} | {:>25} | {:>23}",
        "intvl_us",
        "variant",
        "p50_us med [min..max]",
        "p99_us med [min..max]",
        "cons_cpu med [min..max]",
        "wake med [min..max]"
    );
    for (i_idx, &intvl_us) in INTERVALS_US.iter().enumerate() {
        for (v_idx, &(label, _)) in c_variants.iter().enumerate() {
            let cell = i_idx * c_variants.len() + v_idx;
            let (p50m, p50l, p50h) = median_min_max(&c_p50[cell]);
            let (p99m, p99l, p99h) = median_min_max(&c_p99[cell]);
            let (cm, cl, ch) = median_min_max(&c_cpu[cell]);
            let (wm, wl, wh) = median_min_max(&c_wake[cell]);
            println!(
                "  {intvl_us:9} | {label:14} | {p50m:7.2} [{p50l:7.2}..{p50h:7.2}] | {p99m:7.2} [{p99l:7.2}..{p99h:7.2}] | {cm:7.2} [{cl:7.2}..{ch:7.2}] | {wm:.4} [{wl:.4}..{wh:.4}]"
            );
        }
    }

    // --- (d) Forwarded upstream: old (iter=1024 spin) vs new (20us + upstream rx=0) ---
    const DELAYS_US: &[u64] = &[100, 250, 500, 1_000];
    let d_variants: &[(&str, SpinPolicy, bool, Option<SpinPolicy>)] = &[
        ("old(iter=1024)", SpinPolicy::Iters(1024), false, None),
        ("new(20us,rx=0)", new_warden_policy, true, None),
        // The new policies without `WardenDataClient`, and the old receive spin as a time bound:
        // they tell the receive spin's effect from the client's.
        (
            "raw(20us,rx=0)",
            new_warden_policy,
            false,
            Some(SpinPolicy::Iters(0)),
        ),
        ("raw(20us/20us)", new_warden_policy, false, None),
    ];
    let d_cells = DELAYS_US.len() * d_variants.len();
    let mut d_p50: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); d_cells];
    let mut d_p99: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); d_cells];
    let mut d_ccpu: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); d_cells];
    let mut d_wake: Vec<Vec<f64>> = vec![Vec::with_capacity(rounds); d_cells];

    println!("\n===============================================================================");
    println!("=== COMPARE (d) FORWARDED UPSTREAM RPC: OLD DEFAULTS VS NEW DEFAULTS ===");
    println!("===============================================================================");
    for round in 0..rounds {
        println!("\n--- Compare (d) Round {}/{rounds} ---", round + 1);
        println!(
            "  {:>8} | {:14} | {:>5} | {:>9} | {:>9} | {:>9} | {:>9} | {:>8}",
            "delay_us", "variant", "reqs", "p50_us", "p99_us", "cli_cpu", "rly_cpu", "cli_wake"
        );
        for (d_idx, &delay_us) in DELAYS_US.iter().enumerate() {
            let reqs = cfg.part_d_reqs(delay_us);
            let delay = Duration::from_micros(delay_us);
            for (v_idx, &(label, policy, use_skip, raw_rx)) in d_variants.iter().enumerate() {
                let s =
                    measure_upstream_cell(delay, reqs, cfg.part_d_warmup, policy, use_skip, raw_rx);
                println!(
                    "  {delay_us:8} | {label:14} | {reqs:5} | {:9.2} | {:9.2} | {:9.2} | {:9.2} | {:8.4}",
                    s.p50_us,
                    s.p99_us,
                    s.client_cpu_us_per_req,
                    s.relay_cpu_us_per_req,
                    s.client_wake_frac
                );
                let cell = d_idx * d_variants.len() + v_idx;
                d_p50[cell].push(s.p50_us);
                d_p99[cell].push(s.p99_us);
                d_ccpu[cell].push(s.client_cpu_us_per_req);
                d_wake[cell].push(s.client_wake_frac);
            }
        }
    }
    println!("\n--- Compare (d) {rounds}-Round Summary (median [min..max]) ---");
    // `slow`: rounds whose p50 is at least 1.2 times the median round's.
    println!(
        "  {:>8} | {:14} | {:>27} | {:>4} | {:>27} | {:>25} | {:>23}",
        "delay_us",
        "variant",
        "p50_us med [min..max]",
        "slow",
        "p99_us med [min..max]",
        "cli_cpu med [min..max]",
        "wake med [min..max]"
    );
    for (d_idx, &delay_us) in DELAYS_US.iter().enumerate() {
        for (v_idx, &(label, _, _, _)) in d_variants.iter().enumerate() {
            let cell = d_idx * d_variants.len() + v_idx;
            let (p50m, p50l, p50h) = median_min_max(&d_p50[cell]);
            let slow = d_p50[cell].iter().filter(|&&p| p >= 1.2 * p50m).count();
            let (p99m, p99l, p99h) = median_min_max(&d_p99[cell]);
            let (cm, cl, ch) = median_min_max(&d_ccpu[cell]);
            let (wm, wl, wh) = median_min_max(&d_wake[cell]);
            println!(
                "  {delay_us:8} | {label:14} | {p50m:8.2} [{p50l:8.2}..{p50h:8.2}] | {slow:4} | {p99m:8.2} [{p99l:8.2}..{p99h:8.2}] | {cm:7.2} [{cl:7.2}..{ch:7.2}] | {wm:.4} [{wl:.4}..{wh:.4}]"
            );
        }
    }

    println!(
        "\nring_spin compare-defaults ({mode}) finished in {:.2}s",
        t0.elapsed().as_secs_f64()
    );
}

fn run_all(cfg: BenchConfig) {
    let mode = if cfg.smoke { "smoke" } else { "full" };
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let t0 = Instant::now();
    println!(
        "ring_spin benchmark ({mode}, {build}, cpu_clock={})",
        cpu_clock_source_label()
    );
    run_part_a(cfg);
    run_part_b(cfg);
    run_part_c(cfg);
    run_part_d(cfg);
    println!(
        "\nring_spin ({mode}) finished in {:.2}s",
        t0.elapsed().as_secs_f64()
    );
}

/// Entry point shared with `tests/ring_spin_smoke.rs` via `#[path]`.
pub fn run_smoke() {
    run_all(BenchConfig::smoke());
    run_compare_defaults(BenchConfig::smoke());
}

fn main() {
    let mut smoke = false;
    let mut compare_defaults = false;
    let mut rounds = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => smoke = true,
            "--compare-defaults" => compare_defaults = true,
            "--rounds" => match args.next().and_then(|n| n.parse::<usize>().ok()) {
                Some(n) if n > 0 => rounds = Some(n),
                _ => {
                    eprintln!("--rounds takes a positive number");
                    std::process::exit(2);
                }
            },
            "--bench" => {}
            other => {
                eprintln!(
                    "unknown argument {other:?} (supported: --smoke, --compare-defaults, --rounds N, --bench)"
                );
                std::process::exit(2);
            }
        }
    }
    let mut cfg = if smoke {
        BenchConfig::smoke()
    } else {
        BenchConfig::full()
    };
    if let Some(n) = rounds {
        cfg.rounds = n;
    }
    if compare_defaults {
        run_compare_defaults(cfg);
    } else if smoke {
        run_all(cfg);
        run_compare_defaults(cfg);
    } else {
        run_all(cfg);
    }
}
