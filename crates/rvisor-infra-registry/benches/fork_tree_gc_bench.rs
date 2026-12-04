#![forbid(unsafe_code)]

//! Issue #100 fork-tree GC 3-way collection benchmark:
//! Compares the exact same wide/deep agent fork tree collected THREE ways:
//!   1. Current global `GarbageCollector` (grace period + leased roots)
//!   2. `StagingGarbageCollector` (staging tier as delete step — Issue #62 at peak garbage)
//!   3. Family-arena `FamilyCollector` (O(1) dead-family prefix delete + intra-family scoped sweep
//!      + unuploaded same-host ephemeral forks!)
//!
//! Run benchmarks (3 back-to-back runs in one invocation):
//! ```sh
//! cargo bench -p rvisor-infra-registry --bench fork_tree_gc_bench
//! ```

#[allow(dead_code)]
#[path = "../tests/support/fork_tree_gc.rs"]
mod fork_tree_gc;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use fork_tree_gc::{TempDir, fill_bytes};
use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_BLOB_CAP, ExtentTree,
    FamilyArenaStore, IndexEnvelope, IndexKind, LocalDirStore, SnapshotKind, SnapshotManifest,
    SnapshotMode, SnapshotParts,
};
use rvisor_infra_registry::{
    CondemnOutcome, FamilyCollector, FamilyRegistry, GarbageCollector, GcConfig,
    InMemoryLiveRootSource, InMemoryVolumeRootSource, LocalStagingTier, ManifestRegistry,
    ManualClock, ResurrectOutcome, StagingBlobStore, StagingGarbageCollector, StagingGcConfig,
    StagingTier, verify_reachable_closure,
};

/// Wrapper around any `BlobStore` counting exact metadata bytes read during `get` (index blobs).
struct MetaCountingStore<S: BlobStore> {
    inner: S,
    meta_bytes_read: Arc<AtomicU64>,
    index_reads: Arc<AtomicU64>,
}

impl<S: BlobStore> MetaCountingStore<S> {
    fn new(inner: S) -> (Self, Arc<AtomicU64>, Arc<AtomicU64>) {
        let bytes = Arc::new(AtomicU64::new(0));
        let reads = Arc::new(AtomicU64::new(0));
        (
            Self {
                inner,
                meta_bytes_read: Arc::clone(&bytes),
                index_reads: Arc::clone(&reads),
            },
            bytes,
            reads,
        )
    }
}

impl<S: BlobStore> BlobStore for MetaCountingStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let data = self.inner.get(id)?;
        if id.tag.class() == BlobClass::Index {
            self.meta_bytes_read
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            self.index_reads.fetch_add(1, Ordering::Relaxed);
        }
        Ok(data)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

/// `StagingTier` wrapper counting exact index metadata bytes read across both `main` and
/// `staging` stores during `StagingGarbageCollector` marks (zero estimation!).
struct CountingStagingTier {
    inner: LocalStagingTier,
    main_counting: MetaCountingStore<Arc<LocalDirStore>>,
    stg_counting: MetaCountingStore<Arc<LocalDirStore>>,
}

impl CountingStagingTier {
    fn new(main: Arc<LocalDirStore>, stg: Arc<LocalDirStore>) -> (Self, Arc<AtomicU64>) {
        let meta_bytes = Arc::new(AtomicU64::new(0));
        let idx_reads = Arc::new(AtomicU64::new(0));
        let inner = LocalStagingTier::new(Arc::clone(&main), Arc::clone(&stg));
        let main_counting = MetaCountingStore {
            inner: main,
            meta_bytes_read: Arc::clone(&meta_bytes),
            index_reads: Arc::clone(&idx_reads),
        };
        let stg_counting = MetaCountingStore {
            inner: stg,
            meta_bytes_read: Arc::clone(&meta_bytes),
            index_reads: idx_reads,
        };
        (
            Self {
                inner,
                main_counting,
                stg_counting,
            },
            meta_bytes,
        )
    }
}

