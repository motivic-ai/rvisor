#![forbid(unsafe_code)]

//! Benchmark runner for Arm A (pure-Rust zero-dependency batched Multi-Raft).

use std::env;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobCreateRequest;
use spike_common::{BenchResult, DurabilityMode, LatencyTracker, make_create_batch, now_unix_ms};

use arm_a_custom::cluster::{ShardCluster, run_failover_test, run_membership_test};

fn run_throughput_bench(
    shards: usize,
    durability: DurabilityMode,
    batch_size: usize,
    concurrency: usize,
    duration_secs: f64,
) -> Result<BenchResult, String> {
    let mut clusters = Vec::with_capacity(shards);
    for s in 0..shards {
        let c = ShardCluster::start_3node((s + 1) as u16, durability)
            .map_err(|e| format!("start shard {s}: {e}"))?;
        clusters.push(Arc::new(c));
    }

    // Pre-generate a ring of unique valid 256B-packed batches per worker so payload encoding
    // does not dominate steady-state consensus timing; each iteration stamps fresh RequestIds
    // on the leader only if needed, OR we pre-build 256 unique batches per worker (~50 MB total max)
    // with short 500ms deadlines so every batch is decoded and inserted honestly!
    // Even cleaner: generate batches with unique RequestIds per submission (encoding 256B * B
    // takes only ~2us for B=1024 — let's measure with real fresh RequestIds per batch so
    // dedup never accidentally hits a cached RequestId!).
    let stop = Arc::new(AtomicBool::new(false));
    let total_batches = Arc::new(AtomicU64::new(0));
    let total_creates = Arc::new(AtomicU64::new(0));
    let total_workers = shards * concurrency;
    let start_barrier = Arc::new(Barrier::new(total_workers + 1));

    let mut handles = Vec::with_capacity(total_workers);
    for (shard_idx, cluster) in clusters.iter().enumerate() {
        let shard_id = (shard_idx + 1) as u16;
        let leader = cluster
            .current_leader()
            .ok_or_else(|| format!("shard {shard_id} has no leader"))?;

        for worker_idx in 0..concurrency {
            let leader_w = Arc::clone(&leader);
            let stop_w = Arc::clone(&stop);
            let batches_w = Arc::clone(&total_batches);
            let creates_w = Arc::clone(&total_creates);
            let barrier_w = Arc::clone(&start_barrier);

            handles.push(thread::spawn(move || {
                // Pre-build a base valid batch and mutate the 8-byte batch sequence inside each
                // 256-byte record's `request_id` (offset 16..32) + deadline (offset 104..112)
                // so every single submitted record is a fresh, unique, valid 256B record without
                // wasting benchmark time allocating Vecs from scratch.
                let base_deadline = now_unix_ms() + 400;
                let mut template = make_create_batch(shard_id, 0, batch_size, base_deadline);
                let mut tracker = LatencyTracker::with_capacity(8192);
                let mut seq = ((worker_idx as u64) << 40) + 1;

                // Warmup 3 batches before synchronized measurement start.
                for _ in 0..3 {
                    stamp_batch(&mut template, seq, now_unix_ms() + 400);
                    seq += 1;
                    let _ = leader_w.propose(template.clone(), None, false, Duration::from_secs(5));
                }

                barrier_w.wait();
                while !stop_w.load(Ordering::Relaxed) {
                    let deadline_ms = now_unix_ms() + 400;
                    stamp_batch(&mut template, seq, deadline_ms);
                    seq += 1;
                    let t0 = Instant::now();
                    if let Ok(out) =
                        leader_w.propose(template.clone(), None, false, Duration::from_secs(5))
                    {
                        tracker.record(t0.elapsed());
                        batches_w.fetch_add(1, Ordering::Relaxed);
                        creates_w.fetch_add(out.created_count as u64, Ordering::Relaxed);
                    }
                }
                tracker
            }));
        }
    }

    start_barrier.wait();
    let t_start = Instant::now();
    thread::sleep(Duration::from_secs_f64(duration_secs));
    stop.store(true, Ordering::Release);

    let mut merged = LatencyTracker::default();
    for h in handles {
        let t = h.join().map_err(|_| "worker panicked")?;
        merged.extend_from(&t);
    }
    let elapsed = t_start.elapsed().as_secs_f64();
    let committed_batches = total_batches.load(Ordering::Relaxed);
    let committed_creates = total_creates.load(Ordering::Relaxed);
    let (p50_us, p95_us, p99_us, max_us) = merged.summary_us();

    for c in &clusters {
        c.shutdown_all();
    }

    Ok(BenchResult {
        arm: "arm-a-custom".into(),
        shards,
        durability: durability.as_str().into(),
        batch_size,
        concurrency,
        elapsed_secs: elapsed,
        committed_batches,
        committed_creates,
        creates_per_sec: committed_creates as f64 / elapsed,
        batches_per_sec: committed_batches as f64 / elapsed,
        payload_mb_per_sec: (committed_creates as f64 * JobCreateRequest::WIRE_LEN as f64)
            / (elapsed * 1_000_000.0),
        p50_us,
        p95_us,
        p99_us,
        max_us,
    })
}

fn stamp_batch(buf: &mut [u8], batch_seq: u64, deadline_unix_ms: u64) {
    let seq_bytes = batch_seq.to_le_bytes();
    let dl_bytes = deadline_unix_ms.to_le_bytes();
    let (chunks, _) = buf.as_chunks_mut::<{ JobCreateRequest::WIRE_LEN }>();
    for chunk in chunks {
        chunk[18..26].copy_from_slice(&seq_bytes);
        chunk[104..112].copy_from_slice(&dl_bytes);
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("smoke");

    match cmd {
        "bench" => {
            let shards: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
            let dur = args
                .get(2)
                .map(|s| DurabilityMode::parse(s).unwrap())
                .unwrap_or(DurabilityMode::Mem);
            let batch_size: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1024);
            let concurrency: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(8);
            let secs: f64 = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(2.0);
            let res = run_throughput_bench(shards, dur, batch_size, concurrency, secs).unwrap();
            res.print_line();
        }
        "failover" => {
            let dur = args
                .get(1)
                .map(|s| DurabilityMode::parse(s).unwrap())
                .unwrap_or(DurabilityMode::WalFdatasync);
            let res = run_failover_test(dur).unwrap();
            res.print_line();
            assert_eq!(res.duplicates, 0, "duplicates must be zero");
            assert_eq!(res.losses, 0, "losses must be zero");
            assert!(res.quorum_state_matches, "surviving quorum must match");
        }
        "membership" => {
            let dur = args
                .get(1)
                .map(|s| DurabilityMode::parse(s).unwrap())
                .unwrap_or(DurabilityMode::WalWrite);
            let res = run_membership_test(dur).unwrap();
            res.print_line();
            assert!(res.new_voter_exact_match, "new voter must match leader");
        }
        "smoke" => {
            run_throughput_bench(1, DurabilityMode::Mem, 256, 4, 1.0)
                .unwrap()
                .print_line();
            let f = run_failover_test(DurabilityMode::WalFdatasync).unwrap();
            f.print_line();
            assert_eq!(f.duplicates, 0);
            assert_eq!(f.losses, 0);
            assert!(f.quorum_state_matches);
            let m = run_membership_test(DurabilityMode::WalWrite).unwrap();
            m.print_line();
            assert!(m.new_voter_exact_match);
        }
        other => {
            eprintln!("Usage: arm-a-custom <bench|failover|membership|smoke> [args...]");
            eprintln!("Unknown command: {other}");
            std::process::exit(2);
        }
    }
}
