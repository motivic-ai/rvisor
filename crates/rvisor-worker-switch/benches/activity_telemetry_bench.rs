#![forbid(unsafe_code)]

//! Per-sandbox activity telemetry & heartbeat polling contention benchmark:
//! - Bench 1: Local forwarding packet-path throughput & latency
//!   (3 trials x 20,000 x 1,500 B frames + 2,000 x 64 KiB GSO frames) comparing:
//!   - Baseline (no concurrent heartbeat poller; inline atomic updates on hot path)
//!   - Concurrent lock-free `SandboxActivityHandle` polling (100 and 1,000 sandboxes)
//!   - Concurrent mutex `Switch::sandbox_activity_snapshot()` polling (100 and 1,000 sandboxes)
//! - Bench 2: Heartbeat snapshot read latency (3 trials x 1,000 reads) comparing:
//!   - Lock-free `Vec<SandboxActivityHandle>` scan vs `Switch::sandbox_activity_snapshot()`
//!   - Across 100 and 1,000 sandboxes, both quiet and under active dataplane forwarding.
//!
//! Run in release mode:
//! ```sh
//! cargo bench -p rvisor-worker-switch --bench activity_telemetry_bench
//! ```

use std::hint::black_box;
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Instant;

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort,
    MockUpstreamResolver, NicFrame, RateLimits, SandboxActivityHandle, SandboxRegistration, Switch,
    SwitchConfig, SystemMonotonicClock, UdpTunnelTransport, WardenNicHandle, build_ipv6_tcp_packet,
    build_ipv6_udp_packet, tcp_flags,
};

const TRIALS: usize = 3;
const SMALL_FRAMES: usize = 20_000;
const SMALL_BATCH: usize = 32;
const SMALL_PAYLOAD_BYTES: usize = 1_452; // 40 B IPv6 + 8 B UDP + 1452 B = 1500 B
const GSO_FRAMES: usize = 2_000;
const GSO_BATCH: usize = 25;
const GSO_PAYLOAD_BYTES: usize = 65_536;
const READ_ITERS: usize = 1_000;

struct Fixture {
    switch: Arc<Switch>,
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    src_warden: WardenNicHandle,
    dst_warden: WardenNicHandle,
    src_handle: SandboxActivityHandle,
    dst_handle: SandboxActivityHandle,
    handles: Vec<SandboxActivityHandle>,
    _idle_wardens: Vec<WardenNicHandle>,
}

impl Fixture {
    fn new(sandbox_count: usize) -> Self {
        assert!(sandbox_count >= 2);
        let cfg = SwitchConfig::new(1, 1, [0x3Cu8; 32], [0xA5u8; 32]);
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let transport = Arc::new(UdpTunnelTransport::bind(bind_addr).expect("bind 127.0.0.1:0"));
        let switch = Arc::new(
            Switch::new(
                cfg,
                transport,
                Arc::new(InMemoryLocationDirectory::new()),
                Arc::new(InMemoryAliasDirectory::new()),
                Arc::new(MockUpstreamResolver::new()),
                Arc::new(SystemMonotonicClock::new()),
                None,
            )
            .expect("create switch"),
        );

        let mut handles = Vec::with_capacity(sandbox_count);
        let mut idle_wardens = Vec::with_capacity(sandbox_count - 2);

        let register_one = |job_id: JobId, ring_cap: usize| -> (Ipv6Addr, WardenNicHandle) {
            let (port, warden) = InMemoryNicPort::pair(ring_cap);
            let ip = switch
                .register_sandbox(SandboxRegistration {
                    job_id,
                    tenant_id: 1,
                    network_id: 1,
                    epoch: PlacementEpoch(1),
                    lease_deadline_ms: u64::MAX,
                    egress_blocks: vec![],
                    dedicated_ingress_ips: vec![],
                    egress_policy: EgressPolicy::deny_all(),
                    rate_limits: RateLimits::UNLIMITED,
                    nic: Arc::new(port),
                    imported_state: None,
                })
                .expect("register sandbox");
            (ip, warden)
        };

        let src_id = JobId::new(1, 1);
        let dst_id = JobId::new(1, 2);
        let (src_ip, src_warden) = register_one(src_id, 256);
        let (dst_ip, dst_warden) = register_one(dst_id, 256);
        let src_handle = switch.sandbox_activity_handle(src_id).unwrap();
        let dst_handle = switch.sandbox_activity_handle(dst_id).unwrap();
        handles.push(src_handle.clone());
        handles.push(dst_handle.clone());

        for i in 2..sandbox_count {
            let id = JobId::new((i % 64) as u16 + 1, (i as u64) + 10);
            let (_ip, warden) = register_one(id, 8);
            handles.push(switch.sandbox_activity_handle(id).unwrap());
            idle_wardens.push(warden);
        }

        Self {
            switch,
            src_ip,
            dst_ip,
            src_warden,
            dst_warden,
            src_handle,
            dst_handle,
            handles,
            _idle_wardens: idle_wardens,
        }
    }
}

