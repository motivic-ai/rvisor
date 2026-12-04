#![forbid(unsafe_code)]

//! Issue #100 reproducible release benchmarks for:
//! 1. Delta write amplification (data vs index bytes, clustered vs scattered, false-dirt share)
//! 2. Restore of delta at depth 1, 10, and 100 vs full snapshot (cold & warm cache, local disk
//!    vs 2 ms RTT MockS3, with and without `BlobProfile` prefetch and contiguous `HotSetHintIndex`)
//! 3. `BlobProfile` cross-worker function cold-start value, tenant isolation, repack survival,
//!    and parent-to-child inheritance
//! 4. Copy-out cost of one large snapshot out of a family (with & without `BlobProfile` layout)
//!
//! Run benchmarks (3 back-to-back runs in one invocation):
//! ```sh
//! cargo bench -p rvisor-worker-pager --bench delta_profile_bench
//! ```

#[allow(dead_code)]
#[path = "../tests/support/delta_profile.rs"]
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobId, BlobStore, DEFAULT_BLOB_CAP, EXTENT_PAGE_SIZE, ExtentTree, FamilyArenaStore, FamilyId,
    IndexEnvelope, IndexKind, LocalDirStore, MockS3Server, PlainHttpTransport, S3Config, S3Store,
    SnapshotKind, SnapshotManifest, SnapshotMode, SnapshotParts,
};
use rvisor_protocol::JobId;
use rvisor_worker_pager::{
    BlobProfile, BlobProfileKey, BlobProfileRecorder, CacheConfig, HotSetHintIndex, PagerBlobStore,
    PagerCache, PlainBlobStore, PrefetchPool, ProfileTrigger,
};

use support::*;

