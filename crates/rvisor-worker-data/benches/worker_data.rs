#![forbid(unsafe_code)]

//! Reproducible release-mode benchmarks for `rvisor-worker-data` and `rvisor-warden-data`.
//!
//! Run optimised benchmarks with:
//! ```sh
//! cargo bench -p rvisor-worker-data --bench worker_data
//! cargo bench -p rvisor-worker-data --bench worker_data -- bench_shm_queue_single_reader_vs_multi_reader
//! ```

#[allow(dead_code, unused_imports)]
#[path = "../../rvisor-warden-data/src/lib.rs"]
mod warden_data;

use std::fs;
use std::hint::black_box;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_ring::{RingConfig, RingPairConfig};
use rvisor_worker_data::{
    LocalMultiReaderQueue, RVDT_FLAG_RESPONSE, RVDT_HEADER_LEN, RVDT_MAGIC, RVDT_VERSION,
    SocketDataUpstreamRelay, UpstreamDataRelay, UpstreamEndpoint, WorkerDataConfig,
    WorkerDataDaemon, create_local_shm_queue, default_shm_queue_ring_config,
};

use warden_data::{FencingToken, HeldLeaseRecord, LeaseGuardian, LeaseKind, WardenDataClient};

struct BenchTempDir {
    path: PathBuf,
}

impl BenchTempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-data-bench-{label}-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create bench temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BenchTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn summarize_ns(samples: &mut [u64]) -> (f64, u64, u64, u64) {
    samples.sort_unstable();
    let n = samples.len();
    if n == 0 {
        return (0.0, 0, 0, 0);
    }
    let sum: u128 = samples.iter().map(|&v| u128::from(v)).sum();
    let mean = sum as f64 / n as f64;
    let p50 = samples[n / 2];
    let p95 = samples[(n * 95) / 100];
    let p99 = samples[(n * 99) / 100];
    (mean, p50, p95, p99)
}

// ===========================================================================
// Benchmark 1: Direct Single-Reader ShmRing Queue vs Competing Multi-Reader
// ===========================================================================