#[derive(Clone, Copy)]
enum PollerMode {
    None,
    LockFreeHandles,
    MutexSnapshot,
}

#[derive(Clone, Copy)]
struct Stats {
    median: f64,
    min: f64,
    max: f64,
}

fn summarize(mut samples: Vec<f64>) -> Stats {
    samples.sort_by(|a, b| a.total_cmp(b));
    let median = samples[samples.len() / 2];
    Stats {
        median,
        min: samples[0],
        max: samples[samples.len() - 1],
    }
}

fn run_forward_workload(
    fix: &Fixture,
    frame: &NicFrame,
    total_frames: usize,
    batch_size: usize,
) -> f64 {
    assert_eq!(total_frames % batch_size, 0);
    let tx_before = fix.src_handle.tx_frames();
    let rx_before = fix.dst_handle.rx_frames();
    let mut rx_sink = Vec::with_capacity(batch_size * 2);
    let mut delivered = 0usize;

    let t0 = Instant::now();
    for _ in 0..(total_frames / batch_size) {
        for _ in 0..batch_size {
            fix.src_warden.tx_send(frame.clone()).unwrap();
        }
        fix.switch.poll_sandbox_tx();
        rx_sink.clear();
        delivered += fix.dst_warden.rx_recv_batch(&mut rx_sink, batch_size * 2);
    }
    while delivered < total_frames {
        fix.switch.poll_sandbox_tx();
        rx_sink.clear();
        let n = fix.dst_warden.rx_recv_batch(&mut rx_sink, batch_size * 2);
        if n == 0 {
            break;
        }
        delivered += n;
    }
    let dt = t0.elapsed().as_secs_f64();

    assert_eq!(
        delivered, total_frames,
        "dropped frames during forwarding bench"
    );
    assert_eq!(
        fix.src_handle.tx_frames() - tx_before,
        total_frames as u64,
        "tx_frames mismatch"
    );
    assert_eq!(
        fix.dst_handle.rx_frames() - rx_before,
        total_frames as u64,
        "rx_frames mismatch"
    );
    dt
}

