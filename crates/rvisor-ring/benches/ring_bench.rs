//! Release-mode performance benchmarks for `rvisor-ring`.
//!
//! Run in release mode to get accurate numbers:
//! ```sh
//! cargo bench -p rvisor-ring --bench ring_bench
//! ```
//!
//! Marked `#[ignore]` so default `cargo test --workspace` stays fast; iteration counts scale down
//! automatically under `debug_assertions` so `cargo xtask test rvisor-ring` (`--include-ignored`)
//! still executes and finishes quickly.

#![forbid(unsafe_code)]

use std::hint::black_box;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_ring::ring::{SPIN_CLOCK_CHECK_INTERVAL, SpinPolicy};
use rvisor_ring::{
    DEFAULT_SPIN_ITERS, MemfdRegion, RingConfig, RingPair, RingPairConfig, ShmRing, recv_fds,
    send_fds,
};

fn percentile_ns(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn bench_spsc_throughput() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let ring_cap: u32 = 1024 * 1024; // 1 MiB
    let sizes: &[(usize, u64)] = if cfg!(debug_assertions) {
        &[(64, 5_000), (1024, 2_000), (4096, 1_000), (16_384, 500)]
    } else {
        &[
            (64, 1_000_000),
            (1024, 500_000),
            (4096, 250_000),
            (16_384, 100_000),
        ]
    };

    println!("\n=== rvisor-ring SPSC Throughput ({mode}, ring=1 MiB) ===");
    for &(msg_len, count) in sizes {
        let cfg = RingConfig::new(ring_cap, (msg_len as u32).max(16_384))
            .unwrap()
            .with_spin_iters(1024);
        let (mut prod, mut cons) = ShmRing::create_pair(cfg).unwrap();

        let payload = vec![0x42u8; msg_len];
        let start = Instant::now();

        let producer = thread::spawn(move || {
            for _ in 0..count {
                prod.push_blocking(&payload, None).unwrap();
            }
        });

        let mut out = Vec::with_capacity(msg_len);
        let mut total_bytes = 0u64;
        for _ in 0..count {
            let n = cons.pop_blocking(&mut out, None).unwrap();
            total_bytes += n as u64;
        }
        producer.join().unwrap();

        let elapsed = start.elapsed();
        let secs = elapsed.as_secs_f64();
        let msgs_per_sec = (count as f64) / secs;
        let gib_per_sec = (total_bytes as f64) / (1024.0 * 1024.0 * 1024.0) / secs;
        println!(
            "  payload={msg_len:>6} B | count={count:>9} | {:>10.2} M msgs/s | {:>6.2} GiB/s | elapsed={:.3}s",
            msgs_per_sec / 1e6,
            gib_per_sec,
            secs
        );
    }
}

fn bench_ping_pong_latency_spin_vs_eventfd() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let (warmup, samples_spin, samples_wake) = if cfg!(debug_assertions) {
        (50usize, 500usize, 200usize)
    } else {
        (1_000usize, 50_000usize, 10_000usize)
    };

    println!("\n=== rvisor-ring Ping-Pong RTT Latency ({mode}, 64 B payload) ===");

    for (label, spin_iters, samples, sleep_gap) in [
        ("adaptive-spin (spin=4096)", 4096u32, samples_spin, false),
        ("eventfd-wakeup (spin=0)  ", 0u32, samples_wake, false),
        (
            "eventfd-idle   (spin=0)  ",
            0u32,
            samples_wake.min(2000),
            true,
        ),
    ] {
        let cfg = RingPairConfig::symmetric(
            RingConfig::new(64 * 1024, 4096)
                .unwrap()
                .with_spin_iters(spin_iters),
        );
        let (mut client, mut server) = RingPair::create(cfg).unwrap();
        let total = warmup + samples;

        let echo = thread::spawn(move || {
            let mut buf = Vec::with_capacity(64);
            for _ in 0..total {
                server.recv_blocking(&mut buf, None).unwrap();
                server.send_blocking(&buf, None).unwrap();
            }
        });

        let msg = [0xA5u8; 64];
        let mut resp = Vec::with_capacity(64);
        let mut latencies_ns = Vec::with_capacity(samples);

        for i in 0..total {
            if sleep_gap {
                // Brief pause ensures server has entered kernel poll() before next ping.
                thread::sleep(Duration::from_micros(50));
            }
            let t0 = Instant::now();
            client.send_blocking(&msg, None).unwrap();
            client.recv_blocking(&mut resp, None).unwrap();
            let dt = t0.elapsed().as_nanos() as u64;
            if i >= warmup {
                latencies_ns.push(dt);
            }
        }
        echo.join().unwrap();

        latencies_ns.sort_unstable();
        let mean = latencies_ns.iter().sum::<u64>() as f64 / latencies_ns.len() as f64;
        let p50 = percentile_ns(&latencies_ns, 0.50);
        let p95 = percentile_ns(&latencies_ns, 0.95);
        let p99 = percentile_ns(&latencies_ns, 0.99);
        println!(
            "  {label} | n={samples:>6} | mean={:>8.1} ns ({:>6.2} us) | p50={:>7} ns | p95={:>7} ns | p99={:>7} ns",
            mean,
            mean / 1_000.0,
            p50,
            p95,
            p99
        );
    }
}

