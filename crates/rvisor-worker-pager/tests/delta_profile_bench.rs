#![forbid(unsafe_code)]

//! Issue #100 integration tests and reproducible release benchmarks for:
//! 1. Delta write amplification (data vs index bytes, clustered vs scattered, false-dirt share)
//! 2. Restore of delta at depth 1, 10, and 100 vs full snapshot (cold & warm cache, local disk
//!    vs 2 ms RTT MockS3, with and without `BlobProfile` prefetch and contiguous `HotSetHintIndex`)
//! 3. `BlobProfile` cross-worker function cold-start value, tenant isolation, repack survival,
//!    and parent-to-child inheritance
//! 4. Copy-out cost of one large snapshot out of a family (with & without `BlobProfile` layout)
//!
//! Run benchmarks (3 back-to-back runs in one invocation):
//! ```sh
//! cargo test --release -p rvisor-worker-pager --test delta_profile_bench -- --ignored --nocapture --test-threads=1
//! ```

use std::fs;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_BLOB_CAP, DEFAULT_FETCH_UNIT, EXTENT_PAGE_SIZE,
    ExtentSource, ExtentTree, FamilyArenaStore, FamilyId, HttpRequest, HttpResponse, HttpTransport,
    IndexEnvelope, IndexKind, LocalDirStore, MockS3Server, PlainHttpTransport, S3Config, S3Store,
    SnapshotKind, SnapshotManifest, SnapshotMode, SnapshotParts,
};
use rvisor_protocol::JobId;
use rvisor_worker_pager::{
    BlobProfile, BlobProfileKey, BlobProfileRecorder, CacheConfig, HotSetHintIndex, PagerBlobStore,
    PagerCache, PlainBlobStore, PrefetchPool, ProfileTrigger, VerifyMode,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rv-i100-pager-{label}-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Counting + latency-injecting `HttpTransport` wrapping `PlainHttpTransport` for realistic
/// object-store RTT measurements without mocking away HTTP/SigV4/S3 framing.
struct DelayedCountingTransport {
    inner: PlainHttpTransport,
    rtt: Duration,
    requests: Arc<AtomicU64>,
}

impl HttpTransport for DelayedCountingTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if !self.rtt.is_zero() {
            thread::sleep(self.rtt);
        }
        self.inner.send(req)
    }
}

/// Counting `BlobStore` wrapper measuring exact upstream `get`/`get_range`/`head` counts on local
/// disk or S3 backends.
struct CountingPagerStore<S: BlobStore> {
    inner: PlainBlobStore<S>,
    reads: Arc<AtomicU64>,
}

impl<S: BlobStore> CountingPagerStore<S> {
    fn new(inner: S) -> (Self, Arc<AtomicU64>) {
        let reads = Arc::new(AtomicU64::new(0));
        (
            Self {
                inner: PlainBlobStore(inner),
                reads: Arc::clone(&reads),
            },
            reads,
        )
    }
}

impl<S: BlobStore> BlobStore for CountingPagerStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(
        &self,
        class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

impl<S: BlobStore> PagerBlobStore for CountingPagerStore<S> {}

fn fill_pseudo(buf: &mut [u8], seed: u64) {
    let mut s = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for (i, b) in buf.iter_mut().enumerate() {
        if i % 8 == 0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
        }
        *b = ((s >> ((i & 7) * 8)) & 0xff) as u8;
    }
}

fn median_f64(mut vals: Vec<f64>) -> (f64, f64, f64) {
    vals.sort_by(|a, b| a.total_cmp(b));
    let min = vals[0];
    let max = *vals.last().unwrap();
    let mid = vals[vals.len() / 2];
    (min, mid, max)
}

/// Fault a working set of logical `(guest_offset, len)` ranges through `PagerCache` against `tree`
/// and return `(elapsed_ms, upstream_reads, bytes_verified)`.
fn fault_working_set_via_cache(
    cache: &PagerCache,
    job_id: JobId,
    tree: &ExtentTree,
    working_set: &[(u64, u64)],
    reads_counter: &AtomicU64,
) -> (f64, u64, u64) {
    let r0 = reads_counter.load(Ordering::Relaxed);
    let t0 = Instant::now();
    let mut total_bytes = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    for &(off, len) in working_set {
        let runs = tree.resolve_range(off, len).unwrap();
        for run in runs {
            if let ExtentSource::Blob {
                blob_id,
                blob_offset,
            } = run.source
            {
                let mut done = 0u64;
                while done < run.len {
                    let b_off = u64::from(blob_offset) + done;
                    let want = (run.len - done).min(buf.len() as u64);
                    let res = cache.resolve(job_id, blob_id, b_off, want).unwrap();
                    res.file
                        .read_exact_at(&mut buf[..want as usize], b_off)
                        .unwrap();
                    done += want;
                    total_bytes += want;
                }
            }
        }
    }
    let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let r1 = reads_counter.load(Ordering::Relaxed);
    (dt_ms, r1 - r0, total_bytes)
}

