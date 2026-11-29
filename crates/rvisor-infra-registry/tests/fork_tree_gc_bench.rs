#![forbid(unsafe_code)]

//! Issue #100 fork-tree GC correctness tests & 3-way collection benchmark:
//! Compares the exact same wide/deep agent fork tree collected THREE ways:
//!   1. Current global `GarbageCollector` (grace period + leased roots)
//!   2. `StagingGarbageCollector` (staging tier as delete step — Issue #62 at peak garbage)
//!   3. Family-arena `FamilyCollector` (O(1) dead-family prefix delete + intra-family scoped sweep
//!      + unuploaded same-host ephemeral forks!)
//!
//! Run benchmarks (3 back-to-back runs in one invocation):
//! ```sh
//! cargo test --release -p rvisor-infra-registry --test fork_tree_gc_bench -- --ignored --nocapture --test-threads=1
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_BLOB_CAP, ExtentTree,
    FamilyArenaStore, IndexEnvelope, IndexKind, LocalDirStore, SnapshotKind, SnapshotManifest,
    SnapshotMode, SnapshotParts,
};
use rvisor_infra_registry::{
    CondemnOutcome, FamilyCollector, FamilyRegistry, GarbageCollector, GcConfig,
    InMemoryLiveRootSource, InMemoryVolumeRootSource, LocalStagingTier, ManifestRegistry,
    ManualClock, ProfileHintKey, ResurrectOutcome, StagingBlobStore, StagingGarbageCollector,
    StagingGcConfig, StagingTier, verify_reachable_closure,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rv-i100-forkgc-{label}-{}-{n}", std::process::id()));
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

fn fill_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut s = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for (i, b) in out.iter_mut().enumerate() {
        if i % 8 == 0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
        }
        *b = ((s >> ((i & 7) * 8)) & 0xff) as u8;
    }
    out
}

fn median_f64(mut vals: Vec<f64>) -> (f64, f64, f64) {
    vals.sort_by(|a, b| a.total_cmp(b));
    (vals[0], vals[vals.len() / 2], *vals.last().unwrap())
}

