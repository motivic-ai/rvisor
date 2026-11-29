#![forbid(unsafe_code)]

//! End-to-end tests for [`ProfileRecordingBlobStore`]: first-boot recording
//! (`ProfileTrigger::FunctionBootToServed`), tenant-isolated `BlobProfile` (`RVBP`) and
//! contiguous `HotSetHintIndex` (`RVHS`) persistence, and zero-miss warm scale-up clone preload
//! via [`PagerClientBlobStore::prefetch_blob_profile`].

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_FETCH_UNIT, ExtentTree,
    IndexEnvelope, IndexKind, LeafManifest, LocalDirStore, hash_data,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    BlobProfile, BlobProfileKey, BlobProfileRecorder, CacheConfig, HotSetHintIndex, LogicalRange,
    LogicalSpace, PagerBlobStore, PagerCache, PagerClient, PagerClientBlobStore, PagerConfig,
    PagerDaemon, PagerError, ProfileRecordingBlobStore, ProfileTrigger, SandboxRegistration,
    VerifyMode,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-pager-prof-rec-{label}-{}-{n}",
            std::process::id()
        ));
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

/// Backing `PagerBlobStore` wrapper counting upstream `get` / `get_range` reads.
struct CountingPagerStore<S: PagerBlobStore> {
    inner: S,
    reads: Arc<AtomicU64>,
}

impl<S: PagerBlobStore> CountingPagerStore<S> {
    fn new(inner: S) -> (Self, Arc<AtomicU64>) {
        let reads = Arc::new(AtomicU64::new(0));
        (
            Self {
                inner,
                reads: Arc::clone(&reads),
            },
            reads,
        )
    }
}

impl<S: PagerBlobStore> BlobStore for CountingPagerStore<S> {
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

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

impl<S: PagerBlobStore> PagerBlobStore for CountingPagerStore<S> {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        self.inner.get_leaf_manifest_sidecar(id)
    }

    fn put_leaf_manifest_sidecar(
        &self,
        id: &BlobId,
        manifest: &LeafManifest,
    ) -> Result<(), BlobError> {
        self.inner.put_leaf_manifest_sidecar(id, manifest)
    }
}

fn fill_pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut s = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    for (i, b) in out.iter_mut().enumerate() {
        if i % 8 == 0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
        }
        *b = ((s >> ((i & 7) * 8)) & 0xFF) as u8;
    }
    out
}