fn bench_shm_queue_single_reader_vs_multi_reader() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };

    let sizes: &[(usize, usize)] = if cfg!(debug_assertions) {
        &[(64, 4_096), (256, 4_096), (1024, 2_048), (4096, 1_024)]
    } else {
        &[
            (64, 1_000_000),
            (256, 1_000_000),
            (1024, 500_000),
            (4096, 250_000),
        ]
    };

    const BATCH_SIZE: usize = 64;

    println!(
        "\n=== 1. Direct Single-Reader ShmRing Queue vs Competing Multi-Reader Queue ({mode}) ==="
    );
    println!(
        "  {:>7} | {:<32} | {:>12} | {:>9} | {:>9} | {:>8}",
        "payload", "mode", "M msgs/s", "GiB/s", "ns/msg", "speedup"
    );

    for &(msg_len, count) in sizes {
        let count_aligned = (count / BATCH_SIZE) * BATCH_SIZE;
        let payload = vec![0x5Au8; msg_len];
        let total_bytes = (count_aligned as f64) * (msg_len as f64);

        // Arm A: Direct single-reader ShmRing Queue (UNBATCHED: 1 msg per frame).
        let unbatched_rate = {
            let cfg = RingConfig::new(1024 * 1024, (msg_len as u32 + 64).max(16 * 1024))
                .unwrap()
                .with_spin_iters(4096);
            let (mut prod, mut cons) = create_local_shm_queue(cfg).unwrap();
            let p_payload = payload.clone();

            let t0 = Instant::now();
            let producer = thread::spawn(move || {
                for _ in 0..count_aligned {
                    prod.push_blocking(&p_payload, None).unwrap();
                }
            });

            let mut received = 0usize;
            let mut checksum = 0usize;
            while received < count_aligned {
                cons.drain_frame_blocking(None, |slice| {
                    checksum = checksum.wrapping_add(slice.len());
                    received += 1;
                })
                .unwrap();
            }
            producer.join().unwrap();
            black_box(checksum);
            let secs = t0.elapsed().as_secs_f64();
            let rate = (count_aligned as f64) / secs;
            let gib = total_bytes / (1024.0 * 1024.0 * 1024.0) / secs;
            let ns_per = (secs * 1e9) / (count_aligned as f64);
            (rate, gib, ns_per)
        };

        // Arm B: Direct single-reader ShmRing Queue (BATCHED: up to 64 msgs packed per frame,
        // using the settled `default_shm_queue_ring_config()` — 1 MiB ring + 64 KiB max frame).
        let batched_rate = {
            let cfg = default_shm_queue_ring_config();
            let (mut prod, mut cons) = create_local_shm_queue(cfg).unwrap();
            let batch_storage: Vec<Vec<u8>> = (0..BATCH_SIZE).map(|_| payload.clone()).collect();
            let batches = count_aligned / BATCH_SIZE;

            let t0 = Instant::now();
            let producer = thread::spawn(move || {
                let refs: Vec<&[u8]> = batch_storage.iter().map(Vec::as_slice).collect();
                for _ in 0..batches {
                    prod.push_batch_blocking(&refs, None).unwrap();
                }
            });

            let mut received = 0usize;
            let mut checksum = 0usize;
            while received < count_aligned {
                cons.drain_frame_blocking(None, |slice| {
                    checksum = checksum.wrapping_add(slice.len());
                    received += 1;
                })
                .unwrap();
            }
            producer.join().unwrap();
            black_box(checksum);
            let secs = t0.elapsed().as_secs_f64();
            let rate = (count_aligned as f64) / secs;
            let gib = total_bytes / (1024.0 * 1024.0 * 1024.0) / secs;
            let ns_per = (secs * 1e9) / (count_aligned as f64);
            (rate, gib, ns_per)
        };

        // Arm C: Competing multi-reader Queue (claim + ack, 1 msg at a time).
        let mr_unbatched_count = if cfg!(debug_assertions) {
            count_aligned.min(2_048)
        } else {
            count_aligned.min(200_000)
        };
        let mr_unbatched = {
            let q = Arc::new(LocalMultiReaderQueue::new(65_536, Duration::from_secs(30)).unwrap());
            let q_prod = Arc::clone(&q);
            let p_payload = payload.clone();

            let t0 = Instant::now();
            let producer = thread::spawn(move || {
                for _ in 0..mr_unbatched_count {
                    loop {
                        match q_prod.put(p_payload.clone()) {
                            Ok(_) => break,
                            Err(_) => thread::yield_now(),
                        }
                    }
                }
            });

            let mut received = 0usize;
            let mut checksum = 0usize;
            while received < mr_unbatched_count {
                let got = q.get(1, 1, None);
                if got.is_empty() {
                    core::hint::spin_loop();
                    continue;
                }
                for d in got {
                    checksum = checksum.wrapping_add(d.payload.len());
                    q.ack(d.delivery_id).unwrap();
                    received += 1;
                }
            }
            producer.join().unwrap();
            black_box(checksum);
            let secs = t0.elapsed().as_secs_f64();
            let rate = (mr_unbatched_count as f64) / secs;
            let gib =
                (mr_unbatched_count as f64 * msg_len as f64) / (1024.0 * 1024.0 * 1024.0) / secs;
            let ns_per = (secs * 1e9) / (mr_unbatched_count as f64);
            (rate, gib, ns_per)
        };

        // Arm D: Competing multi-reader Queue (batched put=64 + claim=64 + ack_batch=64).
        let mr_batched_count = (mr_unbatched_count / BATCH_SIZE) * BATCH_SIZE;
        let mr_batched = {
            let q = Arc::new(LocalMultiReaderQueue::new(65_536, Duration::from_secs(30)).unwrap());
            let q_prod = Arc::clone(&q);
            let batch_storage: Vec<Vec<u8>> = (0..BATCH_SIZE).map(|_| payload.clone()).collect();
            let batches = mr_batched_count / BATCH_SIZE;

            let t0 = Instant::now();
            let producer = thread::spawn(move || {
                for _ in 0..batches {
                    loop {
                        let iter = batch_storage.iter().map(Vec::as_slice);
                        match q_prod.put_batch_slices(iter) {
                            Ok(_) => break,
                            Err(_) => thread::yield_now(),
                        }
                    }
                }
            });

            let mut received = 0usize;
            let mut checksum = 0usize;
            let mut ack_ids = Vec::with_capacity(BATCH_SIZE);
            while received < mr_batched_count {
                let got = q.get(1, BATCH_SIZE, None);
                if got.is_empty() {
                    core::hint::spin_loop();
                    continue;
                }
                ack_ids.clear();
                for d in &got {
                    checksum = checksum.wrapping_add(d.payload.len());
                    ack_ids.push(d.delivery_id);
                }
                let acked = q.ack_batch(&ack_ids);
                assert_eq!(acked as usize, got.len());
                received += got.len();
            }
            producer.join().unwrap();
            black_box(checksum);
            let secs = t0.elapsed().as_secs_f64();
            let rate = (mr_batched_count as f64) / secs;
            let gib =
                (mr_batched_count as f64 * msg_len as f64) / (1024.0 * 1024.0 * 1024.0) / secs;
            let ns_per = (secs * 1e9) / (mr_batched_count as f64);
            (rate, gib, ns_per)
        };

        println!(
            "  {:>5} B | {:<32} | {:>12.2} | {:>9.2} | {:>9.1} | {:>7.1}x",
            msg_len,
            "single-reader ShmRing (unbatched)",
            unbatched_rate.0 / 1e6,
            unbatched_rate.1,
            unbatched_rate.2,
            unbatched_rate.0 / mr_unbatched.0
        );
        println!(
            "  {:>5} B | {:<32} | {:>12.2} | {:>9.2} | {:>9.1} | {:>7.1}x",
            msg_len,
            "single-reader ShmRing (batch=64)",
            batched_rate.0 / 1e6,
            batched_rate.1,
            batched_rate.2,
            batched_rate.0 / mr_batched.0
        );
        println!(
            "  {:>5} B | {:<32} | {:>12.2} | {:>9.2} | {:>9.1} | {:>8}",
            msg_len,
            "multi-reader broker (claim+ack)",
            mr_unbatched.0 / 1e6,
            mr_unbatched.1,
            mr_unbatched.2,
            "1.0x"
        );
        println!(
            "  {:>5} B | {:<32} | {:>12.2} | {:>9.2} | {:>9.1} | {:>8}",
            msg_len,
            "multi-reader broker (batch=64)",
            mr_batched.0 / 1e6,
            mr_batched.1,
            mr_batched.2,
            "1.0x"
        );
    }
}