fn bench_scm_rights_fd_passing_latency() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let (warmup, samples) = if cfg!(debug_assertions) {
        (20usize, 200usize)
    } else {
        (200usize, 5_000usize)
    };

    println!("\n=== rvisor-ring SCM_RIGHTS Round-Trip Latency ({mode}) ===");

    for fd_count in [1usize, 16usize] {
        let (client, server) = UnixStream::pair().unwrap();
        let mems: Vec<MemfdRegion> = (0..fd_count)
            .map(|i| MemfdRegion::create(&format!("bench-fd-{i}"), 4096).unwrap())
            .collect();
        let total = warmup + samples;

        let echo = thread::spawn(move || {
            let mut buf = [0u8; 16];
            for _ in 0..total {
                let (n, fds) = recv_fds(&server, &mut buf, fd_count).unwrap();
                assert_eq!(fds.len(), fd_count);
                let borrowed: Vec<BorrowedFd<'_>> = fds.iter().map(AsFd::as_fd).collect();
                send_fds(&server, &buf[..n], &borrowed).unwrap();
            }
        });

        let borrowed: Vec<BorrowedFd<'_>> = mems.iter().map(AsFd::as_fd).collect();
        let mut buf = [0u8; 16];
        let mut latencies_ns = Vec::with_capacity(samples);

        for i in 0..total {
            let t0 = Instant::now();
            send_fds(&client, b"fdping", &borrowed).unwrap();
            let (_n, got) = recv_fds(&client, &mut buf, fd_count).unwrap();
            let dt = t0.elapsed().as_nanos() as u64;
            drop(got);
            if i >= warmup {
                latencies_ns.push(dt);
            }
        }
        echo.join().unwrap();

        latencies_ns.sort_unstable();
        let mean = latencies_ns.iter().sum::<u64>() as f64 / latencies_ns.len() as f64;
        let p50 = percentile_ns(&latencies_ns, 0.50);
        let p95 = percentile_ns(&latencies_ns, 0.95);
        let p99 = percentile_ns(&latencies_ns, 0.99);
        println!(
            "  fds={fd_count:>2} | n={samples:>5} | mean={:>8.1} ns ({:>6.2} us) | p50={:>7} ns ({:>5.2} us) | p95={:>7} ns | p99={:>7} ns ({:>5.2} us)",
            mean,
            mean / 1_000.0,
            p50,
            p50 as f64 / 1_000.0,
            p95,
            p99,
            p99 as f64 / 1_000.0
        );
    }
}

fn current_cpu() -> Option<u32> {
    let stat = std::fs::read_to_string("/proc/thread-self/stat").ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    // After `)`, fields start at field 3 (`state`); field 39 is `processor` (index 36).
    after_comm.split_whitespace().nth(36)?.parse().ok()
}

fn busy_work(duration: Duration) {
    if duration.is_zero() {
        return;
    }
    let start = Instant::now();
    while start.elapsed() < duration {
        core::hint::spin_loop();
    }
}