#[test]
fn blob_profile_survives_repack_inherits_to_child_and_isolates_tenants() {
    let tmp = TempDir::new("profile-it");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());

    let total_size = 2 * 1024 * 1024usize;
    let mut mem = vec![0u8; total_size];
    fill_pseudo(&mut mem, 42);

    // Base full tree + 5 stacked deltas.
    let (mut delta_tree, _) =
        ExtentTree::write_full(store.as_ref(), &mem, 512 * 1024, &[]).unwrap();
    for step in 1u64..=5 {
        let off = (step * 128 * 1024) as usize;
        let mut patch = vec![0u8; 16 * 1024];
        fill_pseudo(&mut patch, 100 + step);
        mem[off..off + patch.len()].copy_from_slice(&patch);
        let (next, _) = delta_tree
            .write_delta(store.as_ref(), &[(off as u64, &patch)], None, 512 * 1024)
            .unwrap();
        delta_tree = next;
    }

    // Record a logical first-touch BlobProfile for Tenant 10, workload "fn:predict".
    let key = BlobProfileKey::new(delta_tree.root_blob(), "fn:predict", 10);
    let mut rec = BlobProfileRecorder::new(key.clone(), ProfileTrigger::FunctionBootToServed);
    rec.record_memory(0, 16 * 1024);
    rec.record_memory(256 * 1024, 16 * 1024);
    rec.record_memory(640 * 1024, 16 * 1024);
    rec.record_memory(256 * 1024, 16 * 1024); // duplicate ignored; order preserved
    let mut profile = rec.finish();
    assert_eq!(profile.ranges.len(), 3);
    assert_eq!(profile.entries_within_budget(32 * 1024).len(), 2);

    // Round-trip BlobProfile through BlobStore.
    let (prof_id, _) = profile.store_to(store.as_ref()).unwrap();
    let loaded = BlobProfile::load_from(store.as_ref(), &prof_id).unwrap();
    assert_eq!(loaded, profile);

    // Tenant isolation: refusing cross-tenant merge.
    let other_tenant_profile = BlobProfileRecorder::new(
        BlobProfileKey::new(delta_tree.root_blob(), "fn:predict", 99),
        ProfileTrigger::FunctionBootToServed,
    )
    .finish();
    assert!(profile.merge_refinement(&other_tenant_profile, 64).is_err());

    // Profile survives a full repack with profile-driven layout!
    let (repacked_tree, _) = ExtentTree::write_full(
        store.as_ref(),
        &mem,
        512 * 1024,
        &profile.memory_layout_order(),
    )
    .unwrap();
    let inherited = profile.inherit_for_child(repacked_tree.root_blob());
    let prefetch_ranges = inherited
        .resolve_memory_prefetch(&repacked_tree, None)
        .unwrap();
    assert!(!prefetch_ranges.is_empty());
    // Because profile-ordered repack packed all 3 hot ranges contiguously into ONE blob,
    // physical prefetch coalesces into a single blob!
    let unique_blobs: std::collections::HashSet<BlobId> =
        prefetch_ranges.iter().map(|p| p.blob_id).collect();
    assert_eq!(
        unique_blobs.len(),
        1,
        "profile-ordered full repack must pack all hot ranges contiguously"
    );

    // Build and materialize contiguous HotSetHintIndex on a second cold worker's PagerCache!
    let (hint_id, _hint) = HotSetHintIndex::build_and_store(
        store.as_ref(),
        store.as_ref(),
        delta_tree.root_blob(),
        &delta_tree,
        &profile,
        4 * 1024 * 1024,
    )
    .unwrap()
    .expect("non-empty hot set");
    let loaded_hint = HotSetHintIndex::load_from(store.as_ref(), &hint_id).unwrap();

    let worker2_cache = PagerCache::open(
        CacheConfig {
            cache_dir: tmp.path().join("worker2-cache"),
            max_cache_bytes: 32 * 1024 * 1024,
            max_job_bytes: rvisor_worker_pager::DEFAULT_MAX_JOB_BYTES,
            fetch_unit_bytes: DEFAULT_FETCH_UNIT,
            verify_mode: VerifyMode::Eager,
            boot_id_override: None,
            lazy_verify_failure_hook: None,
        },
        store.clone(),
    )
    .unwrap();
    let materialized = loaded_hint
        .materialize_from_cache(&worker2_cache, JobId::new(1, 2))
        .unwrap();
    for r in &profile.ranges {
        let got = materialized.get(&r.offset).expect("hot range materialized");
        assert_eq!(
            got.as_slice(),
            &mem[r.offset as usize..(r.offset + r.len) as usize]
        );
    }

    // Hardening checks: validate_for, merge_refinement ordering + workload mismatch, OOB skip,
    // overlapping range dedupe, and malformed RVBP/RVHS rejection.
    loaded_hint
        .validate_for(delta_tree.root_blob(), 10, mem.len() as u64)
        .unwrap();
    assert!(
        loaded_hint
            .validate_for(delta_tree.root_blob(), 99, mem.len() as u64)
            .is_err(),
        "validate_for must reject cross-tenant access"
    );
    assert!(
        loaded_hint
            .validate_for(repacked_tree.root_blob(), 10, mem.len() as u64)
            .is_err(),
        "validate_for must reject mismatched target_snapshot"
    );
    assert!(
        loaded_hint
            .validate_for(delta_tree.root_blob(), 10, 4096)
            .is_err(),
        "validate_for must reject mapping beyond memory_size"
    );

    // merge_refinement puts intersection ranges FIRST in newer's order, and rejects mismatched workload.
    let mut rec2 = BlobProfileRecorder::new(
        BlobProfileKey::new(delta_tree.root_blob(), "fn:predict", 10),
        ProfileTrigger::FunctionBootToServed,
    );
    rec2.record_memory(512 * 1024, 16 * 1024); // newly discovered
    rec2.record_memory(640 * 1024, 16 * 1024); // intersection with original profile!
    let newer = rec2.finish();
    let mut refined = profile.clone();
    refined.merge_refinement(&newer, 64).unwrap();
    assert_eq!(
        refined.ranges[0].offset,
        640 * 1024,
        "intersection range must come first in merge_refinement"
    );
    assert_eq!(refined.ranges[1].offset, 512 * 1024);

    let wrong_workload = BlobProfileRecorder::new(
        BlobProfileKey::new(delta_tree.root_blob(), "fn:other", 10),
        ProfileTrigger::FunctionBootToServed,
    )
    .finish();
    assert!(refined.merge_refinement(&wrong_workload, 64).is_err());

    // Overlapping profile ranges in HotSetHintIndex::build_and_store must not duplicate bytes.
    let mut ov_rec = BlobProfileRecorder::new(
        BlobProfileKey::new(delta_tree.root_blob(), "fn:overlap", 10),
        ProfileTrigger::FunctionBootToServed,
    );
    ov_rec.record_memory(0, 8192);
    ov_rec.record_memory(4096, 8192); // overlaps [4096..8192), only [8192..12288) should be appended!
    let ov_prof = ov_rec.finish();
    let (_, ov_hint) = HotSetHintIndex::build_and_store(
        store.as_ref(),
        store.as_ref(),
        delta_tree.root_blob(),
        &delta_tree,
        &ov_prof,
        64 * 1024,
    )
    .unwrap()
    .expect("non-empty hot set");
    assert_eq!(
        ov_hint.total_hint_bytes, 12288,
        "overlapping intervals must be deduplicated without duplicating bytes"
    );

    // Malformed HotSetHintIndex claiming huge total_hint_bytes must fail before allocating!
    let mut forged = loaded_hint.clone();
    forged.total_hint_bytes = u32::MAX;
    assert!(
        forged
            .materialize_from_cache(&worker2_cache, JobId::new(1, 3))
            .is_err(),
        "materialize_from_cache must fail on total_hint_bytes mismatch before allocating"
    );
}