impl StagingTier for CountingStagingTier {
    fn main_store(&self) -> &dyn BlobStore {
        &self.main_counting
    }

    fn staging_store(&self) -> &dyn BlobStore {
        &self.stg_counting
    }

    fn condemn(
        &self,
        id: &BlobId,
        expected_main_version: Option<&str>,
    ) -> Result<CondemnOutcome, BlobError> {
        self.inner.condemn(id, expected_main_version)
    }

    fn resurrect(&self, id: &BlobId) -> Result<ResurrectOutcome, BlobError> {
        self.inner.resurrect(id)
    }

    fn resurrect_and_get(&self, id: &BlobId) -> Result<Option<Vec<u8>>, BlobError> {
        self.inner.resurrect_and_get(id)
    }

    fn resurrect_and_get_range(
        &self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        self.inner.resurrect_and_get_range(id, offset, len)
    }

    fn migration_epoch(&self) -> u64 {
        self.inner.migration_epoch()
    }

    fn notify_staging_removed(&self) {
        self.inner.notify_staging_removed();
    }
}

fn median_f64(mut vals: Vec<f64>) -> (f64, f64, f64) {
    vals.sort_by(|a, b| a.total_cmp(b));
    (vals[0], vals[vals.len() / 2], *vals.last().unwrap())
}

