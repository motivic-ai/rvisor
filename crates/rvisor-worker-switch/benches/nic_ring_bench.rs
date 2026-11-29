#![forbid(unsafe_code)]

//! Comparative virtual NIC transport benchmark (`InMemoryNicPort` vs `SharedMemNicPort`
//! backed by `rvisor-ring` vs `UnixNicPort`).
//!
//! Run in release mode:
//! ```sh
//! cargo bench -p rvisor-worker-switch --bench nic_ring_bench
//! ```

use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_worker_switch::{
    InMemoryNicPort, NicFrame, NicPort, SharedMemNicPort, UnixNicConnection, UnixNicListener,
    default_shm_nic_ring_config,
};

static TEMP_CTR: AtomicUsize = AtomicUsize::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEMP_CTR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-nic-bench-{label}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create unique bench temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn percentile_ns(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn make_unix_pair(
    label: &str,
    capacity: usize,
) -> (
    TempDirGuard,
    rvisor_worker_switch::UnixNicPort,
    UnixNicConnection,
) {
    let dir = TempDirGuard::new(label);
    let sock_path = dir.path().join("nic.sock");
    let listener = UnixNicListener::bind(&sock_path).expect("bind unix bench socket");
    let path_client = sock_path.clone();
    let client_handle = thread::spawn(move || {
        UnixNicConnection::connect(&path_client).expect("connect unix bench socket")
    });
    let server_conn = listener.accept().expect("accept unix bench socket");
    let port = server_conn.into_nic_port(capacity).expect("into_nic_port");
    let client_conn = client_handle.join().unwrap();
    (dir, port, client_conn)
}

// ============================================================================
// 1. 64 KiB GSO Throughput (Gbps & ns/frame)
// ============================================================================

fn bench_64k_gso_throughput() {
    const WARMUP: usize = 256;
    const FRAMES: usize = 8_192;
    const PAYLOAD_LEN: usize = 65_536 + 60; // Full 64 KiB TCP payload + IPv6/TCP headers

    let frame = NicFrame::new_gso_tcp(vec![0x42u8; PAYLOAD_LEN], 1440, true);

    println!(
        "\n=== 1. 64 KiB GSO Throughput ({FRAMES} x {PAYLOAD_LEN} B frames, 2-thread TX -> Switch) ==="
    );

    // --- InMemoryNicPort ---
    {
        let (port, warden) = InMemoryNicPort::pair(1024);
        let port = Arc::new(port);
        let frame_tx = frame.clone();
        let total = WARMUP + FRAMES;

        let sender = thread::spawn(move || {
            for _ in 0..total {
                while warden.tx_send(frame_tx.clone()).is_err() {
                    core::hint::spin_loop();
                }
            }
        });

        let mut batch = Vec::with_capacity(32);
        let mut got = 0usize;
        while got < WARMUP {
            batch.clear();
            let n = port.tx_dequeue_batch(&mut batch, (WARMUP - got).min(32));
            if n == 0 {
                core::hint::spin_loop();
            }
            got += n;
        }

        let t0 = Instant::now();
        let mut measured = 0usize;
        let mut total_bytes = 0usize;
        while measured < FRAMES {
            batch.clear();
            let n = port.tx_dequeue_batch(&mut batch, (FRAMES - measured).min(32));
            if n == 0 {
                core::hint::spin_loop();
            } else {
                for f in &batch {
                    total_bytes += f.payload.len();
                }
                measured += n;
            }
        }
        let dt = t0.elapsed();
        sender.join().unwrap();
        black_box(total_bytes);

        let gbps = (total_bytes as f64 * 8.0) / dt.as_secs_f64() / 1e9;
        let ns_per_frame = dt.as_nanos() as f64 / FRAMES as f64;
        println!(
            "  InMemoryNicPort            | {:>8.2} Gbps | {:>8.1} ns/frame | bytes={total_bytes}",
            gbps, ns_per_frame
        );
    }

    // --- SharedMemNicPort (`rvisor-ring`, NicPort::tx_dequeue_batch) ---
    {
        let cfg = default_shm_nic_ring_config().with_spin_iters(16_384);
        let (port, mut warden) = SharedMemNicPort::pair_with_ring_config(cfg).unwrap();
        let port = Arc::new(port);
        let frame_tx = frame.clone();
        let total = WARMUP + FRAMES;

        let sender = thread::spawn(move || {
            for _ in 0..total {
                warden.send_blocking(&frame_tx, None).unwrap();
            }
        });

        let mut batch = Vec::with_capacity(32);
        let mut got = 0usize;
        while got < WARMUP {
            batch.clear();
            let n = port.tx_dequeue_batch(&mut batch, (WARMUP - got).min(32));
            if n == 0 {
                core::hint::spin_loop();
            }
            got += n;
        }

        let t0 = Instant::now();
        let mut measured = 0usize;
        let mut total_bytes = 0usize;
        while measured < FRAMES {
            batch.clear();
            let n = port.tx_dequeue_batch(&mut batch, (FRAMES - measured).min(32));
            if n == 0 {
                core::hint::spin_loop();
            } else {
                for f in &batch {
                    total_bytes += f.payload.len();
                }
                measured += n;
            }
        }
        let dt = t0.elapsed();
        sender.join().unwrap();
        black_box(total_bytes);

        let gbps = (total_bytes as f64 * 8.0) / dt.as_secs_f64() / 1e9;
        let ns_per_frame = dt.as_nanos() as f64 / FRAMES as f64;
        println!(
            "  SharedMemNicPort (NicPort) | {:>8.2} Gbps | {:>8.1} ns/frame | bytes={total_bytes}",
            gbps, ns_per_frame
        );
    }

    // --- SharedMemNicPort (`rvisor-ring`, zero-alloc `recv_blocking_into`) ---
    {
        let cfg = default_shm_nic_ring_config().with_spin_iters(16_384);
        let (port, mut warden) = SharedMemNicPort::pair_with_ring_config(cfg).unwrap();
        let port = Arc::new(port);
        let frame_tx = frame.clone();
        let total = WARMUP + FRAMES;

        let sender = thread::spawn(move || {
            for _ in 0..total {
                warden.send_blocking(&frame_tx, None).unwrap();
            }
        });

        let mut payload_buf = Vec::with_capacity(PAYLOAD_LEN);
        for _ in 0..WARMUP {
            let _ = port.recv_blocking_into(&mut payload_buf, None).unwrap();
        }

        let t0 = Instant::now();
        let mut total_bytes = 0usize;
        for _ in 0..FRAMES {
            let _hdr = port.recv_blocking_into(&mut payload_buf, None).unwrap();
            total_bytes += payload_buf.len();
        }
        let dt = t0.elapsed();
        sender.join().unwrap();
        black_box(total_bytes);

        let gbps = (total_bytes as f64 * 8.0) / dt.as_secs_f64() / 1e9;
        let ns_per_frame = dt.as_nanos() as f64 / FRAMES as f64;
        println!(
            "  SharedMemNicPort (0-alloc) | {:>8.2} Gbps | {:>8.1} ns/frame | bytes={total_bytes}",
            gbps, ns_per_frame
        );
    }

    // --- UnixNicPort ---
    {
        let (_dir, port, mut conn) = make_unix_pair("gso-64k", 1024);
        let frame_tx = frame;
        let total = WARMUP + FRAMES;

        let sender = thread::spawn(move || {
            for _ in 0..total {
                conn.send_frame(&frame_tx).unwrap();
            }
        });

        let mut batch = Vec::with_capacity(32);
        let mut got = 0usize;
        while got < WARMUP {
            batch.clear();
            let n = port.tx_dequeue_batch(&mut batch, (WARMUP - got).min(32));
            if n == 0 {
                core::hint::spin_loop();
            }
            got += n;
        }

        let t0 = Instant::now();
        let mut measured = 0usize;
        let mut total_bytes = 0usize;
        while measured < FRAMES {
            batch.clear();
            let n = port.tx_dequeue_batch(&mut batch, (FRAMES - measured).min(32));
            if n == 0 {
                core::hint::spin_loop();
            } else {
                for f in &batch {
                    total_bytes += f.payload.len();
                }
                measured += n;
            }
        }
        let dt = t0.elapsed();
        sender.join().unwrap();
        black_box(total_bytes);

        let gbps = (total_bytes as f64 * 8.0) / dt.as_secs_f64() / 1e9;
        let ns_per_frame = dt.as_nanos() as f64 / FRAMES as f64;
        println!(
            "  UnixNicPort                | {:>8.2} Gbps | {:>8.1} ns/frame | bytes={total_bytes}",
            gbps, ns_per_frame
        );
    }
}

// ============================================================================
// 2. 1,500 B MTU Batch Throughput (Mpps & Gbps)
// ============================================================================

fn bench_1500b_mtu_batch_throughput() {
    const WARMUP: usize = 2_048;
    const FRAMES: usize = 100_000;
    const BATCH: usize = 32;
    const PAYLOAD_LEN: usize = 1_500;

    let frame = NicFrame::new_ip(vec![0x5Au8; PAYLOAD_LEN]);
    let batch_frames: Vec<NicFrame> = vec![frame.clone(); BATCH];

    println!(
        "\n=== 2. 1,500 B MTU Batch Throughput ({FRAMES} x {PAYLOAD_LEN} B frames, batch={BATCH}) ==="
    );

    // --- InMemoryNicPort ---
    {
        let (port, warden) = InMemoryNicPort::pair(1024);
        let port = Arc::new(port);
        let send_vec = batch_frames.clone();
        let total = WARMUP + FRAMES;

        let sender = thread::spawn(move || {
            let mut sent = 0usize;
            while sent < total {
                let want = (total - sent).min(BATCH);
                let n = warden.tx_send_batch(&send_vec[..want]);
                if n == 0 {
                    core::hint::spin_loop();
                } else {
                    sent += n;
                }
            }
        });

        let mut rx = Vec::with_capacity(BATCH);
        let mut got = 0usize;
        while got < WARMUP {
            rx.clear();
            let n = port.tx_dequeue_batch(&mut rx, (WARMUP - got).min(BATCH));
            if n == 0 {
                core::hint::spin_loop();
            }
            got += n;
        }

        let t0 = Instant::now();
        let mut measured = 0usize;
        let mut total_bytes = 0usize;
        while measured < FRAMES {
            rx.clear();
            let n = port.tx_dequeue_batch(&mut rx, (FRAMES - measured).min(BATCH));
            if n == 0 {
                core::hint::spin_loop();
            } else {
                for f in &rx {
                    total_bytes += f.payload.len();
                }
                measured += n;
            }
        }
        let dt = t0.elapsed();
        sender.join().unwrap();
        black_box(total_bytes);

        let mpps = (FRAMES as f64) / dt.as_secs_f64() / 1e6;
        let gbps = (total_bytes as f64 * 8.0) / dt.as_secs_f64() / 1e9;
        println!(
            "  InMemoryNicPort  | {:>7.3} Mpps | {:>7.2} Gbps | elapsed={:.3}s",
            mpps,
            gbps,
            dt.as_secs_f64()
        );
    }

    // --- SharedMemNicPort (`rvisor-ring`) ---
    {
        let cfg = default_shm_nic_ring_config().with_spin_iters(4096);
        let (port, mut warden) = SharedMemNicPort::pair_with_ring_config(cfg).unwrap();
        let port = Arc::new(port);
        let send_vec = batch_frames;
        let total = WARMUP + FRAMES;

        let sender = thread::spawn(move || {
            let mut sent = 0usize;
            while sent < total {
                let want = (total - sent).min(BATCH);
                match warden.tx_send_batch(&send_vec[..want]) {
                    Ok(n) => sent += n,
                    Err(err) if err.is_would_block() => core::hint::spin_loop(),
                    Err(err) => panic!("tx_send_batch failed: {err}"),
                }
            }
        });

        let mut rx = Vec::with_capacity(BATCH);
        let mut got = 0usize;
        while got < WARMUP {
            rx.clear();
            let n = port.tx_dequeue_batch(&mut rx, (WARMUP - got).min(BATCH));
            if n == 0 {
                core::hint::spin_loop();
            }
            got += n;
        }

        let t0 = Instant::now();
        let mut measured = 0usize;
        let mut total_bytes = 0usize;
        while measured < FRAMES {
            rx.clear();
            let n = port.tx_dequeue_batch(&mut rx, (FRAMES - measured).min(BATCH));
            if n == 0 {
                core::hint::spin_loop();
            } else {
                for f in &rx {
                    total_bytes += f.payload.len();
                }
                measured += n;
            }
        }
        let dt = t0.elapsed();
        sender.join().unwrap();
        black_box(total_bytes);

        let mpps = (FRAMES as f64) / dt.as_secs_f64() / 1e6;
        let gbps = (total_bytes as f64 * 8.0) / dt.as_secs_f64() / 1e9;
        println!(
            "  SharedMemNicPort | {:>7.3} Mpps | {:>7.2} Gbps | elapsed={:.3}s",
            mpps,
            gbps,
            dt.as_secs_f64()
        );
    }

    // --- UnixNicPort ---
    {
        let (_dir, port, mut conn) = make_unix_pair("mtu-1500", 1024);
        let total = WARMUP + FRAMES;

        let sender = thread::spawn(move || {
            for _ in 0..total {
                conn.send_frame(&frame).unwrap();
            }
        });

        let mut rx = Vec::with_capacity(BATCH);
        let mut got = 0usize;
        while got < WARMUP {
            rx.clear();
            let n = port.tx_dequeue_batch(&mut rx, (WARMUP - got).min(BATCH));
            if n == 0 {
                core::hint::spin_loop();
            }
            got += n;
        }

        let t0 = Instant::now();
        let mut measured = 0usize;
        let mut total_bytes = 0usize;
        while measured < FRAMES {
            rx.clear();
            let n = port.tx_dequeue_batch(&mut rx, (FRAMES - measured).min(BATCH));
            if n == 0 {
                core::hint::spin_loop();
            } else {
                for f in &rx {
                    total_bytes += f.payload.len();
                }
                measured += n;
            }
        }
        let dt = t0.elapsed();
        sender.join().unwrap();
        black_box(total_bytes);

        let mpps = (FRAMES as f64) / dt.as_secs_f64() / 1e6;
        let gbps = (total_bytes as f64 * 8.0) / dt.as_secs_f64() / 1e9;
        println!(
            "  UnixNicPort      | {:>7.3} Mpps | {:>7.2} Gbps | elapsed={:.3}s",
            mpps,
            gbps,
            dt.as_secs_f64()
        );
    }
}

// ============================================================================
// 3. 64 B Ping-Pong Round-Trip Latency (p50 / p99 us, Spin & Eventfd-Wake)
// ============================================================================

fn print_latency_row(label: &str, samples: &mut [u64]) {
    samples.sort_unstable();
    let mean_us = (samples.iter().sum::<u64>() as f64 / samples.len() as f64) / 1_000.0;
    let p50_us = percentile_ns(samples, 0.50) as f64 / 1_000.0;
    let p99_us = percentile_ns(samples, 0.99) as f64 / 1_000.0;
    println!(
        "  {label:<38} | n={:>5} | mean={:>7.2} us | p50={:>7.2} us | p99={:>7.2} us",
        samples.len(),
        mean_us,
        p50_us,
        p99_us
    );
}

fn bench_64b_ping_pong_rtt() {
    const WARMUP: usize = 500;
    const SAMPLES_FAST: usize = 10_000;
    const SAMPLES_WAKE: usize = 5_000;
    const SAMPLES_IDLE: usize = 1_000;

    let ping = NicFrame::new_ip(vec![0xA5u8; 64]);

    println!("\n=== 3. 64 B Ping-Pong Round-Trip Latency (p50 / p99 us) ===");

    // --- InMemoryNicPort (spin) ---
    {
        let (port, warden) = InMemoryNicPort::pair(64);
        let total = WARMUP + SAMPLES_FAST;
        let echo = thread::spawn(move || {
            let mut tx = Vec::with_capacity(1);
            for _ in 0..total {
                tx.clear();
                while port.tx_dequeue_batch(&mut tx, 1) == 0 {
                    core::hint::spin_loop();
                }
                let f = tx.pop().unwrap();
                port.rx_enqueue(f).unwrap();
            }
        });

        let mut rx = Vec::with_capacity(1);
        let mut lats = Vec::with_capacity(SAMPLES_FAST);
        for i in 0..total {
            let t0 = Instant::now();
            warden.tx_send(ping.clone()).unwrap();
            rx.clear();
            while warden.rx_recv_batch(&mut rx, 1) == 0 {
                core::hint::spin_loop();
            }
            let dt = t0.elapsed().as_nanos() as u64;
            black_box(&rx);
            if i >= WARMUP {
                lats.push(dt);
            }
        }
        echo.join().unwrap();
        print_latency_row("InMemoryNicPort (spin)", &mut lats);
    }

    // --- SharedMemNicPort (adaptive-spin, eventfd-wake, eventfd-idle) ---
    for (label, spin_iters, samples, idle_gap) in [
        ("SharedMemNicPort (spin=4096)", 4096u32, SAMPLES_FAST, false),
        (
            "SharedMemNicPort (eventfd spin=0)",
            0u32,
            SAMPLES_WAKE,
            false,
        ),
        (
            "SharedMemNicPort (eventfd-idle 50us)",
            0u32,
            SAMPLES_IDLE,
            true,
        ),
    ] {
        let cfg = default_shm_nic_ring_config().with_spin_iters(spin_iters);
        let (port, mut warden) = SharedMemNicPort::pair_with_ring_config(cfg).unwrap();
        let total = WARMUP + samples;

        let echo = thread::spawn(move || {
            for _ in 0..total {
                let f = port.recv_blocking(None).unwrap();
                port.send_blocking(&f, None).unwrap();
            }
        });

        let mut lats = Vec::with_capacity(samples);
        for i in 0..total {
            if idle_gap {
                // Brief pause lets the echo thread enter kernel `poll(2)` on its eventfd.
                thread::sleep(Duration::from_micros(50));
            }
            let t0 = Instant::now();
            warden.send_blocking(&ping, None).unwrap();
            let resp = warden.recv_blocking(None).unwrap();
            let dt = t0.elapsed().as_nanos() as u64;
            black_box(resp);
            if i >= WARMUP {
                lats.push(dt);
            }
        }
        echo.join().unwrap();
        print_latency_row(label, &mut lats);
    }

    // --- UnixNicPort ---
    {
        let total = WARMUP + SAMPLES_WAKE;
        let (_dir, port, mut conn) = make_unix_pair("ping-pong", total + 64);

        let echo = thread::spawn(move || {
            let mut tx = Vec::with_capacity(1);
            for _ in 0..total {
                tx.clear();
                while port.tx_dequeue_batch(&mut tx, 1) == 0 {
                    core::hint::spin_loop();
                }
                let f = tx.pop().unwrap();
                port.rx_enqueue(f).unwrap();
            }
        });

        let mut lats = Vec::with_capacity(SAMPLES_WAKE);
        for i in 0..total {
            let t0 = Instant::now();
            conn.send_frame(&ping).unwrap();
            let resp = conn.recv_frame().unwrap();
            let dt = t0.elapsed().as_nanos() as u64;
            black_box(resp);
            if i >= WARMUP {
                lats.push(dt);
            }
        }
        echo.join().unwrap();
        print_latency_row("UnixNicPort (framed unix stream)", &mut lats);
    }
}

// ============================================================================
// 4. Live-Move `drain_unconsumed_from` Cutover Latency (64 Queued Frames)
// ============================================================================

fn bench_live_move_drain_cutover() {
    const WARMUP: usize = 50;
    const ITERS_MEM: usize = 500;
    const ITERS_UNIX: usize = 200;
    const ENQUEUE_COUNT: usize = 96;
    const CONSUME_FIRST: usize = 32;
    const DRAIN_EXPECTED: usize = ENQUEUE_COUNT - CONSUME_FIRST; // 64 queued frames

    let batch_96: Vec<NicFrame> = (0..ENQUEUE_COUNT)
        .map(|i| NicFrame::new_ip(vec![(i as u8).wrapping_mul(11); 1_500]))
        .collect();

    println!(
        "\n=== 4. Live-Move Cutover Drain Latency ({DRAIN_EXPECTED} queued x 1,500 B RX frames) ==="
    );

    // --- InMemoryNicPort ---
    {
        let (port, warden) = InMemoryNicPort::pair(256);
        let mut consumed = Vec::with_capacity(CONSUME_FIRST);
        let mut lats = Vec::with_capacity(ITERS_MEM);

        for iter in 0..(WARMUP + ITERS_MEM) {
            assert_eq!(port.rx_enqueue_batch(&batch_96), ENQUEUE_COUNT);
            consumed.clear();
            assert_eq!(
                warden.rx_recv_batch(&mut consumed, CONSUME_FIRST),
                CONSUME_FIRST
            );
            let frozen_idx = warden.rx_consumer_idx();

            let t0 = Instant::now();
            let drained = port.drain_rx_from(frozen_idx);
            let dt = t0.elapsed().as_nanos() as u64;
            assert_eq!(drained.len(), DRAIN_EXPECTED);
            black_box(drained);

            if iter >= WARMUP {
                lats.push(dt);
            }
        }
        lats.sort_unstable();
        let p50_us = percentile_ns(&lats, 0.50) as f64 / 1_000.0;
        let p99_us = percentile_ns(&lats, 0.99) as f64 / 1_000.0;
        let ns_per_frame = (percentile_ns(&lats, 0.50) as f64) / (DRAIN_EXPECTED as f64);
        println!(
            "  InMemoryNicPort  | n={:>4} | p50={:>7.2} us ({:>6.1} ns/frame) | p99={:>7.2} us",
            lats.len(),
            p50_us,
            ns_per_frame,
            p99_us
        );
    }

    // --- SharedMemNicPort (`RingProducer::drain_unconsumed_from`) ---
    {
        let (port, mut warden) = SharedMemNicPort::pair().unwrap();
        let mut consumed = Vec::with_capacity(ENQUEUE_COUNT);
        let mut lats = Vec::with_capacity(ITERS_MEM);

        for iter in 0..(WARMUP + ITERS_MEM) {
            assert_eq!(port.rx_enqueue_batch(&batch_96), ENQUEUE_COUNT);
            consumed.clear();
            assert_eq!(
                warden.rx_recv_batch(&mut consumed, CONSUME_FIRST).unwrap(),
                CONSUME_FIRST
            );
            let frozen_idx = warden.rx_consumer_idx();

            let t0 = Instant::now();
            let drained = port.drain_rx_from(frozen_idx);
            let dt = t0.elapsed().as_nanos() as u64;
            assert_eq!(drained.len(), DRAIN_EXPECTED);
            black_box(drained);

            // Untimed cleanup: drain the remaining 64 frames on warden so the 512 KiB ring
            // advances cleanly across wrap-around for the next cutover sample.
            consumed.clear();
            assert_eq!(
                warden.rx_recv_batch(&mut consumed, DRAIN_EXPECTED).unwrap(),
                DRAIN_EXPECTED
            );

            if iter >= WARMUP {
                lats.push(dt);
            }
        }
        lats.sort_unstable();
        let p50_us = percentile_ns(&lats, 0.50) as f64 / 1_000.0;
        let p99_us = percentile_ns(&lats, 0.99) as f64 / 1_000.0;
        let ns_per_frame = (percentile_ns(&lats, 0.50) as f64) / (DRAIN_EXPECTED as f64);
        println!(
            "  SharedMemNicPort | n={:>4} | p50={:>7.2} us ({:>6.1} ns/frame) | p99={:>7.2} us",
            lats.len(),
            p50_us,
            ns_per_frame,
            p99_us
        );
    }

    // --- UnixNicPort ---
    {
        let (_dir, port, mut conn) = make_unix_pair("move-cutover", 256);
        let (cmd_tx, cmd_rx) = mpsc::channel::<Option<(usize, u64)>>();
        let (ack_tx, ack_rx) = mpsc::channel::<()>();

        let warden_reader = thread::spawn(move || {
            while let Ok(Some((count, publish_idx))) = cmd_rx.recv() {
                for _ in 0..count {
                    let f = conn.recv_frame().unwrap();
                    black_box(f);
                }
                if publish_idx > 0 {
                    conn.send_consumer_idx_update(publish_idx).unwrap();
                }
                ack_tx.send(()).unwrap();
            }
        });

        let mut lats = Vec::with_capacity(ITERS_UNIX);
        for iter in 0..(WARMUP + ITERS_UNIX) {
            let base = (iter * ENQUEUE_COUNT) as u64;
            // Push in chunks of 16 while the warden reads so the non-blocking Unix socket never
            // hits WouldBlock on write_all.
            for chunk_idx in 0..(ENQUEUE_COUNT / 16) {
                let start = chunk_idx * 16;
                assert_eq!(port.rx_enqueue_batch(&batch_96[start..start + 16]), 16);
                let publish = if chunk_idx + 1 == ENQUEUE_COUNT / 16 {
                    base + CONSUME_FIRST as u64
                } else {
                    0
                };
                cmd_tx.send(Some((16, publish))).unwrap();
                ack_rx.recv().unwrap();
            }

            let target_idx = base + CONSUME_FIRST as u64;
            while port.rx_consumer_idx() < target_idx {
                core::hint::spin_loop();
            }

            let t0 = Instant::now();
            let drained = port.drain_rx_from(target_idx);
            let dt = t0.elapsed().as_nanos() as u64;
            assert_eq!(drained.len(), DRAIN_EXPECTED);
            black_box(drained);

            if iter >= WARMUP {
                lats.push(dt);
            }
        }
        cmd_tx.send(None).unwrap();
        warden_reader.join().unwrap();

        lats.sort_unstable();
        let p50_us = percentile_ns(&lats, 0.50) as f64 / 1_000.0;
        let p99_us = percentile_ns(&lats, 0.99) as f64 / 1_000.0;
        let ns_per_frame = (percentile_ns(&lats, 0.50) as f64) / (DRAIN_EXPECTED as f64);
        println!(
            "  UnixNicPort      | n={:>4} | p50={:>7.2} us ({:>6.1} ns/frame) | p99={:>7.2} us",
            lats.len(),
            p50_us,
            ns_per_frame,
            p99_us
        );
    }
}

fn main() {
    println!(
        "=== rvisor-worker-switch NIC Transport Benchmark (InMemory vs SharedMem vs Unix) ==="
    );
    bench_64k_gso_throughput();
    bench_1500b_mtu_batch_throughput();
    bench_64b_ping_pong_rtt();
    bench_live_move_drain_cutover();
}