#[test]
#[ignore = "bench: run via cargo test --release -p rvisor-worker-pager --test delta_profile_bench -- --ignored --nocapture --test-threads=1"]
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
                let tmp = TempDir::new("b1");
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

#[test]
#[ignore = "bench: run via cargo test --release -p rvisor-worker-pager --test delta_profile_bench -- --ignored --nocapture --test-threads=1"]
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

    let tmp = TempDir::new("b2");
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
                let warm_dir = TempDir::new("warm");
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
                            cache_dir: warm_dir.path().to_path_buf(),
                            max_cache_bytes: 64 * 1024 * 1024,
                            max_job_bytes: rvisor_worker_pager::DEFAULT_MAX_JOB_BYTES,
                            fetch_unit_bytes: DEFAULT_FETCH_UNIT,
                            verify_mode: VerifyMode::Eager,
                            boot_id_override: None,
                            lazy_verify_failure_hook: None,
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
                        let cdir = TempDir::new("cold");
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
                                    cache_dir: cdir.path().to_path_buf(),
                                    max_cache_bytes: 64 * 1024 * 1024,
                                    max_job_bytes: rvisor_worker_pager::DEFAULT_MAX_JOB_BYTES,
                                    fetch_unit_bytes: DEFAULT_FETCH_UNIT,
                                    verify_mode: VerifyMode::Eager,
                                    boot_id_override: None,
                                    lazy_verify_failure_hook: None,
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

#[test]
#[ignore = "bench: run via cargo test --release -p rvisor-worker-pager --test delta_profile_bench -- --ignored --nocapture --test-threads=1"]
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
            let w2_dir = TempDir::new("w2");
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
                        cache_dir: w2_dir.path().to_path_buf(),
                        max_cache_bytes: 64 * 1024 * 1024,
                        max_job_bytes: rvisor_worker_pager::DEFAULT_MAX_JOB_BYTES,
                        fetch_unit_bytes: DEFAULT_FETCH_UNIT,
                        verify_mode: VerifyMode::Eager,
                        boot_id_override: None,
                        lazy_verify_failure_hook: None,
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
        let build_arena_snapshot = |label: &str| -> (TempDir, FamilyArenaStore, FamilyId, BlobId) {
            let ctmp = TempDir::new(label);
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
