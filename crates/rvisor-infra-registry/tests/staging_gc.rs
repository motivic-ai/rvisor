#![forbid(unsafe_code)]

//! Correctness, deterministic interleaving, and concurrent stress tests comparing the
//! sweep-to-staging-tier collector (`StagingGarbageCollector`, zero reservations) against the
//! existing grace-period + versioned-delete / unversioned-reservation collector
//! (`GarbageCollector`).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_LEAF_SIZE, IndexEnvelope, IndexKind,
    LeafManifest, LocalDirStore, MockS3Server, S3Config, S3Store, hash_data, hex_encode,
};
use rvisor_infra_registry::{
    BlobCollector, Clock, GarbageCollector, GcConfig, InMemoryLiveRootSource,
    InMemoryVolumeRootSource, LocalStagingTier, ManifestRegistry, ManualClock, RegistryError,
    StagingBlobStore, StagingGarbageCollector, StagingGcConfig, StagingUploadOutcome,
    StoreStagingTier, SystemClock, UploaderCheckOutcome, VolumeRoots, verify_reachable_closure,
};
use rvisor_protocol::JobId;

// -----------------------------------------------------------------------------
// Test Isolation Helpers
// -----------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-staging-gc-{prefix}-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn put_index_opaque(
    store: &dyn BlobStore,
    kind: IndexKind,
    refs: Vec<BlobId>,
    opaque_payload: &[u8],
) -> BlobId {
    let env = IndexEnvelope::new(kind, refs, opaque_payload.to_vec());
    let (id, _) = store.put_index(&env).expect("put_index");
    id
}

fn put_data_bytes(store: &dyn BlobStore, bytes: &[u8]) -> BlobId {
    let (id, _) = store.put_data(bytes).expect("put_data");
    id
}

fn test_staging_config(condemn_grace_ms: u64) -> StagingGcConfig {
    StagingGcConfig::new(0, 5_000, 1_000, condemn_grace_ms, 10_000).expect("valid staging config")
}

/// Poll `done()` until it returns `true` or `timeout` elapses, avoiding brittle fixed sleeps
/// on slower or loaded CI runners.
fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if done() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

// -----------------------------------------------------------------------------
// Deterministic Store Wrappers (ManualClock, Unversioned, Hookable)
// -----------------------------------------------------------------------------

/// Wraps a [`LocalDirStore`] so `put`/`head`/`list` use an injected [`ManualClock`] timestamp.
struct ManualClockStore {
    inner: Arc<LocalDirStore>,
    clock: Arc<ManualClock>,
    written_at: Mutex<HashMap<BlobId, u64>>,
}

impl ManualClockStore {
    fn new(inner: Arc<LocalDirStore>, clock: Arc<ManualClock>) -> Self {
        Self {
            inner,
            clock,
            written_at: Mutex::new(HashMap::new()),
        }
    }
}

impl BlobStore for ManualClockStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let mut meta = self.inner.put(id, data)?;
        let now = self.clock.now_unix_ms();
        meta.last_written_unix_ms = now;
        self.written_at.lock().unwrap().insert(*id, now);
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        let Some(mut meta) = self.inner.head(id)? else {
            return Ok(None);
        };
        if let Some(&ts) = self.written_at.lock().unwrap().get(id) {
            meta.last_written_unix_ms = ts;
        }
        Ok(Some(meta))
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        let deleted = self.inner.delete(id, expected_version)?;
        if deleted {
            self.written_at.lock().unwrap().remove(id);
        }
        Ok(deleted)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let mut items = self.inner.list(class)?;
        let map = self.written_at.lock().unwrap();
        for (id, meta) in &mut items {
            if let Some(&ts) = map.get(id) {
                meta.last_written_unix_ms = ts;
            }
        }
        Ok(items)
    }
}

/// Strips `version_id` from all operations to model an unversioned object store.
struct UnversionedStore<S: BlobStore> {
    inner: Arc<S>,
}

impl<S: BlobStore> UnversionedStore<S> {
    fn new(inner: Arc<S>) -> Self {
        Self { inner }
    }
}

impl<S: BlobStore> BlobStore for UnversionedStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let mut meta = self.inner.put(id, data)?;
        meta.version_id = None;
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        Ok(self.inner.head(id)?.map(|mut m| {
            m.version_id = None;
            m
        }))
    }

    fn delete(&self, id: &BlobId, _expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, None)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let mut items = self.inner.list(class)?;
        for (_, meta) in &mut items {
            meta.version_id = None;
        }
        Ok(items)
    }
}

type BlobHook = Box<dyn FnOnce(&BlobId) + Send>;

/// Hookable [`BlobStore`] wrapper for deterministic race/interleaving exploration.
struct HookableBlobStore<S: BlobStore> {
    inner: Arc<S>,
    before_put: Mutex<Option<BlobHook>>,
    after_get_not_found: Mutex<Option<BlobHook>>,
    before_delete: Mutex<Option<BlobHook>>,
}

impl<S: BlobStore> HookableBlobStore<S> {
    fn new(inner: Arc<S>) -> Self {
        Self {
            inner,
            before_put: Mutex::new(None),
            after_get_not_found: Mutex::new(None),
            before_delete: Mutex::new(None),
        }
    }

    fn set_before_put(&self, hook: BlobHook) {
        *self.before_put.lock().unwrap() = Some(hook);
    }

    fn set_after_get_not_found(&self, hook: BlobHook) {
        *self.after_get_not_found.lock().unwrap() = Some(hook);
    }

    fn set_before_delete(&self, hook: BlobHook) {
        *self.before_delete.lock().unwrap() = Some(hook);
    }
}

impl<S: BlobStore> BlobStore for HookableBlobStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let hook = self.before_put.lock().unwrap().take();
        if let Some(hook) = hook {
            hook(id);
        }
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let res = self.inner.get(id);
        if matches!(res, Err(BlobError::NotFound(_))) {
            let hook = self.after_get_not_found.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(id);
            }
        }
        res
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        let hook = self.before_delete.lock().unwrap().take();
        if let Some(hook) = hook {
            hook(id);
        }
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

fn s3_store_for_bucket(server: &MockS3Server, bucket: &str, versioned: bool) -> Arc<S3Store> {
    let mut cfg = S3Config::new(server.endpoint(), "us-east-1", bucket, "test-ak", "test-sk");
    cfg.versioned = versioned;
    Arc::new(S3Store::new(cfg).expect("create S3Store"))
}

// -----------------------------------------------------------------------------
// 1. End-to-End Lifecycle, Config Validation, Uploader Strategies & Fail-Closed
// -----------------------------------------------------------------------------