fn bench_1_delta_write_amp_and_false_dirt() {
    println!("\n=== ISSUE #100 BENCH 1: DELTA WRITE AMPLIFICATION & FALSE DIRT (3 RUNS) ===");
    println!(
        "{:<10} | {:<10} | {:>10} | {:>10} | {:>10} | {:>10} | {:>9} | {:>9} | {:>18}",
        "size_mib",
        "pattern",
        "dirty_kib",
        "false_%",
        "data_kib",
        "idx_kib",
        "tot_amp",
        "idx_share",
        "time_ms (min/med/max)"
    );

    let sizes_mib: &[usize] = if cfg!(debug_assertions) {
        &[4]
    } else {
        &[16, 64, 128]
    };
    let runs = if cfg!(debug_assertions) { 1 } else { 3 };

    for &size_mib in sizes_mib {
        let total_size = size_mib * 1024 * 1024;
        let mut base = vec![0u8; total_size];
        fill_pseudo(&mut base, 100 + size_mib as u64);

        for pattern in ["clustered", "scattered"] {
            let mut times = Vec::new();
            let mut last_stats = rvisor_blob::ExtentWriteStats::default();
            let dirty_pages = (size_mib * 16).min(1024); // ~4 MiB dirty on 64 MiB (~6.25%)
            let false_dirt_every = 5usize; // 20% rewritten with identical bytes

            for _ in 0..runs {
                let tmp = tempfile::tempdir().expect("create temp dir");
                let store = LocalDirStore::open(tmp.path().join("blobs")).unwrap();
                let (base_tree, _) =
                    ExtentTree::write_full(&store, &base, DEFAULT_BLOB_CAP, &[]).unwrap();

                let mut owned_writes: Vec<(u64, Vec<u8>)> = Vec::new();
                if pattern == "clustered" {
                    // Package install pattern: 4 contiguous runs across the address space,
                    // with 20% of pages untouched/identical (false dirt).
                    let run_pages = (dirty_pages / 4).max(1);
                    for r in 0..4usize {
                        let base_page = (r * (total_size / EXTENT_PAGE_SIZE as usize) / 4)
                            .min(total_size / EXTENT_PAGE_SIZE as usize - run_pages);
                        for p in 0..run_pages {
                            let off = (base_page + p) * EXTENT_PAGE_SIZE as usize;
                            let mut page = base[off..off + EXTENT_PAGE_SIZE as usize].to_vec();
                            if p % false_dirt_every != 0 {
                                fill_pseudo(&mut page, (r * 10_000 + p) as u64);
                            }
                            owned_writes.push((off as u64, page));
                        }
                    }
                } else {
                    // Scattered heap dirtying: pseudo-random isolated 4 KiB pages across full space.
                    let total_pages = total_size / EXTENT_PAGE_SIZE as usize;
                    for p in 0..dirty_pages {
                        let page_idx = (p.wrapping_mul(2654435761) >> 16) % total_pages;
                        let off = page_idx * EXTENT_PAGE_SIZE as usize;
                        let mut page = base[off..off + EXTENT_PAGE_SIZE as usize].to_vec();
                        if p % false_dirt_every != 0 {
                            fill_pseudo(&mut page, (77_000 + p) as u64);
                        }
                        owned_writes.push((off as u64, page));
                    }
                }

                let refs: Vec<(u64, &[u8])> = owned_writes
                    .iter()
                    .map(|(o, b)| (*o, b.as_slice()))
                    .collect();
                let t0 = Instant::now();
                let (_delta_tree, stats) = base_tree
                    .write_delta(&store, &refs, Some(&base), DEFAULT_BLOB_CAP)
                    .unwrap();
                times.push(t0.elapsed().as_secs_f64() * 1000.0);
                last_stats = stats;
            }

            let (min_ms, med_ms, max_ms) = median_f64(times);
            let true_changed = last_stats
                .dirty_bytes_submitted
                .saturating_sub(last_stats.false_dirt_skipped_bytes)
                .max(1);
            let false_pct = 100.0 * last_stats.false_dirt_skipped_bytes as f64
                / last_stats.dirty_bytes_submitted.max(1) as f64;
            let tot_amp = last_stats.total_bytes_written() as f64 / true_changed as f64;
            let idx_share = 100.0 * last_stats.index_bytes_written as f64
                / last_stats.total_bytes_written().max(1) as f64;
            println!(
                "{:<10} | {:<10} | {:>10.1} | {:>9.1}% | {:>10.1} | {:>10.1} | {:>8.3}x | {:>8.2}% | {:>5.2}/{:>5.2}/{:>5.2}",
                size_mib,
                pattern,
                last_stats.dirty_bytes_submitted as f64 / 1024.0,
                false_pct,
                last_stats.data_bytes_written as f64 / 1024.0,
                last_stats.index_bytes_written as f64 / 1024.0,
                tot_amp,
                idx_share,
                min_ms,
                med_ms,
                max_ms
            );
        }
    }
}

