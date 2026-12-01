#![forbid(unsafe_code)]

//! Switch dataplane loop: the old polling loops vs the event-driven [`Switch::run`], same run.
//!
//! Sandboxes are bare [`WardenShmNicHandle`] endpoints on threads that block on the ring
//! `eventfd` (no spin), so the differences come from the switch loop alone. Per strategy:
//!
//! - `local rtt`: 64 B IPv6/UDP ping A -> switch -> B, echoed back, p50/p99 and switch CPU/RTT.
//! - `tunnel rtt`: A on switch 1 -> `RVTN` UDP tunnel -> switch 2 -> B and back.
//! - `bulk`: 1,500 B frames, 1 pair and 8 pairs through one switch, delivered Gbps.
//! - `idle`: switch-thread CPU% of one core with 100 registered idle sandboxes.
//! - `trickle`: the same 100 sandboxes each sending one frame every 10 ms to a sink sandbox.
//!
//! Switch CPU is read from `/proc/self/task/*/schedstat` for threads named `rvsw-*`.
//!
//! ```sh
//! cargo bench -p rvisor-worker-switch --bench switch_loop_bench
//! ```

use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory, LocationEntry, ManualClock,
    MeshSet, MockUpstreamResolver, NicFrame, NicPort, RateLimits, SandboxRegistration,
    SharedMemNicPort, Switch, SwitchConfig, UdpTunnelTransport, WardenShmNicHandle,
    build_ipv6_udp_packet,
};

const TRIALS: usize = 5;
const RTT_WARMUP: usize = 100;
const RTT_ITERS: usize = 1_000;
const BULK_FRAMES: usize = 100_000;
const BULK_PAIRS: usize = 8;
const IDLE_SANDBOXES: usize = 100;
const CPU_WINDOW: Duration = Duration::from_secs(3);
const NETWORK: u64 = 42;

const TRICKLE_PERIOD: Duration = Duration::from_millis(10);

#[derive(Copy, Clone, Eq, PartialEq)]
enum Strategy {
    /// `run_until(stop, 1 ms)` as the production CLI ran it before this change.
    PollSleep1ms,
    /// The `guest_tcp_3col` / `l2_wakeup_bench` pump: spin 4,000, yield 200, then 50 us sleeps.
    PollSpin,
    /// [`Switch::run`] with [`SwitchConfig::idle_spin`] set to this many microseconds.
    Epoll(u64),
}

const STRATEGIES: [(Strategy, &str); 6] = [
    (Strategy::PollSleep1ms, "poll + 1 ms sleep (old CLI)"),
    (Strategy::PollSpin, "poll + spin/yield/50us (old bench)"),
    (Strategy::Epoll(0), "epoll run, no spin"),
    (Strategy::Epoll(25), "epoll run, 25 us spin"),
    (Strategy::Epoll(50), "epoll run, 50 us spin"),
    (Strategy::Epoll(100), "epoll run, 100 us spin"),
];

impl Strategy {
    fn idle_spin(self) -> Duration {
        match self {
            Self::Epoll(us) => Duration::from_micros(us),
            _ => Duration::ZERO,
        }
    }
}