fn calibrate_spin_host() {
    let trials: usize = if cfg!(debug_assertions) { 40 } else { 2_000 };
    println!("\n=== Host Spin-Loop & Monotonic Clock Calibration (median of {trials} trials) ===");
    if let Some(cpu) = current_cpu() {
        println!("  calibration_cpu={cpu} | clock_check_interval={SPIN_CLOCK_CHECK_INTERVAL}");
    } else {
        println!("  clock_check_interval={SPIN_CLOCK_CHECK_INTERVAL}");
    }

    // 1. Monotonic clock (`Instant::now()`) cost: measure batches of 64 calls.
    const CLOCK_BATCH: u32 = 64;
    let mut clock_ns = Vec::with_capacity(trials);
    for _ in 0..trials {
        let t0 = Instant::now();
        for _ in 0..CLOCK_BATCH {
            black_box(Instant::now());
        }
        clock_ns.push(t0.elapsed().as_nanos() as u64);
    }
    clock_ns.sort_unstable();
    let clock_batch_p50 = percentile_ns(&clock_ns, 0.50);
    let clock_each_ns = clock_batch_p50 as f64 / f64::from(CLOCK_BATCH);
    println!(
        "  Instant::now() cost    | p50={clock_each_ns:>6.2} ns/call (amortized {:.2} ns/iter at interval={SPIN_CLOCK_CHECK_INTERVAL})",
        clock_each_ns / f64::from(SPIN_CLOCK_CHECK_INTERVAL)
    );

    // 2. Raw `core::hint::spin_loop()` duration for 128, 1024, 4096 iterations.
    for iters in [128u32, 1024, 4096] {
        let mut samples = Vec::with_capacity(trials);
        for _ in 0..trials {
            let t0 = Instant::now();
            for _ in 0..iters {
                core::hint::spin_loop();
            }
            samples.push(t0.elapsed().as_nanos() as u64);
        }
        samples.sort_unstable();
        let p50 = percentile_ns(&samples, 0.50);
        let p95 = percentile_ns(&samples, 0.95);
        println!(
            "  raw spin_loop x{iters:<4}    | p50={:>7} ns ({:>6.2} us, {:>5.1} ns/iter) | p95={:>7} ns",
            p50,
            p50 as f64 / 1_000.0,
            p50 as f64 / f64::from(iters),
            p95
        );
    }

    // 3. Consumer empty-ring spin loop (`spin_loop()` + `try_pop()` on empty ring) for 128, 1024, 4096.
    let cfg = RingConfig::new(64 * 1024, 4096).unwrap();
    let (_prod, mut cons) = ShmRing::create_pair(cfg).unwrap();
    let mut out = Vec::with_capacity(64);
    for iters in [128u32, 1024, 4096] {
        let mut samples = Vec::with_capacity(trials);
        for _ in 0..trials {
            let t0 = Instant::now();
            for _ in 0..iters {
                core::hint::spin_loop();
                let _ = black_box(cons.try_pop(&mut out));
            }
            samples.push(t0.elapsed().as_nanos() as u64);
        }
        samples.sort_unstable();
        let p50 = percentile_ns(&samples, 0.50);
        let p95 = percentile_ns(&samples, 0.95);
        println!(
            "  ring spin_pop x{iters:<4}    | p50={:>7} ns ({:>6.2} us, {:>5.1} ns/iter) | p95={:>7} ns",
            p50,
            p50 as f64 / 1_000.0,
            p50 as f64 / f64::from(iters),
            p95
        );
    }
}