fn bench_2_restore_depth_1_10_100_vs_full_and_blob_profile() {
    println!(
        "\n=== ISSUE #100 BENCH 2: RESTORE AT DEPTH 1, 10, 100 VS FULL + BLOB PROFILE (3 RUNS) ==="
    );
    let runs = if cfg!(debug_assertions) { 1 } else { 3 };
    let total_size = if cfg!(debug_assertions) {
        2 * 1024 * 1024usize
    } else {
        16 * 1024 * 1024usize
    };
    let ws_pages = if cfg!(debug_assertions) {
        16usize
    } else {
        64usize
    }; // 256 KiB working set across distinct pages/deltas

    let tmp = tempfile::tempdir().expect("create temp dir");
    let local_store = LocalDirStore::open(tmp.path().join("local-blobs")).unwrap();
    let mock_s3 = MockS3Server::start_with_bucket("bench", false).unwrap();
    let s3_reqs = Arc::new(AtomicU64::new(0));
    let s3_transport = Arc::new(DelayedCountingTransport {
        inner: PlainHttpTransport::new(Duration::from_secs(10), Duration::from_secs(30)),
        rtt: if cfg!(debug_assertions) {
            Duration::from_millis(0)
        } else {
            Duration::from_millis(2)
        },
        requests: Arc::clone(&s3_reqs),
    });
    let s3_store = S3Store::with_transport(
        S3Config::new(
            mock_s3.endpoint(),
            "us-east-1",
            "bench",
            "AKIAEXAMPLE",
            "SECRETEXAMPLE",
        ),
        s3_transport,
    )
    .unwrap();

    // Build synthetic base + stacked deltas up to depth 100 in BOTH local_store and s3_store
    // (each depth dirties 1 working-set page so depth 100 scatters the working set across up to
    // 64 distinct delta blobs!).
    let mut truth = vec![0u8; total_size];
    fill_pseudo(&mut truth, 555);
    let working_set: Vec<(u64, u64)> = (0..ws_pages)
        .map(|i| ((i * 64 * 1024) as u64 % (total_size as u64 - 4096), 4096u64))
        .collect();

    let (mut tree_local, _) =
        ExtentTree::write_full(&local_store, &truth, DEFAULT_BLOB_CAP, &[]).unwrap();
    let mut depth_trees_local: Vec<(usize, ExtentTree, Vec<u8>)> = Vec::new();
    let depths: &[usize] = if cfg!(debug_assertions) {
        &[1, 10]
    } else {
        &[1, 10, 100]
    };

    for step in 1usize..=*depths.last().unwrap() {
        let ws_idx = (step - 1) % ws_pages;
        let off = working_set[ws_idx].0 as usize;
        let mut page = vec![0u8; 4096];
        fill_pseudo(&mut page, 10_000 + step as u64);
        truth[off..off + 4096].copy_from_slice(&page);
        let (next, _) = tree_local
            .write_delta(&local_store, &[(off as u64, &page)], None, DEFAULT_BLOB_CAP)
            .unwrap();
        tree_local = next;
        if depths.contains(&step) {
            depth_trees_local.push((step, tree_local.clone(), truth.clone()));
        }
    }

    // Build profile for the working set.
    let mut rec = BlobProfileRecorder::new(
        BlobProfileKey::new(tree_local.root_blob(), "fn:handler", 1),
        ProfileTrigger::SnapshotRestoreToQuiet,
    );
    for &(off, len) in &working_set {
        rec.record_memory(off, len);
    }
    let profile = rec.finish();

    // Build Full snapshot of depth-100 state (both default fixed-cut and profile-ordered layout).
    let final_truth = &depth_trees_local.last().unwrap().2;
    let (full_default_tree, _) =
        ExtentTree::write_full(&local_store, final_truth, DEFAULT_BLOB_CAP, &[]).unwrap();
    let (full_profile_tree, _) = ExtentTree::write_full(
        &local_store,
        final_truth,
        DEFAULT_BLOB_CAP,
        &profile.memory_layout_order(),
    )
    .unwrap();

    // Build HotSetHintIndex for depth-100 delta snapshot!
    let (depth100_hint_id, depth100_hint) = HotSetHintIndex::build_and_store(
        &local_store,
        &local_store,
        tree_local.root_blob(),
        &tree_local,
        &profile,
        4 * 1024 * 1024,
    )
    .unwrap()
    .expect("non-empty hot set");
    let _ = depth100_hint_id;

    // Mirror all blobs into MockS3 (with RTT temporarily zero? No, only ~120 blobs so mirror directly!).
    for (id, _) in local_store.list(None).unwrap() {
        let raw = local_store.get(&id).unwrap();
        s3_store.put(&id, &raw).unwrap();
    }

    println!(
        "{:<10} | {:<28} | {:<6} | {:>18} | {:>8} | {:>9}",
        "backend", "variant", "cache", "time_ms (min/med/max)", "reqs", "ws_kib"
    );

    let cases: Vec<(&str, &ExtentTree, bool, bool)> = vec![
        ("full (default)", &full_default_tree, false, false),
        ("full (profile-layout)", &full_profile_tree, false, false),
        (
            "delta depth=1 (demand)",
            &depth_trees_local[0].1,
            false,
            false,
        ),
        (
            "delta depth=10 (demand)",
            &depth_trees_local[1].1,
            false,
            false,
        ),
        (
            "delta depth=max (demand)",
            &depth_trees_local.last().unwrap().1,
            false,
            false,
        ),
        (
            "delta depth=max (+prefetch)",
            &depth_trees_local.last().unwrap().1,
            true,
            false,
        ),
        (
            "delta depth=max (+HotSetHint)",
            &depth_trees_local.last().unwrap().1,
            false,
            true,
        ),
    ];

    for (backend_name, is_s3) in [("local", false), ("s3-2ms", true)] {
        for &(label, tree, use_prefetch, use_hot_hint) in &cases {
            for cache_mode in ["cold", "warm"] {
                let mut times = Vec::new();
                let mut last_reqs = 0u64;
                let mut last_bytes = 0u64;

                // For warm cache, pre-populate one shared PagerCache once outside the timed loop.
                let warm_dir = tempfile::tempdir().expect("create temp dir");
                let (warm_store, warm_reads): (Arc<dyn PagerBlobStore>, Arc<AtomicU64>) = if is_s3 {
                    let s3 = S3Store::with_transport(
                        S3Config::new(
                            mock_s3.endpoint(),
                            "us-east-1",
                            "bench",
                            "AKIAEXAMPLE",
                            "SECRETEXAMPLE",
                        ),
                        Arc::new(DelayedCountingTransport {
                            inner: PlainHttpTransport::new(
                                Duration::from_secs(10),
                                Duration::from_secs(30),
                            ),
                            rtt: if cfg!(debug_assertions) {
                                Duration::from_millis(0)
                            } else {
                                Duration::from_millis(2)
                            },
                            requests: Arc::clone(&s3_reqs),
                        }),
                    )
                    .unwrap();
                    let (cs, r) = CountingPagerStore::new(s3);
                    (Arc::new(cs), r)
                } else {
                    let ld = LocalDirStore::open(tmp.path().join("local-blobs")).unwrap();
                    let (cs, r) = CountingPagerStore::new(ld);
                    (Arc::new(cs), r)
                };
                let warm_cache = Arc::new(
                    PagerCache::open(
                        CacheConfig {
                            max_cache_bytes: 64 * 1024 * 1024,
                            ..CacheConfig::new(warm_dir.path())
                        },
                        warm_store,
                    )
                    .unwrap(),
                );
                if cache_mode == "warm" {
                    if use_hot_hint {
                        let _ = depth100_hint
                            .materialize_from_cache(&warm_cache, JobId::new(1, 1))
                            .unwrap();
                    } else {
                        let _ = fault_working_set_via_cache(
                            &warm_cache,
                            JobId::new(1, 1),
                            tree,
                            &working_set,
                            &warm_reads,
                        );
                    }
                }

                for run_idx in 0..runs {
                    let (cache, reads, _cold_dir_guard): (
                        Arc<PagerCache>,
                        Arc<AtomicU64>,
                        Option<TempDir>,
                    ) = if cache_mode == "warm" {
                        (Arc::clone(&warm_cache), Arc::clone(&warm_reads), None)
                    } else {
                        let cdir = tempfile::tempdir().expect("create temp dir");
                        let (store_arc, rc): (Arc<dyn PagerBlobStore>, Arc<AtomicU64>) = if is_s3 {
                            let s3 = S3Store::with_transport(
                                S3Config::new(
                                    mock_s3.endpoint(),
                                    "us-east-1",
                                    "bench",
                                    "AKIAEXAMPLE",
                                    "SECRETEXAMPLE",
                                ),
                                Arc::new(DelayedCountingTransport {
                                    inner: PlainHttpTransport::new(
                                        Duration::from_secs(10),
                                        Duration::from_secs(30),
                                    ),
                                    rtt: if cfg!(debug_assertions) {
                                        Duration::from_millis(0)
                                    } else {
                                        Duration::from_millis(2)
                                    },
                                    requests: Arc::clone(&s3_reqs),
                                }),
                            )
                            .unwrap();
                            let (cs, r) = CountingPagerStore::new(s3);
                            (Arc::new(cs), r)
                        } else {
                            let ld = LocalDirStore::open(tmp.path().join("local-blobs")).unwrap();
                            let (cs, r) = CountingPagerStore::new(ld);
                            (Arc::new(cs), r)
                        };
                        let c = Arc::new(
                            PagerCache::open(
                                CacheConfig {
                                    max_cache_bytes: 64 * 1024 * 1024,
                                    ..CacheConfig::new(cdir.path())
                                },
                                store_arc,
                            )
                            .unwrap(),
                        );
                        (c, rc, Some(cdir))
                    };

                    let jid = JobId::new(1, 100 + run_idx as u64);
                    if use_hot_hint {
                        let r0 = reads.load(Ordering::Relaxed);
                        let t0 = Instant::now();
                        let mat = depth100_hint.materialize_from_cache(&cache, jid).unwrap();
                        let dt = t0.elapsed().as_secs_f64() * 1000.0;
                        let r1 = reads.load(Ordering::Relaxed);
                        times.push(dt);
                        last_reqs = r1 - r0;
                        last_bytes = mat.values().map(|v| v.len() as u64).sum();
                    } else if use_prefetch {
                        // Pre-spawn pool outside timing so warm-cache runs reflect prefetch+fault
                        // cost rather than OS thread spawn/teardown overhead.
                        let pool = PrefetchPool::spawn(Arc::clone(&cache), 8).unwrap();
                        let r0 = reads.load(Ordering::Relaxed);
                        let t0 = Instant::now();
                        let pf = profile.resolve_memory_prefetch(tree, None).unwrap();
                        pool.enqueue(pf);
                        pool.wait_idle();
                        let (_, _, bytes) =
                            fault_working_set_via_cache(&cache, jid, tree, &working_set, &reads);
                        let dt = t0.elapsed().as_secs_f64() * 1000.0;
                        let r1 = reads.load(Ordering::Relaxed);
                        pool.shutdown();
                        times.push(dt);
                        last_reqs = r1 - r0;
                        last_bytes = bytes;
                    } else {
                        let (dt, reqs, bytes) =
                            fault_working_set_via_cache(&cache, jid, tree, &working_set, &reads);
                        times.push(dt);
                        last_reqs = reqs;
                        last_bytes = bytes;
                    }
                }

                let (min_ms, med_ms, max_ms) = median_f64(times);
                println!(
                    "{:<10} | {:<28} | {:<6} | {:>5.2}/{:>5.2}/{:>5.2} | {:>8} | {:>9.1}",
                    backend_name,
                    label,
                    cache_mode,
                    min_ms,
                    med_ms,
                    max_ms,
                    last_reqs,
                    last_bytes as f64 / 1024.0
                );
            }
        }
    }
}

