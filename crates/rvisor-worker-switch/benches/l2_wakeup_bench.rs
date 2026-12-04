#![forbid(unsafe_code)]

//! Layer 2 wakeup strategy benchmark for [`WardenShmNicPump`] + local [`Switch`] forwarding.
//!
//! Same topology as `guest_tcp_3col` Layer 2 without the guest and TCP stacks: a client thread
//! (standing in for the guest vCPU) queues a 64 B IPv6/UDP frame, calls the pump's `tx_waker`,
//! and blocks on a condvar until pump A's RX thread delivers the echo that sandbox B's pump
//! bounced back through the switch. Per strategy, in the same run:
//!
//! - `rtt`: p50/p99 round trip over 2,000 pings, plus pump-thread CPU per round trip.
//! - `idle`: pump-thread CPU% (of one core) across 100 pumps with no traffic.
//! - `trickle`: pump-thread CPU% across 100 pumps each receiving one frame every 10 ms.
//!
//! CPU is read from `/proc/self/task/*/schedstat` for threads named `rvisor-warden-n*`.
//!
//! ```sh
//! cargo bench -p rvisor-worker-switch --bench l2_wakeup_bench
//! ```

use std::collections::VecDeque;
use std::net::Ipv6Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_net::wire::{NIC_FLAG_TX_CSUM, NicFrameMeta};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory, ManualClock,
    MockUpstreamResolver, NicFrame, NicPort, RateLimits, SandboxRegistration, SharedMemNicPort,
    ShmNicError, Switch, SwitchConfig, UdpTunnelTransport, WardenNicDriver, WardenNicPumpConfig,
    WardenShmNicPump, build_ipv6_udp_packet,
};

const TRIALS: usize = 5;
const RTT_WARMUP: usize = 200;
const RTT_ITERS: usize = 2_000;
const IDLE_PUMPS: usize = 100;
const CPU_WINDOW: Duration = Duration::from_secs(3);
const TRICKLE_PERIOD: Duration = Duration::from_millis(10);

#[derive(Copy, Clone)]
struct Strategy {
    name: &'static str,
    rx_poll_timeout: Duration,
    rx_spin: Duration,
    inline_tx: bool,
}

/// The first row reproduces the pre-change pump: TX handed to the TX thread by condvar, RX blocks
/// immediately, and the RX thread re-wakes every 25 ms to check for stop.
const STRATEGIES: [Strategy; 4] = [
    Strategy {
        name: "blocking, 25ms (old)",
        rx_poll_timeout: Duration::from_millis(25),
        rx_spin: Duration::ZERO,
        inline_tx: false,
    },
    Strategy {
        name: "inline TX",
        rx_poll_timeout: Duration::from_secs(1),
        rx_spin: Duration::ZERO,
        inline_tx: true,
    },
    Strategy {
        name: "inline TX + 25us spin",
        rx_poll_timeout: Duration::from_secs(1),
        rx_spin: Duration::from_micros(25),
        inline_tx: true,
    },
    Strategy {
        name: "inline TX + 50us spin",
        rx_poll_timeout: Duration::from_secs(1),
        rx_spin: Duration::from_micros(50),
        inline_tx: true,
    },
];

impl Strategy {
    fn config(self) -> WardenNicPumpConfig {
        WardenNicPumpConfig {
            rx_poll_timeout: self.rx_poll_timeout,
            rx_spin: self.rx_spin,
            inline_tx: self.inline_tx,
            ..WardenNicPumpConfig::default()
        }
    }
}