#[test]
fn function_boot_recording_profile_persistence_tenant_isolation_and_zero_miss_warm_clone() {
    const TENANT_A: u64 = 101;
    const TENANT_B: u64 = 202;

    let tmp = TempDir::new("warm-clone");
    let store_dir = tmp.path().join("store");
    let backing = Arc::new(LocalDirStore::open(&store_dir).expect("open backing"));

    // Build a 1.5 MiB guest memory ExtentTree split across multiple 256 KiB packed data blobs,
    // plus a filesystem image blob to exercise both Memory and Filesystem range recording.
    let mem_size = 1536 * 1024usize;
    let mem = fill_pattern(mem_size, 77);
    let (tree, _) = ExtentTree::write_full(backing.as_ref(), &mem, 256 * 1024, &[])
        .expect("write multi-blob extent tree");

    let fs_payload = fill_pattern(32 * 1024, 99);
    let fs_blob_id = hash_data(&fs_payload);
    backing.put(&fs_blob_id, &fs_payload).expect("put fs blob");

    let (target_blob, _) = backing
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![tree.root_blob(), fs_blob_id],
            b"fn-template-manifest".to_vec(),
        ))
        .expect("put target manifest");

    // -------------------------------------------------------------------------
    // 1. Worker 1 (cold first boot): record boot-to-served touches through
    //    ProfileRecordingBlobStore wrapping PagerClientBlobStore.
    // -------------------------------------------------------------------------
    let sock1 = tmp.path().join("worker1.sock");
    let daemon1 = PagerDaemon::new(
        PagerConfig::new(tmp.path().join("worker1-cache")),
        Arc::clone(&backing) as Arc<dyn PagerBlobStore>,
    )
    .expect("start daemon1");
    daemon1.bind_unix(&sock1).expect("bind worker1");

    let job_cold = JobId::new(1, 1);
    daemon1
        .register_sandbox(SandboxRegistration::new(
            job_cold,
            TENANT_A,
            PlacementEpoch(1),
        ))
        .expect("register cold job");
    let client1 = PagerClient::connect_unix(job_cold, &sock1).expect("connect worker1");
    let pager_store1 = PagerClientBlobStore::new(client1);

    let recorder_store = ProfileRecordingBlobStore::for_function_boot(
        pager_store1,
        target_blob,
        "fn:infer",
        TENANT_A,
    )
    .with_memory_tree(&tree)
    .with_filesystem_blob(0, fs_blob_id, 0, fs_payload.len() as u64);
    assert!(recorder_store.is_recording());

    // Simulate scattered boot-to-served page faults spanning all 6 packed 256 KiB blobs.
    let boot_pages_guest_offsets: Vec<u64> = vec![
        1280 * 1024,
        0,
        512 * 1024 + 4096,
        256 * 1024 + 8192,
        1024 * 1024 + 12288,
        768 * 1024,
        512 * 1024 + 4096, // duplicate touch: must preserve first-touch position!
        1400 * 1024,
        64 * 1024,
    ];
    for &guest_off in &boot_pages_guest_offsets {
        let page = tree
            .read_bytes(&recorder_store, guest_off, 4096)
            .expect("fault page");
        assert_eq!(page, &mem[guest_off as usize..guest_off as usize + 4096]);
    }
    // Automatic filesystem blob recording + explicit record_filesystem touch.
    let fs_slice = recorder_store
        .get_range(&fs_blob_id, 4096, 4096)
        .expect("read fs slice");
    assert_eq!(fs_slice, &fs_payload[4096..8192]);
    assert!(recorder_store.record_filesystem(1, 0, 8192));
    assert!(!recorder_store.record_filesystem(1, 0, 8192)); // deduplicated

    // Finalize & persist BOTH BlobProfile (RVBP) AND contiguous HotSetHintIndex (RVHS) through
    // PagerClientBlobStore -> PagerDaemon #1 -> backing store!
    let artifacts = recorder_store
        .finish_and_store_with_hot_set(recorder_store.inner(), &tree, 2 * 1024 * 1024)
        .expect("persist profile + hot set hint");
    assert!(!recorder_store.is_recording());

    // Reads after finish_and_store must NOT mutate the profile.
    let post_stop = tree
        .read_bytes(&recorder_store, 12 * 4096, 4096)
        .expect("post-stop read");
    assert_eq!(post_stop, &mem[12 * 4096..13 * 4096]);
    assert_eq!(
        recorder_store.recorded_ranges().len(),
        artifacts.profile.ranges.len()
    );

    // Verify exact first-touch order (8 unique memory ranges + 2 filesystem ranges).
    let expected_unique_mem: Vec<u64> = vec![
        1280 * 1024,
        0,
        512 * 1024 + 4096,
        256 * 1024 + 8192,
        1024 * 1024 + 12288,
        768 * 1024,
        1400 * 1024,
        64 * 1024,
    ];
    let mut expected_ranges: Vec<LogicalRange> = expected_unique_mem
        .iter()
        .map(|&off| LogicalRange {
            space: LogicalSpace::Memory,
            offset: off,
            len: 4096,
        })
        .collect();
    expected_ranges.push(LogicalRange {
        space: LogicalSpace::Filesystem(0),
        offset: 4096,
        len: 4096,
    });
    expected_ranges.push(LogicalRange {
        space: LogicalSpace::Filesystem(1),
        offset: 0,
        len: 8192,
    });
    assert_eq!(artifacts.profile.ranges, expected_ranges);
    assert_eq!(
        artifacts.profile.trigger,
        ProfileTrigger::FunctionBootToServed
    );
    assert_eq!(
        artifacts.profile.key,
        BlobProfileKey::new(target_blob, "fn:infer", TENANT_A)
    );
    assert!(!recorder_store.physical_reads().is_empty());

    // Verify BlobProfile persisted cleanly as RVBP / IndexKind::WorkingSetList.
    let loaded_from_backing = BlobProfile::load_from(backing.as_ref(), &artifacts.profile_blob_id)
        .expect("load persisted BlobProfile");
    assert_eq!(loaded_from_backing, artifacts.profile);

    // Verify strict tenant isolation on both BlobProfile and HotSetHintIndex.
    let other_tenant_profile = BlobProfileRecorder::new(
        BlobProfileKey::new(target_blob, "fn:infer", TENANT_B),
        ProfileTrigger::FunctionBootToServed,
    )
    .finish();
    let mut merge_copy = loaded_from_backing.clone();
    assert!(matches!(
        merge_copy.merge_refinement(&other_tenant_profile, 64),
        Err(PagerError::Unauthorized(_))
    ));

    let hint_blob_id = artifacts
        .hot_set_hint_blob_id
        .expect("hot set hint persisted");
    let loaded_hint =
        HotSetHintIndex::load_from(backing.as_ref(), &hint_blob_id).expect("load HotSetHintIndex");
    loaded_hint
        .validate_for(target_blob, TENANT_A, mem_size as u64)
        .expect("owning tenant validates");
    assert!(matches!(
        loaded_hint.validate_for(target_blob, TENANT_B, mem_size as u64),
        Err(PagerError::Unauthorized(_))
    ));

    daemon1.shutdown();

    // -------------------------------------------------------------------------
    // 2. Worker 2 (brand-new COLD PagerDaemon): preload recorded BlobProfile via
    //    PagerClientBlobStore::prefetch_blob_profile -> ZERO cold misses on warm clone!
    // -------------------------------------------------------------------------
    let sock2 = tmp.path().join("worker2.sock");
    let (counting_backing, upstream_reads) =
        CountingPagerStore::new(LocalDirStore::open(&store_dir).expect("reopen backing"));
    let daemon2 = PagerDaemon::new(
        PagerConfig::new(tmp.path().join("worker2-cache")),
        Arc::new(counting_backing) as Arc<dyn PagerBlobStore>,
    )
    .expect("start daemon2");
    daemon2.bind_unix(&sock2).expect("bind worker2");

    let job_warm = JobId::new(2, 1);
    daemon2
        .register_sandbox(SandboxRegistration::new(
            job_warm,
            TENANT_A,
            PlacementEpoch(1),
        ))
        .expect("register warm clone");
    let client2 = PagerClient::connect_unix(job_warm, &sock2).expect("connect worker2");
    let pager_store2 = PagerClientBlobStore::new(client2);

    // Load tenant A's profile through Worker 2's pager and issue prefetch_blob_profile!
    let clone_profile = BlobProfile::load_from(&pager_store2, &artifacts.profile_blob_id)
        .expect("load profile on worker2");
    assert_eq!(clone_profile.key.tenant_id, TENANT_A);
    let prefetched_ranges = pager_store2
        .prefetch_blob_profile(&clone_profile, &tree, None)
        .expect("prefetch_blob_profile");
    assert_eq!(
        prefetched_ranges,
        expected_unique_mem.len(),
        "every recorded memory range must be enqueued for prefetch"
    );

    // Wait for Worker 2's async prefetch pool to populate the local verified cache.
    daemon2.wait_prefetch_idle();

    // Snapshot Worker 2's cache misses & upstream reads right BEFORE the warm clone boots!
    let stats_before = daemon2.cache_stats();
    let upstream_before = upstream_reads.load(Ordering::Relaxed);
    assert!(
        upstream_before > 0,
        "prefetch must have populated the cold worker2 cache from backing store"
    );

    // Fault the ENTIRE recorded boot-to-served working set on the warm clone.
    for &guest_off in &expected_unique_mem {
        let page = tree
            .read_bytes(&pager_store2, guest_off, 4096)
            .expect("warm clone fault");
        assert_eq!(page, &mem[guest_off as usize..guest_off as usize + 4096]);
    }

    let stats_after = daemon2.cache_stats();
    let upstream_after = upstream_reads.load(Ordering::Relaxed);
    assert_eq!(
        stats_after.cache_misses - stats_before.cache_misses,
        0,
        "warm scale-up clone must suffer 0 cold cache misses after prefetch_blob_profile"
    );
    assert_eq!(
        upstream_after - upstream_before,
        0,
        "warm scale-up clone must issue 0 upstream backing-store fetches after prefetch_blob_profile"
    );
    assert!(
        stats_after.cache_hits > stats_before.cache_hits,
        "warm scale-up clone must be served from preloaded pager cache hits"
    );

    daemon2.shutdown();

    // -------------------------------------------------------------------------
    // 3. Worker 3 (cold PagerCache): verify contiguous HotSetHintIndex materializes
    //    the exact recorded memory working set in ONE backing blob fetch!
    // -------------------------------------------------------------------------
    let (counting_w3, w3_reads) =
        CountingPagerStore::new(LocalDirStore::open(&store_dir).expect("open w3 backing"));
    let cache3 = PagerCache::open(
        CacheConfig {
            cache_dir: tmp.path().join("worker3-cache"),
            max_cache_bytes: 32 * 1024 * 1024,
            max_job_bytes: rvisor_worker_pager::DEFAULT_MAX_JOB_BYTES,
            fetch_unit_bytes: DEFAULT_FETCH_UNIT,
            verify_mode: VerifyMode::Eager,
            boot_id_override: None,
            lazy_verify_failure_hook: None,
        },
        Arc::new(counting_w3),
    )
    .expect("open worker3 cache");
    let materialized = loaded_hint
        .materialize_from_cache(&cache3, JobId::new(3, 1))
        .expect("materialize hot set hint");
    assert_eq!(materialized.len(), expected_unique_mem.len());
    for &guest_off in &expected_unique_mem {
        let got = materialized
            .get(&guest_off)
            .expect("hot range materialized");
        assert_eq!(
            got.as_slice(),
            &mem[guest_off as usize..guest_off as usize + 4096]
        );
    }
    assert_eq!(
        w3_reads.load(Ordering::Relaxed),
        1,
        "contiguous HotSetHintIndex must materialize all 8 scattered pages in 1 upstream blob read"
    );
}