fn bench_3_and_4_cross_worker_function_profile_and_copy_out() {
    println!(
        "\n=== ISSUE #100 BENCH 3: CROSS-WORKER FUNCTION COLD START WITH BLOB PROFILE (3 RUNS, S3 2ms RTT) ==="
    );
    let runs = if cfg!(debug_assertions) { 1 } else { 3 };
    let total_size = if cfg!(debug_assertions) {
        2 * 1024 * 1024usize
    } else {
        16 * 1024 * 1024usize
    };
    let ws_count = if cfg!(debug_assertions) {
        8usize
    } else {
        32usize
    };

    let mock_s3 = MockS3Server::start_with_bucket("fn", false).unwrap();
    let s3_setup = S3Store::with_transport(
        S3Config::new(
            mock_s3.endpoint(),
            "us-east-1",
            "fn",
            "AKIAEXAMPLE",
            "SECRETEXAMPLE",
        ),
        Arc::new(PlainHttpTransport::new(
            Duration::from_secs(10),
            Duration::from_secs(30),
        )),
    )
    .unwrap();

    // Base function image spanning multiple blobs (blob_cap = 512 KiB so working set touches
    // 32 distinct blobs/units across the image, modeling a Python/ML function container!).
    let mut img = vec![0u8; total_size];
    fill_pseudo(&mut img, 9001);
    let (img_tree, _) = ExtentTree::write_full(&s3_setup, &img, 512 * 1024, &[]).unwrap();
    let working_set: Vec<(u64, u64)> = (0..ws_count)
        .map(|i| {
            (
                (i * 512 * 1024) as u64 % (total_size as u64 - 64 * 1024),
                64 * 1024,
            )
        })
        .collect();

    // Worker 1 executes instance #1, records BlobProfile (FunctionBootToServed) + HotSetHintIndex,
    // and stores both in shared S3 beside the immutable image.
    let mut rec = BlobProfileRecorder::new(
        BlobProfileKey::new(img_tree.root_blob(), "fn:embed-v1", 42),
        ProfileTrigger::FunctionBootToServed,
    );
    for &(off, len) in &working_set {
        rec.record_memory(off, len);
    }
    let profile = rec.finish();
    let (profile_id, _) = profile.store_to(&s3_setup).unwrap();
    let (hint_id, _) = HotSetHintIndex::build_and_store(
        &s3_setup,
        &PlainBlobStore(
            S3Store::with_transport(
                S3Config::new(
                    mock_s3.endpoint(),
                    "us-east-1",
                    "fn",
                    "AKIAEXAMPLE",
                    "SECRETEXAMPLE",
                ),
                Arc::new(PlainHttpTransport::new(
                    Duration::from_secs(10),
                    Duration::from_secs(30),
                )),
            )
            .unwrap(),
        ),
        img_tree.root_blob(),
        &img_tree,
        &profile,
        8 * 1024 * 1024,
    )
    .unwrap()
    .expect("non-empty hot set");

    // Worker 2 (brand-new cold host!) launches instance #2 under three modes, fetching BOTH
    // metadata (BlobProfile / HotSetHintIndex) AND data through Worker 2's 2ms RTT counted S3 client:
    // (a) No profile (serial demand faults on cold Worker 2)
    // (b) Worker 1's BlobProfile (8-worker parallel prefetch on cold Worker 2)
    // (c) Worker 1's HotSetHintIndex (single contiguous hot-set blob on cold Worker 2)
    for mode in [
        "no-profile (demand)",
        "BlobProfile (8x prefetch)",
        "BlobProfile + HotSetHint",
    ] {
        let mut times = Vec::new();
        let mut last_reqs = 0u64;
        for _ in 0..runs {
            let w2_dir = tempfile::tempdir().expect("create temp dir");
            let s3_w2 = S3Store::with_transport(
                S3Config::new(
                    mock_s3.endpoint(),
                    "us-east-1",
                    "fn",
                    "AKIAEXAMPLE",
                    "SECRETEXAMPLE",
                ),
                Arc::new(DelayedCountingTransport {
                    inner: PlainHttpTransport::new(
                        Duration::from_secs(10),
                        Duration::from_secs(30),
                    ),
                    rtt: if cfg!(debug_assertions) {
                        Duration::from_millis(0)
                    } else {
                        Duration::from_millis(2)
                    },
                    requests: Arc::new(AtomicU64::new(0)),
                }),
            )
            .unwrap();
            let (counting, reads) = CountingPagerStore::new(s3_w2);
            let counting_arc = Arc::new(counting);
            let cache = Arc::new(
                PagerCache::open(
                    CacheConfig {
                        max_cache_bytes: 64 * 1024 * 1024,
                        ..CacheConfig::new(w2_dir.path())
                    },
                    Arc::clone(&counting_arc) as Arc<dyn PagerBlobStore>,
                )
                .unwrap(),
            );
            let pool = if mode == "BlobProfile (8x prefetch)" {
                Some(PrefetchPool::spawn(Arc::clone(&cache), 8).unwrap())
            } else {
                None
            };

            let r0 = reads.load(Ordering::Relaxed);
            let t0 = Instant::now();
            match mode {
                "no-profile (demand)" => {
                    let _ = fault_working_set_via_cache(
                        &cache,
                        JobId::new(1, 200),
                        &img_tree,
                        &working_set,
                        &reads,
                    );
                }
                "BlobProfile (8x prefetch)" => {
                    let loaded_prof =
                        BlobProfile::load_from(counting_arc.as_ref(), &profile_id).unwrap();
                    let pf = loaded_prof
                        .resolve_memory_prefetch(&img_tree, None)
                        .unwrap();
                    let p = pool.as_ref().unwrap();
                    p.enqueue(pf);
                    p.wait_idle();
                    let _ = fault_working_set_via_cache(
                        &cache,
                        JobId::new(1, 201),
                        &img_tree,
                        &working_set,
                        &reads,
                    );
                }
                _ => {
                    let loaded_hint =
                        HotSetHintIndex::load_from(counting_arc.as_ref(), &hint_id).unwrap();
                    loaded_hint
                        .validate_for(img_tree.root_blob(), 42, img_tree.total_size())
                        .unwrap();
                    let _ = loaded_hint
                        .materialize_from_cache(&cache, JobId::new(1, 202))
                        .unwrap();
                }
            }
            times.push(t0.elapsed().as_secs_f64() * 1000.0);
            last_reqs = reads.load(Ordering::Relaxed) - r0;
            if let Some(p) = pool {
                p.shutdown();
            }
        }
        let (min_ms, med_ms, max_ms) = median_f64(times);
        println!(
            "  {:<28} | {:>5.2}/{:>5.2}/{:>5.2} ms | {:>4} reads | ws={:.1} MiB",
            mode,
            min_ms,
            med_ms,
            max_ms,
            last_reqs,
            (ws_count * 64) as f64 / 1024.0
        );
    }

    println!("\n=== ISSUE #100 BENCH 4: COPY-OUT ONE LARGE SNAPSHOT OUT OF A FAMILY (3 RUNS) ===");
    let copy_sizes: &[usize] = if cfg!(debug_assertions) {
        &[4]
    } else {
        &[16, 64]
    };
    let hot: Vec<(u64, u64)> = (0..32).map(|i| (i * 256 * 1024, 64 * 1024)).collect();
    for &sz_mib in copy_sizes {
        let mut times_plain = Vec::new();
        let mut times_prof = Vec::new();
        let mut out_blobs = 0usize;
        let mut out_bytes = 0u64;

        // Isolate `plain` and `profile-layout` into separate fresh arenas per run so neither
        // warms the other's shared store or host dentry cache.
        let build_arena_snapshot = |_label: &str| -> (TempDir, FamilyArenaStore, FamilyId, BlobId) {
            let ctmp = tempfile::tempdir().expect("create temp dir");
            let arena = FamilyArenaStore::open(ctmp.path().join("arena")).unwrap();
            let fid = FamilyId::new(11);
            let overlay = arena.overlay_store(fid).unwrap();
            let shared = arena.shared_store();

            let mut mem = vec![0u8; sz_mib * 1024 * 1024];
            fill_pseudo(&mut mem, 444 + sz_mib as u64);
            let (mut tree, _) =
                ExtentTree::write_full(shared.as_ref(), &mem, DEFAULT_BLOB_CAP, &[]).unwrap();
            for s in 1u64..=20 {
                let off = (s * 128 * 1024) as usize % (mem.len() - 64 * 1024);
                let mut patch = vec![0u8; 64 * 1024];
                fill_pseudo(&mut patch, 5000 + s);
                mem[off..off + patch.len()].copy_from_slice(&patch);
                let (next, _) = tree
                    .write_delta(
                        overlay.as_ref(),
                        &[(off as u64, &patch)],
                        None,
                        DEFAULT_BLOB_CAP,
                    )
                    .unwrap();
                tree = next;
            }
            let (fs_root, _) = shared
                .put_index(&IndexEnvelope::new(
                    IndexKind::ImageIndex,
                    vec![],
                    b"fs".to_vec(),
                ))
                .unwrap();
            let m = SnapshotManifest {
                parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
                mode: SnapshotMode::Delta,
                kind: SnapshotKind::Durable,
                family_id: Some(fid),
                parent_snapshot: None,
                base_image: Some(fs_root),
                fs_root,
                memory_tree_root: Some(tree.root_blob()),
                memory_size: mem.len() as u64,
                gpu_tree_root: None,
                gpu_size: 0,
                schema_epoch: 1,
                arch: 1,
                created_unix_ms: 1000,
            };
            let (mid, _) = m.store_to(overlay.as_ref()).unwrap();
            (ctmp, arena, fid, mid)
        };

        for _ in 0..runs {
            {
                let (_ctmp, arena, fid, mid) = build_arena_snapshot("copyout-plain");
                let t0 = Instant::now();
                let st1 = arena
                    .copy_out_to_full(fid, &mid, DEFAULT_BLOB_CAP, &[])
                    .unwrap();
                times_plain.push(t0.elapsed().as_secs_f64() * 1000.0);
                out_blobs = st1.write_stats.data_blobs_written;
                out_bytes = st1.write_stats.total_bytes_written();
            }
            {
                let (_ctmp, arena, fid, mid) = build_arena_snapshot("copyout-prof");
                let t1 = Instant::now();
                let _ = arena
                    .copy_out_to_full(fid, &mid, DEFAULT_BLOB_CAP, &hot)
                    .unwrap();
                times_prof.push(t1.elapsed().as_secs_f64() * 1000.0);
            }
        }
        let (pmin, pmed, pmax) = median_f64(times_plain);
        let (hmin, hmed, hmax) = median_f64(times_prof);
        println!(
            "  {} MiB snapshot (20 deltas): plain={:.2}/{:.2}/{:.2} ms ({:.1} MiB/s) | profile-layout={:.2}/{:.2}/{:.2} ms | blobs={} bytes={:.2} MiB",
            sz_mib,
            pmin,
            pmed,
            pmax,
            sz_mib as f64 / (pmed / 1000.0),
            hmin,
            hmed,
            hmax,
            out_blobs,
            out_bytes as f64 / (1024.0 * 1024.0)
        );
    }
}

fn main() {
    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    let benchmarks: &[(&str, fn())] = &[
        (
            "bench_1_delta_write_amp_and_false_dirt",
            bench_1_delta_write_amp_and_false_dirt,
        ),
        (
            "bench_2_restore_depth_1_10_100_vs_full_and_blob_profile",
            bench_2_restore_depth_1_10_100_vs_full_and_blob_profile,
        ),
        (
            "bench_3_and_4_cross_worker_function_profile_and_copy_out",
            bench_3_and_4_cross_worker_function_profile_and_copy_out,
        ),
    ];
    let mut ran = 0usize;
    for &(name, func) in benchmarks {
        if filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str())) {
            println!("=== running {name} ===");
            func();
            ran += 1;
        }
    }
    assert!(
        ran > 0,
        "no benchmarks matched filter(s): {filters:?}; available: {:?}",
        benchmarks.iter().map(|(n, _)| *n).collect::<Vec<_>>()
    );
}
