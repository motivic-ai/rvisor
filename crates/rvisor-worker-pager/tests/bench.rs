#![forbid(unsafe_code)]

//! Reproducible benchmarks for `rvisor-worker-pager`:
//! 1. `VerifyMode::{Eager, Lazy, SkipTrusted}` cold-fetch latency & throughput.
//! 2. Warm cache-hit vs cold-fetch latency across fetch-unit sizes (`64 KiB`..`1024 KiB`)
//!    over `rvisor-ring::RingPair` + `SCM_RIGHTS`.
//! 3. `PutMemfd` private-copy upload vs freshness-window `F` dedupe-hit latency.
//! 5. Warm cache-hit resolves from 2, 8 and 32 concurrent jobs on one blob or one blob each,
//!    over `RingPair` sessions and as direct `PagerCache::resolve` calls.
//! 6. Cached page-read round trip through `PagerClient` + `PagerDaemon` across client ring
//!    spin policies (`0`, `128`, `4096` iterations and `20 us` time budget).
//!
//! Run in release mode for settlement measurements:
//! ```sh
//! cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobId, DEFAULT_LEAF_SIZE, LeafManifest, MemoryStore, MockS3Server, S3Config,
    S3Store,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_ring::ring::SpinPolicy;
use rvisor_ring::{DEFAULT_SPIN_ITERS, MemfdRegion, RingPair};
use rvisor_worker_pager::{
    PagerBlobStore, PagerClient, PagerConfig, PagerDaemon, PrefetchRange, SandboxRegistration,
    VerifyMode, WorkingSetList, apply_working_set_prefetch, default_pager_ring_config,
};

struct BenchTempDir {
    path: PathBuf,
}

impl BenchTempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-pager-bench-{label}-{pid}-{seq}"));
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

fn fill_pattern(len: usize, seed: u8) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    let mut state: u64 = 0x517C_C1B7_2722_0A95 ^ (u64::from(seed) << 32);
    let (chunks, _) = buf.as_chunks_mut::<8>();
    for chunk in chunks {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        *chunk = state.to_le_bytes();
    }
    buf
}

fn seed_blob(store: &dyn PagerBlobStore, data: &[u8]) -> BlobId {
    let (id, manifest) = LeafManifest::compute(BlobClass::Data, data, DEFAULT_LEAF_SIZE).unwrap();
    store.put(&id, data).unwrap();
    store.put_leaf_manifest_sidecar(&id, &manifest).unwrap();
    id
}