fn pump_cpu_ns() -> u64 {
    let mut total = 0u64;
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    for task in tasks.flatten() {
        let dir = task.path();
        let is_pump = std::fs::read_to_string(dir.join("comm"))
            .map(|c| c.starts_with("rvisor-warden-n"))
            .unwrap_or(false);
        if !is_pump {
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

fn percentile_us(sorted: &[u64], pct: f64) -> f64 {
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx] as f64 / 1_000.0
}

fn median_min_max(mut v: Vec<f64>) -> (f64, f64, f64) {
    v.sort_by(f64::total_cmp);
    (v[v.len() / 2], v[0], v[v.len() - 1])
}

type Queue = Mutex<VecDeque<(NicFrameMeta, Vec<u8>)>>;

#[allow(clippy::type_complexity)]
fn drain_queue(
    q: &Queue,
    emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
) -> usize {
    let mut q = q.lock().unwrap();
    let mut sent = 0;
    while let Some((meta, pkt)) = q.pop_front() {
        if emit(meta, &pkt).is_err() {
            q.push_front((meta, pkt));
            break;
        }
        sent += 1;
    }
    sent
}

/// Sandbox B: swaps IPv6 source and destination and queues the frame back.
struct EchoDriver {
    tx: Queue,
}

impl WardenNicDriver for EchoDriver {
    fn process_rx_batch(&self, frames: &[(NicFrameMeta, &[u8])]) {
        let mut q = self.tx.lock().unwrap();
        for &(_, pkt) in frames {
            let mut reply = pkt.to_vec();
            reply[8..40].rotate_left(16);
            q.push_back((
                NicFrameMeta::new(NIC_FLAG_TX_CSUM, 0, reply.len() as u32),
                reply,
            ));
        }
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        drain_queue(&self.tx, emit)
    }

    fn poll_timers(&self) {}

    fn next_timer_wait(&self) -> Option<Duration> {
        Some(Duration::from_millis(5))
    }
}

/// Sandbox A: the client queues pings; RX counts echoes and wakes the waiting client.
struct ClientDriver {
    tx: Queue,
    replies: Mutex<u64>,
    cv: Condvar,
}

impl WardenNicDriver for ClientDriver {
    fn process_rx_batch(&self, frames: &[(NicFrameMeta, &[u8])]) {
        *self.replies.lock().unwrap() += frames.len() as u64;
        self.cv.notify_one();
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        drain_queue(&self.tx, emit)
    }

    fn poll_timers(&self) {}

    fn next_timer_wait(&self) -> Option<Duration> {
        Some(Duration::from_millis(5))
    }
}

/// Idle/trickle sandbox: counts RX frames, never transmits, no timers.
struct SinkDriver {
    rx: AtomicU64,
}

impl WardenNicDriver for SinkDriver {
    fn process_rx_batch(&self, frames: &[(NicFrameMeta, &[u8])]) {
        self.rx.fetch_add(frames.len() as u64, Ordering::Relaxed);
    }

    fn drain_tx_batch(
        &self,
        _emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        0
    }

    fn poll_timers(&self) {}

    fn next_timer_wait(&self) -> Option<Duration> {
        None
    }
}

/// Same switch loop as `guest_tcp_3col`'s `SwitchPumpGuard`: spin, yield, then 50 us sleeps.
struct SwitchThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SwitchThread {
    fn spawn(sw: Arc<Switch>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut idle = 0u32;
            while !stop_bg.load(Ordering::Acquire) {
                if sw.poll_once() > 0 {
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
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for SwitchThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn register(sw: &Switch, job_id: JobId, port: &Arc<SharedMemNicPort>) -> Ipv6Addr {
    sw.register_sandbox(SandboxRegistration {
        job_id,
        tenant_id: 1,
        network_id: 42,
        epoch: PlacementEpoch(1),
        lease_deadline_ms: u64::MAX,
        egress_blocks: vec![],
        dedicated_ingress_ips: vec![],
        egress_policy: EgressPolicy::deny_all(),
        rate_limits: RateLimits::UNLIMITED,
        nic: Arc::clone(port) as Arc<dyn NicPort>,
        imported_state: None,
    })
    .expect("register sandbox")
}

struct RttResult {
    p50_us: f64,
    p99_us: f64,
    cpu_us_per_rtt: f64,
}

fn run_rtt(strategy: Strategy, seq: u64) -> RttResult {
    let transport =
        Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind udp"));
    let sw = Arc::new(
        Switch::new(
            SwitchConfig::new(1, 1, [0x5A; 32], [0xC3; 32]),
            transport,
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            Arc::new(ManualClock::new(10_000)),
            None,
        )
        .expect("Switch::new"),
    );
    let (port_a, warden_a) = SharedMemNicPort::pair().expect("pair A");
    let (port_b, warden_b) = SharedMemNicPort::pair().expect("pair B");
    let (port_a, port_b) = (Arc::new(port_a), Arc::new(port_b));
    let ip_a = register(&sw, JobId::new(9, seq * 2), &port_a);
    let ip_b = register(&sw, JobId::new(9, seq * 2 + 1), &port_b);

    let client = Arc::new(ClientDriver {
        tx: Mutex::new(VecDeque::new()),
        replies: Mutex::new(0),
        cv: Condvar::new(),
    });
    let echo = Arc::new(EchoDriver {
        tx: Mutex::new(VecDeque::new()),
    });
    let mut pump_a = WardenShmNicPump::spawn(
        warden_a,
        Arc::clone(&client) as Arc<dyn WardenNicDriver>,
        strategy.config(),
    )
    .expect("pump A");
    let mut pump_b = WardenShmNicPump::spawn(
        warden_b,
        Arc::clone(&echo) as Arc<dyn WardenNicDriver>,
        strategy.config(),
    )
    .expect("pump B");
    let switch_thread = SwitchThread::spawn(Arc::clone(&sw));
    let waker = pump_a.tx_waker();

    // 40 B IPv6 + 8 B UDP + 16 B body = 64 B frame.
    let ping = build_ipv6_udp_packet(ip_a, ip_b, 40_000, 50_000, &[0x5A; 16]);
    let meta = NicFrameMeta::new(NIC_FLAG_TX_CSUM, 0, ping.len() as u32);
    let mut samples = Vec::with_capacity(RTT_ITERS);
    let mut expected = 0u64;
    let mut cpu_start = 0;
    for i in 0..RTT_WARMUP + RTT_ITERS {
        if i == RTT_WARMUP {
            cpu_start = pump_cpu_ns();
        }
        expected += 1;
        let t0 = Instant::now();
        client.tx.lock().unwrap().push_back((meta, ping.clone()));
        waker();
        let mut got = client.replies.lock().unwrap();
        while *got < expected {
            let (g, res) = client.cv.wait_timeout(got, Duration::from_secs(5)).unwrap();
            got = g;
            assert!(!res.timed_out(), "{}: echo lost at ping {i}", strategy.name);
        }
        drop(got);
        if i >= RTT_WARMUP {
            samples.push(t0.elapsed().as_nanos() as u64);
        }
    }
    let cpu_ns = pump_cpu_ns() - cpu_start;

    drop(switch_thread);
    pump_a.shutdown();
    pump_b.shutdown();
    samples.sort_unstable();
    RttResult {
        p50_us: percentile_us(&samples, 0.50),
        p99_us: percentile_us(&samples, 0.99),
        cpu_us_per_rtt: cpu_ns as f64 / 1_000.0 / RTT_ITERS as f64,
    }
}

/// Returns pump-thread CPU% of one core over [`CPU_WINDOW`] across [`IDLE_PUMPS`] pumps, with
/// one frame per pump every [`TRICKLE_PERIOD`] when `trickle` is set.
fn run_idle(strategy: Strategy, trickle: bool) -> f64 {
    let mut ports = Vec::with_capacity(IDLE_PUMPS);
    let mut pumps = Vec::with_capacity(IDLE_PUMPS);
    let sink = Arc::new(SinkDriver {
        rx: AtomicU64::new(0),
    });
    for _ in 0..IDLE_PUMPS {
        let (port, warden) = SharedMemNicPort::pair().expect("idle pair");
        let pump = WardenShmNicPump::spawn(
            warden,
            Arc::clone(&sink) as Arc<dyn WardenNicDriver>,
            strategy.config(),
        )
        .expect("idle pump");
        ports.push(port);
        pumps.push(pump);
    }
    thread::sleep(Duration::from_millis(300));

    let stop = Arc::new(AtomicBool::new(false));
    let feeder = trickle.then(|| {
        let stop = Arc::clone(&stop);
        let ports = std::mem::take(&mut ports);
        thread::spawn(move || {
            let frame = NicFrame::new_ip(vec![0x60; 64]);
            let step = TRICKLE_PERIOD / IDLE_PUMPS as u32;
            let mut next = Instant::now();
            let mut i = 0usize;
            while !stop.load(Ordering::Acquire) {
                let _ = ports[i % IDLE_PUMPS].try_send(&frame);
                i += 1;
                next += step;
                if let Some(d) = next.checked_duration_since(Instant::now()) {
                    thread::sleep(d);
                }
            }
            ports
        })
    });

    let cpu0 = pump_cpu_ns();
    let t0 = Instant::now();
    thread::sleep(CPU_WINDOW);
    let cpu = pump_cpu_ns() - cpu0;
    let wall = t0.elapsed();

    stop.store(true, Ordering::Release);
    if let Some(f) = feeder {
        ports = f.join().expect("feeder");
    }
    if trickle {
        assert!(
            sink.rx.load(Ordering::Relaxed) > 0,
            "trickle frames never arrived"
        );
    }
    drop(pumps);
    drop(ports);
    cpu as f64 / wall.as_nanos() as f64 * 100.0
}

fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, Iterator::count)
}

fn soft_open_file_limit() -> Option<usize> {
    std::fs::read_to_string("/proc/self/limits")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("Max open files"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Exits before measuring anything when the soft open-file limit cannot hold [`IDLE_PUMPS`]
/// pumps, rather than panicking in the first idle window.
fn require_open_file_limit() {
    let before = open_fds();
    let (port, warden) = SharedMemNicPort::pair().expect("probe pair");
    let sink = Arc::new(SinkDriver {
        rx: AtomicU64::new(0),
    });
    let pump = WardenShmNicPump::spawn(warden, sink, STRATEGIES[0].config()).expect("probe pump");
    let per_pump = open_fds() - before;
    drop((pump, port));

    let need = before + per_pump * IDLE_PUMPS + 32;
    let Some(soft) = soft_open_file_limit() else {
        return;
    };
    if soft < need {
        eprintln!(
            "l2_wakeup_bench: {IDLE_PUMPS} idle pumps hold {per_pump} descriptors each and need an open-file soft limit of at least {need}; it is {soft}. Raise it first, for example `ulimit -n {}`.",
            need.next_power_of_two()
        );
        std::process::exit(1);
    }
}

fn main() {
    require_open_file_limit();
    println!("=== L2 wakeup strategy: WardenShmNicPump + Switch local forwarding ===");
    println!(
        "trials={TRIALS} rtt={RTT_WARMUP}+{RTT_ITERS} x 64 B echo | idle/trickle: {IDLE_PUMPS} pumps, {} s window, trickle 1 frame/pump/{} ms",
        CPU_WINDOW.as_secs(),
        TRICKLE_PERIOD.as_millis()
    );

    let n = STRATEGIES.len();
    let mut p50 = vec![Vec::new(); n];
    let mut p99 = vec![Vec::new(); n];
    let mut cpu_rtt = vec![Vec::new(); n];
    let mut idle = vec![Vec::new(); n];
    let mut trickle = vec![Vec::new(); n];
    let mut seq = 1u64;
    for trial in 1..=TRIALS {
        for (k, s) in STRATEGIES.iter().enumerate() {
            let r = run_rtt(*s, seq);
            seq += 1;
            let i = run_idle(*s, false);
            let t = run_idle(*s, true);
            println!(
                "  trial {trial} | {:<24} | rtt p50={:>7.2} us p99={:>7.2} us cpu/rtt={:>6.2} us | idle={:>6.3}% | trickle={:>6.2}%",
                s.name, r.p50_us, r.p99_us, r.cpu_us_per_rtt, i, t
            );
            p50[k].push(r.p50_us);
            p99[k].push(r.p99_us);
            cpu_rtt[k].push(r.cpu_us_per_rtt);
            idle[k].push(i);
            trickle[k].push(t);
        }
    }

    println!(
        "\n| Strategy | RTT p50 (us) | RTT p99 (us) | pump CPU / RTT (us) | idle CPU, 100 pumps (% core) | trickle CPU, 100 pumps (% core) |"
    );
    println!("|---|---:|---:|---:|---:|---:|");
    let cell = |v: &Vec<f64>, prec: usize| {
        let (m, lo, hi) = median_min_max(v.clone());
        format!("{m:.prec$} `[{lo:.prec$}–{hi:.prec$}]`")
    };
    for (k, s) in STRATEGIES.iter().enumerate() {
        println!(
            "| {} | {} | {} | {} | {} | {} |",
            s.name,
            cell(&p50[k], 2),
            cell(&p99[k], 2),
            cell(&cpu_rtt[k], 2),
            cell(&idle[k], 3),
            cell(&trickle[k], 2),
        );
    }
}