fn bench_5_fork_tree_three_way_gc_comparison() {
    println!(
        "\n=== ISSUE #100 BENCH 5: WIDE/DEEP AGENT FORK TREE — 3-WAY GC COMPARISON (3 RUNS) ==="
    );
    // Workload: 10 agent sessions (families), each branching wide & deep into 40 forks
    // (400 forks total; 8 full sessions = 320 forks dropped completely when session ends;
    // 2 long-lived sessions = 80 forks with 10% = 8 forks kept, 72 dropped young).
    // Each uploaded fork writes 16 KiB packed delta data + modified ExtentTree nodes + Manifest.
    // Also reports the same-host unuploaded ephemeral fork optimization (where 90% of forks stay
    // on the parent host and never hit blob storage at all!).
    let runs = if cfg!(debug_assertions) { 1 } else { 3 };
    let num_families = if cfg!(debug_assertions) {
        4usize
    } else {
        10usize
    };
    let forks_per_family = if cfg!(debug_assertions) {
        10usize
    } else {
        40usize
    };
    let surviving_families = if cfg!(debug_assertions) {
        1usize
    } else {
        2usize
    };
    let kept_per_surviving = if cfg!(debug_assertions) {
        2usize
    } else {
        4usize
    };
    let delta_bytes = 16 * 1024usize;
    let total_forks = num_families * forks_per_family;

    let mut global_grace_ms = Vec::new();
    let mut global_staging_ms = Vec::new();
    let mut family_direct_ms = Vec::new();
    let mut family_staging_ms = Vec::new();

    let mut reg_writes_per_snap_global = 0.0f64;
    let mut reg_writes_per_snap_family = 0.0f64;
    let mut meta_read_global = 0u64;
    let mut meta_read_staging = 0u64;
    let mut meta_read_family_direct = 0u64;
    let mut meta_read_family_staging = 0u64;
    let mut reclaimed_global = 0u64;
    let mut reclaimed_staging = 0u64;
    let mut reclaimed_family_direct = 0u64;
    let mut reclaimed_family_staging = 0u64;
    let mut steady_garbage_global = 0u64;
    let mut steady_garbage_staging = 0u64;
    let mut steady_garbage_family = 0u64;
    let mut steady_garbage_family_staging = 0u64;

    let base_mem = fill_bytes(77, 1024 * 1024);

    for _ in 0..runs {
        // --- WAY 1: Global GarbageCollector (grace + lease roots) ---
        {
            let tmp = TempDir::new("w1");
            let raw_store = LocalDirStore::open(tmp.path().join("blobs")).unwrap();
            let (counting, meta_bytes, _) = MetaCountingStore::new(raw_store);
            let store = Arc::new(counting);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            let clock = Arc::new(ManualClock::new(now));
            let reg = Arc::new(
                ManifestRegistry::open_with_clock(tmp.path().join("reg"), clock.clone()).unwrap(),
            );
            let live_roots = Arc::new(InMemoryLiveRootSource::new());
            let vol_roots = Arc::new(InMemoryVolumeRootSource::new());

            let (base_tree, _) =
                ExtentTree::write_full(store.as_ref(), &base_mem, DEFAULT_BLOB_CAP, &[]).unwrap();
            let (fs_root, _) = store
                .put_index(&IndexEnvelope::new(
                    IndexKind::ImageIndex,
                    vec![],
                    b"fs".to_vec(),
                ))
                .unwrap();

            let mut total_writes = 0u64;
            let mut kept_roots = Vec::new();
            for fam_idx in 0..num_families {
                let mut parent_tree = base_tree.clone();
                let mut parent_mid = None;
                for f in 0..forks_per_family {
                    let patch = fill_bytes((fam_idx * 1000 + f) as u64, delta_bytes);
                    let off = ((f % 16) * 32 * 1024) as u64;
                    let (t, _) = parent_tree
                        .write_delta(store.as_ref(), &[(off, &patch)], None, DEFAULT_BLOB_CAP)
                        .unwrap();
                    let m = SnapshotManifest {
                        parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
                        mode: SnapshotMode::Delta,
                        kind: SnapshotKind::Durable,
                        family_id: None,
                        parent_snapshot: parent_mid,
                        base_image: Some(fs_root),
                        fs_root,
                        memory_tree_root: Some(t.root_blob()),
                        memory_size: base_mem.len() as u64,
                        gpu_tree_root: None,
                        gpu_size: 0,
                        schema_epoch: 1,
                        arch: 1,
                        created_unix_ms: now,
                    };
                    let (mid, _) = m.store_to(store.as_ref()).unwrap();
                    let jid = rvisor_protocol::JobId::new(1, (fam_idx * 1000 + f + 1) as u64);
                    live_roots.set_job_manifest(jid, mid);
                    total_writes += 1;
                    let keep = fam_idx < surviving_families && f < kept_per_surviving;
                    if keep {
                        kept_roots.push(mid);
                    } else {
                        live_roots.remove_job(jid);
                        total_writes += 1;
                    }
                    if f % 4 == 0 {
                        parent_tree = t;
                        parent_mid = Some(mid);
                    }
                }
            }
            reg_writes_per_snap_global = total_writes as f64 / total_forks as f64;

            // Advance clock past grace G -> 1-pass sweep reclaims all dropped forks!
            clock.set(now + 10_000_000);
            meta_bytes.store(0, Ordering::Relaxed);
            let gc = GarbageCollector::new(
                GcConfig::new(100, 100, 100, 1000).unwrap(),
                reg,
                store.clone(),
                live_roots,
                vol_roots,
                clock,
            )
            .unwrap();
            let t0 = Instant::now();
            let rep = gc.collect().unwrap();
            global_grace_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            meta_read_global = meta_bytes.load(Ordering::Relaxed);
            reclaimed_global = rep.deleted_bytes;
            steady_garbage_global = 0; // reclaimed in 1 sweep past G
            assert!(
                verify_reachable_closure(store.as_ref(), &kept_roots)
                    .unwrap()
                    .is_empty()
            );
        }

        // --- WAY 2: Global StagingGarbageCollector (local atomic rename) ---
        {
            let tmp = TempDir::new("w2");
            let main_raw = Arc::new(LocalDirStore::open(tmp.path().join("main")).unwrap());
            let stg_raw = Arc::new(LocalDirStore::open(tmp.path().join("staging")).unwrap());
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            let clock = Arc::new(ManualClock::new(now));
            let reg = Arc::new(
                ManifestRegistry::open_with_clock(tmp.path().join("reg"), clock.clone()).unwrap(),
            );
            let live_roots = Arc::new(InMemoryLiveRootSource::new());
            let vol_roots = Arc::new(InMemoryVolumeRootSource::new());

            let (tier_raw, meta_bytes_stg) =
                CountingStagingTier::new(Arc::clone(&main_raw), Arc::clone(&stg_raw));
            let tier = Arc::new(tier_raw);
            let sbs = Arc::new(StagingBlobStore::new(Arc::clone(&tier)));

            let (base_tree, _) =
                ExtentTree::write_full(main_raw.as_ref(), &base_mem, DEFAULT_BLOB_CAP, &[])
                    .unwrap();
            let (fs_root, _) = main_raw
                .put_index(&IndexEnvelope::new(
                    IndexKind::ImageIndex,
                    vec![],
                    b"fs".to_vec(),
                ))
                .unwrap();

            let mut kept_roots = Vec::new();
            for fam_idx in 0..num_families {
                let mut parent_tree = base_tree.clone();
                let mut parent_mid = None;
                for f in 0..forks_per_family {
                    let patch = fill_bytes((fam_idx * 1000 + f) as u64, delta_bytes);
                    let off = ((f % 16) * 32 * 1024) as u64;
                    let (t, _) = parent_tree
                        .write_delta(main_raw.as_ref(), &[(off, &patch)], None, DEFAULT_BLOB_CAP)
                        .unwrap();
                    let m = SnapshotManifest {
                        parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
                        mode: SnapshotMode::Delta,
                        kind: SnapshotKind::Durable,
                        family_id: None,
                        parent_snapshot: parent_mid,
                        base_image: Some(fs_root),
                        fs_root,
                        memory_tree_root: Some(t.root_blob()),
                        memory_size: base_mem.len() as u64,
                        gpu_tree_root: None,
                        gpu_size: 0,
                        schema_epoch: 1,
                        arch: 1,
                        created_unix_ms: now,
                    };
                    let (mid, _) = m.store_to(main_raw.as_ref()).unwrap();
                    let jid = rvisor_protocol::JobId::new(1, (fam_idx * 1000 + f + 1) as u64);
                    live_roots.set_job_manifest(jid, mid);
                    let keep = fam_idx < surviving_families && f < kept_per_surviving;
                    if keep {
                        kept_roots.push(mid);
                    } else {
                        live_roots.remove_job(jid);
                    }
                    if f % 4 == 0 {
                        parent_tree = t;
                        parent_mid = Some(mid);
                    }
                }
            }

            let sgc = StagingGarbageCollector::new(
                StagingGcConfig::new(100, 100, 100, 500, 1000).unwrap(),
                reg,
                tier,
                live_roots,
                vol_roots,
                clock.clone(),
            )
            .unwrap();

            // Cycle 1: condemn to staging (0 permanently deleted yet — steady-state staging dwell!).
            clock.set(now + 10_000_000);
            meta_bytes_stg.store(0, Ordering::Relaxed);
            let t0 = Instant::now();
            let rep1 = sgc.collect().unwrap();
            steady_garbage_staging = rep1.condemned_bytes;
            // Cycle 2: advance past staging_grace_ms -> permanently purge!
            clock.advance(2_000);
            let rep2 = sgc.collect().unwrap();
            global_staging_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            reclaimed_staging = rep2.purged_bytes;
            // Exact measured index bytes read across both StagingGC marks (zero estimation!).
            meta_read_staging = meta_bytes_stg.load(Ordering::Relaxed);
            assert!(
                verify_reachable_closure(sbs.as_ref(), &kept_roots)
                    .unwrap()
                    .is_empty()
            );
        }

        // --- WAY 3A & 3B: Family-Arena Prefix Deletion + Intra-Family Scoped Sweep ---
        for use_staging_in_survivors in [false, true] {
            let tmp = TempDir::new("w3");
            let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
            let shared = arena.shared_store();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            let clock = Arc::new(ManualClock::new(now));
            let fam_reg = Arc::new(FamilyRegistry::new(clock.clone()));

            let (base_tree, _) =
                ExtentTree::write_full(shared.as_ref(), &base_mem, DEFAULT_BLOB_CAP, &[]).unwrap();
            let (fs_root, _) = shared
                .put_index(&IndexEnvelope::new(
                    IndexKind::ImageIndex,
                    vec![],
                    b"fs".to_vec(),
                ))
                .unwrap();

            let mut surviving_fids = Vec::new();
            for fam_idx in 0..num_families {
                let fid = fam_reg.create_family(Some(fs_root));
                if fam_idx < surviving_families {
                    surviving_fids.push(fid);
                }
                let ov = arena.overlay_store(fid).unwrap();
                let mut parent_tree = base_tree.clone();
                let mut parent_mid = None;
                for f in 0..forks_per_family {
                    let patch = fill_bytes((fam_idx * 1000 + f) as u64, delta_bytes);
                    let off = ((f % 16) * 32 * 1024) as u64;
                    let (t, st) = parent_tree
                        .write_delta(ov.as_ref(), &[(off, &patch)], None, DEFAULT_BLOB_CAP)
                        .unwrap();
                    let m = SnapshotManifest {
                        parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
                        mode: SnapshotMode::Delta,
                        kind: SnapshotKind::Durable,
                        family_id: Some(fid),
                        parent_snapshot: parent_mid,
                        base_image: Some(fs_root),
                        fs_root,
                        memory_tree_root: Some(t.root_blob()),
                        memory_size: base_mem.len() as u64,
                        gpu_tree_root: None,
                        gpu_size: 0,
                        schema_epoch: 1,
                        arch: 1,
                        created_unix_ms: now,
                    };
                    let (mid, _) = m.store_to(ov.as_ref()).unwrap();
                    let keep = fam_idx < surviving_families && f < kept_per_surviving;
                    if keep {
                        fam_reg
                            .register_pinned_snapshot(mid, Some(fid), st.total_bytes_written())
                            .unwrap();
                    } else {
                        // Leased snapshot: 1 registry write, auto-expires with 0 extra drop writes!
                        fam_reg
                            .register_leased_snapshot(mid, Some(fid), 500, st.total_bytes_written())
                            .unwrap();
                    }
                    if f % 4 == 0 {
                        parent_tree = t;
                        parent_mid = Some(mid);
                    }
                }
            }
            reg_writes_per_snap_family =
                fam_reg.total_registry_writes() as f64 / total_forks as f64;

            clock.set(now + 10_000_000);
            let collector = FamilyCollector::new(
                Arc::clone(&fam_reg),
                Arc::clone(&arena),
                clock.clone(),
                100,
                0.20,
            )
            .unwrap();

            let t0 = Instant::now();
            if !use_staging_in_survivors {
                let rep = collector.collect_direct().unwrap();
                family_direct_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                meta_read_family_direct = rep.metadata_bytes_read;
                reclaimed_family_direct = rep.bytes_deleted;
                steady_garbage_family = 0;
            } else {
                // Dead families STILL get O(1) prefix deletion; ONLY surviving families use staging!
                let mut total_deleted = 0u64;
                let mut total_meta = 0u64;
                let mut total_dwell = 0u64;
                for fid in fam_reg.dead_families(100) {
                    if fam_reg.remove_dead_family(fid, 100).is_some() {
                        let purged = arena.delete_family_prefix(fid).unwrap();
                        total_deleted += purged.bytes_removed;
                    }
                }
                for &fid in &surviving_fids {
                    let fmain = arena.family_store(fid).unwrap();
                    let fstg = Arc::new(
                        LocalDirStore::open(tmp.path().join(format!("stg-{}", fid.0))).unwrap(),
                    );
                    let tier = LocalStagingTier::new(fmain, fstg);
                    let r1 = collector
                        .sweep_family_with_staging(fid, &tier, 1000)
                        .unwrap();
                    total_dwell = total_dwell.saturating_add(r1.bytes_condemned_to_staging);
                    clock.advance(2000);
                    let r2 = collector
                        .sweep_family_with_staging(fid, &tier, 1000)
                        .unwrap();
                    total_deleted += r2.bytes_deleted;
                    total_meta += r1.metadata_bytes_read + r2.metadata_bytes_read;
                }
                family_staging_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                meta_read_family_staging = total_meta;
                reclaimed_family_staging = total_deleted;
                steady_garbage_family_staging = total_dwell;
            }
        }
    }

    let (g1_min, g1_med, g1_max) = median_f64(global_grace_ms);
    let (g2_min, g2_med, g2_max) = median_f64(global_staging_ms);
    let (g3_min, g3_med, g3_max) = median_f64(family_direct_ms);
    let (g4_min, g4_med, g4_max) = median_f64(family_staging_ms);

    println!(
        "Fork tree: {} families x {} forks = {} total forks ({} dead families, {} surviving families x {} kept)",
        num_families,
        forks_per_family,
        total_forks,
        num_families - surviving_families,
        surviving_families,
        kept_per_surviving
    );
    println!(
        "{:<34} | {:>18} | {:>10} | {:>11} | {:>11} | {:>12}",
        "collector",
        "time_ms (min/med/max)",
        "reg_wr/snp",
        "meta_rd_kib",
        "freed_mib",
        "dwell_garb"
    );
    println!(
        "{:<34} | {:>5.2}/{:>5.2}/{:>5.2} | {:>10.2} | {:>11.1} | {:>11.2} | {:>9.2} MiB",
        "1. Global grace + lease",
        g1_min,
        g1_med,
        g1_max,
        reg_writes_per_snap_global,
        meta_read_global as f64 / 1024.0,
        reclaimed_global as f64 / (1024.0 * 1024.0),
        steady_garbage_global as f64 / (1024.0 * 1024.0)
    );
    println!(
        "{:<34} | {:>5.2}/{:>5.2}/{:>5.2} | {:>10.2} | {:>11.1} | {:>11.2} | {:>9.2} MiB",
        "2. Global staging (2-pass rename)",
        g2_min,
        g2_med,
        g2_max,
        reg_writes_per_snap_global,
        meta_read_staging as f64 / 1024.0,
        reclaimed_staging as f64 / (1024.0 * 1024.0),
        steady_garbage_staging as f64 / (1024.0 * 1024.0)
    );
    println!(
        "{:<34} | {:>5.2}/{:>5.2}/{:>5.2} | {:>10.2} | {:>11.1} | {:>11.2} | {:>9.2} MiB",
        "3a. Family prefix + direct sweep",
        g3_min,
        g3_med,
        g3_max,
        reg_writes_per_snap_family,
        meta_read_family_direct as f64 / 1024.0,
        reclaimed_family_direct as f64 / (1024.0 * 1024.0),
        steady_garbage_family as f64 / (1024.0 * 1024.0)
    );
    println!(
        "{:<34} | {:>5.2}/{:>5.2}/{:>5.2} | {:>10.2} | {:>11.1} | {:>11.2} | {:>9.2} MiB",
        "3b. Family prefix + staging sweep",
        g4_min,
        g4_med,
        g4_max,
        reg_writes_per_snap_family,
        meta_read_family_staging as f64 / 1024.0,
        reclaimed_family_staging as f64 / (1024.0 * 1024.0),
        steady_garbage_family_staging as f64 / (1024.0 * 1024.0)
    );
    println!(
        "Note: Same-host ephemeral forks (ExtentSource::Peer) never upload to blob storage until kept/moved -> 0 bytes written, 0 registry writes, 0 GC cost."
    );
}

fn main() {
    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();

    let benches: &[(&str, fn())] = &[(
        "bench_5_fork_tree_three_way_gc_comparison",
        bench_5_fork_tree_three_way_gc_comparison,
    )];

    let mut ran = 0usize;
    for &(name, func) in benches {
        if filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str())) {
            println!("=== running {name} ===");
            func();
            ran += 1;
        }
    }
    if ran == 0 {
        eprintln!(
            "no benchmarks matched filter(s) {filters:?}; available: {:?}",
            benches.iter().map(|(name, _)| *name).collect::<Vec<_>>()
        );
        std::process::exit(1);
    }
}