#[test]
fn staging_lifecycle_local_rename_and_store_tier() {
    // Validate StagingGcConfig invariant enforcement.
    assert!(StagingGcConfig::new(10_000, 5_000, 1_000, 0, 16_000).is_err());
    assert!(StagingGcConfig::new(10_000, 5_000, 1_000, 0, 16_001).is_ok());
    assert!(StagingGcConfig::new(0, 5_000, 1_000, 0, 6_000).is_err());
    assert!(StagingGcConfig::new(0, 5_000, 1_000, 0, 6_001).is_ok());

    for use_local_rename in [true, false] {
        let dir = TempDir::new(if use_local_rename {
            "lifecycle-local"
        } else {
            "lifecycle-store"
        });
        let t0 = SystemClock::current_unix_ms();
        let clock = Arc::new(ManualClock::new(t0));
        let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
        let live_roots = Arc::new(InMemoryLiveRootSource::new());
        let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

        let main_dir = Arc::new(LocalDirStore::open(dir.path().join("main")).unwrap());
        let staging_dir = Arc::new(LocalDirStore::open(dir.path().join("staging")).unwrap());

        let tier: Arc<dyn rvisor_infra_registry::StagingTier> = if use_local_rename {
            Arc::new(LocalStagingTier::with_clock(
                main_dir.clone(),
                staging_dir.clone(),
                clock.clone(),
            ))
        } else {
            let timed_main = Arc::new(ManualClockStore::new(main_dir.clone(), clock.clone()));
            let timed_staging = Arc::new(ManualClockStore::new(staging_dir.clone(), clock.clone()));
            Arc::new(StoreStagingTier::new(timed_main, timed_staging))
        };

        let store = StagingBlobStore::new(tier.clone());
        let cfg = test_staging_config(0);
        let gc = StagingGarbageCollector::new(
            cfg.clone(),
            registry.clone(),
            tier.clone(),
            live_roots.clone(),
            volume_roots.clone(),
            clock.clone(),
        )
        .expect("create staging gc");

        // Build live DAG + unreferenced garbage blobs.
        let live_data = put_data_bytes(&store, b"live-data-payload-0123456789abcdef");
        let live_ext = put_index_opaque(
            &store,
            IndexKind::ExtentTreeNode,
            vec![live_data],
            b"\xffopaque-ext",
        );
        let live_manifest = put_index_opaque(
            &store,
            IndexKind::Manifest,
            vec![live_ext],
            b"\x00opaque-manifest",
        );
        let vol_data = put_data_bytes(&store, b"volume-block-live");
        let vol_root = put_index_opaque(
            &store,
            IndexKind::VolumeTreeNode,
            vec![vol_data],
            b"opaque-vol",
        );

        let dead_bytes_a = b"dead-blob-for-resurrect-range-check-0123456789";
        let dead_a = put_data_bytes(&store, dead_bytes_a);
        let dead_b = put_data_bytes(&store, b"dead-blob-for-permanent-purge");
        let dead_idx = put_index_opaque(&store, IndexKind::ExtentTreeNode, vec![dead_b], b"dead");

        registry
            .register_template("tpl-1", live_manifest, 1)
            .unwrap();
        volume_roots.set_volume(
            "v1",
            VolumeRoots {
                root_index_blobs: vec![vol_root],
                unflushed_tail_blobs: vec![],
            },
        );

        // Fail-closed check: root source error aborts without condemning or deleting anything.
        live_roots.set_error(Some("shard unavailable".into()));
        assert!(matches!(
            gc.collect(),
            Err(RegistryError::RootSource {
                source: "live_jobs",
                ..
            })
        ));
        assert!(tier.main_store().head(&dead_a).unwrap().is_some());
        assert!(tier.staging_store().head(&dead_a).unwrap().is_none());
        live_roots.set_error(None);

        // Cycle 1: Condemns dead_a, dead_b, dead_idx to staging. Nothing permanently purged!
        clock.advance(1_000);
        let rep1 = gc.collect().expect("cycle 1");
        assert!(rep1.dangling_refs.is_empty());
        assert_eq!(rep1.condemned_count, 3);
        assert_eq!(rep1.purged_count, 0);
        assert_eq!(rep1.skipped_staging_grace_count, 3);
        assert!(tier.main_store().head(&dead_a).unwrap().is_none());
        assert!(tier.staging_store().head(&dead_a).unwrap().is_some());

        // Reading dead_a via StagingBlobStore::get_range resurrects it back to main!
        let slice = store.get_range(&dead_a, 5, 10).expect("get_range staging");
        assert_eq!(slice, &dead_bytes_a[5..15]);
        assert!(tier.main_store().head(&dead_a).unwrap().is_some());
        if use_local_rename {
            assert!(tier.staging_store().head(&dead_a).unwrap().is_none());
        } else {
            // StoreStagingTier::new defaults to lazy staging cleanup (cleaned by Phase 2).
            assert!(tier.staging_store().head(&dead_a).unwrap().is_some());
        }
        assert_eq!(store.stats().staging_resurrections, 1);

        // Out-of-bounds range returns OutOfBounds (not NotFound).
        assert!(matches!(
            store.get_range(&dead_a, 100, 5),
            Err(BlobError::OutOfBounds { .. })
        ));

        // Re-condemn dead_a and verify Strategy A (uploader_check_and_resurrect) resurrects it.
        clock.advance(1_000);
        let rep1b = gc.collect().expect("re-condemn dead_a");
        assert_eq!(rep1b.condemned_count, 1);
        assert_eq!(rep1b.purged_count, 0);
        assert!(tier.main_store().head(&dead_a).unwrap().is_none());

        assert!(matches!(
            store.uploader_check_and_resurrect(&dead_a).unwrap(),
            UploaderCheckOutcome::ResurrectedFromStaging(_)
        ));
        assert!(tier.main_store().head(&dead_a).unwrap().is_some());

        // Strategy B (upload_direct_on_main_miss): skips staging lookup on cold upload.
        let cold_bytes = b"brand-new-cold-upload";
        let cold_id = hash_data(cold_bytes);
        assert!(matches!(
            store
                .upload_direct_on_main_miss(&cold_id, cold_bytes)
                .unwrap(),
            StagingUploadOutcome::UploadedToMain(_)
        ));
        assert!(matches!(
            store
                .upload_direct_on_main_miss(&cold_id, cold_bytes)
                .unwrap(),
            StagingUploadOutcome::MainHit(_)
        ));
        // Pin dead_a & cold_id so they survive Cycle 2.
        let keep_manifest =
            put_index_opaque(&store, IndexKind::Manifest, vec![dead_a, cold_id], b"keep");
        live_roots.set_job_manifest(JobId::new(1, 1), keep_manifest);

        // Advance past staging_grace_ms: Cycle 2 permanently purges dead_b + dead_idx!
        clock.advance(cfg.staging_grace_ms + 2_000);
        let summary = gc.collect_summary().expect("cycle 2 summary");
        assert!(summary.dangling_refs.is_empty());
        assert_eq!(summary.reclaimed_count, 2);
        assert!(summary.reclaimed_bytes > 0);
        assert!(tier.staging_store().head(&dead_b).unwrap().is_none());
        assert!(tier.staging_store().head(&dead_idx).unwrap().is_none());

        // All live roots remain 100% reachable in `main`.
        let dangling =
            verify_reachable_closure(tier.main_store(), &[live_manifest, vol_root, keep_manifest])
                .expect("verify");
        assert!(
            dangling.is_empty(),
            "unexpected dangling refs: {dangling:?}"
        );
    }
}

// -----------------------------------------------------------------------------
// 2. Deterministic Interleaving (a): Unversioned Condemn vs Concurrent Re-Upload
// -----------------------------------------------------------------------------

#[test]
fn deterministic_unversioned_condemn_vs_concurrent_reupload() {
    let dir = TempDir::new("det-reupload");
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));

    let main_raw = Arc::new(LocalDirStore::open(dir.path().join("main")).unwrap());
    let staging_raw = Arc::new(LocalDirStore::open(dir.path().join("staging")).unwrap());
    let main_timed = Arc::new(ManualClockStore::new(main_raw, clock.clone()));
    let staging_timed = Arc::new(ManualClockStore::new(staging_raw, clock.clone()));
    let main_unv = Arc::new(UnversionedStore::new(main_timed));
    let staging_unv = Arc::new(UnversionedStore::new(staging_timed));
    let main_hooked = Arc::new(HookableBlobStore::new(main_unv.clone()));

    let tier = Arc::new(StoreStagingTier::new(
        main_hooked.clone(),
        staging_unv.clone(),
    ));
    let store = StagingBlobStore::new(tier.clone());
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    let cfg = test_staging_config(0);
    let gc = StagingGarbageCollector::new(
        cfg.clone(),
        registry.clone(),
        tier.clone(),
        live_roots.clone(),
        volume_roots.clone(),
        clock.clone(),
    )
    .unwrap();

    // Two aged unreferenced blobs:
    // - blob_reader: tested via reader fallback + resurrection right after the race
    // - blob_gc_save: untouched by any reader; saved by Cycle 2 Phase 2 resurrection!
    let payload_a = b"unversioned-reupload-race-reader-resurrect";
    let payload_b = b"unversioned-reupload-race-gc-resurrect";
    let blob_a = put_data_bytes(&*main_unv, payload_a);
    let blob_b = put_data_bytes(&*main_unv, payload_b);

    clock.advance(cfg.staging_grace_ms + 5_000);
    let mark1 = gc.mark().unwrap();
    assert!(!mark1.marked.contains(&blob_a));
    assert!(!mark1.marked.contains(&blob_b));

    // Inject concurrent unversioned re-upload + root commit right between `staging.put`
    // and `main.delete(id, None)` during Phase 1 condemn!
    let main_for_hook = main_unv.clone();
    let staging_for_hook = staging_unv.clone();
    let live_for_hook = live_roots.clone();
    let hook_fired = Arc::new(AtomicUsize::new(0));

    // Sub-case 1: first condemned blob re-uploaded right before `main.delete(id, None)`
    let m_a_slot: Arc<Mutex<Option<BlobId>>> = Arc::new(Mutex::new(None));
    {
        let main_h = main_for_hook.clone();
        let staging_h = staging_for_hook.clone();
        let live_h = live_for_hook.clone();
        let fired = hook_fired.clone();
        let m_slot = m_a_slot.clone();
        main_hooked.set_before_delete(Box::new(move |target_id| {
            // Confirm `staging.put` ALREADY happened strictly before `main.delete`!
            assert!(
                staging_h.head(target_id).unwrap().is_some(),
                "staging.put MUST complete strictly before main.delete"
            );
            // Concurrent uploader re-puts exact same bytes to unversioned `main` and commits root!
            let bytes = if *target_id == blob_a {
                payload_a.as_slice()
            } else {
                payload_b.as_slice()
            };
            main_h.put(target_id, bytes).expect("concurrent re-put");
            let manifest = put_index_opaque(&*main_h, IndexKind::Manifest, vec![*target_id], b"m");
            live_h.set_job_manifest(JobId::new(1, 10), manifest);
            *m_slot.lock().unwrap() = Some(manifest);
            fired.fetch_add(1, Ordering::SeqCst);
        }));
    }

    let rep1 = gc.sweep(&mark1).unwrap();
    assert_eq!(hook_fired.load(Ordering::SeqCst), 1);
    assert_eq!(rep1.condemned_count, 2);
    assert_eq!(rep1.purged_count, 0);

    let committed_manifest = m_a_slot.lock().unwrap().expect("hook committed manifest");
    let committed_blob = if live_roots.job_roots(JobId::new(1, 10)).is_some() {
        // Determine which of blob_a/blob_b the hook raced with (list order is sorted by BlobId).
        let env = IndexEnvelope::decode(&store.get(&committed_manifest).unwrap()).unwrap();
        env.refs[0]
    } else {
        unreachable!()
    };

    // Unversioned `main.delete` wiped `committed_blob` from `main` EVEN THOUGH uploader just put it!
    assert!(
        main_unv.head(&committed_blob).unwrap().is_none(),
        "unversioned main.delete wiped main copy"
    );
    // Yet the blob is 100% safe in `staging`!
    assert!(
        staging_unv.head(&committed_blob).unwrap().is_some(),
        "blob MUST survive in staging after unversioned condemn-vs-reupload race"
    );

    // Reader fetches via StagingBlobStore -> succeeds and resurrects back to `main`!
    let expected = if committed_blob == blob_a {
        payload_a.as_slice()
    } else {
        payload_b.as_slice()
    };
    assert_eq!(store.get(&committed_blob).unwrap(), expected);
    assert!(main_unv.head(&committed_blob).unwrap().is_some());
    // Default StoreStagingTier uses lazy staging cleanup; stale duplicate stays until Phase 2.
    assert!(staging_unv.head(&committed_blob).unwrap().is_some());

    // Now test the second blob WITHOUT any reader touching it: commit a root pointing to the
    // other condemned blob while it sits in staging, advance past staging_grace_ms, and verify
    // Cycle 2 resurrects it back to `main` instead of purging it!
    let other_blob = if committed_blob == blob_a {
        blob_b
    } else {
        blob_a
    };
    assert!(main_unv.head(&other_blob).unwrap().is_none());
    assert!(staging_unv.head(&other_blob).unwrap().is_some());
    let m2 = put_index_opaque(&*main_unv, IndexKind::Manifest, vec![other_blob], b"m2");
    live_roots.set_job_manifest(JobId::new(1, 11), m2);

    clock.advance(cfg.staging_grace_ms + 5_000);
    let rep2 = gc.collect().unwrap();
    assert!(rep2.dangling_refs.is_empty());
    assert_eq!(rep2.resurrected_marked_count, 1);
    assert_eq!(rep2.cleaned_duplicate_count, 1); // committed_blob duplicate cleaned
    assert_eq!(rep2.purged_count, 0);
    assert!(main_unv.head(&other_blob).unwrap().is_some());
    assert!(staging_unv.head(&committed_blob).unwrap().is_none());

    // Cycle 3 cleans the deferred staging duplicate of `other_blob` after confirming it in `main`.
    let rep3 = gc.collect().unwrap();
    assert!(rep3.dangling_refs.is_empty());
    assert_eq!(rep3.cleaned_duplicate_count, 1);
    assert_eq!(rep3.purged_count, 0);
    assert!(staging_unv.head(&other_blob).unwrap().is_none());
    assert!(
        verify_reachable_closure(&*main_unv, &[committed_manifest, m2])
            .unwrap()
            .is_empty()
    );
}

