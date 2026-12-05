#![forbid(unsafe_code)]

//! Wave 4 per-sandbox external egress bandwidth throttling benchmark across 1,000 sandboxes.
//!
//! Measures:
//! - Bench 1: Pure `EgressBandwidthBucket::try_consume` microbenchmark across 1,000 sandboxes
//!   (3 trials x 1,000,000 ops): uncapped fast-path vs capped (100 Mbps, 64 KiB burst).
//! - Bench 2: Full `Switch` external egress dataplane across 1,000 registered sandboxes
//!   (3 trials x 100,000 x 1,250 B IPv4 UDP frames):
//!   - Mode A: 1,000 sandboxes uncapped (`UNLIMITED`) — baseline throughput/pps/ns-per-frame.
//!   - Mode B: 1,000 sandboxes capped at 100 Mbps each (high ceiling, 0 drops) — hot-path overhead.
//!   - Mode C: 1,000 sandboxes capped at 5 Mbps each over simulated 199 ms (`ManualClock`) —
//!     pacing accuracy vs theoretical 5.0 Gbps aggregate ceiling + initial burst.
//!   - Mode D: Mixed proportional MIG fleet (700 uncapped + 300 capped at 1/7 share = 5 Mbps) —
//!     zero interference on uncapped sandboxes + exact pacing on capped sandboxes.
//!
//! Run in release mode:
//! ```sh
//! cargo bench -p rvisor-worker-switch --bench egress_bandwidth_bench
//! ```

use std::hint::black_box;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    EgressBandwidthBucket, EgressBandwidthLimit, EgressBlock, EgressPacket, EgressPolicy,
    EgressSink, InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort, IpCidr,
    ManualClock, MockUpstreamResolver, NicFrame, RateLimits, SandboxRegistration, Switch,
    SwitchConfig, UdpTunnelTransport, WardenNicHandle, build_ipv4_udp_packet,
};

const TRIALS: usize = 3;
const SANDBOX_COUNT: usize = 1_000;
const MICRO_OPS: usize = 1_000_000;
const DATAPLANE_FRAMES: usize = 100_000;
const FRAME_WIRE_BYTES: usize = 1_250; // 20 B IPv4 + 8 B UDP + 1222 B payload = 1250 B (10,000 bits)
const UDP_PAYLOAD_BYTES: usize = FRAME_WIRE_BYTES - 28;
const HOST_MIG_BPS: u64 = 10_000_000_000; // 10 Gbps host share

#[derive(Default)]
struct CountingEgressSink {
    packets: AtomicU64,
    bytes: AtomicU64,
    uncapped_packets: AtomicU64,
    capped_packets: AtomicU64,
    capped_bytes: AtomicU64,
    capped_start_seq: u64,
}

impl CountingEgressSink {
    fn new(capped_start_seq: u64) -> Self {
        Self {
            packets: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            uncapped_packets: AtomicU64::new(0),
            capped_packets: AtomicU64::new(0),
            capped_bytes: AtomicU64::new(0),
            capped_start_seq,
        }
    }

    fn reset(&self) {
        self.packets.store(0, Ordering::Relaxed);
        self.bytes.store(0, Ordering::Relaxed);
        self.uncapped_packets.store(0, Ordering::Relaxed);
        self.capped_packets.store(0, Ordering::Relaxed);
        self.capped_bytes.store(0, Ordering::Relaxed);
    }
}

impl EgressSink for CountingEgressSink {
    fn on_egress(&self, pkt: EgressPacket) {
        let len = pkt.payload.len() as u64;
        self.packets.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(len, Ordering::Relaxed);
        if self.capped_start_seq > 0 {
            if pkt.job_id.sequence >= self.capped_start_seq {
                self.capped_packets.fetch_add(1, Ordering::Relaxed);
                self.capped_bytes.fetch_add(len, Ordering::Relaxed);
            } else {
                self.uncapped_packets.fetch_add(1, Ordering::Relaxed);
            }
        }
        black_box(len);
    }
}

fn median_f64(vals: &[f64]) -> f64 {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    s[s.len() / 2]
}

fn min_max_f64(vals: &[f64]) -> (f64, f64) {
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for &v in vals {
        if v < lo {
            lo = v;
        }
        if v > hi {
            hi = v;
        }
    }
    (lo, hi)
}

struct SandboxSender {
    job_id: JobId,
    warden: WardenNicHandle,
    frame: NicFrame,
}

struct SwitchFixture {
    switch: Switch,
    clock: Arc<ManualClock>,
    sink: Arc<CountingEgressSink>,
    sandboxes: Vec<SandboxSender>,
}