struct SwitchThread {
    sw: Arc<Switch>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SwitchThread {
    fn spawn(sw: &Arc<Switch>, strategy: Strategy, name: &str) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (bg, stop_bg) = (Arc::clone(sw), Arc::clone(&stop));
        let handle = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || match strategy {
                Strategy::Epoll(_) => bg.run(),
                Strategy::PollSleep1ms => {
                    while !stop_bg.load(Ordering::Relaxed) {
                        if bg.poll_once() == 0 {
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
                Strategy::PollSpin => {
                    let mut idle = 0u32;
                    while !stop_bg.load(Ordering::Acquire) {
                        if bg.poll_once() > 0 {
                            idle = 0;
                            continue;
                        }
                        idle = idle.saturating_add(1);
                        if idle < 4_000 {
                            core::hint::spin_loop();
                        } else if idle < 4_200 {
                            thread::yield_now();
                        } else {
                            thread::sleep(Duration::from_micros(50));
                        }
                    }
                }
            })
            .expect("spawn switch thread");
        Self {
            sw: Arc::clone(sw),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for SwitchThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.sw.stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Owns endpoint threads; sets `stop` and joins on drop.
struct Workers {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

fn switch_cpu_ns() -> u64 {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    let mut total = 0u64;
    for task in tasks.flatten() {
        let dir = task.path();
        let ours = std::fs::read_to_string(dir.join("comm")).is_ok_and(|c| c.starts_with("rvsw-"));
        if !ours {
            continue;
        }
        if let Ok(stat) = std::fs::read_to_string(dir.join("schedstat")) {
            total += stat
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    total
}

struct Cluster {
    locations: Arc<InMemoryLocationDirectory>,
}

impl Cluster {
    fn new() -> Self {
        Self {
            locations: Arc::new(InMemoryLocationDirectory::new()),
        }
    }

    fn switch(&self, worker_id: u64, strategy: Strategy) -> Arc<Switch> {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut cfg = SwitchConfig::new(worker_id, 1, [0x5A; 32], [0xC3; 32]);
        cfg.idle_spin = strategy.idle_spin();
        Arc::new(
            Switch::new(
                cfg,
                Arc::new(UdpTunnelTransport::bind(addr).expect("bind udp")),
                Arc::clone(&self.locations) as _,
                Arc::new(InMemoryAliasDirectory::new()),
                Arc::new(MockUpstreamResolver::new()),
                Arc::new(ManualClock::new(10_000)),
                None,
            )
            .expect("Switch::new"),
        )
    }

    fn sandbox(&self, sw: &Switch, job_id: JobId) -> (Ipv6Addr, WardenShmNicHandle) {
        let (port, mut warden) = SharedMemNicPort::pair().expect("shm pair");
        warden.set_spin_iters(0);
        let ip = sw
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: 1,
                network_id: NETWORK,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![],
                dedicated_ingress_ips: vec![],
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port) as Arc<dyn NicPort>,
                imported_state: None,
            })
            .expect("register sandbox");
        self.locations.upsert(LocationEntry {
            job_id,
            worker_id: sw.worker_id(),
            worker_addr: sw.local_tunnel_addr(),
            region_id: sw.region_id(),
            epoch: PlacementEpoch(1),
            tenant_id: 1,
            environment_id: 0,
            network_id: NETWORK,
            mesh_ids: MeshSet::EMPTY,
        });
        (ip, warden)
    }
}

/// Echoes every frame back with IPv6 source and destination swapped.
fn spawn_echo(stop: &Arc<AtomicBool>, mut warden: WardenShmNicHandle) -> JoinHandle<()> {
    let stop = Arc::clone(stop);
    thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            if let Ok(mut frame) = warden.recv_blocking(Some(Duration::from_millis(50))) {
                frame.payload[8..40].rotate_left(16);
                let _ = warden.send_blocking(&frame, Some(Duration::from_secs(1)));
            }
        }
    })
}

fn percentile_us(sorted: &[u64], pct: f64) -> f64 {
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx] as f64 / 1_000.0
}

struct Rtt {
    p50: f64,
    p99: f64,
    cpu_us: f64,
}

fn measure_rtt(client: &mut WardenShmNicHandle, ping: &NicFrame) -> Rtt {
    let mut samples = Vec::with_capacity(RTT_ITERS);
    let mut cpu0 = 0;
    for i in 0..RTT_WARMUP + RTT_ITERS {
        if i == RTT_WARMUP {
            cpu0 = switch_cpu_ns();
        }
        let t0 = Instant::now();
        client.tx_send(ping).expect("tx_send ping");
        client
            .recv_blocking(Some(Duration::from_secs(5)))
            .expect("echo lost");
        if i >= RTT_WARMUP {
            samples.push(t0.elapsed().as_nanos() as u64);
        }
    }
    let cpu = switch_cpu_ns() - cpu0;
    samples.sort_unstable();
    Rtt {
        p50: percentile_us(&samples, 0.50),
        p99: percentile_us(&samples, 0.99),
        cpu_us: cpu as f64 / 1_000.0 / RTT_ITERS as f64,
    }
}

fn ping_frame(src: Ipv6Addr, dst: Ipv6Addr, len: usize) -> NicFrame {
    NicFrame::new_ip(build_ipv6_udp_packet(
        src,
        dst,
        40_000,
        50_000,
        &vec![0x5A; len - 48],
    ))
}

fn run_local_rtt(strategy: Strategy, seq: u64) -> Rtt {
    let c = Cluster::new();
    let sw = c.switch(1, strategy);
    let (ip_a, mut a) = c.sandbox(&sw, JobId::new(1, seq * 2));
    let (ip_b, b) = c.sandbox(&sw, JobId::new(1, seq * 2 + 1));
    let stop = Arc::new(AtomicBool::new(false));
    let _workers = Workers {
        stop: Arc::clone(&stop),
        handles: vec![spawn_echo(&stop, b)],
    };
    let _sw = SwitchThread::spawn(&sw, strategy, "rvsw-1");
    measure_rtt(&mut a, &ping_frame(ip_a, ip_b, 64))
}

fn run_tunnel_rtt(strategy: Strategy, seq: u64) -> Rtt {
    let c = Cluster::new();
    let sw1 = c.switch(1, strategy);
    let sw2 = c.switch(2, strategy);
    let (ip_a, mut a) = c.sandbox(&sw1, JobId::new(2, seq * 2));
    let (ip_b, b) = c.sandbox(&sw2, JobId::new(2, seq * 2 + 1));
    let stop = Arc::new(AtomicBool::new(false));
    let _workers = Workers {
        stop: Arc::clone(&stop),
        handles: vec![spawn_echo(&stop, b)],
    };
    let _t1 = SwitchThread::spawn(&sw1, strategy, "rvsw-1");
    let _t2 = SwitchThread::spawn(&sw2, strategy, "rvsw-2");
    measure_rtt(&mut a, &ping_frame(ip_a, ip_b, 64))
}

/// Delivered Gbps of 1,500 B frames from `pairs` senders to `pairs` receivers on one switch, the
/// fraction of sent frames that arrived, and switch-thread CPU (% of one core) until the last
/// frame arrived (sampled every 2 ms).
fn run_bulk(strategy: Strategy, seq: u64, pairs: usize) -> (f64, f64, f64) {
    let c = Cluster::new();
    let sw = c.switch(1, strategy);
    let per_pair = BULK_FRAMES / pairs;
    let received = Arc::new(AtomicU64::new(0));
    let mut senders = Vec::new();
    let mut receivers = Vec::new();
    for p in 0..pairs as u64 {
        let (ip_s, s) = c.sandbox(&sw, JobId::new(3, seq * 100 + 2 * p));
        let (ip_r, r) = c.sandbox(&sw, JobId::new(3, seq * 100 + 2 * p + 1));
        senders.push((ping_frame(ip_s, ip_r, 1_500), s));
        receivers.push(r);
    }
    let _sw = SwitchThread::spawn(&sw, strategy, "rvsw-1");
    let t0 = Instant::now();
    let cpu0 = switch_cpu_ns();
    let sampling = Arc::new(AtomicBool::new(true));
    let sampler = {
        let sampling = Arc::clone(&sampling);
        thread::spawn(move || {
            let mut samples = Vec::new();
            while sampling.load(Ordering::Acquire) {
                samples.push((t0.elapsed().as_nanos() as u64, switch_cpu_ns()));
                thread::sleep(Duration::from_millis(2));
            }
            samples
        })
    };
    let last_rx = Arc::new(AtomicU64::new(0));
    let mut handles = Vec::new();
    for mut r in receivers {
        let (received, last_rx) = (Arc::clone(&received), Arc::clone(&last_rx));
        handles.push(thread::spawn(move || {
            let mut buf = Vec::with_capacity(1_600);
            let mut got = 0usize;
            while got < per_pair {
                if r.recv_blocking_into(&mut buf, Some(Duration::from_millis(300)))
                    .is_err()
                {
                    break;
                }
                got += 1;
                received.fetch_add(1, Ordering::Relaxed);
                last_rx.fetch_max(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }));
    }
    for (frame, mut s) in senders {
        handles.push(thread::spawn(move || {
            for _ in 0..per_pair {
                if s.send_blocking(&frame, Some(Duration::from_secs(2)))
                    .is_err()
                {
                    break;
                }
            }
            // Keep the ring open until the receivers finish.
            thread::sleep(Duration::from_millis(400));
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    sampling.store(false, Ordering::Release);
    let samples = sampler.join().expect("sampler");
    let last = last_rx.load(Ordering::Relaxed);
    let (t_cpu, cpu) = samples
        .iter()
        .rev()
        .find(|&&(t, _)| t <= last)
        .copied()
        .unwrap_or((1, cpu0));
    let got = received.load(Ordering::Relaxed);
    let gbps = got as f64 * 1_500.0 * 8.0 / (last as f64 / 1e9) / 1e9;
    let cpu_pct = (cpu - cpu0) as f64 / t_cpu as f64 * 100.0;
    (
        gbps,
        got as f64 / (per_pair * pairs) as f64 * 100.0,
        cpu_pct,
    )
}

fn run_idle(strategy: Strategy) -> f64 {
    let c = Cluster::new();
    let sw = c.switch(1, strategy);
    let wardens: Vec<_> = (0..IDLE_SANDBOXES as u64)
        .map(|i| c.sandbox(&sw, JobId::new(4, i)).1)
        .collect();
    let _sw = SwitchThread::spawn(&sw, strategy, "rvsw-1");
    thread::sleep(Duration::from_millis(300));
    let cpu0 = switch_cpu_ns();
    let t0 = Instant::now();
    thread::sleep(CPU_WINDOW);
    let cpu = switch_cpu_ns() - cpu0;
    let wall = t0.elapsed();
    drop(wardens);
    cpu as f64 / wall.as_nanos() as f64 * 100.0
}

fn run_trickle(strategy: Strategy) -> f64 {
    let c = Cluster::new();
    let sw = c.switch(1, strategy);
    let (sink_ip, mut sink) = c.sandbox(&sw, JobId::new(5, 0));
    let sources: Vec<_> = (1..=IDLE_SANDBOXES as u64)
        .map(|i| {
            let (ip, w) = c.sandbox(&sw, JobId::new(5, i));
            (ping_frame(ip, sink_ip, 64), w)
        })
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicU64::new(0));
    let sink_thread = {
        let (stop, received) = (Arc::clone(&stop), Arc::clone(&received));
        thread::spawn(move || {
            let mut buf = Vec::new();
            while !stop.load(Ordering::Acquire) {
                if sink
                    .recv_blocking_into(&mut buf, Some(Duration::from_millis(50)))
                    .is_ok()
                {
                    received.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
    };
    let feeder = {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            let mut sources = sources;
            let step = TRICKLE_PERIOD / IDLE_SANDBOXES as u32;
            let mut next = Instant::now();
            let mut i = 0usize;
            while !stop.load(Ordering::Acquire) {
                let (frame, w) = &mut sources[i % IDLE_SANDBOXES];
                let _ = w.tx_send(frame);
                i += 1;
                next += step;
                if let Some(d) = next.checked_duration_since(Instant::now()) {
                    thread::sleep(d);
                }
            }
        })
    };
    let _sw = SwitchThread::spawn(&sw, strategy, "rvsw-1");
    thread::sleep(Duration::from_millis(300));
    let cpu0 = switch_cpu_ns();
    let t0 = Instant::now();
    thread::sleep(CPU_WINDOW);
    let cpu = switch_cpu_ns() - cpu0;
    let wall = t0.elapsed();
    let _workers = Workers {
        stop,
        handles: vec![feeder, sink_thread],
    };
    assert!(
        received.load(Ordering::Relaxed) > 0,
        "trickle never arrived"
    );
    cpu as f64 / wall.as_nanos() as f64 * 100.0
}

fn median_min_max(mut v: Vec<f64>) -> (f64, f64, f64) {
    v.sort_by(f64::total_cmp);
    (v[v.len() / 2], v[0], v[v.len() - 1])
}

fn main() {
    println!("=== Switch loop: polling vs epoll, same run ===");
    println!(
        "trials={TRIALS} rtt={RTT_WARMUP}+{RTT_ITERS} x 64 B | bulk {BULK_FRAMES} x 1,500 B over 1 and {BULK_PAIRS} pairs | idle {IDLE_SANDBOXES} sandboxes, {} s",
        CPU_WINDOW.as_secs()
    );
    const COLS: usize = 14;
    let n = STRATEGIES.len();
    let mut cols: Vec<Vec<Vec<f64>>> = vec![vec![Vec::new(); COLS]; n];
    let mut seq = 1u64;
    for trial in 1..=TRIALS {
        for (k, &(s, name)) in STRATEGIES.iter().enumerate() {
            let l = run_local_rtt(s, seq);
            let t = run_tunnel_rtt(s, seq);
            let (b1, d1, c1) = run_bulk(s, seq, 1);
            let (b8, d8, c8) = run_bulk(s, seq + 1, BULK_PAIRS);
            let idle = run_idle(s);
            let trickle = run_trickle(s);
            seq += 2;
            println!(
                "  trial {trial} | {name:<34} | local p50={:>8.2} p99={:>8.2} cpu/rtt={:>7.2} us | tunnel p50={:>8.2} p99={:>8.2} cpu/rtt={:>7.2} us | bulk 1p={b1:>6.2} Gbps ({d1:.1}%, sw cpu {c1:.0}%) {BULK_PAIRS}p={b8:>6.2} Gbps ({d8:.1}%, sw cpu {c8:.0}%) | idle={idle:>7.3}% trickle={trickle:>6.2}%",
                l.p50, l.p99, l.cpu_us, t.p50, t.p99, t.cpu_us
            );
            let row = [
                l.p50, l.p99, l.cpu_us, t.p50, t.p99, t.cpu_us, b1, d1, b8, d8, idle, trickle, c1,
                c8,
            ];
            for (c, v) in row.into_iter().enumerate() {
                cols[k][c].push(v);
            }
        }
    }

    println!(
        "\n| Loop | local RTT p50 (us) | local RTT p99 (us) | switch CPU / local RTT (us) | tunnel RTT p50 (us) | tunnel RTT p99 (us) | switch CPU / tunnel RTT (us) | bulk 1 pair (Gbps) | bulk {BULK_PAIRS} pairs (Gbps) | idle CPU, {IDLE_SANDBOXES} sandboxes (% core) | trickle CPU, {IDLE_SANDBOXES} x 1 frame / {} ms (% core) |",
        TRICKLE_PERIOD.as_millis()
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    let cell = |v: &Vec<f64>, prec: usize| {
        let (m, lo, hi) = median_min_max(v.clone());
        format!("{m:.prec$} `[{lo:.prec$}–{hi:.prec$}]`")
    };
    for (k, &(_, name)) in STRATEGIES.iter().enumerate() {
        let c = &cols[k];
        println!(
            "| {name} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            cell(&c[0], 2),
            cell(&c[1], 2),
            cell(&c[2], 2),
            cell(&c[3], 2),
            cell(&c[4], 2),
            cell(&c[5], 2),
            cell(&c[6], 2),
            cell(&c[8], 2),
            cell(&c[10], 3),
            cell(&c[11], 2),
        );
    }
    println!("\nbulk switch-thread CPU, % of one core until the last frame (median [min–max]):");
    for (k, &(_, name)) in STRATEGIES.iter().enumerate() {
        println!(
            "  {name:<34} 1 pair {} | {BULK_PAIRS} pairs {}",
            cell(&cols[k][12], 1),
            cell(&cols[k][13], 1)
        );
    }
    println!("\nbulk delivered % (median [min–max]):");
    for (k, &(_, name)) in STRATEGIES.iter().enumerate() {
        println!(
            "  {name:<34} 1 pair {} | {BULK_PAIRS} pairs {}",
            cell(&cols[k][7], 1),
            cell(&cols[k][9], 1)
        );
    }
}