// -----------------------------------------------------------------------------
// 3. Deterministic Interleaving (b): Unversioned Condemn vs Dedupe `main.head` Hit
// -----------------------------------------------------------------------------

#[test]
fn deterministic_unversioned_condemn_vs_dedupe_head_hit_and_commit() {
    let dir = TempDir::new("det-dedupe-head");
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));

    let main_raw = Arc::new(LocalDirStore::open(dir.path().join("main")).unwrap());
    let staging_raw = Arc::new(LocalDirStore::open(dir.path().join("staging")).unwrap());
    let main_unv = Arc::new(UnversionedStore::new(Arc::new(ManualClockStore::new(
        main_raw,
        clock.clone(),
    ))));
    let staging_unv = Arc::new(UnversionedStore::new(Arc::new(ManualClockStore::new(
        staging_raw,
        clock.clone(),
    ))));
    let main_hooked = Arc::new(HookableBlobStore::new(main_unv.clone()));

    let tier = Arc::new(StoreStagingTier::new(
        main_hooked.clone(),
        staging_unv.clone(),
    ));
    let store = StagingBlobStore::new(tier.clone());
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    let cfg = test_staging_config(0);
    let gc = StagingGarbageCollector::new(
        cfg.clone(),
        registry.clone(),
        tier.clone(),
        live_roots.clone(),
        volume_roots.clone(),
        clock.clone(),
    )
    .unwrap();

    let payload = b"aged-deduped-blob-seen-by-main-head-right-before-condemn-delete";
    let blob = put_data_bytes(&*main_unv, payload);

    clock.advance(cfg.staging_grace_ms + 5_000);
    let mark1 = gc.mark().unwrap();
    assert!(!mark1.marked.contains(&blob));

    // Right before Phase 1 calls `main.delete(blob, None)`, an uploader calls `main.head(&blob)`,
    // sees `Some(_)` (dedupe hit -> skips uploading `blob`!), and commits a manifest referencing it!
    let manifest_slot: Arc<Mutex<Option<BlobId>>> = Arc::new(Mutex::new(None));
    {
        let main_h = main_unv.clone();
        let live_h = live_roots.clone();
        let m_slot = manifest_slot.clone();
        main_hooked.set_before_delete(Box::new(move |id| {
            assert_eq!(*id, blob);
            assert!(
                main_h.head(id).unwrap().is_some(),
                "uploader observes dedupe hit in main right before main.delete"
            );
            let m = put_index_opaque(&*main_h, IndexKind::Manifest, vec![*id], b"dedupe-m");
            live_h.set_job_manifest(JobId::new(2, 1), m);
            *m_slot.lock().unwrap() = Some(m);
        }));
    }

    let rep1 = gc.sweep(&mark1).unwrap();
    assert_eq!(rep1.condemned_count, 1);
    assert_eq!(rep1.purged_count, 0);
    assert!(main_unv.head(&blob).unwrap().is_none());
    assert!(staging_unv.head(&blob).unwrap().is_some());

    // Reader immediately succeeds via staging fallback + resurrection!
    assert_eq!(store.get(&blob).unwrap(), payload);
    assert!(main_unv.head(&blob).unwrap().is_some());

    // Subsequent GC preserves the manifest and resurrected blob across arbitrary time advances.
    let m = manifest_slot.lock().unwrap().unwrap();
    clock.advance(cfg.staging_grace_ms * 3);
    let rep2 = gc.collect().unwrap();
    assert!(rep2.dangling_refs.is_empty());
    assert_eq!(rep2.condemned_count, 0);
    assert_eq!(rep2.purged_count, 0);
    assert!(
        verify_reachable_closure(&*main_unv, &[m])
            .unwrap()
            .is_empty()
    );
}

// -----------------------------------------------------------------------------
// 4. Deterministic Interleaving (c): Phase 2 `staging.delete` vs Concurrent Resurrect
//    + Concurrent Reader Migration-Epoch Retry
// -----------------------------------------------------------------------------

#[test]
fn deterministic_phase2_staging_delete_vs_concurrent_resurrect() {
    let dir = TempDir::new("det-phase2-race");
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));

    let main_raw = Arc::new(LocalDirStore::open(dir.path().join("main")).unwrap());
    let staging_raw = Arc::new(LocalDirStore::open(dir.path().join("staging")).unwrap());
    let main_unv = Arc::new(UnversionedStore::new(Arc::new(ManualClockStore::new(
        main_raw,
        clock.clone(),
    ))));
    let staging_unv = Arc::new(UnversionedStore::new(Arc::new(ManualClockStore::new(
        staging_raw,
        clock.clone(),
    ))));
    let main_hooked = Arc::new(HookableBlobStore::new(main_unv.clone()));
    let staging_hooked = Arc::new(HookableBlobStore::new(staging_unv.clone()));

    let tier = Arc::new(StoreStagingTier::new(
        main_hooked.clone(),
        staging_hooked.clone(),
    ));
    let store = Arc::new(StagingBlobStore::new(tier.clone()));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    let cfg = test_staging_config(0);
    let gc = Arc::new(
        StagingGarbageCollector::new(
            cfg.clone(),
            registry.clone(),
            tier.clone(),
            live_roots.clone(),
            volume_roots.clone(),
            clock.clone(),
        )
        .unwrap(),
    );

    // Interleaving C1: Reader calls `resurrect`, finishes `staging.get`, and pauses RIGHT
    // BEFORE `main.put` while Phase 2 runs `staging.delete(id, None)`!
    let payload1 = b"phase2-delete-after-resurrect-staging-get";
    let blob1 = put_data_bytes(&*main_unv, payload1);
    clock.advance(1_000);
    assert_eq!(gc.collect().unwrap().condemned_count, 1);
    clock.advance(cfg.staging_grace_ms + 5_000);

    let (got_staging_tx, got_staging_rx) = std::sync::mpsc::channel::<()>();
    let (resume_put_tx, resume_put_rx) = std::sync::mpsc::channel::<()>();
    main_hooked.set_before_put(Box::new(move |_| {
        got_staging_tx.send(()).unwrap();
        resume_put_rx.recv().unwrap();
    }));

    let store_t = store.clone();
    let reader_handle = thread::spawn(move || store_t.get(&blob1).expect("resurrect must succeed"));

    // Wait until reader has read `blob1` from staging and is paused right before `main.put`.
    got_staging_rx.recv().unwrap();

    // Phase 2 runs to completion and permanently deletes `blob1` from `staging`!
    let rep_p2 = gc.collect().unwrap();
    assert_eq!(rep_p2.purged_count, 1);
    assert!(staging_unv.head(&blob1).unwrap().is_none());

    // Reader resumes `main.put`: `blob1` is now durable in `main` and reader returns exact bytes!
    resume_put_tx.send(()).unwrap();
    assert_eq!(reader_handle.join().unwrap(), payload1);
    assert_eq!(main_unv.get(&blob1).unwrap(), payload1);

    // Interleaving C2: Phase 2 passes `main.head` check (`None`) and pauses RIGHT BEFORE
    // `staging.delete`; meanwhile a concurrent uploader resurrects `blob2` into `main`!
    let m1 = put_index_opaque(&*main_unv, IndexKind::Manifest, vec![blob1], b"pin1");
    live_roots.set_job_manifest(JobId::new(3, 1), m1);
    let payload2 = b"phase2-delete-after-main-head-check";
    let blob2 = put_data_bytes(&*main_unv, payload2);
    clock.advance(1_000);
    assert_eq!(gc.collect().unwrap().condemned_count, 1);
    clock.advance(cfg.staging_grace_ms + 5_000);

    let store_for_hook = store.clone();
    let main_for_hook = main_unv.clone();
    staging_hooked.set_before_delete(Box::new(move |id| {
        if *id == blob2 {
            // Concurrent uploader resurrects blob2 directly into main right before staging.delete!
            let bytes = store_for_hook.get(id).expect("resurrect before delete");
            assert_eq!(bytes, payload2);
            assert!(main_for_hook.head(id).unwrap().is_some());
        }
    }));

    let _rep_c2 = gc.collect().unwrap();
    // `main` MUST remain intact after Phase 2's `staging.delete` finishes!
    assert_eq!(main_unv.get(&blob2).unwrap(), payload2);
    assert!(staging_unv.head(&blob2).unwrap().is_none());

    // Interleaving C3: Deterministic concurrent-reader migration_epoch retry (explicit eager-del)!
    // Reader B misses `main`, pauses inside `after_get_not_found` BEFORE checking `staging`.
    // Meanwhile Reader A resurrects `blob3` via an eager-delete tier (writes `main`, bumps
    // `migration_epoch`, deletes `staging`). Reader B then resumes, misses `staging`, sees
    // `migration_epoch` advanced, retries `main`, and SUCCEEDS with zero spurious 404!
    let eager_tier = Arc::new(StoreStagingTier::with_eager_staging_delete(
        main_hooked.clone(),
        staging_hooked.clone(),
        true,
    ));
    let eager_store = Arc::new(StagingBlobStore::new(eager_tier));
    let payload3 = b"concurrent-reader-migration-epoch-retry";
    let blob3 = put_data_bytes(&*main_unv, payload3);
    let m2 = put_index_opaque(
        &*main_unv,
        IndexKind::Manifest,
        vec![blob1, blob2],
        b"pin12",
    );
    live_roots.set_job_manifest(JobId::new(3, 2), m2);
    clock.advance(1_000);
    assert_eq!(gc.collect().unwrap().condemned_count, 1);
    assert!(main_unv.head(&blob3).unwrap().is_none());
    assert!(staging_unv.head(&blob3).unwrap().is_some());

    let store_a = eager_store.clone();
    let main_a = main_unv.clone();
    let staging_a = staging_unv.clone();
    main_hooked.set_after_get_not_found(Box::new(move |id| {
        assert_eq!(*id, blob3);
        // Reader A completely migrates blob3 from staging -> main while Reader B is paused
        // between its `main` miss and its `staging` lookup!
        assert_eq!(store_a.get(id).expect("Reader A resurrect"), payload3);
        assert!(main_a.head(id).unwrap().is_some());
        assert!(staging_a.head(id).unwrap().is_none());
    }));

    // Reader B must retry `main` via `migration_epoch` and NEVER return a spurious `NotFound`!
    assert_eq!(
        eager_store
            .get(&blob3)
            .expect("Reader B must catch concurrent resurrection via migration_epoch"),
        payload3
    );
    assert!(main_unv.head(&blob3).unwrap().is_some());
}