fn bench_spin_policy_vs_service_time() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let (reps, warmup, samples) = if cfg!(debug_assertions) {
        (3usize, 10usize, 30usize)
    } else {
        (3usize, 100usize, 2_000usize)
    };

    calibrate_spin_host();

    let policies: &[(&str, SpinPolicy)] = &[
        ("iter=0", SpinPolicy::Iters(0)),
        ("iter=128", SpinPolicy::Iters(DEFAULT_SPIN_ITERS)),
        ("iter=1024", SpinPolicy::Iters(1024)),
        ("iter=4096", SpinPolicy::Iters(4096)),
        ("time=5us", SpinPolicy::Duration(Duration::from_micros(5))),
        ("time=20us", SpinPolicy::Duration(Duration::from_micros(20))),
        ("time=50us", SpinPolicy::Duration(Duration::from_micros(50))),
    ];
    let service_times_us: &[u64] = &[0, 1, 5, 10, 20, 50];

    println!(
        "\n=== rvisor-ring Ping-Pong RTT vs Peer Service Time ({mode}, 64 B payload, {reps} reps, n={samples}/cell) ==="
    );

    let cell_count = policies.len() * service_times_us.len();
    let mut all_p50: Vec<Vec<f64>> = vec![Vec::with_capacity(reps); cell_count];
    let mut all_p99: Vec<Vec<f64>> = vec![Vec::with_capacity(reps); cell_count];
    let mut all_wake: Vec<Vec<f64>> = vec![Vec::with_capacity(reps); cell_count];

    for rep in 0..reps {
        println!("\n--- Repetition {}/{reps} ---", rep + 1);
        println!(
            "  {:10} | {:>5} | {:>5} | {:>8} | {:>8} | {:>8} | {:>9} | {:>9}",
            "policy", "S_us", "n", "p50_us", "p95_us", "p99_us", "wake_frac", "cpu(q/r)"
        );

        let mut cell_idx = 0usize;
        for &(label, policy) in policies {
            for &s_us in service_times_us {
                let cfg = RingPairConfig::symmetric(RingConfig::new(64 * 1024, 4096).unwrap());
                let (mut client, mut server) = RingPair::create(cfg).unwrap();
                client.rx_mut().set_spin_policy(policy);
                client.tx_mut().set_spin_policy(policy);
                // Keep responder spinning across back-to-back pings so responder wakeups do not
                // confound the requester's spin policy measurement.
                server
                    .rx_mut()
                    .set_spin_policy(SpinPolicy::Duration(Duration::from_micros(200)));

                let client_wakes = client.rx().wake_counter();
                let total = warmup + samples;
                let work = Duration::from_micros(s_us);

                let responder = thread::spawn(move || {
                    let mut buf = Vec::with_capacity(64);
                    for _ in 0..total {
                        server.recv_blocking(&mut buf, None).unwrap();
                        busy_work(work);
                        server.send_blocking(&buf, None).unwrap();
                    }
                    current_cpu()
                });

                let msg = [0xA5u8; 64];
                let mut resp = Vec::with_capacity(64);
                let mut latencies_ns = Vec::with_capacity(samples);
                let mut woke_rts = 0usize;

                for i in 0..total {
                    let w0 = client_wakes.load(Ordering::Relaxed);
                    let t0 = Instant::now();
                    client.send_blocking(&msg, None).unwrap();
                    client.recv_blocking(&mut resp, None).unwrap();
                    let dt = t0.elapsed().as_nanos() as u64;
                    let w1 = client_wakes.load(Ordering::Relaxed);
                    if i >= warmup {
                        latencies_ns.push(dt);
                        if w1 > w0 {
                            woke_rts += 1;
                        }
                    }
                }
                let req_cpu = current_cpu();
                let rsp_cpu = responder.join().unwrap();

                latencies_ns.sort_unstable();
                let p50_us = percentile_ns(&latencies_ns, 0.50) as f64 / 1_000.0;
                let p95_us = percentile_ns(&latencies_ns, 0.95) as f64 / 1_000.0;
                let p99_us = percentile_ns(&latencies_ns, 0.99) as f64 / 1_000.0;
                let wake_frac = woke_rts as f64 / samples as f64;
                let cpu_str = match (req_cpu, rsp_cpu) {
                    (Some(q), Some(r)) => format!("{q}/{r}"),
                    _ => "n/a".to_owned(),
                };

                println!(
                    "  {label:10} | {s_us:5} | {samples:5} | {p50_us:8.2} | {p95_us:8.2} | {p99_us:8.2} | {wake_frac:9.4} | {cpu_str:>9}"
                );

                all_p50[cell_idx].push(p50_us);
                all_p99[cell_idx].push(p99_us);
                all_wake[cell_idx].push(wake_frac);
                cell_idx += 1;
            }
        }
    }

    println!("\n--- 3-Repetition Summary (median [min..max]) ---");
    println!(
        "  {:10} | {:>5} | {:>23} | {:>23} | {:>23}",
        "policy", "S_us", "p50_us med [min..max]", "p99_us med [min..max]", "wake med [min..max]"
    );
    let mut cell_idx = 0usize;
    for &(label, _) in policies {
        for &s_us in service_times_us {
            let mut p50s = all_p50[cell_idx].clone();
            let mut p99s = all_p99[cell_idx].clone();
            let mut wakes = all_wake[cell_idx].clone();
            p50s.sort_by(|a, b| a.total_cmp(b));
            p99s.sort_by(|a, b| a.total_cmp(b));
            wakes.sort_by(|a, b| a.total_cmp(b));
            let mid = p50s.len() / 2;
            println!(
                "  {label:10} | {s_us:5} | {:6.2} [{:6.2}..{:6.2}] | {:6.2} [{:6.2}..{:6.2}] | {:.4} [{:.4}..{:.4}]",
                p50s[mid],
                p50s[0],
                p50s[p50s.len() - 1],
                p99s[mid],
                p99s[0],
                p99s[p99s.len() - 1],
                wakes[mid],
                wakes[0],
                wakes[wakes.len() - 1],
            );
            cell_idx += 1;
        }
    }
}

fn main() {
    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    let cases: [(&str, fn()); 4] = [
        ("bench_spsc_throughput", bench_spsc_throughput),
        (
            "bench_ping_pong_latency_spin_vs_eventfd",
            bench_ping_pong_latency_spin_vs_eventfd,
        ),
        (
            "bench_scm_rights_fd_passing_latency",
            bench_scm_rights_fd_passing_latency,
        ),
        (
            "bench_spin_policy_vs_service_time",
            bench_spin_policy_vs_service_time,
        ),
    ];
    for (name, func) in cases {
        if filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str())) {
            func();
        }
    }
}