// ===========================================================================
// Benchmark 2: WardenDataClient <-> WorkerDataDaemon Ring over RingPair
// ===========================================================================

fn bench_warden_daemon_ring_throughput_and_rtt() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };

    // 4 MiB ring capacity with 2 MiB max frame fits 256 x 4 KiB (1 MiB) in a SINGLE RingPair frame.
    let ring_cfg = RingConfig::new(4 * 1024 * 1024, 2 * 1024 * 1024)
        .unwrap()
        .with_spin_iters(4096);

    // --- Part 2A: Cross-thread Unix socket + SCM_RIGHTS + RingPair ---
    let dir = BenchTempDir::new("ring-xthread");
    let sock = dir.path().join("daemon.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig {
        ring_config: RingPairConfig::symmetric(ring_cfg),
        default_ring_capacity: 65_536,
        ..WorkerDataConfig::default()
    })
    .unwrap();
    let handle = daemon.start_unix(&sock).unwrap();

    let mut client = WardenDataClient::connect_unix_with_config(
        &sock,
        JobId::new(0, 1),
        4096,
        Some(Duration::from_secs(10)),
    )
    .unwrap();

    // Baseline Ping RTT.
    let ping_iters: usize = if cfg!(debug_assertions) { 200 } else { 20_000 };
    for _ in 0..100 {
        client.ping().unwrap();
    }
    let mut ping_samples = Vec::with_capacity(ping_iters);
    let t_ping = Instant::now();
    for _ in 0..ping_iters {
        let t = Instant::now();
        client.ping().unwrap();
        ping_samples.push(t.elapsed().as_nanos() as u64);
    }
    let ping_secs = t_ping.elapsed().as_secs_f64();
    let (p_mean, p_p50, p_p95, p_p99) = summarize_ns(&mut ping_samples);
    println!(
        "\n=== 2A. Cross-Thread WardenDataClient <-> WorkerDataDaemon over RingPair ({mode}) ==="
    );
    println!(
        "  Ping RTT (n={ping_iters}) | mean={p_mean:7.1} ns | p50={p_p50:6} ns | p95={p_p95:6} ns | p99={p_p99:6} ns | {:>9.0} rpcs/s",
        ping_iters as f64 / ping_secs
    );
    println!(
        "  {:>7} | {:>5} | {:>10} | {:>7} | {:>11} | {:>11} | {:>11} | {:>11}",
        "payload",
        "batch",
        "M msgs/s",
        "GiB/s",
        "app_p50(us)",
        "app_p99(us)",
        "fch_p50(us)",
        "fch_p99(us)"
    );

    for &msg_len in &[64usize, 256, 1024, 4096] {
        // Dedicated 4096-entry ring per payload size, pre-warmed across its full circular buffer
        // so we measure true steady-state slot reuse rather than one-time OS page-fault allocation.
        let ring = client
            .ring_create_or_open(&format!("bench-ring-{msg_len}"), 4096)
            .unwrap();
        let item = vec![0x3Cu8; msg_len];
        let warm_refs: Vec<&[u8]> = vec![item.as_slice(); 256];
        for _ in 0..16 {
            client.ring_append_batch(ring.ring_id, &warm_refs).unwrap();
            client
                .ring_fetch_slices(ring.ring_id, 1, 256, 0, |_, s| {
                    black_box(s.len());
                })
                .unwrap();
        }
        for &batch_size in &[1usize, 64, 256] {
            let rounds: usize = if cfg!(debug_assertions) {
                match batch_size {
                    1 => 200,
                    64 => 40,
                    _ => 20,
                }
            } else {
                match (msg_len, batch_size) {
                    (_, 1) => 10_000,
                    (4096, 256) => 1_000,
                    (_, 64) => 4_000,
                    (_, 256) => 2_000,
                    _ => 2_000,
                }
            };

            let refs: Vec<&[u8]> = vec![item.as_slice(); batch_size];
            // Warmup.
            for _ in 0..20 {
                client.ring_append_batch(ring.ring_id, &refs).unwrap();
                let mut cnt = 0usize;
                client
                    .ring_fetch_slices(ring.ring_id, 1, batch_size as u32, 0, |_, s| {
                        black_box(s.len());
                        cnt += 1;
                    })
                    .unwrap();
                assert_eq!(cnt, batch_size);
            }

            let mut app_ns = Vec::with_capacity(rounds);
            let mut fch_ns = Vec::with_capacity(rounds);
            let t_wall = Instant::now();
            for _ in 0..rounds {
                let ta = Instant::now();
                client.ring_append_batch(ring.ring_id, &refs).unwrap();
                app_ns.push(ta.elapsed().as_nanos() as u64);

                let tf = Instant::now();
                let mut got = 0usize;
                client
                    .ring_fetch_slices(ring.ring_id, 1, batch_size as u32, 0, |_, s| {
                        black_box(s.len());
                        got += 1;
                    })
                    .unwrap();
                fch_ns.push(tf.elapsed().as_nanos() as u64);
                debug_assert_eq!(got, batch_size);
            }
            let wall_secs = t_wall.elapsed().as_secs_f64();
            let total_msgs = (rounds * batch_size) as f64;
            let m_msgs_s = (total_msgs / wall_secs) / 1e6;
            let gib_s = (total_msgs * msg_len as f64) / (1024.0 * 1024.0 * 1024.0) / wall_secs;

            let (_, a_p50, _, a_p99) = summarize_ns(&mut app_ns);
            let (_, f_p50, _, f_p99) = summarize_ns(&mut fch_ns);
            println!(
                "  {:>5} B | {:>5} | {:>10.2} | {:>7.2} | {:>11.2} | {:>11.2} | {:>11.2} | {:>11.2}",
                msg_len,
                batch_size,
                m_msgs_s,
                gib_s,
                a_p50 as f64 / 1_000.0,
                a_p99 as f64 / 1_000.0,
                f_p50 as f64 / 1_000.0,
                f_p99 as f64 / 1_000.0,
            );
        }
    }

    client.close();
    handle.shutdown();

    // --- Part 2B: Real Cross-Process (child `rvisor-worker-data` OS process) ---
    let xdir = BenchTempDir::new("ring-xproc");
    let xsock = xdir.path().join("xproc.sock");
    let bin = env!("CARGO_BIN_EXE_rvisor-worker-data");
    let child = Command::new(bin)
        .args([
            "--listen",
            &format!("unix://{}", xsock.display()),
            "--ring-capacity",
            "4194304",
            "--max-msg-len",
            "2097152",
            "--spin-iters",
            "4096",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-worker-data");
    let mut guard = ChildGuard::new(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    while !xsock.exists() {
        assert!(Instant::now() < deadline, "daemon socket did not appear");
        thread::sleep(Duration::from_millis(5));
    }

    let mut xclient = WardenDataClient::connect_unix_with_config(
        &xsock,
        JobId::new(0, 2),
        4096,
        Some(Duration::from_secs(10)),
    )
    .unwrap();

    for _ in 0..100 {
        xclient.ping().unwrap();
    }
    let xping_iters: usize = if cfg!(debug_assertions) { 200 } else { 10_000 };
    let mut xping_ns = Vec::with_capacity(xping_iters);
    let t_xp = Instant::now();
    for _ in 0..xping_iters {
        let t = Instant::now();
        xclient.ping().unwrap();
        xping_ns.push(t.elapsed().as_nanos() as u64);
    }
    let xp_secs = t_xp.elapsed().as_secs_f64();
    let (xp_mean, xp_p50, xp_p95, xp_p99) = summarize_ns(&mut xping_ns);
    println!(
        "\n=== 2B. Real Cross-Process WardenDataClient <-> rvisor-worker-data Binary ({mode}) ==="
    );
    println!(
        "  Ping RTT (n={xping_iters}) | mean={xp_mean:7.1} ns | p50={xp_p50:6} ns | p95={xp_p95:6} ns | p99={xp_p99:6} ns | {:>9.0} rpcs/s",
        xping_iters as f64 / xp_secs
    );
    println!(
        "  {:>7} | {:>5} | {:>10} | {:>7} | {:>11} | {:>11} | {:>11} | {:>11}",
        "payload",
        "batch",
        "M msgs/s",
        "GiB/s",
        "app_p50(us)",
        "app_p99(us)",
        "fch_p50(us)",
        "fch_p99(us)"
    );

    for &(msg_len, batch_size) in &[
        (64usize, 1usize),
        (64, 64),
        (64, 256),
        (1024, 1),
        (1024, 64),
        (1024, 256),
        (4096, 64),
        (4096, 256),
    ] {
        let xring = xclient
            .ring_create_or_open(&format!("xproc-bench-{msg_len}"), 4096)
            .unwrap();
        let rounds: usize = if cfg!(debug_assertions) {
            20
        } else if batch_size == 1 {
            5_000
        } else if msg_len == 4096 && batch_size == 256 {
            1_000
        } else {
            2_000
        };
        let item = vec![0x77u8; msg_len];
        let refs: Vec<&[u8]> = vec![item.as_slice(); batch_size];

        // Warm all circular slots once per payload size.
        let warm_rounds = if batch_size == 1 {
            64
        } else {
            4096 / batch_size
        };
        for _ in 0..warm_rounds.max(20) {
            xclient.ring_append_batch(xring.ring_id, &refs).unwrap();
            xclient
                .ring_fetch_slices(xring.ring_id, 1, batch_size as u32, 0, |_, s| {
                    black_box(s.len());
                })
                .unwrap();
        }

        let mut app_ns = Vec::with_capacity(rounds);
        let mut fch_ns = Vec::with_capacity(rounds);
        let t_wall = Instant::now();
        for _ in 0..rounds {
            let ta = Instant::now();
            xclient.ring_append_batch(xring.ring_id, &refs).unwrap();
            app_ns.push(ta.elapsed().as_nanos() as u64);

            let tf = Instant::now();
            xclient
                .ring_fetch_slices(xring.ring_id, 1, batch_size as u32, 0, |_, s| {
                    black_box(s.len());
                })
                .unwrap();
            fch_ns.push(tf.elapsed().as_nanos() as u64);
        }
        let wall_secs = t_wall.elapsed().as_secs_f64();
        let total_msgs = (rounds * batch_size) as f64;
        let m_msgs_s = (total_msgs / wall_secs) / 1e6;
        let gib_s = (total_msgs * msg_len as f64) / (1024.0 * 1024.0 * 1024.0) / wall_secs;

        let (_, a_p50, _, a_p99) = summarize_ns(&mut app_ns);
        let (_, f_p50, _, f_p99) = summarize_ns(&mut fch_ns);
        println!(
            "  {:>5} B | {:>5} | {:>10.2} | {:>7.2} | {:>11.2} | {:>11.2} | {:>11.2} | {:>11.2}",
            msg_len,
            batch_size,
            m_msgs_s,
            gib_s,
            a_p50 as f64 / 1_000.0,
            a_p99 as f64 / 1_000.0,
            f_p50 as f64 / 1_000.0,
            f_p99 as f64 / 1_000.0,
        );
    }

    xclient.close();
    guard.shutdown();
}

// ===========================================================================
// Benchmark 3: LeaseGuardian Local Deadline Check Latency (ns/op)
// ===========================================================================

fn bench_lease_guardian_local_check_latency() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let iters: usize = if cfg!(debug_assertions) {
        50_000
    } else {
        5_000_000
    };

    println!("\n=== 3. LeaseGuardian Local Deadline Check Latency ({mode}, n={iters}) ===");
    println!(
        "  {:>6} | {:<32} | {:>10} | {:>10}",
        "leases", "operation", "ns/op", "M ops/s"
    );

    for &n_leases in &[1usize, 16, 64] {
        let guardian = LeaseGuardian::new();
        let t0 = Instant::now();
        for i in 0..n_leases {
            guardian
                .register_lease(HeldLeaseRecord::new(
                    (i as u64) + 1,
                    "primary",
                    LeaseKind::Lock,
                    FencingToken((i as u64) + 1),
                    t0 + Duration::from_secs(600),
                    1_800_000_600_000,
                    Duration::from_millis(500),
                ))
                .unwrap();
        }
        let target_obj = (n_leases as u64) / 2 + 1;

        // 1) `check_local` (includes real `Instant::now()` vDSO read + RwLock + lookup).
        let t_a = Instant::now();
        let mut valid_count = 0usize;
        for _ in 0..iters {
            let st = guardian.check_local(black_box(target_obj), black_box("primary"));
            if st.is_valid() {
                valid_count += 1;
            }
        }
        black_box(valid_count);
        let ns_a = t_a.elapsed().as_nanos() as f64 / iters as f64;
        println!(
            "  {:>6} | {:<32} | {:>10.2} | {:>10.2}",
            n_leases,
            "check_local (with Instant::now)",
            ns_a,
            1_000.0 / ns_a
        );

        // 2) `check_local_at` (pre-read `Instant`, isolates lookup + deadline math).
        let now = Instant::now();
        let t_b = Instant::now();
        let mut valid_b = 0usize;
        for _ in 0..iters {
            let st = guardian.check_local_at(black_box(target_obj), black_box("primary"), now);
            if st.is_valid() {
                valid_b += 1;
            }
        }
        black_box(valid_b);
        let ns_b = t_b.elapsed().as_nanos() as f64 / iters as f64;
        println!(
            "  {:>6} | {:<32} | {:>10.2} | {:>10.2}",
            n_leases,
            "check_local_at (pre-read now)",
            ns_b,
            1_000.0 / ns_b
        );

        // 3) `any_breached_at` (O(1) cached earliest safe stop check).
        let t_c = Instant::now();
        let mut breached_c = 0usize;
        for _ in 0..iters {
            if guardian.any_breached_at(black_box(now)) {
                breached_c += 1;
            }
        }
        black_box(breached_c);
        let ns_c = t_c.elapsed().as_nanos() as f64 / iters as f64;
        println!(
            "  {:>6} | {:<32} | {:>10.2} | {:>10.2}",
            n_leases,
            "any_breached_at (O(1) cached)",
            ns_c,
            1_000.0 / ns_c
        );

        // 4) `poll_deadlines_at` (fast-path read-lock check when no lease breached).
        let t_d = Instant::now();
        let mut empty_d = 0usize;
        for _ in 0..iters {
            if guardian.poll_deadlines_at(black_box(now)).is_empty() {
                empty_d += 1;
            }
        }
        black_box(empty_d);
        let ns_d = t_d.elapsed().as_nanos() as f64 / iters as f64;
        println!(
            "  {:>6} | {:<32} | {:>10.2} | {:>10.2}",
            n_leases,
            "poll_deadlines_at (fast-path)",
            ns_d,
            1_000.0 / ns_d
        );
    }
}

// ===========================================================================
// Benchmark 4: Upstream forward round trip and the pooled-connection check
// ===========================================================================

/// Answers every `RVDT` request on one connection with an `Ok` frame of 8 payload bytes.
fn answer_rvdt_requests(mut conn: impl Read + Write) {
    const RVDT_FLAG_STREAM_END: u16 = 0x0008;
    let mut frame = [0u8; RVDT_HEADER_LEN + 16];
    while conn.read_exact(&mut frame).is_ok() {
        frame[6..8].copy_from_slice(&(RVDT_FLAG_RESPONSE | RVDT_FLAG_STREAM_END).to_le_bytes());
        frame[20..24].copy_from_slice(&8u32.to_le_bytes());
        if conn.write_all(&frame[..RVDT_HEADER_LEN + 8]).is_err() {
            return;
        }
    }
}

fn counter_add_frame(stream_id: u64) -> [u8; RVDT_HEADER_LEN + 16] {
    let mut frame = [0u8; RVDT_HEADER_LEN + 16];
    frame[0..4].copy_from_slice(&RVDT_MAGIC);
    frame[4..6].copy_from_slice(&RVDT_VERSION.to_le_bytes());
    frame[8..10].copy_from_slice(&0x0401u16.to_le_bytes());
    frame[12..20].copy_from_slice(&stream_id.to_le_bytes());
    frame[20..24].copy_from_slice(&16u32.to_le_bytes());
    frame[24..32].copy_from_slice(&7u64.to_le_bytes());
    frame[32..40].copy_from_slice(&1i64.to_le_bytes());
    frame
}

/// The check `SocketDataUpstreamRelay` makes on a pooled connection before it reuses it.
fn peek_ns_per_op(idle: impl AsFd, iters: usize) -> f64 {
    use rustix::net::{RecvFlags, recv};
    let mut byte = [0u8; 1];
    let start = Instant::now();
    for _ in 0..iters {
        let res = recv(
            idle.as_fd(),
            &mut byte[..],
            RecvFlags::PEEK | RecvFlags::DONTWAIT,
        );
        assert_eq!(
            black_box(res).err(),
            Some(rustix::io::Errno::AGAIN),
            "an idle connection has nothing to read"
        );
    }
    start.elapsed().as_nanos() as f64 / iters as f64
}

fn bench_upstream_forward_and_pooled_connection_check() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let iters: usize = if cfg!(debug_assertions) {
        2_000
    } else {
        200_000
    };

    println!(
        "\n=== 4. Upstream forward round trip and the pooled-connection check ({mode}, n={iters}) ==="
    );
    println!(
        "  {:>9} | {:>20} | {:>18} | {:>10}",
        "transport", "forward ns/op", "check alone ns/op", "share"
    );

    let dir = BenchTempDir::new("upstream-forward");
    for transport in ["tcp", "unix"] {
        let (endpoint, upstream, check_ns) = if transport == "tcp" {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().unwrap();
            let idle = TcpStream::connect(addr).expect("connect idle");
            let (_idle_peer, _) = listener.accept().expect("accept idle");
            let check_ns = peek_ns_per_op(&idle, iters);
            let upstream = thread::spawn(move || {
                let (conn, _) = listener.accept().expect("accept");
                conn.set_nodelay(true).unwrap();
                answer_rvdt_requests(conn);
            });
            (UpstreamEndpoint::Tcp(addr.to_string()), upstream, check_ns)
        } else {
            let path = dir.path().join("upstream.sock");
            let listener = UnixListener::bind(&path).expect("bind");
            let (idle, _idle_peer) = UnixStream::pair().expect("pair");
            let check_ns = peek_ns_per_op(&idle, iters);
            let upstream = thread::spawn(move || {
                let (conn, _) = listener.accept().expect("accept");
                answer_rvdt_requests(conn);
            });
            (UpstreamEndpoint::Unix(path), upstream, check_ns)
        };

        let relay = SocketDataUpstreamRelay::new_cluster(vec![endpoint]).expect("relay");
        let job = JobId::new(0, 1);
        relay.forward(job, 7, &counter_add_frame(1)).expect("warm");
        let start = Instant::now();
        for i in 0..iters {
            let reply = relay.forward(job, 7, &counter_add_frame(i as u64 + 2));
            black_box(reply.expect("forward"));
        }
        let forward_ns = start.elapsed().as_nanos() as f64 / iters as f64;
        drop(relay);
        upstream.join().unwrap();

        println!(
            "  {:>9} | {:>20.0} | {:>18.0} | {:>9.2}%",
            transport,
            forward_ns,
            check_ns,
            100.0 * check_ns / forward_ns
        );
    }
}

fn main() {
    let cases: &[(&str, fn())] = &[
        (
            "bench_shm_queue_single_reader_vs_multi_reader",
            bench_shm_queue_single_reader_vs_multi_reader,
        ),
        (
            "bench_warden_daemon_ring_throughput_and_rtt",
            bench_warden_daemon_ring_throughput_and_rtt,
        ),
        (
            "bench_lease_guardian_local_check_latency",
            bench_lease_guardian_local_check_latency,
        ),
        (
            "bench_upstream_forward_and_pooled_connection_check",
            bench_upstream_forward_and_pooled_connection_check,
        ),
    ];

    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();

    let mut ran = 0usize;
    for &(name, func) in cases {
        if filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str())) {
            func();
            ran += 1;
        }
    }
    if ran == 0 {
        let valid: Vec<&str> = cases.iter().map(|(n, _)| *n).collect();
        eprintln!(
            "no rvisor-worker-data bench matched filters {:?}\nvalid cases: {}",
            filters,
            valid.join(", ")
        );
        std::process::exit(1);
    }
}