// -----------------------------------------------------------------------------
// 5. Deterministic Interleaving (d): Marked Data & Index Blobs Found in Staging
//    (Plus Lazy Staging Cleanup Mode)
// -----------------------------------------------------------------------------

#[test]
fn deterministic_phase2_resurrects_marked_blobs_and_lazy_cleanup() {
    for eager_delete in [true, false] {
        let dir = TempDir::new(if eager_delete {
            "marked-staging-eager"
        } else {
            "marked-staging-lazy"
        });
        let t0 = SystemClock::current_unix_ms();
        let clock = Arc::new(ManualClock::new(t0));

        let main_raw = Arc::new(LocalDirStore::open(dir.path().join("main")).unwrap());
        let staging_raw = Arc::new(LocalDirStore::open(dir.path().join("staging")).unwrap());
        let main_timed = Arc::new(ManualClockStore::new(main_raw, clock.clone()));
        let staging_timed = Arc::new(ManualClockStore::new(staging_raw, clock.clone()));

        let tier = Arc::new(StoreStagingTier::with_eager_staging_delete(
            main_timed.clone(),
            staging_timed.clone(),
            eager_delete,
        ));
        let store = StagingBlobStore::new(tier.clone());
        let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
        let live_roots = Arc::new(InMemoryLiveRootSource::new());
        let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

        let cfg = test_staging_config(0);
        let gc = StagingGarbageCollector::new(
            cfg.clone(),
            registry.clone(),
            tier.clone(),
            live_roots.clone(),
            volume_roots.clone(),
            clock.clone(),
        )
        .unwrap();

        // Put a data blob + index blob into `main`, then condemn BOTH into `staging`!
        let d_leaf = put_data_bytes(&*main_timed, b"marked-data-sitting-in-staging");
        let idx_node = put_index_opaque(
            &*main_timed,
            IndexKind::ExtentTreeNode,
            vec![d_leaf],
            b"marked-index-sitting-in-staging",
        );
        let d_dup = put_data_bytes(&*main_timed, b"marked-duplicate-in-both-tiers");
        let d_dead = put_data_bytes(&*main_timed, b"genuinely-dead-in-staging");

        clock.advance(1_000);
        let rep1 = gc.collect().unwrap();
        assert_eq!(rep1.condemned_count, 4);

        // Resurrect d_dup via reader: in lazy mode it leaves a stale copy in staging!
        assert_eq!(
            store.get(&d_dup).unwrap(),
            b"marked-duplicate-in-both-tiers"
        );
        if eager_delete {
            assert!(staging_timed.head(&d_dup).unwrap().is_none());
        } else {
            assert!(staging_timed.head(&d_dup).unwrap().is_some());
        }

        // Now commit a root referencing `idx_node` (in staging!) and `d_dup` (in main + maybe staging),
        // and advance clock 10x past `staging_grace_ms`!
        let root_manifest = put_index_opaque(
            &*main_timed,
            IndexKind::Manifest,
            vec![idx_node, d_dup],
            b"root-manifest",
        );
        registry
            .register_template("revived", root_manifest, 1)
            .unwrap();
        clock.advance(cfg.staging_grace_ms * 10);

        // Cycle 2:
        // - mark() reads `idx_node` from staging and resurrects it to main!
        // - Phase 2 finds `d_leaf` in staging (even at 10x staging_grace_ms!), sees it is MARKED,
        //   and resurrects it back to main instead of purging!
        // - Phase 2 purges ONLY `d_dead`!
        let rep2 = gc.collect().unwrap();
        assert!(rep2.dangling_refs.is_empty());
        assert_eq!(rep2.resurrected_marked_count, 1); // d_leaf (idx_node was already resurrected in mark())
        assert_eq!(rep2.purged_count, 1); // d_dead only
        assert!(main_timed.head(&idx_node).unwrap().is_some());
        assert!(main_timed.head(&d_leaf).unwrap().is_some());
        assert!(main_timed.head(&d_dup).unwrap().is_some());
        assert!(main_timed.head(&d_dead).unwrap().is_none());

        if eager_delete {
            assert!(staging_timed.list(None).unwrap().is_empty());
        } else {
            // Stale copies of idx_node and d_dup in staging were cleaned as duplicates in Cycle 2;
            // d_leaf's staging duplicate is deferred to Cycle 3 once Phase 1 observes it in main!
            assert_eq!(rep2.cleaned_duplicate_count, 2);
            assert!(staging_timed.head(&d_leaf).unwrap().is_some());
            let rep3 = gc.collect().unwrap();
            assert!(rep3.dangling_refs.is_empty());
            assert_eq!(rep3.cleaned_duplicate_count, 1);
            assert_eq!(rep3.purged_count, 0);
            assert!(staging_timed.list(None).unwrap().is_empty());
        }
        assert!(
            verify_reachable_closure(&*main_timed, &[root_manifest])
                .unwrap()
                .is_empty()
        );
    }
}

// -----------------------------------------------------------------------------
// 6. Local Atomic Rename Concurrent Stress (Uploaders + Readers + Staging GC)
// -----------------------------------------------------------------------------

