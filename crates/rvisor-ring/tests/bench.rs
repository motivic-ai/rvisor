//! Release-mode performance benchmarks for `rvisor-ring`.
//!
//! Run in release mode to get accurate numbers:
//! ```sh
//! cargo test -p rvisor-ring --release --test bench -- --ignored --nocapture
//! ```
//!
//! Marked `#[ignore]` so default `cargo test --workspace` stays fast; iteration counts scale down
//! automatically under `debug_assertions` so `cargo xtask test rvisor-ring` (`--include-ignored`)
//! still executes and finishes quickly.

#![forbid(unsafe_code)]

use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_ring::{MemfdRegion, RingConfig, RingPair, RingPairConfig, ShmRing, recv_fds, send_fds};

fn percentile_ns(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[test]
#[ignore = "benchmark: run with `cargo test -p rvisor-ring --release --test bench -- --ignored --nocapture`"]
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

#[test]
#[ignore = "benchmark: run with `cargo test -p rvisor-ring --release --test bench -- --ignored --nocapture`"]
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

#[test]
#[ignore = "benchmark: run with `cargo test -p rvisor-ring --release --test bench -- --ignored --nocapture`"]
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