fn build_switch_fixture(capped_start_seq: u64) -> SwitchFixture {
    let mut cfg = SwitchConfig::new(1, 1, [0x22u8; 32], [0x33u8; 32]);
    cfg.tx_batch_size = 64;
    let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let transport = Arc::new(UdpTunnelTransport::bind(bind_addr).expect("bind 127.0.0.1:0"));
    let clock = Arc::new(ManualClock::new(10_000));
    let sink = Arc::new(CountingEgressSink::new(capped_start_seq));
    let switch = Switch::new(
        cfg,
        transport,
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock.clone(),
        Some(sink.clone()),
    )
    .expect("create switch");

    let dst_ip = Ipv4Addr::new(198, 51, 100, 10);
    let payload = vec![0xABu8; UDP_PAYLOAD_BYTES];
    let policy = EgressPolicy::allow_cidrs(vec![IpCidr::v4(dst_ip, 32)]);

    let mut sandboxes = Vec::with_capacity(SANDBOX_COUNT);
    for i in 0..SANDBOX_COUNT {
        let job_id = JobId::new(1, (i as u64) + 1);
        let pub_ip = Ipv4Addr::new(203, 0, 113, ((i / 64) + 1) as u8);
        let port_base = 10_000 + ((i % 64) as u16) * 64;
        let (port, warden) = InMemoryNicPort::pair(128);
        switch
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: 1,
                network_id: 1,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![EgressBlock {
                    region_id: 1,
                    public_ipv4: pub_ip,
                    port_base,
                    port_len: 64,
                }],
                dedicated_ingress_ips: vec![],
                egress_policy: policy.clone(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .expect("register sandbox");

        let pkt = build_ipv4_udp_packet(pub_ip, dst_ip, port_base, 443, &payload);
        assert_eq!(pkt.len(), FRAME_WIRE_BYTES);
        sandboxes.push(SandboxSender {
            job_id,
            warden,
            frame: NicFrame::new_ip(pkt),
        });
    }

    SwitchFixture {
        switch,
        clock,
        sink,
        sandboxes,
    }
}

fn bench_micro_bucket() {
    println!(
        "--- Bench 1: Pure EgressBandwidthBucket::try_consume across {SANDBOX_COUNT} sandboxes ({TRIALS} trials x {MICRO_OPS} ops) ---"
    );

    // 1a. Uncapped fast path
    let mut uncapped_ns = Vec::with_capacity(TRIALS);
    let mut uncapped_mpps = Vec::with_capacity(TRIALS);
    for _ in 0..TRIALS {
        let buckets: Vec<EgressBandwidthBucket> = (0..SANDBOX_COUNT)
            .map(|_| EgressBandwidthBucket::new(EgressBandwidthLimit::UNLIMITED, 1_000))
            .collect();
        let t0 = Instant::now();
        let mut passed = 0u64;
        for i in 0..MICRO_OPS {
            let now_ms = 1_000 + (i / 10_000) as u64;
            if buckets[i % SANDBOX_COUNT].try_consume(FRAME_WIRE_BYTES as u64, now_ms) {
                passed += 1;
            }
        }
        let elapsed = t0.elapsed();
        assert_eq!(passed, MICRO_OPS as u64);
        black_box(passed);
        uncapped_ns.push(elapsed.as_nanos() as f64 / MICRO_OPS as f64);
        uncapped_mpps.push(MICRO_OPS as f64 / elapsed.as_secs_f64() / 1_000_000.0);
    }
    let (u_lo, u_hi) = min_max_f64(&uncapped_ns);
    let (um_lo, um_hi) = min_max_f64(&uncapped_mpps);
    println!(
        "  uncapped (UNLIMITED):   {:6.2} ns/op [{:5.2}..{:5.2}] | {:6.2} Mop/s [{:5.2}..{:5.2}]",
        median_f64(&uncapped_ns),
        u_lo,
        u_hi,
        median_f64(&uncapped_mpps),
        um_lo,
        um_hi
    );

    // 1b. Capped (100 Mbps, 64 KiB burst) with advancing ms clock
    let mut capped_ns = Vec::with_capacity(TRIALS);
    let mut capped_mpps = Vec::with_capacity(TRIALS);
    let mut last_passed = 0u64;
    let mut last_throttled = 0u64;
    for _ in 0..TRIALS {
        let limit = EgressBandwidthLimit::from_mbps(100, 65_536);
        let buckets: Vec<EgressBandwidthBucket> = (0..SANDBOX_COUNT)
            .map(|_| EgressBandwidthBucket::new(limit, 1_000))
            .collect();
        let t0 = Instant::now();
        let mut passed = 0u64;
        let mut throttled = 0u64;
        for i in 0..MICRO_OPS {
            // Advance 1 ms every 1,000 ops (simulates 1 Mpps aggregate = 1 kpps/sandbox across 1,000 ms).
            let now_ms = 1_000 + (i / 1_000) as u64;
            if buckets[i % SANDBOX_COUNT].try_consume(FRAME_WIRE_BYTES as u64, now_ms) {
                passed += 1;
            } else {
                throttled += 1;
            }
        }
        let elapsed = t0.elapsed();
        assert_eq!(passed + throttled, MICRO_OPS as u64);
        last_passed = passed;
        last_throttled = throttled;
        black_box((passed, throttled));
        capped_ns.push(elapsed.as_nanos() as f64 / MICRO_OPS as f64);
        capped_mpps.push(MICRO_OPS as f64 / elapsed.as_secs_f64() / 1_000_000.0);
    }
    let (c_lo, c_hi) = min_max_f64(&capped_ns);
    let (cm_lo, cm_hi) = min_max_f64(&capped_mpps);
    println!(
        "  capped (100Mbps/64KiB): {:6.2} ns/op [{:5.2}..{:5.2}] | {:6.2} Mop/s [{:5.2}..{:5.2}] (passed={last_passed}, throttled={last_throttled})",
        median_f64(&capped_ns),
        c_lo,
        c_hi,
        median_f64(&capped_mpps),
        cm_lo,
        cm_hi
    );
}

fn bench_dataplane_1000_sandboxes() {
    println!(
        "\n--- Bench 2: Full Switch External Egress across {SANDBOX_COUNT} sandboxes ({TRIALS} trials x {DATAPLANE_FRAMES} x {FRAME_WIRE_BYTES} B frames) ---"
    );

    // Helper: run 100 rounds x 1,000 sandboxes (1 frame per sandbox per round = 100,000 frames),
    // advancing `ManualClock` by `step_ms` per round.
    let run_mode = |label: &str,
                    capped_start_seq: u64,
                    configure: &dyn Fn(&Switch, &[SandboxSender]),
                    rounds: usize,
                    step_ms: u64|
     -> (f64, f64, u64, u64, u64, u64, u64) {
        let mut ns_vals = Vec::with_capacity(TRIALS);
        let mut kpps_vals = Vec::with_capacity(TRIALS);
        let mut gbps_vals = Vec::with_capacity(TRIALS);
        let mut out_delivered = 0u64;
        let mut out_throttled = 0u64;
        let mut out_bytes = 0u64;
        let mut out_uncapped = 0u64;
        let mut out_capped_bytes = 0u64;

        for _ in 0..TRIALS {
            let SwitchFixture {
                switch,
                clock,
                sink,
                sandboxes,
            } = build_switch_fixture(capped_start_seq);
            configure(&switch, &sandboxes);
            sink.reset();

            let total_frames = rounds * SANDBOX_COUNT;
            let t0 = Instant::now();
            for r in 0..rounds {
                if r > 0 && step_ms > 0 {
                    clock.advance_ms(step_ms);
                }
                for sb in &sandboxes {
                    sb.warden.tx_send(sb.frame.clone()).expect("tx_send");
                }
                let processed = switch.poll_sandbox_tx();
                assert_eq!(processed, SANDBOX_COUNT);
            }
            let elapsed = t0.elapsed();

            let delivered = sink.packets.load(Ordering::Relaxed);
            let bytes = sink.bytes.load(Ordering::Relaxed);
            let stats = switch.stats();
            assert_eq!(
                delivered + stats.egress_bandwidth_throttled_drops,
                total_frames as u64,
                "{label}: delivered + throttled must equal total sent"
            );
            assert_eq!(stats.spoofed_egress_drops, 0);
            assert_eq!(stats.egress_policy_drops, 0);

            out_delivered = delivered;
            out_throttled = stats.egress_bandwidth_throttled_drops;
            out_bytes = bytes;
            out_uncapped = sink.uncapped_packets.load(Ordering::Relaxed);
            out_capped_bytes = sink.capped_bytes.load(Ordering::Relaxed);

            let secs = elapsed.as_secs_f64();
            ns_vals.push(elapsed.as_nanos() as f64 / total_frames as f64);
            kpps_vals.push(total_frames as f64 / secs / 1_000.0);
            gbps_vals.push((bytes as f64 * 8.0) / secs / 1_000_000_000.0);
        }

        let med_ns = median_f64(&ns_vals);
        let (ns_lo, ns_hi) = min_max_f64(&ns_vals);
        let med_kpps = median_f64(&kpps_vals);
        let (kp_lo, kp_hi) = min_max_f64(&kpps_vals);
        let med_gbps = median_f64(&gbps_vals);
        println!(
            "  {label:<36} {:7.1} ns/f [{:6.1}..{:6.1}] | {:7.1} kpps [{:6.1}..{:6.1}] | delivered={out_delivered} throttled={out_throttled} ({med_gbps:.2} Gbps wall)",
            med_ns, ns_lo, ns_hi, med_kpps, kp_lo, kp_hi
        );
        (
            med_ns,
            med_kpps,
            out_delivered,
            out_throttled,
            out_bytes,
            out_uncapped,
            out_capped_bytes,
        )
    };

    // Mode A: 1,000 uncapped sandboxes (baseline)
    let (base_ns, base_kpps, base_deliv, base_throt, _, _, _) = run_mode(
        "Mode A: 1000 uncapped (UNLIMITED)",
        0,
        &|_, _| {},
        DATAPLANE_FRAMES / SANDBOX_COUNT,
        10,
    );
    assert_eq!(base_deliv, DATAPLANE_FRAMES as u64);
    assert_eq!(base_throt, 0);

    // Mode B: 1,000 capped at 100 Mbps (high ceiling -> 0 drops, measures pure hot-path overhead)
    let (hi_ns, hi_kpps, hi_deliv, hi_throt, _, _, _) = run_mode(
        "Mode B: 1000 capped 100Mbps (0 drop)",
        0,
        &|sw, sbs| {
            let lim = EgressBandwidthLimit::from_mbps(100, 65_536);
            for sb in sbs {
                sw.set_egress_bandwidth_limit(sb.job_id, lim).unwrap();
            }
        },
        DATAPLANE_FRAMES / SANDBOX_COUNT,
        10,
    );
    assert_eq!(hi_deliv, DATAPLANE_FRAMES as u64);
    assert_eq!(hi_throt, 0);
    let overhead_ns = hi_ns - base_ns;
    let overhead_pct = ((hi_ns / base_ns) - 1.0) * 100.0;
    println!(
        "    => capped hot-path overhead vs uncapped: {overhead_ns:+.1} ns/frame ({overhead_pct:+.2}%, kpps ratio: {:.3}x)",
        hi_kpps / base_kpps
    );

    // Mode C: 1,000 sandboxes capped at 10 Mbps each (burst = 12,500 B = 10 frames) over 1,000 ms
    // We send 1,500 frames per sandbox? No: 100 rounds x 10 ms = 990 ms elapsed; each sandbox sends 100 frames
    // = 125,000 B = 1,000,000 bits in 990 ms (~1.01 Mbps) — wait, to actively pace at 10 Mbps,
    // use 2 Mbps cap (250,000 B/s) with 12,500 B burst over 100 rounds x 10 ms (= 990 ms)!
    // Wait: at 100 rounds x 2 ms = 198 ms (500 fps/sandbox = 5 Mbps offered) with 2 Mbps cap,
    // OR 10 Mbps cap at 100 rounds x 1 ms (= 99 ms simulated, 100 frames = 10 Mbps offered? 100*10k bits / 0.1s = 10 Mbps!).
    // Even better: 200 rounds x 1 ms = 199 ms simulated (200k frames offered = 10 Mbps * 2x offered = 20 Mbps/sandbox)
    // vs 10 Mbps cap (10,000 bits/ms -> 1 frame/ms, burst = 12,500 B = 10 frames):
    // Theoretical delivered per sandbox over 199 ms = 10 (initial burst) + 199 = 209? Wait: 200 offered < 209!
    // So set burst = 6,250 B (5 frames), cap = 10 Mbps (1 frame/ms), send 2 frames/sandbox every 1 ms for 100 rounds (200 frames/sandbox offered over 99 ms):
    // Exact theoretical allowed per sandbox = 5 (burst) + 99 (refill) = 104 frames (104,000 across 1,000 sandboxes), throttled = 96,000!
    // Let's keep 1 frame per round with step_ms = 1 ms and cap = 5 Mbps (0.5 frame/ms) + burst = 6,250 B (5 frames), 200 rounds (= 199 ms):
    // Exact theoretical per sandbox = 5 + floor(199 * 0.5) = 104 frames -> 104,000 delivered, 96,000 throttled!
    // Aggregate simulated rate (excl. burst) = 99,000 * 10,000 bits / 0.199 s = 4.975 Gbps vs 5.000 Gbps target (0.5% error)!
    let mode_c_rounds = 200usize;
    let mode_c_step_ms = 1u64;
    let mode_c_cap_bps = 5_000_000u64; // 5 Mbps per sandbox = 5.0 Gbps aggregate across 1,000 sandboxes
    let mode_c_burst_bytes = 6_250u64; // 5 frames initial burst
    let (_, _, c_deliv, c_throt, c_bytes, _, _) = run_mode(
        "Mode C: 1000 capped 5Mbps (paced)",
        0,
        &|sw, sbs| {
            let lim = EgressBandwidthLimit::from_bps(mode_c_cap_bps, mode_c_burst_bytes);
            for sb in sbs {
                sw.set_egress_bandwidth_limit(sb.job_id, lim).unwrap();
            }
        },
        mode_c_rounds,
        mode_c_step_ms,
    );
    let elapsed_sim_ms = (mode_c_rounds as u64 - 1) * mode_c_step_ms;
    let theoretical_bytes_per_sb = mode_c_burst_bytes + (mode_c_cap_bps * elapsed_sim_ms) / 8_000;
    let theoretical_total_bytes = theoretical_bytes_per_sb * SANDBOX_COUNT as u64;
    let accuracy_pct = (c_bytes as f64 / theoretical_total_bytes as f64) * 100.0;
    assert!(c_throt > 0, "Mode C must actively throttle");
    assert!(
        (98.5..=100.5).contains(&accuracy_pct),
        "Mode C pacing accuracy out of range: {accuracy_pct:.2}% (got {c_bytes} B vs {theoretical_total_bytes} B)"
    );
    println!(
        "    => Mode C pacing accuracy: delivered={c_deliv} frames ({c_bytes} B) vs theoretical {theoretical_total_bytes} B ({accuracy_pct:.2}%)"
    );

    // Mode D: Mixed MIG fleet — 700 uncapped + 300 capped at 1/7 of 10 Gbps (1.428571 Gbps -> test with 1/7 of 35 Mbps = 5 Mbps share to pace cleanly in 200 rounds x 1 ms)
    // Better: use real `proportional_share(35_000_000, 1, 7, 6_250)` = 5,000,000 bps on 300 sandboxes (seqs 701..=1000) and UNLIMITED on 700 sandboxes (seqs 1..=700).
    let mig_cap = EgressBandwidthLimit::proportional_share(35_000_000, 1, 7, 6_250);
    assert_eq!(mig_cap.bits_per_sec, 5_000_000);
    // Also verify 1/7 of 10 Gbps proportional math directly:
    let h100_1_7 = EgressBandwidthLimit::proportional_share(HOST_MIG_BPS, 1, 7, 0);
    assert_eq!(h100_1_7.bits_per_sec, 1_428_571_428);

    let (_, _, _, d_throt, _, d_uncapped_pkts, d_capped_bytes) = run_mode(
        "Mode D: Mixed MIG (700 uncap/300 cap)",
        701,
        &|sw, sbs| {
            for sb in sbs {
                if sb.job_id.sequence >= 701 {
                    sw.set_egress_bandwidth_limit(sb.job_id, mig_cap).unwrap();
                }
            }
        },
        mode_c_rounds,
        mode_c_step_ms,
    );
    let expected_uncapped = 700u64 * mode_c_rounds as u64;
    assert_eq!(
        d_uncapped_pkts, expected_uncapped,
        "uncapped sandboxes must suffer zero drops in mixed fleet"
    );
    let expected_capped_bytes = theoretical_bytes_per_sb * 300;
    let mig_accuracy_pct = (d_capped_bytes as f64 / expected_capped_bytes as f64) * 100.0;
    assert!(d_throt > 0);
    assert!(
        (98.5..=100.5).contains(&mig_accuracy_pct),
        "Mode D MIG accuracy out of range: {mig_accuracy_pct:.2}%"
    );
    println!(
        "    => Mode D mixed fleet: 700 uncapped delivered={d_uncapped_pkts}/{expected_uncapped} (100.00%, 0 drops) | 300 capped={d_capped_bytes} B vs theoretical {expected_capped_bytes} B ({mig_accuracy_pct:.2}%)"
    );
}

fn main() {
    println!("=== Wave 4 Per-Sandbox Egress Bandwidth Throttling Benchmark (1,000 Sandboxes) ===");
    bench_micro_bucket();
    bench_dataplane_1000_sandboxes();
}