#[test]
fn local_atomic_rename_concurrent_reupload_and_read_stress() {
    let dir = TempDir::new("local-rename-stress");
    let main_dir = Arc::new(LocalDirStore::open(dir.path().join("main")).unwrap());
    let staging_dir = Arc::new(LocalDirStore::open(dir.path().join("staging")).unwrap());
    let clock = Arc::new(SystemClock);

    let tier = Arc::new(LocalStagingTier::new(main_dir.clone(), staging_dir.clone()));
    let store = Arc::new(StagingBlobStore::new(tier.clone()));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    // CI-safe real-clock grace windows (450 ms > 150 + 50 ms, plus 50 ms condemn grace).
    let cfg = StagingGcConfig::new(0, 150, 50, 50, 450).unwrap();
    let gc = Arc::new(
        StagingGarbageCollector::new(
            cfg.clone(),
            registry.clone(),
            tier.clone(),
            live_roots.clone(),
            volume_roots.clone(),
            clock,
        )
        .unwrap(),
    );

    let pool: Arc<Vec<(BlobId, Vec<u8>)>> = Arc::new(
        (0..24)
            .map(|i| {
                let data = format!("local-rename-shared-blob-{i:04}-payload").into_bytes();
                let id = put_data_bytes(&*main_dir, &data);
                (id, data)
            })
            .collect(),
    );

    // Register one pinned template root so readers also continuously verify permanently live data.
    let pinned_data = put_data_bytes(&*main_dir, b"local-rename-pinned-template-leaf");
    let pinned_manifest = put_index_opaque(
        &*main_dir,
        IndexKind::Manifest,
        vec![pinned_data],
        b"pinned",
    );
    registry
        .register_template("pinned-stress", pinned_manifest, 1)
        .unwrap();

    // Let initial pool age past condemn_grace_ms so GC starts condemning right away.
    thread::sleep(Duration::from_millis(cfg.condemn_grace_ms + 25));

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(7)); // 4 uploaders + 2 readers + 1 GC
    let uploads_completed = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();

    // 4 concurrent uploaders using ZERO reservations, mixing Strategy A, Strategy B, and raw put!
    for t_idx in 0..4usize {
        let store = store.clone();
        let main_dir = main_dir.clone();
        let live_roots = live_roots.clone();
        let pool = pool.clone();
        let stop = stop.clone();
        let barrier = barrier.clone();
        let uploads = uploads_completed.clone();

        handles.push(thread::spawn(move || {
            barrier.wait();
            let mut seq = 0u64;
            while !stop.load(Ordering::Relaxed) {
                seq += 1;
                let job_id = JobId::new(20, t_idx as u64);
                let (reuse_id, reuse_bytes) = &pool[(seq as usize + t_idx) % pool.len()];

                match seq % 3 {
                    0 => {
                        store
                            .upload_with_staging_check(reuse_id, reuse_bytes)
                            .expect("strategy A");
                    }
                    1 => {
                        store
                            .upload_direct_on_main_miss(reuse_id, reuse_bytes)
                            .expect("strategy B");
                    }
                    _ => {
                        main_dir.put(reuse_id, reuse_bytes).expect("raw re-put");
                    }
                }

                let unique = format!("local-unique-{t_idx}-{seq}");
                let dirty_id = put_data_bytes(&*store, unique.as_bytes());
                let manifest_id = put_index_opaque(
                    &*store,
                    IndexKind::Manifest,
                    vec![*reuse_id, dirty_id],
                    b"local-stress-manifest",
                );
                live_roots.set_job_manifest(job_id, manifest_id);
                uploads.fetch_add(1, Ordering::Relaxed);
                if seq.is_multiple_of(7) {
                    live_roots.remove_job(job_id);
                }
                thread::sleep(Duration::from_millis(2));
            }
        }));
    }

    // 2 concurrent readers fetching both the pinned template and live job closures via StagingBlobStore.
    let reads_completed = Arc::new(AtomicUsize::new(0));
    for _ in 0..2 {
        let store = store.clone();
        let live_roots = live_roots.clone();
        let stop = stop.clone();
        let barrier = barrier.clone();
        let reads = reads_completed.clone();

        handles.push(thread::spawn(move || {
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                // Pinned template root must ALWAYS be readable.
                assert_eq!(
                    store.get(&pinned_data).expect("pinned blob readable"),
                    b"local-rename-pinned-template-leaf"
                );
                reads.fetch_add(1, Ordering::Relaxed);

                let snapshot = live_roots.snapshot_all();
                for (job, roots) in snapshot {
                    for root in roots {
                        let raw = match store.get(&root) {
                            Ok(b) => b,
                            Err(BlobError::NotFound(_)) => {
                                // Only fail if the job/root is STILL live in `live_roots`!
                                let still_live = live_roots
                                    .job_roots(job)
                                    .is_some_and(|r| r.contains(&root));
                                assert!(
                                    !still_live,
                                    "live job root {root:?} missing while still rooted in {job:?}"
                                );
                                continue;
                            }
                            Err(err) => panic!("unexpected read error on root: {err}"),
                        };
                        if let Ok((_, refs)) = IndexEnvelope::parse_refs(&raw) {
                            for child in refs {
                                match store.get(&child) {
                                    Ok(bytes) => {
                                        assert!(!bytes.is_empty());
                                        reads.fetch_add(1, Ordering::Relaxed);
                                    }
                                    Err(BlobError::NotFound(_)) => {
                                        let still_live = live_roots
                                            .job_roots(job)
                                            .is_some_and(|r| r.contains(&root));
                                        assert!(
                                            !still_live,
                                            "live child {child:?} missing while root {root:?} still rooted in {job:?}"
                                        );
                                    }
                                    Err(err) => panic!("unexpected read error on child: {err}"),
                                }
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
        }));
    }

    // 1 concurrent StagingGarbageCollector thread.
    let gc_cycles = Arc::new(AtomicUsize::new(0));
    let condemned_total = Arc::new(AtomicUsize::new(0));
    let purged_total = Arc::new(AtomicUsize::new(0));
    let gc_handle = {
        let gc = gc.clone();
        let store = store.clone();
        let live_roots = live_roots.clone();
        let stop = stop.clone();
        let barrier = barrier.clone();
        let cycles = gc_cycles.clone();
        let condemned = condemned_total.clone();
        let purged = purged_total.clone();

        thread::spawn(move || {
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let rep = gc.collect().expect("staging gc collect");
                assert!(
                    rep.dangling_refs.is_empty(),
                    "dangling refs during local rename stress: {:?}",
                    rep.dangling_refs
                );
                cycles.fetch_add(1, Ordering::Relaxed);
                condemned.fetch_add(rep.condemned_count, Ordering::Relaxed);
                purged.fetch_add(rep.purged_count, Ordering::Relaxed);

                let roots: Vec<BlobId> = live_roots
                    .snapshot_all()
                    .into_iter()
                    .flat_map(|(_, r)| r)
                    .collect();
                let dangling = verify_reachable_closure(&*store, &roots).expect("verify");
                assert!(dangling.is_empty(), "live job dangling refs: {dangling:?}");
                thread::sleep(Duration::from_millis(4));
            }
        })
    };

    wait_until(Duration::from_secs(10), || {
        gc_cycles.load(Ordering::Relaxed) >= 8
            && uploads_completed.load(Ordering::Relaxed) >= 40
            && reads_completed.load(Ordering::Relaxed) >= 20
    });
    stop.store(true, Ordering::Relaxed);

    for h in handles {
        h.join().expect("worker join");
    }
    gc_handle.join().expect("gc join");

    // Final sweep after condemn_grace_ms + staging_grace_ms reclaims condemned garbage.
    thread::sleep(Duration::from_millis(cfg.condemn_grace_ms + 30));
    let rep_c = gc.collect().expect("final condemn");
    assert!(rep_c.dangling_refs.is_empty());
    thread::sleep(Duration::from_millis(cfg.staging_grace_ms + 50));
    let rep_p = gc.collect().expect("final purge");
    assert!(rep_p.dangling_refs.is_empty());

    let total_condemned =
        condemned_total.load(Ordering::Relaxed) + rep_c.condemned_count + rep_p.condemned_count;
    let total_purged =
        purged_total.load(Ordering::Relaxed) + rep_c.purged_count + rep_p.purged_count;
    assert!(total_condemned > 0, "expected condemned blobs");
    assert!(total_purged > 0, "expected permanently purged blobs");
    assert!(
        reads_completed.load(Ordering::Relaxed) > 0,
        "expected reader verifications"
    );
}

// -----------------------------------------------------------------------------
// 7. Unversioned Concurrent Stress: BOTH Collectors Side-by-Side
// -----------------------------------------------------------------------------

#[test]
fn unversioned_concurrent_stress_current_vs_staging() {
    // 7a. Current GarbageCollector (requires reserve_blobs / release_reservation on unversioned store)
    {
        let dir = TempDir::new("unv-stress-current");
        let raw = Arc::new(LocalDirStore::open(dir.path().join("blobs")).unwrap());
        let store = Arc::new(UnversionedStore::new(raw));
        let clock = Arc::new(SystemClock);
        let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
        let live_roots = Arc::new(InMemoryLiveRootSource::new());
        let volume_roots = Arc::new(InMemoryVolumeRootSource::new());
        let cfg = GcConfig::new(100, 150, 50, 450).unwrap();
        let gc = Arc::new(
            GarbageCollector::new(
                cfg.clone(),
                registry.clone(),
                store.clone(),
                live_roots.clone(),
                volume_roots,
                clock,
            )
            .unwrap(),
        );

        let pool: Arc<Vec<(BlobId, Vec<u8>)>> = Arc::new(
            (0..20)
                .map(|i| {
                    let b = format!("unv-cur-shared-{i}").into_bytes();
                    let id = put_data_bytes(&*store, &b);
                    (id, b)
                })
                .collect(),
        );
        thread::sleep(Duration::from_millis(cfg.grace_period_g_ms + 40));

        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(5));
        let uploads = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for t_idx in 0..4usize {
            let store = store.clone();
            let registry = registry.clone();
            let live_roots = live_roots.clone();
            let pool = pool.clone();
            let stop = stop.clone();
            let barrier = barrier.clone();
            let uploads = uploads.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                let mut seq = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    seq += 1;
                    let job_id = JobId::new(30, t_idx as u64);
                    let (reuse_id, reuse_bytes) = &pool[(seq as usize + t_idx) % pool.len()];
                    let dirty_bytes = format!("cur-{t_idx}-{seq}").into_bytes();
                    let dirty_id = hash_data(&dirty_bytes);
                    let m_env = IndexEnvelope::new(
                        IndexKind::Manifest,
                        vec![*reuse_id, dirty_id],
                        b"cur".to_vec(),
                    );
                    let m_bytes = m_env.encode().unwrap();
                    let m_id = rvisor_blob::hash_index(&m_bytes);

                    // Reserve all blobs referenced by the upcoming manifest before head/put!
                    let res = registry
                        .reserve_blobs(&[*reuse_id, dirty_id, m_id], 5_000)
                        .unwrap();
                    if store.head(reuse_id).unwrap().is_none() {
                        store.put(reuse_id, reuse_bytes).unwrap();
                    }
                    store.put(&dirty_id, &dirty_bytes).unwrap();
                    store.put(&m_id, &m_bytes).unwrap();
                    live_roots.set_job_manifest(job_id, m_id);
                    registry.release_reservation(res).unwrap();
                    uploads.fetch_add(1, Ordering::Relaxed);
                    if seq.is_multiple_of(9) {
                        live_roots.remove_job(job_id);
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }));
        }

        let gc_cycles = Arc::new(AtomicUsize::new(0));
        let deleted = Arc::new(AtomicUsize::new(0));
        let gc_h = {
            let gc = gc.clone();
            let store = store.clone();
            let live_roots = live_roots.clone();
            let stop = stop.clone();
            let barrier = barrier.clone();
            let cycles = gc_cycles.clone();
            let deleted = deleted.clone();
            thread::spawn(move || {
                barrier.wait();
                while !stop.load(Ordering::Relaxed) {
                    let rep = gc.collect().unwrap();
                    assert!(rep.dangling_refs.is_empty());
                    cycles.fetch_add(1, Ordering::Relaxed);
                    deleted.fetch_add(rep.deleted_count, Ordering::Relaxed);
                    let roots: Vec<BlobId> = live_roots
                        .snapshot_all()
                        .into_iter()
                        .flat_map(|(_, r)| r)
                        .collect();
                    assert!(
                        verify_reachable_closure(&*store, &roots)
                            .unwrap()
                            .is_empty()
                    );
                    thread::sleep(Duration::from_millis(4));
                }
            })
        };

        wait_until(Duration::from_secs(10), || {
            gc_cycles.load(Ordering::Relaxed) >= 6 && uploads.load(Ordering::Relaxed) >= 30
        });
        stop.store(true, Ordering::Relaxed);
        for h in handles {
            h.join().unwrap();
        }
        gc_h.join().unwrap();
        thread::sleep(Duration::from_millis(cfg.grace_period_g_ms + 50));
        let final_rep = gc.collect().unwrap();
        assert!(final_rep.dangling_refs.is_empty());
        assert!(deleted.load(Ordering::Relaxed) + final_rep.deleted_count > 0);
    }

    // 7b. StagingGarbageCollector on UnversionedStore with ZERO reservations (default lazy-del)!
    {
        let dir = TempDir::new("unv-stress-staging");
        let main_unv = Arc::new(UnversionedStore::new(Arc::new(
            LocalDirStore::open(dir.path().join("main")).unwrap(),
        )));
        let staging_unv = Arc::new(UnversionedStore::new(Arc::new(
            LocalDirStore::open(dir.path().join("staging")).unwrap(),
        )));
        let tier = Arc::new(StoreStagingTier::new(main_unv.clone(), staging_unv.clone()));
        assert!(!tier.delete_staging_on_resurrect());
        let store = Arc::new(StagingBlobStore::new(tier.clone()));
        let clock = Arc::new(SystemClock);
        let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
        let live_roots = Arc::new(InMemoryLiveRootSource::new());
        let volume_roots = Arc::new(InMemoryVolumeRootSource::new());
        let cfg = StagingGcConfig::new(0, 150, 50, 50, 450).unwrap();
        let gc = Arc::new(
            StagingGarbageCollector::new(
                cfg.clone(),
                registry.clone(),
                tier.clone(),
                live_roots.clone(),
                volume_roots,
                clock,
            )
            .unwrap(),
        );

        let pool: Arc<Vec<(BlobId, Vec<u8>)>> = Arc::new(
            (0..20)
                .map(|i| {
                    let b = format!("unv-stg-shared-{i}").into_bytes();
                    let id = put_data_bytes(&*main_unv, &b);
                    (id, b)
                })
                .collect(),
        );
        thread::sleep(Duration::from_millis(cfg.condemn_grace_ms + 25));

        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(5));
        let uploads = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for t_idx in 0..4usize {
            let store = store.clone();
            let live_roots = live_roots.clone();
            let pool = pool.clone();
            let stop = stop.clone();
            let barrier = barrier.clone();
            let uploads = uploads.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                let mut seq = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    seq += 1;
                    let job_id = JobId::new(31, t_idx as u64);
                    let (reuse_id, reuse_bytes) = &pool[(seq as usize + t_idx) % pool.len()];
                    // ZERO reservations!
                    if seq.is_multiple_of(2) {
                        store
                            .upload_with_staging_check(reuse_id, reuse_bytes)
                            .unwrap();
                    } else {
                        store
                            .upload_direct_on_main_miss(reuse_id, reuse_bytes)
                            .unwrap();
                    }
                    let dirty_id = put_data_bytes(&*store, format!("stg-{t_idx}-{seq}").as_bytes());
                    let m = put_index_opaque(
                        &*store,
                        IndexKind::Manifest,
                        vec![*reuse_id, dirty_id],
                        b"stg",
                    );
                    live_roots.set_job_manifest(job_id, m);
                    uploads.fetch_add(1, Ordering::Relaxed);
                    if seq.is_multiple_of(9) {
                        live_roots.remove_job(job_id);
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }));
        }

        let gc_cycles = Arc::new(AtomicUsize::new(0));
        let purged = Arc::new(AtomicUsize::new(0));
        let gc_h = {
            let gc = gc.clone();
            let store = store.clone();
            let live_roots = live_roots.clone();
            let stop = stop.clone();
            let barrier = barrier.clone();
            let cycles = gc_cycles.clone();
            let purged = purged.clone();
            thread::spawn(move || {
                barrier.wait();
                while !stop.load(Ordering::Relaxed) {
                    let rep = gc.collect().unwrap();
                    assert!(rep.dangling_refs.is_empty());
                    cycles.fetch_add(1, Ordering::Relaxed);
                    purged.fetch_add(rep.purged_count, Ordering::Relaxed);
                    let roots: Vec<BlobId> = live_roots
                        .snapshot_all()
                        .into_iter()
                        .flat_map(|(_, r)| r)
                        .collect();
                    assert!(
                        verify_reachable_closure(&*store, &roots)
                            .unwrap()
                            .is_empty()
                    );
                    thread::sleep(Duration::from_millis(4));
                }
            })
        };

        wait_until(Duration::from_secs(10), || {
            gc_cycles.load(Ordering::Relaxed) >= 6 && uploads.load(Ordering::Relaxed) >= 30
        });
        stop.store(true, Ordering::Relaxed);
        for h in handles {
            h.join().unwrap();
        }
        gc_h.join().unwrap();
        thread::sleep(Duration::from_millis(cfg.condemn_grace_ms + 30));
        let r1 = gc.collect().unwrap();
        assert!(r1.dangling_refs.is_empty());
        thread::sleep(Duration::from_millis(cfg.staging_grace_ms + 50));
        let r2 = gc.collect().unwrap();
        assert!(r2.dangling_refs.is_empty());
        assert!(purged.load(Ordering::Relaxed) + r2.purged_count > 0);
    }
}