#[test]
fn profile_recording_blob_store_generic_store_and_repack_coalescing() {
    let tmp = TempDir::new("generic");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open local store");

    let mem = fill_pattern(1024 * 1024, 123);
    let (tree, _) = ExtentTree::write_full(&store, &mem, 256 * 1024, &[]).expect("write_full");
    let target = tree.root_blob();

    let rec_store = ProfileRecordingBlobStore::for_function_boot(store, target, "fn:edge", 7)
        .with_memory_tree(&tree);

    // Pause/resume recording works cleanly.
    rec_store.stop_recording();
    let _ = tree.read_bytes(&rec_store, 0, 4096).expect("paused read");
    assert!(rec_store.recorded_ranges().is_empty());

    rec_store.resume_recording();
    for &off in &[768 * 1024u64, 512 * 1024, 128 * 1024] {
        let _ = tree
            .read_bytes(&rec_store, off, 8192)
            .expect("recorded read");
    }
    assert!(rec_store.record_memory(256 * 1024, 4096));

    let (profile_id, profile) = rec_store
        .finish_and_store_profile()
        .expect("finish_and_store_profile");
    assert_eq!(profile.ranges.len(), 4);
    assert_eq!(profile.ranges[0].offset, 768 * 1024);
    assert_eq!(profile.ranges[1].offset, 512 * 1024);
    assert_eq!(profile.ranges[2].offset, 128 * 1024);
    assert_eq!(profile.ranges[3].offset, 256 * 1024);

    let inner_store = rec_store.into_inner();
    let loaded = BlobProfile::load_from(&inner_store, &profile_id).expect("reload profile");
    assert_eq!(loaded, profile);

    // Repack full snapshot with profile-driven layout -> all 4 hot ranges coalesce into ONE blob!
    let (repacked, _) = ExtentTree::write_full(
        &inner_store,
        &mem,
        256 * 1024,
        &loaded.memory_layout_order(),
    )
    .expect("repack");
    let inherited = loaded.inherit_for_child(repacked.root_blob());
    let prefetch = inherited
        .resolve_memory_prefetch(&repacked, None)
        .expect("resolve prefetch");
    let unique_blobs: HashSet<BlobId> = prefetch.iter().map(|r| r.blob_id).collect();
    assert_eq!(unique_blobs.len(), 1);
}