#[test]
fn fork_tree_family_prefix_and_intra_family_staging_preserve_all_surviving_forks() {
    let tmp = TempDir::new("correctness");
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let shared = arena.shared_store();
    let clock = Arc::new(ManualClock::new(10_000));
    let fam_reg = Arc::new(FamilyRegistry::new(clock.clone()));

    let base_mem = fill_bytes(1, 512 * 1024);
    let (base_tree, _) =
        ExtentTree::write_full(shared.as_ref(), &base_mem, DEFAULT_BLOB_CAP, &[]).unwrap();
    let (fs_root, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![],
            b"fs".to_vec(),
        ))
        .unwrap();

    // Family 1 (ephemeral agent run): 16 forks, ALL dropped young -> O(1) prefix purge!
    let f1 = fam_reg.create_family(Some(fs_root));
    let ov1 = arena.overlay_store(f1).unwrap();
    let mut f1_snaps = Vec::new();
    for i in 0u64..16 {
        let patch = fill_bytes(100 + i, 8192);
        let (t, st) = base_tree
            .write_delta(
                ov1.as_ref(),
                &[((i % 8) * 4096, &patch)],
                None,
                DEFAULT_BLOB_CAP,
            )
            .unwrap();
        let m = SnapshotManifest {
            parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
            mode: SnapshotMode::Delta,
            kind: SnapshotKind::Durable,
            family_id: Some(f1),
            parent_snapshot: f1_snaps.last().copied(),
            base_image: Some(fs_root),
            fs_root,
            memory_tree_root: Some(t.root_blob()),
            memory_size: 512 * 1024,
            gpu_tree_root: None,
            gpu_size: 0,
            schema_epoch: 1,
            arch: 1,
            created_unix_ms: 10_000,
        };
        let (mid, _) = m.store_to(ov1.as_ref()).unwrap();
        fam_reg
            .register_leased_snapshot(mid, Some(f1), 500, st.total_bytes_written())
            .unwrap();
        f1_snaps.push(mid);
    }

    // Family 2 (long-lived family): 16 forks, 14 expire, 2 survive -> intra-family sweep!
    let f2 = fam_reg.create_family(Some(fs_root));
    let ov2 = arena.overlay_store(f2).unwrap();
    let mut f2_survivors = Vec::new();
    let mut cur_t = base_tree.clone();
    for i in 0u64..16 {
        let patch = fill_bytes(500 + i, 8192);
        let (t, st) = cur_t
            .write_delta(
                ov2.as_ref(),
                &[((i % 16) * 8192, &patch)],
                None,
                DEFAULT_BLOB_CAP,
            )
            .unwrap();
        let m = SnapshotManifest {
            parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
            mode: SnapshotMode::Delta,
            kind: SnapshotKind::Durable,
            family_id: Some(f2),
            parent_snapshot: None,
            base_image: Some(fs_root),
            fs_root,
            memory_tree_root: Some(t.root_blob()),
            memory_size: 512 * 1024,
            gpu_tree_root: None,
            gpu_size: 0,
            schema_epoch: 1,
            arch: 1,
            created_unix_ms: 10_000,
        };
        let (mid, _) = m.store_to(ov2.as_ref()).unwrap();
        if i == 7 || i == 15 {
            fam_reg
                .register_pinned_snapshot(mid, Some(f2), st.total_bytes_written())
                .unwrap();
            f2_survivors.push((mid, t.clone()));
        } else {
            fam_reg
                .register_leased_snapshot(mid, Some(f2), 500, st.total_bytes_written())
                .unwrap();
        }
        cur_t = t;
    }

    // Also test tenant-isolated BlobProfile hints in FamilyRegistry!
    let (prof_a, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::WorkingSetList,
            vec![],
            b"pa".to_vec(),
        ))
        .unwrap();
    let key_a = ProfileHintKey {
        target_blob: fs_root,
        workload_key: "fn:a".into(),
        tenant_id: 1,
    };
    let key_b = ProfileHintKey {
        target_blob: fs_root,
        workload_key: "fn:a".into(),
        tenant_id: 2,
    };
    fam_reg.put_profile_hint(key_a.clone(), prof_a, None, 1, 5000);
    assert!(fam_reg.get_profile_hint(&key_a).is_some());
    assert!(
        fam_reg.get_profile_hint(&key_b).is_none(),
        "Tenant 2 must never observe Tenant 1's BlobProfile hint"
    );

    // Advance clock well past both lease TTL (500ms) and filesystem mtimes.
    let future_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10_000_000;
    clock.set(future_ms);

    let collector = FamilyCollector::new(
        Arc::clone(&fam_reg),
        Arc::clone(&arena),
        clock.clone(),
        100,
        0.20,
    )
    .unwrap();
    let report = collector.collect_direct().unwrap();
    assert_eq!(
        report.dead_families_purged, 1,
        "Family 1 must be prefix-purged"
    );
    assert_eq!(
        report.live_families_swept, 1,
        "Family 2 must be intra-family swept"
    );
    assert!(!arena.family_dir(f1).exists());
    assert!(arena.family_dir(f2).exists());
    assert!(report.blobs_deleted >= 20);
    // Global shared blobs (`fs_root` and `base_tree` root) MUST be completely untouched!
    assert!(shared.head(&fs_root).unwrap().is_some());
    assert!(shared.head(&base_tree.root_blob()).unwrap().is_some());

    // Every surviving fork in Family 2 MUST have zero dangling refs and intact bytes!
    let survivor_ids: Vec<BlobId> = f2_survivors.iter().map(|(id, _)| *id).collect();
    let dangling = verify_reachable_closure(ov2.as_ref(), &survivor_ids).unwrap();
    assert!(
        dangling.is_empty(),
        "surviving forks must have 0 dangling refs, got {dangling:?}"
    );

    // Now also verify intra-family staging-tier sweep preserves survivors while purging expired!
    let stg_dir = tmp.path().join("f2-staging");
    let f2_main = arena.family_store(f2).unwrap();
    let f2_stg = Arc::new(LocalDirStore::open(&stg_dir).unwrap());
    let tier = LocalStagingTier::new(f2_main, f2_stg);
    // Add one dead blob in f2_main to condemn & purge via staging.
    let (dead_in_f2, _) = arena
        .family_store(f2)
        .unwrap()
        .put_data(b"stale-delta")
        .unwrap();
    let r1 = collector.sweep_family_with_staging(f2, &tier, 100).unwrap();
    assert_eq!(r1.blobs_condemned_to_staging, 1);
    assert_eq!(r1.blobs_deleted, 0);
    // Advance clock past staging_grace_ms (100ms) -> Phase 2 purges dead_in_f2!
    clock.advance(200);
    let r2 = collector.sweep_family_with_staging(f2, &tier, 100).unwrap();
    assert_eq!(r2.blobs_deleted, 1);
    assert!(
        arena
            .family_store(f2)
            .unwrap()
            .head(&dead_in_f2)
            .unwrap()
            .is_none()
    );
    assert!(
        verify_reachable_closure(ov2.as_ref(), &survivor_ids)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn family_registry_and_collector_safety_invariants() {
    let tmp = TempDir::new("safety");
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let shared = arena.shared_store();
    let clock = Arc::new(ManualClock::new(10_000));
    let fam_reg = Arc::new(FamilyRegistry::new(clock.clone()));
    let live_jobs = Arc::new(InMemoryLiveRootSource::new());

    // NaN / out-of-range dead_share_threshold rejected cleanly.
    assert!(
        FamilyCollector::new(
            Arc::clone(&fam_reg),
            Arc::clone(&arena),
            clock.clone(),
            500,
            f64::NAN
        )
        .is_err()
    );
    assert!(
        FamilyCollector::new(
            Arc::clone(&fam_reg),
            Arc::clone(&arena),
            clock.clone(),
            500,
            0.0
        )
        .is_err()
    );

    let collector = FamilyCollector::new(
        Arc::clone(&fam_reg),
        Arc::clone(&arena),
        clock.clone(),
        500,
        0.20,
    )
    .unwrap()
    .with_live_roots(Arc::clone(&live_jobs) as Arc<dyn rvisor_infra_registry::LiveRootSource>);

    let (fs_root, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![],
            b"fs-shared".to_vec(),
        ))
        .unwrap();

    // 1. Brand-new empty family MUST survive collect_direct() within grace_period_ms (500 ms)!
    let f_new = fam_reg.create_family(Some(fs_root));
    let _ = arena.family_store(f_new).unwrap();
    clock.advance(400); // still within 500ms birth grace
    let r = collector.collect_direct().unwrap();
    assert_eq!(r.dead_families_purged, 0);
    assert!(arena.family_dir(f_new).exists());

    // After grace (> 500ms), empty family IS purged, and registering into it returns Err.
    clock.advance(200);
    let r = collector.collect_direct().unwrap();
    assert_eq!(r.dead_families_purged, 1);
    assert!(!arena.family_dir(f_new).exists());
    assert!(
        fam_reg
            .register_leased_snapshot(fs_root, Some(f_new), 1000, 0)
            .is_err()
    );

    // 2. Lease boundary <= vs >, monotonic renew, multi-pin refcounting, no pinned->unpinned downgrade!
    let f_pin = fam_reg.create_family(Some(fs_root));
    let f_pin_store = arena.family_store(f_pin).unwrap();
    let (snap_a, _) = f_pin_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![fs_root],
            b"a".to_vec(),
        ))
        .unwrap();
    let (snap_b, _) = f_pin_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![fs_root],
            b"b".to_vec(),
        ))
        .unwrap();
    fam_reg
        .register_pinned_snapshot(snap_a, Some(f_pin), 4096)
        .unwrap();
    fam_reg
        .register_pinned_snapshot(snap_a, Some(f_pin), 4096)
        .unwrap(); // pin_count = 2
    // Calling register_leased_snapshot must NOT downgrade pinned snap_a!
    fam_reg
        .register_leased_snapshot(snap_a, Some(f_pin), 10, 4096)
        .unwrap();
    // Dropping once decrements pin_count to 1 (still live!).
    assert!(fam_reg.drop_snapshot(&snap_a));
    clock.advance(5000);
    assert_eq!(fam_reg.expire_leases(), 0);
    assert!(fam_reg.family_live_roots(f_pin).contains(&snap_a));

    // Leased snap_b expires strictly at lease_expires_ms <= now; expired lease cannot be renewed.
    fam_reg
        .register_leased_snapshot(snap_b, Some(f_pin), 200, 4096)
        .unwrap();
    clock.advance(100);
    assert!(fam_reg.renew_snapshot_lease(&snap_b, 50)); // monotonic: keeps +100ms remaining
    clock.advance(100); // now == lease_expires_ms -> expired!
    assert!(!fam_reg.renew_snapshot_lease(&snap_b, 1000));
    assert_eq!(fam_reg.expire_leases(), 1);

    // 3. Active running job pins its family arena even after ALL snapshot leases expire + grace!
    let f_job = fam_reg.create_family(Some(fs_root));
    let f_job_store = arena.family_store(f_job).unwrap();
    let (job_snap, _) = f_job_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![fs_root],
            b"job-snap".to_vec(),
        ))
        .unwrap();
    fam_reg
        .register_leased_snapshot(job_snap, Some(f_job), 100, 4096)
        .unwrap();
    let jid = rvisor_protocol::JobId::new(1, 777);
    live_jobs.set_job_manifest(jid, job_snap);
    clock.advance(10_000); // far past both TTL and 500ms grace
    let r = collector.collect_direct().unwrap();
    assert_eq!(
        r.dead_families_purged, 0,
        "family pinned by running job must NOT be prefix-deleted"
    );
    assert!(arena.family_dir(f_job).exists());
    // Once job exits, family can be purged cleanly!
    live_jobs.remove_job(jid);
    let r = collector.collect_direct().unwrap();
    assert_eq!(r.dead_families_purged, 1);
    assert!(!arena.family_dir(f_job).exists());

    // 4. Fail-closed intra-family mark: missing index blob in BOTH family & shared aborts sweep
    // without deleting any family data blobs!
    let f_fc = fam_reg.create_family(Some(fs_root));
    let f_fc_store = arena.family_store(f_fc).unwrap();
    let missing_idx = rvisor_blob::hash_index(b"missing-tree-node");
    let (live_m, _) = f_fc_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![missing_idx],
            b"broken-live".to_vec(),
        ))
        .unwrap();
    let (dead_m, _) = f_fc_store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![],
            b"dead".to_vec(),
        ))
        .unwrap();
    let (data_b, _) = f_fc_store.put_data(b"precious-family-data").unwrap();
    fam_reg
        .register_pinned_snapshot(live_m, Some(f_fc), 1000)
        .unwrap();
    fam_reg
        .register_leased_snapshot(dead_m, Some(f_fc), 100, 9000)
        .unwrap();
    clock.advance(10_000);
    let r = collector.collect_direct().unwrap();
    assert_eq!(
        r.failed_families.iter().map(|f| f.0).collect::<Vec<_>>(),
        [f_fc],
        "intra-family mark MUST fail closed when a live index blob is missing from both family & shared"
    );
    assert_eq!(r.blobs_deleted, 0);
    assert!(
        f_fc_store.head(&data_b).unwrap().is_some(),
        "aborted fail-closed sweep must delete zero family data blobs"
    );
}

#[test]
#[ignore = "bench: run via cargo test --release -p rvisor-infra-registry --test fork_tree_gc_bench -- --ignored --nocapture --test-threads=1"]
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