// -----------------------------------------------------------------------------
// 8. MockS3Server Versioned & Unversioned Concurrent Stress (Both Collectors)
// -----------------------------------------------------------------------------

#[test]
fn mock_s3_versioned_and_unversioned_concurrent_stress() {
    let server = MockS3Server::start().expect("start MockS3Server");

    for versioned in [true, false] {
        let mode = if versioned { "ver" } else { "unv" };

        // 8a. Current GarbageCollector on MockS3Server
        {
            let bucket = format!("cur-{mode}");
            server.create_bucket(&bucket, versioned);
            let s3 = s3_store_for_bucket(&server, &bucket, versioned);
            let clock = Arc::new(SystemClock);
            let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
            let live_roots = Arc::new(InMemoryLiveRootSource::new());
            let volume_roots = Arc::new(InMemoryVolumeRootSource::new());
            let cfg = GcConfig::new(100, 150, 50, 500).unwrap();
            let gc = Arc::new(
                GarbageCollector::new(
                    cfg.clone(),
                    registry.clone(),
                    s3.clone(),
                    live_roots.clone(),
                    volume_roots,
                    clock,
                )
                .unwrap(),
            );

            let pool: Arc<Vec<(BlobId, Vec<u8>)>> = Arc::new(
                (0..12)
                    .map(|i| {
                        let b = format!("s3-cur-{mode}-pool-{i}").into_bytes();
                        let id = put_data_bytes(&*s3, &b);
                        (id, b)
                    })
                    .collect(),
            );
            thread::sleep(Duration::from_millis(cfg.grace_period_g_ms + 50));

            let stop = Arc::new(AtomicBool::new(false));
            let barrier = Arc::new(Barrier::new(4));
            let uploads = Arc::new(AtomicUsize::new(0));
            let mut handles = Vec::new();
            for t_idx in 0..3usize {
                let s3 = s3.clone();
                let registry = registry.clone();
                let live_roots = live_roots.clone();
                let pool = pool.clone();
                let stop = stop.clone();
                let barrier = barrier.clone();
                let uploads = uploads.clone();
                handles.push(thread::spawn(move || {
                    barrier.wait();
                    let mut seq = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        seq += 1;
                        let job_id = JobId::new(40, t_idx as u64);
                        let (reuse_id, reuse_bytes) = &pool[(seq as usize + t_idx) % pool.len()];
                        let dirty_bytes = format!("s3c-{mode}-{t_idx}-{seq}").into_bytes();
                        let dirty_id = hash_data(&dirty_bytes);
                        let m_env = IndexEnvelope::new(
                            IndexKind::Manifest,
                            vec![*reuse_id, dirty_id],
                            b"s3c".to_vec(),
                        );
                        let m_bytes = m_env.encode().unwrap();
                        let m_id = rvisor_blob::hash_index(&m_bytes);

                        let res = if !versioned {
                            Some(
                                registry
                                    .reserve_blobs(&[*reuse_id, dirty_id, m_id], 5_000)
                                    .unwrap(),
                            )
                        } else {
                            None
                        };
                        if versioned {
                            // Refresh timestamp & version on aged reused blob.
                            s3.put(reuse_id, reuse_bytes).unwrap();
                        } else if s3.head(reuse_id).unwrap().is_none() {
                            s3.put(reuse_id, reuse_bytes).unwrap();
                        }
                        s3.put(&dirty_id, &dirty_bytes).unwrap();
                        s3.put(&m_id, &m_bytes).unwrap();
                        live_roots.set_job_manifest(job_id, m_id);
                        if let Some(r) = res {
                            registry.release_reservation(r).unwrap();
                        }
                        uploads.fetch_add(1, Ordering::Relaxed);
                        if seq.is_multiple_of(6) {
                            live_roots.remove_job(job_id);
                        }
                        thread::sleep(Duration::from_millis(3));
                    }
                }));
            }

            let gc_cycles = Arc::new(AtomicUsize::new(0));
            let deleted = Arc::new(AtomicUsize::new(0));
            let gc_h = {
                let gc = gc.clone();
                let s3 = s3.clone();
                let live_roots = live_roots.clone();
                let stop = stop.clone();
                let barrier = barrier.clone();
                let cycles = gc_cycles.clone();
                let deleted = deleted.clone();
                thread::spawn(move || {
                    barrier.wait();
                    while !stop.load(Ordering::Relaxed) {
                        let rep = gc.collect().unwrap();
                        assert!(rep.dangling_refs.is_empty(), "s3 cur {mode} dangling");
                        cycles.fetch_add(1, Ordering::Relaxed);
                        deleted.fetch_add(rep.deleted_count, Ordering::Relaxed);
                        let roots: Vec<BlobId> = live_roots
                            .snapshot_all()
                            .into_iter()
                            .flat_map(|(_, r)| r)
                            .collect();
                        assert!(verify_reachable_closure(&*s3, &roots).unwrap().is_empty());
                        thread::sleep(Duration::from_millis(6));
                    }
                })
            };

            wait_until(Duration::from_secs(10), || {
                gc_cycles.load(Ordering::Relaxed) >= 5 && uploads.load(Ordering::Relaxed) >= 24
            });
            stop.store(true, Ordering::Relaxed);
            for h in handles {
                h.join().unwrap();
            }
            gc_h.join().unwrap();
            thread::sleep(Duration::from_millis(cfg.grace_period_g_ms + 50));
            let final_rep = gc.collect().unwrap();
            assert!(final_rep.dangling_refs.is_empty());
            assert!(
                deleted.load(Ordering::Relaxed) + final_rep.deleted_count > 0,
                "expected S3 current {mode} deletions"
            );
        }

        // 8b. StagingGarbageCollector on MockS3Server (ZERO reservations, default lazy-del!)
        {
            let main_bucket = format!("stg-main-{mode}");
            let staging_bucket = format!("stg-tier-{mode}");
            server.create_bucket(&main_bucket, versioned);
            server.create_bucket(&staging_bucket, versioned);
            let s3_main = s3_store_for_bucket(&server, &main_bucket, versioned);
            let s3_staging = s3_store_for_bucket(&server, &staging_bucket, versioned);
            let tier = Arc::new(StoreStagingTier::new(s3_main.clone(), s3_staging.clone()));
            assert!(!tier.delete_staging_on_resurrect());
            let store = Arc::new(StagingBlobStore::new(tier.clone()));
            let clock = Arc::new(SystemClock);
            let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
            let live_roots = Arc::new(InMemoryLiveRootSource::new());
            let volume_roots = Arc::new(InMemoryVolumeRootSource::new());
            let cfg = StagingGcConfig::new(0, 150, 50, 50, 500).unwrap();
            let gc = Arc::new(
                StagingGarbageCollector::new(
                    cfg.clone(),
                    registry.clone(),
                    tier.clone(),
                    live_roots.clone(),
                    volume_roots,
                    clock,
                )
                .unwrap(),
            );

            let pool: Arc<Vec<(BlobId, Vec<u8>)>> = Arc::new(
                (0..12)
                    .map(|i| {
                        let b = format!("s3-stg-{mode}-pool-{i}").into_bytes();
                        let id = put_data_bytes(&*s3_main, &b);
                        (id, b)
                    })
                    .collect(),
            );
            thread::sleep(Duration::from_millis(cfg.condemn_grace_ms + 25));

            let stop = Arc::new(AtomicBool::new(false));
            let barrier = Arc::new(Barrier::new(4));
            let uploads = Arc::new(AtomicUsize::new(0));
            let mut handles = Vec::new();
            for t_idx in 0..3usize {
                let store = store.clone();
                let live_roots = live_roots.clone();
                let pool = pool.clone();
                let stop = stop.clone();
                let barrier = barrier.clone();
                let uploads = uploads.clone();
                handles.push(thread::spawn(move || {
                    barrier.wait();
                    let mut seq = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        seq += 1;
                        let job_id = JobId::new(41, t_idx as u64);
                        let (reuse_id, reuse_bytes) = &pool[(seq as usize + t_idx) % pool.len()];
                        // ZERO reservations even on unversioned S3!
                        if seq.is_multiple_of(2) {
                            store
                                .upload_with_staging_check(reuse_id, reuse_bytes)
                                .unwrap();
                        } else {
                            store
                                .upload_direct_on_main_miss(reuse_id, reuse_bytes)
                                .unwrap();
                        }
                        let dirty =
                            put_data_bytes(&*store, format!("s3s-{mode}-{t_idx}-{seq}").as_bytes());
                        let m = put_index_opaque(
                            &*store,
                            IndexKind::Manifest,
                            vec![*reuse_id, dirty],
                            b"s3s",
                        );
                        live_roots.set_job_manifest(job_id, m);
                        uploads.fetch_add(1, Ordering::Relaxed);
                        if seq.is_multiple_of(6) {
                            live_roots.remove_job(job_id);
                        }
                        thread::sleep(Duration::from_millis(3));
                    }
                }));
            }

            let gc_cycles = Arc::new(AtomicUsize::new(0));
            let purged = Arc::new(AtomicUsize::new(0));
            let gc_h = {
                let gc = gc.clone();
                let store = store.clone();
                let live_roots = live_roots.clone();
                let stop = stop.clone();
                let barrier = barrier.clone();
                let cycles = gc_cycles.clone();
                let purged = purged.clone();
                thread::spawn(move || {
                    barrier.wait();
                    while !stop.load(Ordering::Relaxed) {
                        let rep = gc.collect().unwrap();
                        assert!(rep.dangling_refs.is_empty(), "s3 stg {mode} dangling");
                        cycles.fetch_add(1, Ordering::Relaxed);
                        purged.fetch_add(rep.purged_count, Ordering::Relaxed);
                        let roots: Vec<BlobId> = live_roots
                            .snapshot_all()
                            .into_iter()
                            .flat_map(|(_, r)| r)
                            .collect();
                        assert!(
                            verify_reachable_closure(&*store, &roots)
                                .unwrap()
                                .is_empty()
                        );
                        thread::sleep(Duration::from_millis(6));
                    }
                })
            };

            wait_until(Duration::from_secs(10), || {
                gc_cycles.load(Ordering::Relaxed) >= 5 && uploads.load(Ordering::Relaxed) >= 24
            });
            stop.store(true, Ordering::Relaxed);
            for h in handles {
                h.join().unwrap();
            }
            gc_h.join().unwrap();
            thread::sleep(Duration::from_millis(cfg.condemn_grace_ms + 30));
            let r1 = gc.collect().unwrap();
            assert!(r1.dangling_refs.is_empty());
            thread::sleep(Duration::from_millis(cfg.staging_grace_ms + 50));
            let r2 = gc.collect().unwrap();
            assert!(r2.dangling_refs.is_empty());
            assert!(
                purged.load(Ordering::Relaxed) + r2.purged_count > 0,
                "expected S3 staging {mode} purges"
            );
        }
    }
}