fn bench1_mode(sandbox_count: usize, mode: PollerMode, label: &str) {
    let fix = Fixture::new(sandbox_count);
    let small_frame = NicFrame::new_ip(build_ipv6_udp_packet(
        fix.src_ip,
        fix.dst_ip,
        4000,
        5000,
        &vec![0xABu8; SMALL_PAYLOAD_BYTES],
    ));
    let gso_frame = NicFrame::new_gso_tcp(
        build_ipv6_tcp_packet(
            fix.src_ip,
            fix.dst_ip,
            4001,
            5001,
            1,
            1,
            tcp_flags::ACK,
            65535,
            &vec![0x42u8; GSO_PAYLOAD_BYTES],
        ),
        1460,
        true,
    );

    let stop = Arc::new(AtomicBool::new(false));
    let poll_count = Arc::new(AtomicU64::new(0));
    let poller = match mode {
        PollerMode::None => None,
        PollerMode::LockFreeHandles => {
            let handles = fix.handles.clone();
            let sw = Arc::clone(&fix.switch);
            let stop_c = Arc::clone(&stop);
            let polls_c = Arc::clone(&poll_count);
            Some(thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    let now = sw.activity_clock_now_ms();
                    let mut acc = 0u64;
                    for h in &handles {
                        acc = acc.wrapping_add(h.idle_ms(now));
                        acc = acc.wrapping_add(h.tx_frames());
                        acc = acc.wrapping_add(h.rx_frames());
                    }
                    black_box(acc);
                    polls_c.fetch_add(1, Ordering::Relaxed);
                }
            }))
        }
        PollerMode::MutexSnapshot => {
            let sw = Arc::clone(&fix.switch);
            let stop_c = Arc::clone(&stop);
            let polls_c = Arc::clone(&poll_count);
            Some(thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    let snap = sw.sandbox_activity_snapshot();
                    let mut acc = 0u64;
                    for a in &snap {
                        acc = acc.wrapping_add(a.last_active_ms);
                        acc = acc.wrapping_add(a.tx_frames);
                        acc = acc.wrapping_add(a.rx_frames);
                    }
                    black_box(acc);
                    polls_c.fetch_add(1, Ordering::Relaxed);
                }
            }))
        }
    };

    let mut small_ns = Vec::with_capacity(TRIALS);
    let mut small_kpps = Vec::with_capacity(TRIALS);
    let mut gso_ns = Vec::with_capacity(TRIALS);
    let mut gso_gbps = Vec::with_capacity(TRIALS);

    for _ in 0..TRIALS {
        let dt_small = run_forward_workload(&fix, &small_frame, SMALL_FRAMES, SMALL_BATCH);
        small_ns.push(dt_small * 1e9 / SMALL_FRAMES as f64);
        small_kpps.push(SMALL_FRAMES as f64 / dt_small / 1e3);

        let dt_gso = run_forward_workload(&fix, &gso_frame, GSO_FRAMES, GSO_BATCH);
        gso_ns.push(dt_gso * 1e9 / GSO_FRAMES as f64);
        gso_gbps.push(((GSO_FRAMES * GSO_PAYLOAD_BYTES) as f64 * 8.0) / dt_gso / 1e9);
    }

    stop.store(true, Ordering::Release);
    if let Some(t) = poller {
        t.join().unwrap();
    }

    let s_ns = summarize(small_ns);
    let s_kpps = summarize(small_kpps);
    let g_ns = summarize(gso_ns);
    let g_gbps = summarize(gso_gbps);
    let polls = poll_count.load(Ordering::Relaxed);

    println!("  [{sandbox_count:>4} sb] {label:<28} (bg polls: {polls})");
    println!(
        "    1500B UDP (20k):  {:7.1} ns/frame [{:.1}..{:.1}] | {:7.1} kpps [{:.1}..{:.1}]",
        s_ns.median, s_ns.min, s_ns.max, s_kpps.median, s_kpps.min, s_kpps.max
    );
    println!(
        "    64KiB GSO (2k):   {:7.1} ns/frame [{:.1}..{:.1}] | {:7.2} Gbps [{:.2}..{:.2}]",
        g_ns.median, g_ns.min, g_ns.max, g_gbps.median, g_gbps.min, g_gbps.max
    );
}