fn summarize_ns(mut samples: Vec<u64>) -> (f64, f64, f64, f64) {
    samples.sort_unstable();
    let n = samples.len();
    let sum: u128 = samples.iter().map(|&x| u128::from(x)).sum();
    let mean_us = (sum as f64) / (n as f64) / 1_000.0;
    let p50_us = samples[n / 2] as f64 / 1_000.0;
    let p95_us = samples[(n * 95) / 100] as f64 / 1_000.0;
    let p99_us = samples[(n * 99) / 100] as f64 / 1_000.0;
    (mean_us, p50_us, p95_us, p99_us)
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1"]
fn bench_verify_modes_and_cache_hit_latency() {
    let unit_bytes: usize = 256 * 1024;
    #[cfg(debug_assertions)]
    let num_units: usize = 8;
    #[cfg(not(debug_assertions))]
    let num_units: usize = 128;

    #[cfg(debug_assertions)]
    let warm_iters: usize = 50;
    #[cfg(not(debug_assertions))]
    let warm_iters: usize = 1_000;

    let total_blob_len = unit_bytes * num_units;
    let store = Arc::new(MemoryStore::new());
    let data = fill_pattern(total_blob_len, 0x2A);
    let blob_id = seed_blob(store.as_ref(), &data);

    println!(
        "\n=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair ({num_units} units, {}) ===",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    println!(
        "  {:12} | {:>10} | {:>10} | {:>10} | {:>10} | {:>10}",
        "mode", "mean (us)", "p50 (us)", "p95 (us)", "p99 (us)", "GiB/s"
    );

    for (label, mode) in [
        ("Eager", VerifyMode::Eager),
        ("Lazy", VerifyMode::Lazy),
        ("SkipTrusted", VerifyMode::SkipTrusted),
    ] {
        let tmp = BenchTempDir::new(label);
        let mut cfg = PagerConfig::new(tmp.path().join("cache"));
        cfg.fetch_unit_bytes = unit_bytes;
        cfg.verify_mode = mode;
        cfg.max_cache_bytes = (total_blob_len as u64) * 2;

        let daemon = PagerDaemon::new(cfg, Arc::clone(&store) as Arc<dyn PagerBlobStore>).unwrap();
        let job = JobId::new(1, 1);
        daemon
            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
            .unwrap();
        let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
        daemon.attach_session(job, s_ep).unwrap();
        let mut client = PagerClient::connect_endpoint(job, c_ep).unwrap();

        let mut samples = Vec::with_capacity(num_units);
        let wall_start = Instant::now();
        for u in 0..num_units {
            let off = (u * unit_bytes) as u64;
            let t0 = Instant::now();
            let _ = client.resolve_blob(blob_id, off, 4096).unwrap();
            samples.push(t0.elapsed().as_nanos() as u64);
        }
        let wall = wall_start.elapsed();
        daemon.flush_lazy_verifications();

        let (mean, p50, p95, p99) = summarize_ns(samples);
        let gbps = (total_blob_len as f64) / (1024.0 * 1024.0 * 1024.0) / wall.as_secs_f64();
        println!("  {label:12} | {mean:10.2} | {p50:10.2} | {p95:10.2} | {p99:10.2} | {gbps:10.2}");

        // Measure warm cache-hit resolve on the Eager run (same path for all modes).
        if mode == VerifyMode::Eager {
            let mut hit_samples = Vec::with_capacity(warm_iters);
            for i in 0..warm_iters {
                let off = ((i % num_units) * unit_bytes) as u64;
                let t0 = Instant::now();
                let _ = client.resolve_blob(blob_id, off, 4096).unwrap();
                hit_samples.push(t0.elapsed().as_nanos() as u64);
            }
            let (h_mean, h_p50, h_p95, h_p99) = summarize_ns(hit_samples);
            println!(
                "  {:12} | {h_mean:10.2} | {h_p50:10.2} | {h_p95:10.2} | {h_p99:10.2} | {:>10}",
                "WarmCacheHit", "n/a"
            );
        }
    }
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1"]
fn bench_fetch_unit_sweep_and_put_memfd() {
    #[cfg(debug_assertions)]
    let total_bytes: usize = 2 * 1024 * 1024;
    #[cfg(not(debug_assertions))]
    let total_bytes: usize = 32 * 1024 * 1024;

    let store = Arc::new(MemoryStore::new());
    let data = fill_pattern(total_bytes, 0x6B);
    let blob_id = seed_blob(store.as_ref(), &data);

    println!(
        "\n=== 2. FETCH UNIT SWEEP: EAGER COLD RESOLVE OVER RingPair ({} MiB total) ===",
        total_bytes / (1024 * 1024)
    );
    println!(
        "  {:>10} | {:>7} | {:>10} | {:>10} | {:>10}",
        "unit_kib", "units", "mean (us)", "p99 (us)", "GiB/s"
    );

    for unit_kib in [64usize, 128, 256, 512, 1024] {
        let unit_bytes = unit_kib * 1024;
        let units = total_bytes / unit_bytes;
        let tmp = BenchTempDir::new("unit-sweep");
        let mut cfg = PagerConfig::new(tmp.path().join("cache"));
        cfg.fetch_unit_bytes = unit_bytes;
        cfg.verify_mode = VerifyMode::Eager;
        cfg.max_cache_bytes = (total_bytes as u64) * 2;

        let daemon = PagerDaemon::new(cfg, Arc::clone(&store) as Arc<dyn PagerBlobStore>).unwrap();
        let job = JobId::new(2, 1);
        daemon
            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
            .unwrap();
        let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
        daemon.attach_session(job, s_ep).unwrap();
        let mut client = PagerClient::connect_endpoint(job, c_ep).unwrap();

        let mut samples = Vec::with_capacity(units);
        let t_wall = Instant::now();
        for u in 0..units {
            let off = (u * unit_bytes) as u64;
            let t0 = Instant::now();
            let _ = client.resolve_blob(blob_id, off, 4096).unwrap();
            samples.push(t0.elapsed().as_nanos() as u64);
        }
        let wall = t_wall.elapsed();
        let (mean, _p50, _p95, p99) = summarize_ns(samples);
        let gbps = (total_bytes as f64) / (1024.0 * 1024.0 * 1024.0) / wall.as_secs_f64();
        println!("  {unit_kib:10} | {units:7} | {mean:10.2} | {p99:10.2} | {gbps:10.2}");
    }

    // PutMemfd private-copy + hash + upload vs fresh existence-cache dedupe hit.
    #[cfg(debug_assertions)]
    let upload_iters: usize = 8;
    #[cfg(not(debug_assertions))]
    let upload_iters: usize = 64;

    let upload_size: usize = 1024 * 1024; // 1 MiB blob
    let tmp = BenchTempDir::new("put-memfd");
    let up_store = Arc::new(MemoryStore::new());
    let daemon = PagerDaemon::new(PagerConfig::new(tmp.path().join("cache")), up_store).unwrap();
    let job = JobId::new(2, 2);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon.attach_session(job, s_ep).unwrap();
    let mut client = PagerClient::connect_endpoint(job, c_ep).unwrap();

    let memfd = MemfdRegion::create("bench-upload", upload_size).unwrap();
    let mut cold_samples = Vec::with_capacity(upload_iters);
    let mut dedup_samples = Vec::with_capacity(upload_iters);

    for i in 0..upload_iters {
        let buf = fill_pattern(upload_size, i as u8);
        memfd.write_at(0, &buf).unwrap();

        let t0 = Instant::now();
        let _ = client
            .put_memfd(BlobClass::Data, &memfd, 0, upload_size as u64)
            .unwrap();
        cold_samples.push(t0.elapsed().as_nanos() as u64);

        let t1 = Instant::now();
        let _ = client
            .put_memfd(BlobClass::Data, &memfd, 0, upload_size as u64)
            .unwrap();
        dedup_samples.push(t1.elapsed().as_nanos() as u64);
    }

    let (c_mean, c_p50, _c_p95, c_p99) = summarize_ns(cold_samples);
    let (d_mean, d_p50, _d_p95, d_p99) = summarize_ns(dedup_samples);
    println!(
        "\n=== 3. PutMemfd PRIVATE-COPY UPLOAD VS FRESHNESS-F DEDUPE HIT (1 MiB, n={upload_iters}) ==="
    );
    println!(
        "  cold upload (pread+hash+put) | mean={c_mean:8.2} us | p50={c_p50:8.2} us | p99={c_p99:8.2} us"
    );
    println!(
        "  dedupe hit  (pread+hash+hit) | mean={d_mean:8.2} us | p50={d_p50:8.2} us | p99={d_p99:8.2} us"
    );
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1"]
fn bench_cold_vs_prefetched_latency_injected_s3() {
    let tmp = BenchTempDir::new("s3-prefetch");
    let srv = MockS3Server::start_with_bucket("bench-blobs", true).unwrap();
    // 2 ms simulated remote S3 RTT per request.
    srv.set_latency(Duration::from_millis(2));
    let s3_cfg = S3Config::new(srv.endpoint(), "us-east-1", "bench-blobs", "ak", "sk");
    let s3_store = Arc::new(S3Store::new(s3_cfg).unwrap());

    #[cfg(debug_assertions)]
    let ws_units: usize = 4;
    #[cfg(not(debug_assertions))]
    let ws_units: usize = 16;

    let unit_bytes = 256 * 1024;
    let data = fill_pattern(unit_bytes * ws_units, 0x88);
    let blob_id = seed_blob(s3_store.as_ref(), &data);

    let ws_list = WorkingSetList::new(
        (0..ws_units)
            .map(|u| PrefetchRange {
                blob_id,
                offset: (u * unit_bytes) as u64,
                len: 4096,
            })
            .collect(),
    );
    let (ws_id, _) = ws_list.store_to(s3_store.as_ref()).unwrap();

    // Run A: Cold sequential faults over latency-injected S3.
    let daemon_cold = PagerDaemon::new(
        PagerConfig::new(tmp.path().join("cache-cold")),
        Arc::clone(&s3_store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    let job = JobId::new(3, 1);
    daemon_cold
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon_cold.attach_session(job, s_ep).unwrap();
    let mut c_cold = PagerClient::connect_endpoint(job, c_ep).unwrap();

    let t_cold = Instant::now();
    for u in 0..ws_units {
        let _ = c_cold
            .resolve_blob(blob_id, (u * unit_bytes) as u64, 4096)
            .unwrap();
    }
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;

    // Run B: Cold cache -> WorkingSetList prefetch -> fault resolution.
    let daemon_warm = PagerDaemon::new(
        PagerConfig::new(tmp.path().join("cache-warm")),
        Arc::clone(&s3_store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    daemon_warm
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let (c_ep2, s_ep2) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon_warm.attach_session(job, s_ep2).unwrap();
    let mut c_warm = PagerClient::connect_endpoint(job, c_ep2).unwrap();

    let handle =
        apply_working_set_prefetch(Arc::clone(daemon_warm.cache()), s3_store.as_ref(), &ws_id)
            .unwrap();
    let report = handle.wait();
    assert_eq!(report.succeeded, ws_units);

    let t_warm = Instant::now();
    for u in 0..ws_units {
        let _ = c_warm
            .resolve_blob(blob_id, (u * unit_bytes) as u64, 4096)
            .unwrap();
    }
    let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;

    println!("\n=== 4. LATENCY-INJECTED S3 (2 ms RTT, {ws_units} x 256 KiB working set) ===");
    println!(
        "  cold sequential faults: {cold_ms:7.2} ms | after WorkingSetList prefetch: {warm_ms:7.2} ms ({:.1}x speedup)",
        cold_ms / warm_ms.max(0.001)
    );
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1"]
fn bench_concurrent_warm_resolve() {
    const UNIT: usize = 256 * 1024;
    const UNITS: usize = 4;
    #[cfg(debug_assertions)]
    let (ring_iters, direct_iters) = (50usize, 200usize);
    #[cfg(not(debug_assertions))]
    let (ring_iters, direct_iters) = (2_000usize, 20_000usize);

    let store = Arc::new(MemoryStore::new());
    let blobs: Vec<BlobId> = (0..32u8)
        .map(|i| seed_blob(store.as_ref(), &fill_pattern(UNIT * UNITS, 0x90 + i)))
        .collect();

    println!("\n=== 5. CONCURRENT WARM CACHE-HIT RESOLVE (distinct jobs, 256 KiB units) ===");
    println!(
        "  {:6} | {:8} | {:>4} | {:>12} | {:>10} | {:>10}",
        "path", "blobs", "jobs", "resolves/s", "p50 (us)", "p99 (us)"
    );
    for ring in [true, false] {
        for same in [true, false] {
            for jobs in [2usize, 8, 32] {
                let tmp = BenchTempDir::new("concurrent-warm");
                let mut cfg = PagerConfig::new(tmp.path().join("cache"));
                cfg.fetch_unit_bytes = UNIT;
                cfg.max_cache_bytes = (blobs.len() * UNIT * UNITS) as u64 * 2;
                let daemon =
                    PagerDaemon::new(cfg, Arc::clone(&store) as Arc<dyn PagerBlobStore>).unwrap();
                let iters = if ring { ring_iters } else { direct_iters };
                let barrier = Arc::new(Barrier::new(jobs + 1));
                let handles: Vec<_> = (0..jobs)
                    .map(|j| {
                        let job = JobId::new(5, j as u64 + 1);
                        daemon
                            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
                            .unwrap();
                        let blob = blobs[if same { 0 } else { j }];
                        let cache = Arc::clone(daemon.cache());
                        let mut client = ring.then(|| {
                            let (c_ep, s_ep) =
                                RingPair::create(default_pager_ring_config()).unwrap();
                            daemon.attach_session(job, s_ep).unwrap();
                            PagerClient::connect_endpoint(job, c_ep).unwrap()
                        });
                        let barrier = Arc::clone(&barrier);
                        thread::spawn(move || {
                            let mut resolve = |i: usize| {
                                let off = ((i % UNITS) * UNIT) as u64;
                                match client.as_mut() {
                                    Some(c) => drop(c.resolve_blob(blob, off, 4096).unwrap()),
                                    None => drop(cache.resolve(job, blob, off, 4096).unwrap()),
                                }
                            };
                            (0..UNITS).for_each(&mut resolve);
                            barrier.wait();
                            let mut samples = Vec::with_capacity(iters);
                            for i in 0..iters {
                                let t0 = Instant::now();
                                resolve(i);
                                samples.push(t0.elapsed().as_nanos() as u64);
                            }
                            samples
                        })
                    })
                    .collect();
                barrier.wait();
                let t0 = Instant::now();
                let samples: Vec<u64> = handles
                    .into_iter()
                    .flat_map(|h| h.join().unwrap())
                    .collect();
                let rate = samples.len() as f64 / t0.elapsed().as_secs_f64();
                let (_mean, p50, _p95, p99) = summarize_ns(samples);
                println!(
                    "  {:6} | {:8} | {jobs:4} | {rate:12.0} | {p50:10.2} | {p99:10.2}",
                    if ring { "ring" } else { "direct" },
                    if same { "one" } else { "one each" }
                );
            }
        }
    }
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-worker-pager --test bench bench_warm_resolve_spin_policy -- --ignored --nocapture --test-threads=1"]
fn bench_warm_resolve_spin_policy() {
    const UNIT_BYTES: usize = 256 * 1024;
    const NUM_UNITS: usize = 16;
    #[cfg(debug_assertions)]
    let (reps, warmup, samples) = (3usize, 10usize, 50usize);
    #[cfg(not(debug_assertions))]
    let (reps, warmup, samples) = (3usize, 100usize, 2_000usize);

    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };

    let total_blob_len = UNIT_BYTES * NUM_UNITS;
    let store = Arc::new(MemoryStore::new());
    let data = fill_pattern(total_blob_len, 0x5E);
    let blob_id = seed_blob(store.as_ref(), &data);

    let policies: &[(&str, SpinPolicy)] = &[
        ("iter=0", SpinPolicy::Iters(0)),
        ("iter=128", SpinPolicy::Iters(DEFAULT_SPIN_ITERS)),
        ("iter=4096", SpinPolicy::Iters(4096)),
        ("time=20us", SpinPolicy::Duration(Duration::from_micros(20))),
    ];

    println!(
        "\n=== 6. WARM CACHE-HIT PAGE RESOLVE VS CLIENT RING SPIN POLICY ({mode}, {reps} reps, n={samples}/policy) ==="
    );

    let mut all_p50: Vec<Vec<f64>> = vec![Vec::with_capacity(reps); policies.len()];
    let mut all_p95: Vec<Vec<f64>> = vec![Vec::with_capacity(reps); policies.len()];
    let mut all_p99: Vec<Vec<f64>> = vec![Vec::with_capacity(reps); policies.len()];
    let mut all_wake: Vec<Vec<f64>> = vec![Vec::with_capacity(reps); policies.len()];
    let mut all_srv_wake: Vec<Vec<f64>> = vec![Vec::with_capacity(reps); policies.len()];

    for rep in 0..reps {
        println!("\n--- Repetition {}/{reps} ---", rep + 1);
        println!(
            "  {:10} | {:>5} | {:>8} | {:>8} | {:>8} | {:>9} | {:>9}",
            "policy", "n", "p50_us", "p95_us", "p99_us", "wake_frac", "srv_wake"
        );

        for (p_idx, &(label, policy)) in policies.iter().enumerate() {
            let tmp = BenchTempDir::new("warm-spin");
            let mut cfg = PagerConfig::new(tmp.path().join("cache"));
            cfg.fetch_unit_bytes = UNIT_BYTES;
            cfg.verify_mode = VerifyMode::Eager;
            cfg.max_cache_bytes = (total_blob_len as u64) * 2;

            let daemon =
                PagerDaemon::new(cfg, Arc::clone(&store) as Arc<dyn PagerBlobStore>).unwrap();
            let job = JobId::new(6, (rep * policies.len() + p_idx) as u64 + 1);
            daemon
                .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
                .unwrap();

            let (mut c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
            c_ep.rx_mut().set_spin_policy(policy);
            c_ep.tx_mut().set_spin_policy(policy);
            let client_wakes = c_ep.rx().wake_counter();
            let server_wakes = s_ep.rx().wake_counter();

            daemon.attach_session(job, s_ep).unwrap();
            let mut client = PagerClient::connect_endpoint(job, c_ep).unwrap();

            // Pre-warm all fetch units in the daemon's host cache.
            for u in 0..NUM_UNITS {
                let off = (u * UNIT_BYTES) as u64;
                let _ = client.resolve_blob(blob_id, off, 4096).unwrap();
            }

            let total = warmup + samples;
            let mut latencies_ns = Vec::with_capacity(samples);
            let mut woke_rts = 0usize;
            let mut srv_woke_rts = 0usize;

            for i in 0..total {
                let off = ((i % NUM_UNITS) * UNIT_BYTES) as u64;
                let cw0 = client_wakes.load(Ordering::Relaxed);
                let sw0 = server_wakes.load(Ordering::Relaxed);
                let t0 = Instant::now();
                let resolved = client.resolve_blob(blob_id, off, 4096).unwrap();
                let dt = t0.elapsed().as_nanos() as u64;
                let cw1 = client_wakes.load(Ordering::Relaxed);
                let sw1 = server_wakes.load(Ordering::Relaxed);
                drop(resolved);
                if i >= warmup {
                    latencies_ns.push(dt);
                    if cw1 > cw0 {
                        woke_rts += 1;
                    }
                    if sw1 > sw0 {
                        srv_woke_rts += 1;
                    }
                }
            }

            let (_mean, p50_us, p95_us, p99_us) = summarize_ns(latencies_ns);
            let wake_frac = woke_rts as f64 / samples as f64;
            let srv_wake_frac = srv_woke_rts as f64 / samples as f64;
            println!(
                "  {label:10} | {samples:5} | {p50_us:8.2} | {p95_us:8.2} | {p99_us:8.2} | {wake_frac:9.4} | {srv_wake_frac:9.4}"
            );

            all_p50[p_idx].push(p50_us);
            all_p95[p_idx].push(p95_us);
            all_p99[p_idx].push(p99_us);
            all_wake[p_idx].push(wake_frac);
            all_srv_wake[p_idx].push(srv_wake_frac);

            client.close();
            daemon.shutdown();
        }
    }

    println!("\n--- 3-Repetition Summary (median [min..max]) ---");
    println!(
        "  {:10} | {:>23} | {:>23} | {:>23} | {:>23} | {:>23}",
        "policy",
        "p50_us med [min..max]",
        "p95_us med [min..max]",
        "p99_us med [min..max]",
        "wake med [min..max]",
        "srv_wake med [min..max]"
    );
    for (p_idx, &(label, _)) in policies.iter().enumerate() {
        let mut p50s = all_p50[p_idx].clone();
        let mut p95s = all_p95[p_idx].clone();
        let mut p99s = all_p99[p_idx].clone();
        let mut wakes = all_wake[p_idx].clone();
        let mut srv_wakes = all_srv_wake[p_idx].clone();
        p50s.sort_by(|a, b| a.total_cmp(b));
        p95s.sort_by(|a, b| a.total_cmp(b));
        p99s.sort_by(|a, b| a.total_cmp(b));
        wakes.sort_by(|a, b| a.total_cmp(b));
        srv_wakes.sort_by(|a, b| a.total_cmp(b));
        let mid = p50s.len() / 2;
        println!(
            "  {label:10} | {:6.2} [{:6.2}..{:6.2}] | {:6.2} [{:6.2}..{:6.2}] | {:6.2} [{:6.2}..{:6.2}] | {:.4} [{:.4}..{:.4}] | {:.4} [{:.4}..{:.4}]",
            p50s[mid],
            p50s[0],
            p50s[p50s.len() - 1],
            p95s[mid],
            p95s[0],
            p95s[p95s.len() - 1],
            p99s[mid],
            p99s[0],
            p99s[p99s.len() - 1],
            wakes[mid],
            wakes[0],
            wakes[wakes.len() - 1],
            srv_wakes[mid],
            srv_wakes[0],
            srv_wakes[srv_wakes.len() - 1],
        );
    }
}