// -----------------------------------------------------------------------------
// 9. Versioned Eager-Delete Safety: Stalled Resurrect Never Deletes Re-Condemned Version
// -----------------------------------------------------------------------------

#[test]
fn store_staging_tier_eager_delete_uses_staging_version_id() {
    let server = MockS3Server::start().expect("start MockS3Server");
    server.create_bucket("eager-main", true);
    server.create_bucket("eager-stg", true);
    let s3_main = s3_store_for_bucket(&server, "eager-main", true);
    let s3_stg = s3_store_for_bucket(&server, "eager-stg", true);

    // Default constructor uses lazy staging cleanup (`delete_staging_on_resurrect = false`).
    let default_tier = StoreStagingTier::new(s3_main.clone(), s3_stg.clone());
    assert!(!default_tier.delete_staging_on_resurrect());

    // Opt-in eager delete captures staging's `version_id` before reading/deleting.
    let main_hooked = Arc::new(HookableBlobStore::new(s3_main.clone()));
    let eager_tier = Arc::new(StoreStagingTier::with_eager_staging_delete(
        main_hooked.clone(),
        s3_stg.clone(),
        true,
    ));
    let store = StagingBlobStore::new(eager_tier);

    let payload = b"versioned-eager-delete-stall-protection";
    let id = hash_data(payload);
    let v1_meta = s3_stg.put(&id, payload).unwrap();
    assert!(v1_meta.version_id.is_some());

    // Simulate a resurrector stalling right before `main.put` while another GC cycle writes a
    // newer version `v2` to `staging` (re-condemning the blob).
    let s3_stg_hook = s3_stg.clone();
    let v2_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let v2_slot_h = v2_slot.clone();
    main_hooked.set_before_put(Box::new(move |blob_id| {
        let v2 = s3_stg_hook.put(blob_id, payload).unwrap();
        assert_ne!(v2.version_id, v1_meta.version_id);
        *v2_slot_h.lock().unwrap() = v2.version_id;
    }));

    // Resurrect succeeds, puts to `main`, and its conditional `staging.delete(id, Some(v1))`
    // deletes ONLY `v1` while leaving the newer `v2` intact in `staging`!
    assert_eq!(store.get(&id).unwrap(), payload);
    assert!(s3_main.head(&id).unwrap().is_some());
    let current_stg = s3_stg
        .head(&id)
        .unwrap()
        .expect("newer v2 in staging MUST survive conditional delete of v1");
    assert_eq!(current_stg.version_id, *v2_slot.lock().unwrap());
}

// -----------------------------------------------------------------------------
// 10. LocalStagingTier Leaf-Manifest (`.lm`) Sidecar Migration & Cleanup
// -----------------------------------------------------------------------------