fn bench2_reads(sandbox_count: usize, active_dataplane: bool) {
    let fix = Fixture::new(sandbox_count);
    let stop = Arc::new(AtomicBool::new(false));
    let forwarded_total = Arc::new(AtomicU64::new(0));

    let dataplane = if active_dataplane {
        let sw = Arc::clone(&fix.switch);
        let src_w = fix.src_warden.clone();
        let dst_w = fix.dst_warden.clone();
        let pkt = NicFrame::new_ip(build_ipv6_udp_packet(
            fix.src_ip,
            fix.dst_ip,
            4002,
            5002,
            &vec![0x77u8; SMALL_PAYLOAD_BYTES],
        ));
        let stop_c = Arc::clone(&stop);
        let fwd_c = Arc::clone(&forwarded_total);
        Some(thread::spawn(move || {
            let mut rx_sink = Vec::with_capacity(64);
            while !stop_c.load(Ordering::Relaxed) {
                for _ in 0..SMALL_BATCH {
                    src_w.tx_send(pkt.clone()).unwrap();
                }
                sw.poll_sandbox_tx();
                rx_sink.clear();
                let n = dst_w.rx_recv_batch(&mut rx_sink, 64);
                assert_eq!(n, SMALL_BATCH);
                fwd_c.fetch_add(n as u64, Ordering::Relaxed);
            }
        }))
    } else {
        None
    };

    let mut lockfree_us = Vec::with_capacity(TRIALS);
    let mut mutex_us = Vec::with_capacity(TRIALS);

    for _ in 0..TRIALS {
        let t0 = Instant::now();
        let mut acc = 0u64;
        for _ in 0..READ_ITERS {
            let now = fix.switch.activity_clock_now_ms();
            for h in &fix.handles {
                acc = acc.wrapping_add(h.idle_ms(now));
                acc = acc.wrapping_add(h.tx_frames());
                acc = acc.wrapping_add(h.rx_frames());
            }
        }
        black_box(acc);
        lockfree_us.push(t0.elapsed().as_secs_f64() * 1e6 / READ_ITERS as f64);

        let t1 = Instant::now();
        let mut acc2 = 0u64;
        for _ in 0..READ_ITERS {
            let snap = fix.switch.sandbox_activity_snapshot();
            assert_eq!(snap.len(), sandbox_count);
            for a in &snap {
                acc2 = acc2.wrapping_add(a.last_active_ms);
                acc2 = acc2.wrapping_add(a.tx_frames);
                acc2 = acc2.wrapping_add(a.rx_frames);
            }
        }
        black_box(acc2);
        mutex_us.push(t1.elapsed().as_secs_f64() * 1e6 / READ_ITERS as f64);
    }

    stop.store(true, Ordering::Release);
    if let Some(t) = dataplane {
        t.join().unwrap();
    }

    let lf = summarize(lockfree_us);
    let mx = summarize(mutex_us);
    let mode_tag = if active_dataplane { "active" } else { "quiet " };
    let fwd = forwarded_total.load(Ordering::Relaxed);
    if active_dataplane {
        assert_eq!(fix.src_handle.tx_frames(), fwd);
        assert_eq!(fix.dst_handle.rx_frames(), fwd);
    }
    println!(
        "  [{sandbox_count:>4} sb | {mode_tag}] lock-free handles: {:6.2} us/read [{:.2}..{:.2}] | mutex snapshot: {:6.2} us/read [{:.2}..{:.2}] (speedup: {:.1}x, fwd: {fwd})",
        lf.median,
        lf.min,
        lf.max,
        mx.median,
        mx.min,
        mx.max,
        mx.median / lf.median.max(0.001)
    );
}

fn main() {
    println!("=== rvisor-worker-switch Activity Telemetry & Contention Benchmark ===");
    println!("\n--- Bench 1: Local Forwarding Packet-Path Throughput & Latency (3 trials) ---");
    for &n in &[100usize, 1_000usize] {
        bench1_mode(n, PollerMode::None, "baseline (no poller)");
        bench1_mode(
            n,
            PollerMode::LockFreeHandles,
            "concurrent lock-free handles",
        );
        bench1_mode(n, PollerMode::MutexSnapshot, "concurrent mutex snapshot");
    }

    println!("\n--- Bench 2: Heartbeat Snapshot Read Latency (3 trials x 1,000 reads) ---");
    for &n in &[100usize, 1_000usize] {
        bench2_reads(n, false);
        bench2_reads(n, true);
    }
}