/// Review finding (low): no `HotSetHintIndex` (and no 0-byte hint data blob) is written when no
/// memory range fits `max_hot_set_bytes`.
#[test]
fn hot_set_hint_skipped_when_no_memory_range_fits() {
    let tmp = TempDir::new("hot-none");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open local store");
    let mem = fill_pattern(256 * 1024, 9);
    let (tree, _) = ExtentTree::write_full(&store, &mem, 256 * 1024, &[]).expect("write_full");
    let rec = ProfileRecordingBlobStore::for_function_boot(store, tree.root_blob(), "fn:big", 7);
    assert!(rec.record_memory(0, 64 * 1024));
    let before = rec.inner().list(None).expect("list").len();

    let artifacts = rec
        .finish_and_store_with_hot_set(rec.inner(), &tree, 4096)
        .expect("finish");
    assert!(artifacts.hot_set_hint_blob_id.is_none());
    assert!(artifacts.hot_set_hint.is_none());
    assert_eq!(
        rec.inner().list(None).expect("list").len(),
        before + 1,
        "only the profile blob may be written"
    );
}

/// Review finding (medium): `register_memory_tree` batches its reverse-map inserts. Registering a
/// tree with many runs per blob (twice) must still map a whole-blob read back to every run once,
/// in blob-offset order.
#[test]
fn register_memory_tree_maps_many_runs_per_blob() {
    let tmp = TempDir::new("many-runs");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open local store");
    let pages = 256u64;
    let mem = fill_pattern((pages * 4096) as usize, 11);
    let hot: Vec<(u64, u64)> = (0..pages)
        .rev()
        .filter(|p| p % 2 == 1)
        .map(|p| (p * 4096, 4096))
        .collect();
    let (tree, _) = ExtentTree::write_full(&store, &mem, 1024 * 1024, &hot).expect("write_full");
    let hot_blob = match tree.resolve_range(hot[0].0, 4096).expect("resolve")[0].source {
        rvisor_blob::ExtentSource::Blob { blob_id, .. } => blob_id,
        other => panic!("unexpected source {other:?}"),
    };

    let rec = ProfileRecordingBlobStore::for_function_boot(store, tree.root_blob(), "fn:runs", 7)
        .with_memory_tree(&tree);
    rec.register_memory_tree(&tree);
    let _ = rec.get(&hot_blob).expect("read hot blob");

    let ranges = rec.recorded_ranges();
    let got: Vec<u64> = ranges.iter().map(|r| r.offset).collect();
    let want: Vec<u64> = hot.iter().map(|&(off, _)| off).collect();
    assert_eq!(got, want);
    assert!(
        ranges
            .iter()
            .all(|r| r.len == 4096 && r.space == LogicalSpace::Memory)
    );
}