#[test]
fn local_staging_tier_migrates_and_purges_leaf_manifest_sidecars() {
    let dir = TempDir::new("lm-sidecar");
    let main_dir = Arc::new(LocalDirStore::open(dir.path().join("main")).unwrap());
    let staging_dir = Arc::new(LocalDirStore::open(dir.path().join("staging")).unwrap());
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let tier = Arc::new(LocalStagingTier::with_clock(
        main_dir.clone(),
        staging_dir.clone(),
        clock.clone(),
    ));
    let store = StagingBlobStore::new(tier.clone());
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());
    let cfg = test_staging_config(0);
    let gc = StagingGarbageCollector::new(
        cfg.clone(),
        registry,
        tier,
        live_roots,
        volume_roots,
        clock.clone(),
    )
    .unwrap();

    let payload = vec![0xABu8; 128 * 1024];
    let (id, lm) = LeafManifest::compute(BlobClass::Data, &payload, DEFAULT_LEAF_SIZE).unwrap();
    main_dir.put(&id, &payload).unwrap();
    main_dir.put_leaf_manifest(&id, &lm).unwrap();

    let lm_rel = format!("lm/d-{}.lm", hex_encode(&id.digest));
    let main_lm = main_dir.root().join(&lm_rel);
    let staging_lm = staging_dir.root().join(&lm_rel);
    assert!(main_lm.exists(), "sidecar must start in main/lm");
    assert!(!staging_lm.exists());

    // 1. Condemn moves both blob and `.lm` sidecar to staging.
    clock.advance(1_000);
    let rep1 = gc.collect().unwrap();
    assert_eq!(rep1.condemned_count, 1);
    assert!(
        !main_lm.exists(),
        "condemn must move sidecar out of main/lm"
    );
    assert!(
        staging_lm.exists(),
        "condemn must move sidecar to staging/lm"
    );

    // 2. Resurrect moves both blob and `.lm` sidecar back to main.
    assert_eq!(store.get(&id).unwrap(), payload);
    assert!(
        main_lm.exists(),
        "resurrect must restore sidecar to main/lm"
    );
    assert!(
        !staging_lm.exists(),
        "resurrect must remove sidecar from staging/lm"
    );
    assert_eq!(main_dir.get_leaf_manifest(&id).unwrap(), lm);

    // 3. Re-condemn and purge in Phase 2 deletes both blob and `.lm` sidecar cleanly (zero leak).
    clock.advance(1_000);
    assert_eq!(gc.collect().unwrap().condemned_count, 1);
    assert!(staging_lm.exists());
    clock.advance(cfg.staging_grace_ms + 2_000);
    let rep2 = gc.collect().unwrap();
    assert_eq!(rep2.purged_count, 1);
    assert!(!main_lm.exists(), "no leaked sidecar in main/lm");
    assert!(!staging_lm.exists(), "no leaked sidecar in staging/lm");
}

// -----------------------------------------------------------------------------
// 11. S3StagingTier (Server-Side CopyObject: Zero Payload Transfer + Lifecycle)
// -----------------------------------------------------------------------------

#[test]
fn s3_staging_tier_copy_object_zero_payload_version_race_and_lifecycle() {
    use rvisor_blob::{HttpRequest, HttpResponse, HttpTransport, PlainHttpTransport};
    use rvisor_infra_registry::{CondemnOutcome, S3StagingTier, StagingTier};

    struct WireCountingTransport {
        inner: PlainHttpTransport,
        tx_bytes: AtomicU64,
        rx_bytes: AtomicU64,
        copy_reqs: AtomicU64,
    }

    impl WireCountingTransport {
        fn new() -> Self {
            Self {
                inner: PlainHttpTransport::default(),
                tx_bytes: AtomicU64::new(0),
                rx_bytes: AtomicU64::new(0),
                copy_reqs: AtomicU64::new(0),
            }
        }
        fn reset(&self) {
            self.tx_bytes.store(0, Ordering::SeqCst);
            self.rx_bytes.store(0, Ordering::SeqCst);
            self.copy_reqs.store(0, Ordering::SeqCst);
        }
    }

    impl HttpTransport for WireCountingTransport {
        fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
            self.tx_bytes
                .fetch_add(req.body.len() as u64, Ordering::SeqCst);
            if req.method == "PUT"
                && req
                    .headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("x-amz-copy-source"))
            {
                assert_eq!(
                    req.body.len(),
                    0,
                    "S3 CopyObject request must carry 0 payload bytes"
                );
                self.copy_reqs.fetch_add(1, Ordering::SeqCst);
            }
            let resp = self.inner.send(req)?;
            self.rx_bytes
                .fetch_add(resp.body.len() as u64, Ordering::SeqCst);
            Ok(resp)
        }
    }

    let server = MockS3Server::start().expect("start MockS3Server");
    let transport = Arc::new(WireCountingTransport::new());

    let mut main_cfg = S3Config::new(server.endpoint(), "us-east-1", "s3stg-bkt", "ak", "sk");
    main_cfg.prefix = Some("main".into());
    main_cfg.versioned = true;
    let main_s3 = Arc::new(S3Store::with_transport(main_cfg.clone(), transport.clone()).unwrap());

    let mut stg_cfg = main_cfg;
    stg_cfg.prefix = Some("staging".into());
    let stg_s3 = Arc::new(S3Store::with_transport(stg_cfg, transport.clone()).unwrap());

    main_s3.create_bucket().unwrap();
    main_s3.put_bucket_versioning(true).unwrap();

    let tier = Arc::new(S3StagingTier::new(main_s3.clone(), stg_s3.clone()));
    assert!(!tier.delete_staging_on_resurrect());
    assert!(!tier.cleans_staging_on_resurrect());

    // Lifecycle helper installs rule targeting `staging/` prefix and rejects days == 0.
    assert!(
        tier.install_staging_expiration_lifecycle("bad", 0, None)
            .is_err()
    );
    let xml = tier
        .install_staging_expiration_lifecycle("expire-staging", 1, Some(1))
        .unwrap();
    assert!(xml.contains("<Prefix>staging/</Prefix>"));
    assert!(xml.contains("<NoncurrentDays>1</NoncurrentDays>"));
    let fetched_xml = stg_s3.get_bucket_lifecycle().unwrap().unwrap();
    assert!(fetched_xml.contains("expire-staging"));

    let payload = vec![0x42u8; 256 * 1024];
    let (live_id, _) = main_s3.put_data(&vec![0x11u8; 32 * 1024]).unwrap();
    let (dead_id, dead_meta) = main_s3.put_data(&payload).unwrap();

    // VersionRace check: stale expected_main_version cleans up redundant staging copy.
    transport.reset();
    let race_out = tier.condemn(&dead_id, Some("stale-version-id")).unwrap();
    assert_eq!(race_out, CondemnOutcome::VersionRace);
    assert_eq!(transport.tx_bytes.load(Ordering::SeqCst), 0);
    assert_eq!(transport.copy_reqs.load(Ordering::SeqCst), 1);
    assert!(main_s3.head(&dead_id).unwrap().is_some());
    assert!(
        stg_s3.head(&dead_id).unwrap().is_none(),
        "VersionRace must remove redundant staged copy"
    );

    // Full StagingGarbageCollector Phase 1 condemn via server-side CopyObject:
    // ZERO payload bytes sent or received for the 256 KiB dead blob!
    let now = SystemClock::current_unix_ms() + 100_000;
    let clock = Arc::new(ManualClock::new(now));
    let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let manifest_env = IndexEnvelope::new(IndexKind::Manifest, vec![live_id], b"m".to_vec());
    let (manifest_id, _) = main_s3.put_index(&manifest_env).unwrap();
    reg.register_template("tmpl", manifest_id, 1).unwrap();
    let cfg = StagingGcConfig::new(0, 5_000, 1_000, 0, 10_000).unwrap();
    let gc = StagingGarbageCollector::new(
        cfg.clone(),
        reg,
        tier.clone(),
        Arc::new(InMemoryLiveRootSource::new()),
        Arc::new(InMemoryVolumeRootSource::new()),
        clock.clone(),
    )
    .unwrap();

    transport.reset();
    let rep1 = gc.collect().unwrap();
    assert_eq!(rep1.condemned_count, 1);
    assert_eq!(
        rep1.condemned_bytes,
        payload.len() as u64,
        "sweep_phase1_condemn must record exact bytes from main listing"
    );
    assert_eq!(rep1.purged_count, 0);
    assert_eq!(transport.copy_reqs.load(Ordering::SeqCst), 1);
    assert_eq!(
        transport.tx_bytes.load(Ordering::SeqCst),
        0,
        "P1 condemn via CopyObject must transmit 0 request body bytes"
    );
    assert!(
        transport.rx_bytes.load(Ordering::SeqCst) < 16 * 1024,
        "P1 condemn via CopyObject must NOT download the 256 KiB blob (rx={})",
        transport.rx_bytes.load(Ordering::SeqCst)
    );
    assert!(main_s3.head(&dead_id).unwrap().is_none());
    assert!(stg_s3.head(&dead_id).unwrap().is_some());

    // Range resurrection via StagingBlobStore: CopyObject + 4 KiB ranged GET (NOT 256 KiB GET+PUT!)
    let stg_store = StagingBlobStore::new(tier.clone());
    transport.reset();
    let slice = stg_store.get_range(&dead_id, 4096, 4096).unwrap();
    assert_eq!(slice.len(), 4096);
    assert_eq!(slice, payload[4096..8192]);
    assert_eq!(transport.copy_reqs.load(Ordering::SeqCst), 1);
    assert_eq!(transport.tx_bytes.load(Ordering::SeqCst), 0);
    assert!(
        transport.rx_bytes.load(Ordering::SeqCst) < 16 * 1024,
        "range resurrection must NOT download full 256 KiB blob (rx={})",
        transport.rx_bytes.load(Ordering::SeqCst)
    );
    assert!(main_s3.head(&dead_id).unwrap().is_some());

    // Re-condemn and let Phase 2 purge after staging_grace_ms.
    // Note: because `staging` is versioned and `lazy-del` kept `v1` in `staging` during
    // resurrection, re-condemning stacked `v2` on top of `v1`. Deleting `v2` by `?versionId=v2`
    // exposes `v1` as latest until the subsequent sweep (or S3 `NoncurrentVersionExpiration`)
    // removes `v1` as well — a real versioned-S3 interaction with lazy staging cleanup.
    let _ = dead_meta;
    let rep_recondemn = gc.collect().unwrap();
    assert_eq!(rep_recondemn.condemned_count, 1);
    clock.advance(cfg.staging_grace_ms + 5_000);
    let rep2 = gc.collect().unwrap();
    assert_eq!(rep2.purged_count, 1);
    assert_eq!(rep2.purged_bytes, payload.len() as u64);
    assert!(main_s3.head(&dead_id).unwrap().is_none());
    // Prior version `v1` resurfaced after `v2` was deleted by versionId; next cycle purges `v1`.
    assert!(stg_s3.head(&dead_id).unwrap().is_some());
    let rep3 = gc.collect().unwrap();
    assert_eq!(rep3.purged_count, 1);
    assert!(main_s3.head(&dead_id).unwrap().is_none());
    assert!(stg_s3.head(&dead_id).unwrap().is_none());
}
