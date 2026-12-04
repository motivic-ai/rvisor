#![forbid(unsafe_code)]

//! Comprehensive acceptance, chaos, persistence, and black-box HTTP tests for
//! `rvisor-infra-registry` (C7 + U8).

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, IndexEnvelope, IndexKind, LocalDirStore,
    format_key, hash_data, hash_index,
};
use rvisor_infra_registry::{
    BuildEntry, Clock, DanglingReason, FreshnessExistenceCache, GarbageCollector, GcConfig,
    InMemoryLiveRootSource, InMemoryVolumeRootSource, ManifestMetadata, ManifestRegistry,
    ManualClock, RegistryError, STATE_FILE_NAME, SnapshotEntry, SystemClock, UploadOutcome,
    VolumeRoots, upload_data_with_dedupe, upload_index_with_dedupe, upload_with_dedupe,
    verify_reachable_closure,
};
use rvisor_protocol::JobId;

// -----------------------------------------------------------------------------
// Test Isolation Helpers (unique temp dirs + child process drop guard)
// -----------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-reg-test-{prefix}-{pid}-{seq}"));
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

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate();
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

fn test_gc_config() -> GcConfig {
    GcConfig::new(10_000, 5_000, 1_000, 20_000).expect("valid GC config")
}

// -----------------------------------------------------------------------------
// Custom BlobStore Wrappers (version race & unversioned store simulation)
// -----------------------------------------------------------------------------

/// Wraps a [`LocalDirStore`] and injects a concurrent rewrite of target blobs right before
/// `delete` forwards to the underlying store, exercising `BlobError::VersionMismatch`.
struct RacingRewriteStore {
    inner: Arc<LocalDirStore>,
    rewrite_targets: Mutex<HashSet<BlobId>>,
    rewritten_count: AtomicUsize,
}

impl RacingRewriteStore {
    fn new(inner: Arc<LocalDirStore>, targets: impl IntoIterator<Item = BlobId>) -> Self {
        Self {
            inner,
            rewrite_targets: Mutex::new(targets.into_iter().collect()),
            rewritten_count: AtomicUsize::new(0),
        }
    }
}

impl BlobStore for RacingRewriteStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        let should_rewrite = {
            let mut guard = self.rewrite_targets.lock().expect("lock targets");
            guard.remove(id)
        };
        if should_rewrite {
            // Simulate a concurrent uploader refreshing the exact same bytes between
            // GC's `list` and `delete`.
            let bytes = self.inner.get(id)?;
            let _ = self.inner.put(id, &bytes)?;
            self.rewritten_count.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

/// Wraps any [`BlobStore`] to simulate an unversioned object store (`version_id = None`).
struct UnversionedStore {
    inner: Arc<dyn BlobStore>,
}

impl UnversionedStore {
    fn new(inner: Arc<dyn BlobStore>) -> Self {
        Self { inner }
    }
}

impl BlobStore for UnversionedStore {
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
        let mut list = self.inner.list(class)?;
        for (_, meta) in &mut list {
            meta.version_id = None;
        }
        Ok(list)
    }
}

/// Wrapper around [`LocalDirStore`] whose `head`/`list`/`put` timestamps come from a [`ManualClock`]
/// so deterministic time-travel uploader tests need zero sleeps.
struct ManualClockBlobStore {
    inner: Arc<LocalDirStore>,
    clock: Arc<ManualClock>,
    written_at: Mutex<std::collections::HashMap<BlobId, u64>>,
}

impl ManualClockBlobStore {
    fn new(inner: Arc<LocalDirStore>, clock: Arc<ManualClock>) -> Self {
        Self {
            inner,
            clock,
            written_at: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl BlobStore for ManualClockBlobStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let mut meta = self.inner.put(id, data)?;
        let now = self.clock.now_unix_ms();
        meta.last_written_unix_ms = now;
        self.written_at.lock().expect("lock").insert(*id, now);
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
        if let Some(&ts) = self.written_at.lock().expect("lock").get(id) {
            meta.last_written_unix_ms = ts;
        }
        Ok(Some(meta))
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        let deleted = self.inner.delete(id, expected_version)?;
        if deleted {
            self.written_at.lock().expect("lock").remove(id);
        }
        Ok(deleted)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let mut items = self.inner.list(class)?;
        let map = self.written_at.lock().expect("lock");
        for (id, meta) in &mut items {
            if let Some(&ts) = map.get(id) {
                meta.last_written_unix_ms = ts;
            }
        }
        Ok(items)
    }
}

// -----------------------------------------------------------------------------
// 1. Envelope-Only Mark Over Multi-Level DAGs With Opaque Payloads
// -----------------------------------------------------------------------------

#[test]
fn envelope_only_mark_multi_level_dags() {
    let dir = TempDir::new("dag-mark");
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let now = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(now));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(dir.path().join("state"), clock.clone())
            .expect("open registry"),
    );
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    // Arbitrary opaque non-UTF-8 / random-looking payloads that GC must NEVER parse.
    let opaque_a = [0xFF, 0x00, 0xDE, 0xAD, 0xBE, 0xEF, 0x42, 0x13];
    let opaque_b = b"\x00corrupt-if-parsed-payload\xff\xfe\xfd";

    // DAG 1: Manifest -> ExtentTreeNode -> Data (including diamond sharing)
    let d_shared = put_data_bytes(&*store, b"shared-base-page-data");
    let d_ext_1 = put_data_bytes(&*store, b"extent-leaf-1");
    let d_ext_2 = put_data_bytes(&*store, b"extent-leaf-2");
    let ext_leaf_a = put_index_opaque(
        &*store,
        IndexKind::ExtentTreeNode,
        vec![d_shared, d_ext_1],
        &opaque_a,
    );
    let ext_leaf_b = put_index_opaque(
        &*store,
        IndexKind::ExtentTreeNode,
        vec![d_shared, d_ext_2],
        opaque_b,
    );
    let ext_root = put_index_opaque(
        &*store,
        IndexKind::ExtentTreeNode,
        vec![ext_leaf_a, ext_leaf_b],
        b"opaque-extent-root",
    );
    let manifest_root = put_index_opaque(
        &*store,
        IndexKind::Manifest,
        vec![ext_root, ext_leaf_a], // shared node referenced twice in DAG
        b"opaque-manifest-payload-never-parsed",
    );

    // DAG 2: ImageIndex -> Data (via Spec -> ImageIndex -> Data AND Spec -> Data)
    let d_img_1 = put_data_bytes(&*store, b"image-file-chunk-1");
    let d_img_2 = put_data_bytes(&*store, b"image-file-chunk-2");
    let img_idx = put_index_opaque(
        &*store,
        IndexKind::ImageIndex,
        vec![d_img_1, d_img_2],
        &opaque_a,
    );
    let d_spec_direct = put_data_bytes(&*store, b"direct-spec-data");
    let spec_root = put_index_opaque(
        &*store,
        IndexKind::Spec,
        vec![img_idx, d_spec_direct],
        opaque_b, // NOT a valid ColdBootSpec payload — proves envelope-only traversal!
    );

    // DAG 3: VolumeTreeNode -> nested VolumeTreeNode -> Data
    let d_vol_1 = put_data_bytes(&*store, b"volume-block-1");
    let d_vol_2 = put_data_bytes(&*store, b"volume-block-2");
    let vol_child = put_index_opaque(&*store, IndexKind::VolumeTreeNode, vec![d_vol_1], &opaque_a);
    let vol_root = put_index_opaque(
        &*store,
        IndexKind::VolumeTreeNode,
        vec![vol_child, d_vol_2],
        opaque_b,
    );

    // Unreferenced garbage DAG (should be swept once past grace period G)
    let d_garbage = put_data_bytes(&*store, b"dead-data-blob");
    let idx_garbage = put_index_opaque(
        &*store,
        IndexKind::ExtentTreeNode,
        vec![d_garbage],
        b"dead-index-blob",
    );

    // Wire roots across registry, live jobs, and volumes
    registry
        .register_template("base-tpl", manifest_root, 1)
        .expect("register template");
    live_roots.set_job_manifest(JobId::new(1, 42), spec_root);
    volume_roots.set_volume(
        "vol-main",
        VolumeRoots {
            root_index_blobs: vec![vol_root],
            unflushed_tail_blobs: vec![],
        },
    );

    let cfg = test_gc_config();
    let gc = GarbageCollector::new(
        cfg.clone(),
        registry,
        store.clone(),
        live_roots,
        volume_roots,
        clock.clone(),
    )
    .expect("create gc");

    // Advance past grace period G so garbage blobs are eligible for deletion
    clock.advance(cfg.grace_period_g_ms + 5_000);

    let report = gc.collect().expect("gc collect");
    assert!(report.dangling_refs.is_empty());
    assert_eq!(report.root_count, 3);
    assert_eq!(report.marked_count, 16);
    assert_eq!(report.scanned_count, 18);
    assert_eq!(report.deleted_count, 2);
    assert_eq!(report.skipped_fresh_count, 0);

    // Garbage deleted
    assert!(store.head(&d_garbage).expect("head").is_none());
    assert!(store.head(&idx_garbage).expect("head").is_none());

    // Every single reachable node across all 3 DAGs survived
    let dangling =
        verify_reachable_closure(&*store, &[manifest_root, spec_root, vol_root]).expect("verify");
    assert!(
        dangling.is_empty(),
        "unexpected dangling refs: {dangling:?}"
    );
}

// -----------------------------------------------------------------------------
// 2. Root Coverage: Templates (U8 Multi-Epoch), Snapshots, Builds, Jobs, Volumes
// -----------------------------------------------------------------------------

#[test]
fn root_coverage_templates_u8_snapshots_builds_jobs_volumes() {
    let dir = TempDir::new("root-coverage");
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(dir.path().join("state"), clock.clone())
            .expect("open registry"),
    );
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    // Templates with U8 multi-epoch upgrades (epochs 1 -> 2 -> 3)
    let d_tpl_1 = put_data_bytes(&*store, b"tpl-epoch-1-data");
    let m_tpl_1 = put_index_opaque(&*store, IndexKind::Manifest, vec![d_tpl_1], b"m1");
    let d_tpl_2 = put_data_bytes(&*store, b"tpl-epoch-2-data");
    let m_tpl_2 = put_index_opaque(&*store, IndexKind::Manifest, vec![d_tpl_2], b"m2");
    let d_tpl_3 = put_data_bytes(&*store, b"tpl-epoch-3-data");
    let m_tpl_3 = put_index_opaque(&*store, IndexKind::Manifest, vec![d_tpl_3], b"m3");

    registry
        .register_template("ml-worker", m_tpl_1, 1)
        .expect("reg v1");
    registry
        .put_manifest_metadata(ManifestMetadata {
            manifest: m_tpl_1,
            shape_class: 11,
            min_build: "1.0.0".into(),
            schema_epoch: 1,
        })
        .expect("put meta v1");

    let upgraded_v2 = registry
        .upgrade_template("ml-worker", m_tpl_2, 2)
        .expect("upgrade v2");
    assert_eq!(upgraded_v2.current_manifest, m_tpl_2);
    assert_eq!(upgraded_v2.schema_epoch, 2);
    assert_eq!(upgraded_v2.pinned_manifests, vec![(1, m_tpl_1)]);

    let upgraded_v3 = registry
        .upgrade_template("ml-worker", m_tpl_3, 3)
        .expect("upgrade v3");
    assert_eq!(upgraded_v3.current_manifest, m_tpl_3);
    assert_eq!(
        upgraded_v3.pinned_manifests,
        vec![(1, m_tpl_1), (2, m_tpl_2)]
    );

    registry
        .put_manifest_metadata(ManifestMetadata {
            manifest: m_tpl_3,
            shape_class: 42,
            min_build: "3.0.0".into(),
            schema_epoch: 3,
        })
        .expect("put meta v3");

    // Verify U8 schema-epoch lookup & metadata resolution
    assert_eq!(
        registry.resolve_template_for_epoch("ml-worker", 1),
        Some(m_tpl_1)
    );
    assert_eq!(
        registry.resolve_template_for_epoch("ml-worker", 2),
        Some(m_tpl_2)
    );
    assert_eq!(
        registry.resolve_template_for_epoch("ml-worker", 3),
        Some(m_tpl_3)
    );
    assert_eq!(registry.resolve_template_for_epoch("ml-worker", 99), None);
    assert_eq!(registry.shape_class_for_manifest(&m_tpl_3), Some(42));
    let (resolved_id, resolved_meta) = registry
        .resolve_template_with_metadata("ml-worker", None)
        .expect("resolve current");
    assert_eq!(resolved_id, m_tpl_3);
    assert_eq!(resolved_meta.expect("meta").shape_class, 42);

    // Warden builds (active vs inactive)
    let d_build_active = put_data_bytes(&*store, b"warden-bin-v2");
    let idx_build_active = put_index_opaque(
        &*store,
        IndexKind::BuildIndex,
        vec![d_build_active],
        b"v2-meta",
    );
    let d_build_inactive = put_data_bytes(&*store, b"warden-bin-v0");
    let idx_build_inactive = put_index_opaque(
        &*store,
        IndexKind::BuildIndex,
        vec![d_build_inactive],
        b"v0-meta",
    );

    registry
        .register_build(BuildEntry {
            build_version: "2.0.0".into(),
            build_index: idx_build_active,
            min_schema_epoch: 1,
            max_schema_epoch: 2,
            active: true,
        })
        .expect("reg active build");
    registry
        .register_build(BuildEntry {
            build_version: "0.9.0".into(),
            build_index: idx_build_inactive,
            min_schema_epoch: 1,
            max_schema_epoch: 1,
            active: false,
        })
        .expect("reg inactive build");

    // Verify U8 build-to-template epoch selection picks epoch 2 for build 2.0.0 (1..=2)
    assert_eq!(
        registry.resolve_template_for_build("ml-worker", "2.0.0"),
        Some((2, m_tpl_2))
    );

    // Snapshots: permanent vs expiring
    let d_snap_perm = put_data_bytes(&*store, b"snap-permanent");
    let m_snap_perm = put_index_opaque(&*store, IndexKind::Manifest, vec![d_snap_perm], b"sp");
    let d_snap_exp = put_data_bytes(&*store, b"snap-expiring");
    let m_snap_exp = put_index_opaque(&*store, IndexKind::Manifest, vec![d_snap_exp], b"se");

    registry
        .register_snapshot(SnapshotEntry {
            snapshot_id: "snap-perm".into(),
            tenant_id: 100,
            manifest: m_snap_perm,
            created_unix_ms: t0,
            expires_unix_ms: None,
        })
        .expect("reg perm snap");
    registry
        .register_snapshot(SnapshotEntry {
            snapshot_id: "snap-exp".into(),
            tenant_id: 200,
            manifest: m_snap_exp,
            created_unix_ms: t0,
            expires_unix_ms: Some(t0 + 50_000),
        })
        .expect("reg exp snap");

    // Live job roots (using JobId)
    let d_job_1 = put_data_bytes(&*store, b"live-job-1-mem");
    let m_job_1 = put_index_opaque(&*store, IndexKind::Manifest, vec![d_job_1], b"job1");
    let d_job_2 = put_data_bytes(&*store, b"live-job-2-mem");
    let m_job_2 = put_index_opaque(&*store, IndexKind::Spec, vec![d_job_2], b"job2");
    live_roots.set_job_manifest(JobId::new(3, 1001), m_job_1);
    live_roots.set_job_manifest(JobId::new(3, 1002), m_job_2);

    // Live volume roots + unflushed log tail blobs (B:F13)
    let d_vol_tree = put_data_bytes(&*store, b"volume-committed-extent");
    let idx_vol_root = put_index_opaque(
        &*store,
        IndexKind::VolumeTreeNode,
        vec![d_vol_tree],
        b"vol-root",
    );
    let d_vol_tail_raw = put_data_bytes(&*store, b"volume-unflushed-tail-data");
    let d_vol_tail_nested = put_data_bytes(&*store, b"volume-unflushed-tail-leaf");
    let idx_vol_tail = put_index_opaque(
        &*store,
        IndexKind::VolumeTreeNode,
        vec![d_vol_tail_nested],
        b"vol-tail-idx",
    );
    volume_roots.set_volume(
        "vol-shared-db",
        VolumeRoots {
            root_index_blobs: vec![idx_vol_root],
            unflushed_tail_blobs: vec![d_vol_tail_raw, idx_vol_tail],
        },
    );

    // Cached manifest metadata for an UNREFERENCED manifest must NOT root it
    let d_meta_only = put_data_bytes(&*store, b"meta-only-unreferenced");
    let m_meta_only = put_index_opaque(&*store, IndexKind::Manifest, vec![d_meta_only], b"mo");
    registry
        .put_manifest_metadata(ManifestMetadata {
            manifest: m_meta_only,
            shape_class: 99,
            min_build: "1.0.0".into(),
            schema_epoch: 1,
        })
        .expect("put meta only");

    let cfg = test_gc_config(); // G = 20_000 ms
    let gc = GarbageCollector::new(
        cfg.clone(),
        registry.clone(),
        store.clone(),
        live_roots.clone(),
        volume_roots.clone(),
        clock.clone(),
    )
    .expect("create gc");

    // Cycle 1: advance by 30_000 ms (> G=20_000, but < snap-exp deadline 50_000).
    // Inactive build + meta-only unreferenced manifest should be swept; everything else survives!
    clock.advance(30_000);
    let r1 = gc.collect().expect("gc cycle 1");
    assert!(r1.dangling_refs.is_empty());
    assert_eq!(r1.deleted_count, 4); // idx_build_inactive, d_build_inactive, m_meta_only, d_meta_only
    assert!(store.head(&idx_build_inactive).unwrap().is_none());
    assert!(store.head(&m_meta_only).unwrap().is_none());
    assert!(store.head(&m_tpl_1).unwrap().is_some());
    assert!(store.head(&m_tpl_2).unwrap().is_some());
    assert!(store.head(&m_tpl_3).unwrap().is_some());
    assert!(store.head(&m_snap_exp).unwrap().is_some());
    assert!(store.head(&d_vol_tail_raw).unwrap().is_some());
    assert!(store.head(&d_vol_tail_nested).unwrap().is_some());

    // Cannot retire active current epoch 3
    let err = registry
        .retire_template_epoch("ml-worker", 3)
        .expect_err("retiring active epoch must fail");
    assert!(matches!(err, RegistryError::InvalidInput(_)));

    // Now:
    // - retire template epoch 1
    // - expire snap-exp (by advancing past t0 + 50_000)
    // - deactivate build 2.0.0
    // - exit live job (3, 1001)
    // - delete volume "vol-shared-db"
    assert!(
        registry
            .retire_template_epoch("ml-worker", 1)
            .expect("retire")
    );
    registry
        .set_build_active("2.0.0", false)
        .expect("deactivate");
    live_roots.remove_job(JobId::new(3, 1001));
    volume_roots.remove_volume("vol-shared-db");

    clock.set(t0 + 60_000);
    let r2 = gc.collect().expect("gc cycle 2");
    assert!(r2.dangling_refs.is_empty());
    // Swept:
    // - template epoch 1: m_tpl_1, d_tpl_1 (2)
    // - expired snap-exp: m_snap_exp, d_snap_exp (2)
    // - deactivated build: idx_build_active, d_build_active (2)
    // - exited job 1: m_job_1, d_job_1 (2)
    // - removed volume: idx_vol_root, d_vol_tree, d_vol_tail_raw, idx_vol_tail, d_vol_tail_nested (5)
    assert_eq!(r2.deleted_count, 13);

    // Remaining live roots MUST still be 100% intact:
    // template epochs 2 & 3, permanent snapshot, live job 2
    for alive in [
        m_tpl_2,
        d_tpl_2,
        m_tpl_3,
        d_tpl_3,
        m_snap_perm,
        d_snap_perm,
        m_job_2,
        d_job_2,
    ] {
        assert!(store.head(&alive).unwrap().is_some(), "blob must survive");
    }
}

// -----------------------------------------------------------------------------
// 3. Fail-Closed Safety (Root Provider Errors & Missing/Corrupt Index Blobs)
// -----------------------------------------------------------------------------

#[test]
fn fail_closed_on_live_and_volume_root_errors() {
    let dir = TempDir::new("fail-closed-roots");
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    let garbage_1 = put_data_bytes(&*store, b"unreferenced-garbage-1");
    let garbage_2 = put_data_bytes(&*store, b"unreferenced-garbage-2");

    let cfg = test_gc_config();
    let gc = GarbageCollector::new(
        cfg.clone(),
        registry,
        store.clone(),
        live_roots.clone(),
        volume_roots.clone(),
        clock.clone(),
    )
    .expect("create gc");

    clock.advance(cfg.grace_period_g_ms + 5_000);

    // 1. LiveRootSource error -> MUST abort and delete ZERO blobs
    live_roots.set_error(Some("shard 7 quorum lost".into()));
    let err = gc.collect().expect_err("must fail closed on live root err");
    assert!(matches!(
        err,
        RegistryError::RootSource {
            source: "live_jobs",
            ..
        }
    ));
    assert!(store.head(&garbage_1).unwrap().is_some());
    assert!(store.head(&garbage_2).unwrap().is_some());

    // 2. VolumeRootSource error -> MUST abort and delete ZERO blobs
    live_roots.set_error(None);
    volume_roots.set_error(Some("volume coordinator unreachable".into()));
    let err = gc
        .collect()
        .expect_err("must fail closed on volume root err");
    assert!(matches!(
        err,
        RegistryError::RootSource {
            source: "volumes",
            ..
        }
    ));
    assert!(store.head(&garbage_1).unwrap().is_some());
    assert!(store.head(&garbage_2).unwrap().is_some());

    // 3. Once both sources recover, sweep reclaims the garbage
    volume_roots.set_error(None);
    let report = gc.collect().expect("gc succeeds after recovery");
    assert_eq!(report.deleted_count, 2);
}

#[test]
fn missing_and_corrupt_index_blobs_abort_or_report() {
    let dir = TempDir::new("dangling-index");
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    // Create a root manifest referencing a missing Index blob and a missing Data blob
    let missing_idx = hash_index(b"never-uploaded-extent-tree-node");
    let missing_data = hash_data(b"never-uploaded-data-leaf");
    let root_manifest = put_index_opaque(
        &*store,
        IndexKind::Manifest,
        vec![missing_idx, missing_data],
        b"broken-manifest",
    );

    // Also store a corrupt Index blob (bad magic bytes)
    let corrupt_bytes = b"NOT_RVIX_CORRUPT_HEADER_BYTES";
    let corrupt_idx = hash_index(corrupt_bytes);
    store.put(&corrupt_idx, corrupt_bytes).expect("put corrupt");

    // Unreferenced garbage blob that must NOT be deleted when abort_on_missing_index is true
    let garbage = put_data_bytes(&*store, b"garbage-preserved-on-abort");

    registry
        .register_template("broken-tpl", root_manifest, 1)
        .expect("reg");
    live_roots.set_job_manifest(JobId::new(1, 1), corrupt_idx);

    clock.advance(30_000);

    // Mode A: abort_on_missing_index = true -> aborts and deletes ZERO blobs!
    let mut cfg_abort = test_gc_config();
    cfg_abort.abort_on_missing_index = true;
    let gc_abort = GarbageCollector::new(
        cfg_abort,
        registry.clone(),
        store.clone(),
        live_roots.clone(),
        volume_roots.clone(),
        clock.clone(),
    )
    .expect("gc abort");

    let err = gc_abort
        .collect()
        .expect_err("must abort on missing/corrupt index");
    match err {
        RegistryError::MarkAborted { dangling_refs } => {
            assert_eq!(dangling_refs.len(), 2);
            assert!(dangling_refs.iter().any(|d| {
                d.missing == missing_idx && d.reason == DanglingReason::MissingIndexBlob
            }));
            assert!(dangling_refs.iter().any(|d| {
                d.missing == corrupt_idx
                    && matches!(d.reason, DanglingReason::InvalidIndexEnvelope(_))
            }));
        }
        other => panic!("expected MarkAborted, got {other:?}"),
    }
    assert!(
        store.head(&garbage).unwrap().is_some(),
        "garbage must not be deleted when mark aborts"
    );

    // Mode B: abort_on_missing_index = false -> reports all 3 dangling refs & sweeps garbage
    let mut cfg_report = test_gc_config();
    cfg_report.abort_on_missing_index = false;
    let gc_report = GarbageCollector::new(
        cfg_report,
        registry,
        store.clone(),
        live_roots,
        volume_roots,
        clock,
    )
    .expect("gc report");

    let report = gc_report.collect().expect("gc report succeeds");
    assert_eq!(report.deleted_count, 1);
    assert!(store.head(&garbage).unwrap().is_none());
    assert_eq!(report.dangling_refs.len(), 3);
    assert!(report.dangling_refs.iter().any(|d| {
        d.missing == missing_data
            && d.parent == Some(root_manifest)
            && d.reason == DanglingReason::MissingDataBlob
    }));
}

// -----------------------------------------------------------------------------
// 4. GcConfig Invariant Validation
// -----------------------------------------------------------------------------

#[test]
fn gc_config_validation_rejects_unsafe_windows() {
    // Equal to boundary: G == F + max_commit + slack -> REJECTED
    assert!(matches!(
        GcConfig::new(100, 50, 10, 160),
        Err(RegistryError::InvalidGcConfig(_))
    ));
    // Below boundary: G < F + max_commit + slack -> REJECTED
    assert!(matches!(
        GcConfig::new(100, 50, 10, 159),
        Err(RegistryError::InvalidGcConfig(_))
    ));
    // Zero grace -> REJECTED
    assert!(matches!(
        GcConfig::new(0, 0, 0, 0),
        Err(RegistryError::InvalidGcConfig(_))
    ));
    // Overflow in F + max_commit + slack -> REJECTED
    assert!(matches!(
        GcConfig::new(u64::MAX, 1, 0, u64::MAX),
        Err(RegistryError::InvalidGcConfig(_))
    ));
    // Strictly greater: G == F + max_commit + slack + 1 -> ACCEPTED
    let valid = GcConfig::new(100, 50, 10, 161).expect("valid config");
    valid.validate().expect("validate ok");

    // GarbageCollector::new also enforces validate() even if GcConfig was built via struct literal
    let dir = TempDir::new("gc-cfg-reject");
    let store = Arc::new(LocalDirStore::open(dir.path()).expect("open store"));
    let clock = Arc::new(ManualClock::new(1000));
    let unsafe_cfg = GcConfig {
        freshness_window_f_ms: 500,
        max_commit_time_ms: 200,
        clock_slack_ms: 50,
        grace_period_g_ms: 750, // equal, NOT strictly greater!
        abort_on_missing_index: true,
        verify_index_blobs: false,
    };
    let err = GarbageCollector::new(
        unsafe_cfg,
        Arc::new(ManifestRegistry::in_memory(clock.clone())),
        store,
        Arc::new(InMemoryLiveRootSource::new()),
        Arc::new(InMemoryVolumeRootSource::new()),
        clock,
    )
    .expect_err("must reject unsafe config");
    assert!(matches!(err, RegistryError::InvalidGcConfig(_)));
}

// -----------------------------------------------------------------------------
// 5. Freshness-Aware Uploader Dedupe & Rewrite Refresh
// -----------------------------------------------------------------------------

#[test]
fn freshness_uploader_dedupe_and_refresh() {
    let dir = TempDir::new("uploader-freshness");
    let raw_store = Arc::new(LocalDirStore::open(dir.path()).expect("open store"));
    let clock = Arc::new(ManualClock::new(10_000));
    let store = ManualClockBlobStore::new(raw_store, clock.clone());
    let cache = FreshnessExistenceCache::new(1_000); // F = 1000ms

    let payload = b"repeatable-page-content";
    let id = hash_data(payload);

    // 1. First upload -> Uploaded at t=10_000
    assert_eq!(
        upload_with_dedupe(&store, &cache, &clock, &id, payload).expect("upload 1"),
        UploadOutcome::Uploaded
    );
    assert_eq!(cache.get(&id), Some(10_000));

    // 2. At t=10_500 (age 500 < F=1000) -> CacheHit
    clock.set(10_500);
    assert_eq!(
        upload_with_dedupe(&store, &cache, &clock, &id, payload).expect("upload 2"),
        UploadOutcome::CacheHit
    );

    // 3. Cold cache at t=10_800 (store age 800 < F=1000) -> StoreHeadHit,
    //    and cache records the TRUE store write time (10_000), NOT now (10_800)!
    let cold_cache = FreshnessExistenceCache::new(1_000);
    clock.set(10_800);
    assert_eq!(
        upload_with_dedupe(&store, &cold_cache, &clock, &id, payload).expect("upload 3"),
        UploadOutcome::StoreHeadHit
    );
    assert_eq!(cold_cache.get(&id), Some(10_000));

    // 4. At t=11_000 (age 1000 == F -> expired!) -> MUST rewrite via store.put and refresh timestamp!
    clock.set(11_000);
    assert_eq!(
        upload_with_dedupe(&store, &cold_cache, &clock, &id, payload).expect("upload 4"),
        UploadOutcome::Uploaded
    );
    assert_eq!(cold_cache.get(&id), Some(11_000));
    assert_eq!(
        store.head(&id).unwrap().unwrap().last_written_unix_ms,
        11_000
    );

    // 5. Evict expired entries
    clock.set(12_500);
    assert_eq!(cold_cache.evict_expired(clock.now_unix_ms()), 1);
    assert!(cold_cache.is_empty());
}

// -----------------------------------------------------------------------------
// 6. Dedupe-vs-GC Race & Chaos Stress Test (A:F12, short-lived pass manifests)
// -----------------------------------------------------------------------------

#[test]
fn dedupe_vs_gc_chaos_stress_short_lived_passes() {
    let dir = TempDir::new("chaos-dedupe-gc");
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let clock = Arc::new(SystemClock);
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(dir.path().join("state"), clock.clone())
            .expect("open registry"),
    );
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    // Fast real-time windows satisfying G > F + max_commit + clock_slack:
    // F = 30ms, max_commit = 100ms, clock_slack = 30ms -> sum = 160ms < G = 180ms.
    let cfg = GcConfig::new(30, 100, 30, 180).expect("valid chaos gc config");
    let cache = Arc::new(FreshnessExistenceCache::new(cfg.freshness_window_f_ms));
    let gc = Arc::new(
        GarbageCollector::new(
            cfg.clone(),
            registry.clone(),
            store.clone(),
            live_roots.clone(),
            volume_roots.clone(),
            clock.clone(),
        )
        .expect("create gc"),
    );

    // Repeating content pool so uploaders constantly hit dedupe AND expire across F boundaries.
    let repeating_pool: Arc<Vec<Vec<u8>>> = Arc::new(
        (0..24u32)
            .map(|i| {
                let mut buf = vec![0u8; 512];
                for (j, b) in buf.iter_mut().enumerate() {
                    *b = ((i as usize * 31 + j * 17) & 0xFF) as u8;
                }
                buf
            })
            .collect(),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let cache_hits = Arc::new(AtomicUsize::new(0));
    let head_hits = Arc::new(AtomicUsize::new(0));
    let uploads = Arc::new(AtomicUsize::new(0));
    let passes_committed = Arc::new(AtomicUsize::new(0));
    let total_sweeps = Arc::new(AtomicUsize::new(0));
    let total_deleted = Arc::new(AtomicUsize::new(0));
    let total_version_races = Arc::new(AtomicUsize::new(0));

    let num_uploaders = 4usize;
    let start_barrier = Arc::new(Barrier::new(num_uploaders + 1));

    // Spawn uploader threads continuously generating short-lived pass manifests + periodic snapshots.
    let mut handles = Vec::new();
    for worker_idx in 0..num_uploaders {
        let store = store.clone();
        let cache = cache.clone();
        let clock = clock.clone();
        let registry = registry.clone();
        let live_roots = live_roots.clone();
        let pool = repeating_pool.clone();
        let stop = stop.clone();
        let cache_hits = cache_hits.clone();
        let head_hits = head_hits.clone();
        let uploads = uploads.clone();
        let passes_committed = passes_committed.clone();
        let barrier = start_barrier.clone();

        handles.push(thread::spawn(move || {
            barrier.wait();
            let mut rng: u64 = 0x9E37_79B9_7F4A_7C15u64 ^ ((worker_idx as u64 + 1) * 0xBF58_476D);
            let mut seq: u64 = 0;

            while !stop.load(Ordering::Relaxed) {
                seq += 1;
                // Pick one of 3 simulated spot jobs owned by this thread.
                let job_id = JobId::new((worker_idx + 1) as u16, seq % 3);

                // Pick 3 repeating blobs + 2 unique ephemeral dirty blobs per pass!
                let mut data_refs = Vec::with_capacity(5);
                for _ in 0..3 {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    let chunk = &pool[(rng as usize) % pool.len()];
                    let (id, outcome) =
                        upload_data_with_dedupe(&*store, &cache, &clock, chunk).expect("upload");
                    match outcome {
                        UploadOutcome::CacheHit => {
                            cache_hits.fetch_add(1, Ordering::Relaxed);
                        }
                        UploadOutcome::StoreHeadHit => {
                            head_hits.fetch_add(1, Ordering::Relaxed);
                        }
                        UploadOutcome::Uploaded => {
                            uploads.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    data_refs.push(id);
                }

                for dirty_i in 0..2u32 {
                    let payload = format!("ephemeral-w{worker_idx}-s{seq}-d{dirty_i}");
                    let (id, _) =
                        upload_data_with_dedupe(&*store, &cache, &clock, payload.as_bytes())
                            .expect("upload dirty");
                    uploads.fetch_add(1, Ordering::Relaxed);
                    data_refs.push(id);
                }

                // Upload ExtentTreeNode -> Manifest via freshness-aware dedupe helper
                let ext_env = IndexEnvelope::new(
                    IndexKind::ExtentTreeNode,
                    data_refs,
                    format!("ext-{worker_idx}-{seq}").into_bytes(),
                );
                let (ext_id, _) =
                    upload_index_with_dedupe(&*store, &cache, &clock, &ext_env).expect("ext");
                let manifest_env = IndexEnvelope::new(
                    IndexKind::Manifest,
                    vec![ext_id],
                    format!("pass-{worker_idx}-{seq}").into_bytes(),
                );
                let (manifest_id, _) =
                    upload_index_with_dedupe(&*store, &cache, &clock, &manifest_env)
                        .expect("manifest");

                // Commit pass manifest to live job table (older pass becomes unreferenced garbage!)
                live_roots.set_job_manifest(job_id, manifest_id);
                passes_committed.fetch_add(1, Ordering::Relaxed);

                // Periodically retain a snapshot and rotate an older one
                if seq.is_multiple_of(25) {
                    let snap_id = format!("chaos-snap-w{worker_idx}-{}", (seq / 25) % 4);
                    registry
                        .register_snapshot(SnapshotEntry {
                            snapshot_id: snap_id,
                            tenant_id: worker_idx as u64 + 1,
                            manifest: manifest_id,
                            created_unix_ms: clock.now_unix_ms(),
                            expires_unix_ms: None,
                        })
                        .expect("register snapshot");
                }

                // Periodically drop a job so even repeating blobs can become temporarily unreferenced
                // and then re-referenced by a later pass (triggering the exact A:F12 window!).
                if seq.is_multiple_of(19) {
                    live_roots.remove_job(job_id);
                }

                thread::sleep(Duration::from_millis(2));
            }
        }));
    }

    // GC thread continuously marking, sweeping, and auditing live roots.
    let gc_handle = {
        let gc = gc.clone();
        let store = store.clone();
        let registry = registry.clone();
        let live_roots = live_roots.clone();
        let stop = stop.clone();
        let total_sweeps = total_sweeps.clone();
        let total_deleted = total_deleted.clone();
        let total_version_races = total_version_races.clone();
        let barrier = start_barrier.clone();

        thread::spawn(move || {
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let report = gc.collect().expect("chaos gc collect must succeed");
                assert!(
                    report.dangling_refs.is_empty(),
                    "GC reported dangling references during chaos run: {:?}",
                    report.dangling_refs
                );
                total_sweeps.fetch_add(1, Ordering::Relaxed);
                total_deleted.fetch_add(report.deleted_count, Ordering::Relaxed);
                total_version_races.fetch_add(report.skipped_version_race_count, Ordering::Relaxed);

                // Audit every currently committed live job & retained snapshot root closure.
                let mut roots = registry.collect_roots(SystemClock::current_unix_ms());
                for (_, job_roots) in live_roots.snapshot_all() {
                    roots.extend(job_roots);
                }
                let dangling = verify_reachable_closure(&*store, &roots).expect("audit closure");
                assert!(
                    dangling.is_empty(),
                    "dangling refs in committed roots during chaos run: {dangling:?}"
                );

                thread::sleep(Duration::from_millis(5));
            }
        })
    };

    // Run chaos workload for ~900ms (multiple grace periods G=140ms and ~25 freshness windows F=35ms).
    let run_start = Instant::now();
    while run_start.elapsed() < Duration::from_millis(900) {
        thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::Relaxed);

    for h in handles {
        h.join().expect("uploader thread panicked");
    }
    gc_handle.join().expect("gc thread panicked");

    // Wait one grace period after uploaders finish and run a final sweep to reclaim tail garbage.
    thread::sleep(Duration::from_millis(cfg.grace_period_g_ms + 30));
    let final_report = gc.collect().expect("final gc collect");
    assert!(
        final_report.dangling_refs.is_empty(),
        "final GC dangling refs: {:?}",
        final_report.dangling_refs
    );
    total_deleted.fetch_add(final_report.deleted_count, Ordering::Relaxed);

    // Exhaustive final verification of every live job and every retained snapshot.
    let mut final_roots = registry.collect_roots(SystemClock::current_unix_ms());
    for (_, job_roots) in live_roots.snapshot_all() {
        final_roots.extend(job_roots);
    }
    assert!(
        !final_roots.is_empty(),
        "expected active roots at end of chaos test"
    );
    let final_dangling = verify_reachable_closure(&*store, &final_roots).expect("final audit");
    assert!(
        final_dangling.is_empty(),
        "final dangling refs: {final_dangling:?}"
    );

    // Verify the chaos test genuinely exercised dedupe, uploads, sweeps, and garbage reclamation.
    assert!(passes_committed.load(Ordering::Relaxed) > 20);
    assert!(total_sweeps.load(Ordering::Relaxed) >= 5);
    assert!(
        cache_hits.load(Ordering::Relaxed) + head_hits.load(Ordering::Relaxed) > 0,
        "expected dedupe hits during chaos test"
    );
    assert!(
        total_deleted.load(Ordering::Relaxed) > 0,
        "expected unreferenced pass garbage to be reclaimed"
    );
    // Keep reference to metric so we know it was tracked
    let _ = total_version_races.load(Ordering::Relaxed);
}

// -----------------------------------------------------------------------------
// 7. Versioned Delete Race Test (VersionMismatch Preserves Rewritten Blob)
// -----------------------------------------------------------------------------

#[test]
fn versioned_delete_race_preserves_rewritten_blob() {
    let dir = TempDir::new("version-race");
    let raw_store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    let raced_blob = put_data_bytes(&*raw_store, b"reused-blob-racing-delete");
    let ordinary_garbage = put_data_bytes(&*raw_store, b"ordinary-unreferenced-blob");

    let racing_store = Arc::new(RacingRewriteStore::new(raw_store.clone(), [raced_blob]));

    let cfg = test_gc_config();
    let gc = GarbageCollector::new(
        cfg.clone(),
        registry,
        racing_store.clone(),
        live_roots,
        volume_roots,
        clock.clone(),
    )
    .expect("create gc");

    clock.advance(cfg.grace_period_g_ms + 5_000);

    let report = gc
        .collect()
        .expect("sweep must not fail on VersionMismatch");
    assert_eq!(racing_store.rewritten_count.load(Ordering::SeqCst), 1);
    assert_eq!(report.skipped_version_race_count, 1);
    assert_eq!(report.deleted_count, 1);

    // Raced blob MUST survive with exact bytes; ordinary garbage deleted!
    assert_eq!(
        raw_store.get(&raced_blob).expect("raced blob must survive"),
        b"reused-blob-racing-delete"
    );
    assert!(raw_store.head(&ordinary_garbage).unwrap().is_none());
}

// -----------------------------------------------------------------------------
// 8. Unversioned Store Reservation Test (Past Grace Period & Mark-Sweep Race)
// -----------------------------------------------------------------------------

#[test]
fn unversioned_store_reservation_protects_old_blob_and_serializes_delete() {
    let dir = TempDir::new("unversioned-reservation");
    let raw_store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let unversioned = Arc::new(UnversionedStore::new(raw_store.clone()));
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(dir.path().join("state"), clock.clone())
            .expect("open registry"),
    );
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    let old_a = put_data_bytes(&*unversioned, b"old-blob-reserved-before-mark");
    let old_b = put_data_bytes(&*unversioned, b"old-blob-reserved-after-mark");
    let unreserved = put_data_bytes(&*unversioned, b"old-blob-unreserved");

    // Verify store truly produces None version_id
    assert!(
        unversioned
            .head(&old_a)
            .unwrap()
            .unwrap()
            .version_id
            .is_none()
    );

    let cfg = test_gc_config();
    let gc = GarbageCollector::new(
        cfg.clone(),
        registry.clone(),
        unversioned.clone(),
        live_roots,
        volume_roots,
        clock.clone(),
    )
    .expect("create gc");

    // Advance well past grace period G
    clock.advance(cfg.grace_period_g_ms + 10_000);

    // Case A: Reserve old_a BEFORE mark
    let res_a = registry
        .reserve_blobs(&[old_a], 60_000)
        .expect("reserve old_a");

    // Run mark phase: old_a is marked as root; old_b and unreserved are NOT marked.
    let mark = gc.mark().expect("mark");
    assert!(mark.marked.contains(&old_a));
    assert!(!mark.marked.contains(&old_b));

    // Case B: Reserve old_b AFTER mark, BEFORE sweep!
    let res_b = registry
        .reserve_blobs(&[old_b], 30_000)
        .expect("reserve old_b");

    let sweep_report = gc.sweep(&mark).expect("sweep");
    assert_eq!(sweep_report.skipped_reserved_count, 1); // old_b caught by live sweep check!
    assert_eq!(sweep_report.deleted_count, 1); // only unreserved deleted!
    assert!(unversioned.head(&old_a).unwrap().is_some());
    assert!(unversioned.head(&old_b).unwrap().is_some());
    assert!(unversioned.head(&unreserved).unwrap().is_none());

    // Case C: Explicit release of res_a allows old_a to be swept; old_b still protected!
    assert!(registry.release_reservation(res_a).expect("release res_a"));
    let report_after_release = gc.collect().expect("collect after release");
    assert_eq!(report_after_release.deleted_count, 1);
    assert!(unversioned.head(&old_a).unwrap().is_none());
    assert!(unversioned.head(&old_b).unwrap().is_some());

    // Case D: Advance clock past res_b TTL (30_000 ms) -> res_b expires automatically, old_b swept!
    clock.advance(30_000);
    assert!(!registry.is_blob_reserved(&old_b));
    let report_after_expiry = gc.collect().expect("collect after expiry");
    assert_eq!(report_after_expiry.deleted_count, 1);
    assert!(unversioned.head(&old_b).unwrap().is_none());
    let _ = res_b;
}

// -----------------------------------------------------------------------------
// 9. Registry Persistence Across Restart & State Corruption Detection
// -----------------------------------------------------------------------------

#[test]
fn registry_persistence_survives_restart_and_detects_corruption() {
    let dir = TempDir::new("persistence");
    let state_dir = dir.path().join("state");
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));

    let m1 = hash_index(b"tpl-manifest-epoch-1");
    let m2 = hash_index(b"tpl-manifest-epoch-2");
    let snap_m = hash_index(b"snap-manifest");
    let build_idx = hash_index(b"build-index");
    let reserved_blob = hash_data(b"reserved-blob");

    let res_id_1 = {
        let reg = ManifestRegistry::open_with_clock(&state_dir, clock.clone()).expect("open 1");
        reg.register_template("ubuntu-24", m1, 1).expect("reg tpl");
        reg.upgrade_template("ubuntu-24", m2, 2).expect("upgrade");
        reg.register_snapshot(SnapshotEntry {
            snapshot_id: "s-1".into(),
            tenant_id: 77,
            manifest: snap_m,
            created_unix_ms: 1_700_000_000_000,
            expires_unix_ms: Some(1_700_000_999_000),
        })
        .expect("reg snap");
        reg.register_build(BuildEntry {
            build_version: "0.4.2".into(),
            build_index: build_idx,
            min_schema_epoch: 1,
            max_schema_epoch: 2,
            active: true,
        })
        .expect("reg build");
        reg.put_manifest_metadata(ManifestMetadata {
            manifest: m2,
            shape_class: 7,
            min_build: "0.4.2".into(),
            schema_epoch: 2,
        })
        .expect("put meta");
        reg.reserve_blobs(&[reserved_blob], 60_000)
            .expect("reserve")
    };

    // Reopen fresh registry from disk
    let reopened = ManifestRegistry::open_with_clock(&state_dir, clock.clone()).expect("open 2");
    let tpl = reopened.get_template("ubuntu-24").expect("tpl exists");
    assert_eq!(tpl.current_manifest, m2);
    assert_eq!(tpl.schema_epoch, 2);
    assert_eq!(tpl.pinned_manifests, vec![(1, m1)]);
    assert_eq!(
        reopened.resolve_template_for_epoch("ubuntu-24", 1),
        Some(m1)
    );

    let snap = reopened.get_snapshot("s-1").expect("snap exists");
    assert_eq!(snap.tenant_id, 77);
    assert_eq!(snap.manifest, snap_m);
    assert_eq!(snap.expires_unix_ms, Some(1_700_000_999_000));

    let build = reopened.get_build("0.4.2").expect("build exists");
    assert_eq!(build.build_index, build_idx);
    assert!(build.active);

    let meta = reopened.get_manifest_metadata(&m2).expect("meta exists");
    assert_eq!(meta.shape_class, 7);
    assert_eq!(meta.min_build, "0.4.2");

    // Reservation survived restart and next ReservationId is strictly monotonic
    assert!(reopened.is_blob_reserved(&reserved_blob));
    let res_id_2 = reopened
        .reserve_blobs(&[reserved_blob], 60_000)
        .expect("reserve 2");
    assert!(res_id_2.0 > res_id_1.0);
    drop(reopened);

    // Corrupt 1 byte of the persisted state file -> checksum must reject on load!
    let state_file = state_dir.join(STATE_FILE_NAME);
    let mut raw = fs::read(&state_file).expect("read state file");
    raw[12] ^= 0xFF;
    fs::write(&state_file, &raw).expect("write corrupt state");

    let err = ManifestRegistry::open_with_clock(&state_dir, clock)
        .expect_err("corrupt state must fail checksum");
    assert!(matches!(err, RegistryError::StateFormat(_)));
}

// -----------------------------------------------------------------------------
// 10. HTTP Server Binary Black-Box Test (Ephemeral Port + Restart Persistence)
// -----------------------------------------------------------------------------

fn http_request(addr: SocketAddr, method: &str, target: &str, body: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to registry http server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let body_bytes = body.unwrap_or("").as_bytes();
    let req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    );
    stream.write_all(req.as_bytes()).expect("write req header");
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).expect("write req body");
    }
    stream.flush().expect("flush");

    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).expect("read response");
    let resp_str = String::from_utf8(resp).expect("utf-8 response");
    let (headers, resp_body) = resp_str
        .split_once("\r\n\r\n")
        .expect("valid HTTP response framing");
    let status_line = headers.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    (status, resp_body.to_owned())
}

fn spawn_registry_binary(
    blob_dir: &Path,
    state_dir: &Path,
    addr_file: &Path,
) -> (ChildGuard, SocketAddr) {
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-registry");
    let child = Command::new(bin)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().expect("utf8 blob_dir"),
            "--state-dir",
            state_dir.to_str().expect("utf8 state_dir"),
            "--addr-file",
            addr_file.to_str().expect("utf8 addr_file"),
            "--freshness-ms",
            "10",
            "--max-commit-ms",
            "10",
            "--clock-slack-ms",
            "10",
            "--grace-ms",
            "50",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-infra-registry binary");

    let guard = ChildGuard::new(child);

    // Wait for atomic --addr-file to appear
    let deadline = Instant::now() + Duration::from_secs(5);
    let addr = loop {
        if let Ok(text) = fs::read_to_string(addr_file) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                break trimmed.parse::<SocketAddr>().expect("valid SocketAddr");
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for --addr-file {}",
            addr_file.display()
        );
        thread::sleep(Duration::from_millis(10));
    };

    (guard, addr)
}

#[test]
fn http_binary_black_box_lifecycle_and_gc() {
    let dir = TempDir::new("http-blackbox");
    let blob_dir = dir.path().join("blobs");
    let state_dir = dir.path().join("state");
    let addr_file_1 = dir.path().join("addr1.txt");

    // Pre-populate blob store with template DAG (v1 & v2), snapshot DAG, and garbage blob
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let d_tpl_1 = put_data_bytes(&store, b"http-tpl-v1-data");
    let m_tpl_1 = put_index_opaque(&store, IndexKind::Manifest, vec![d_tpl_1], b"http-m1");
    let d_tpl_2 = put_data_bytes(&store, b"http-tpl-v2-data");
    let m_tpl_2 = put_index_opaque(&store, IndexKind::Manifest, vec![d_tpl_2], b"http-m2");

    let d_snap = put_data_bytes(&store, b"http-snap-data");
    let m_snap = put_index_opaque(&store, IndexKind::Manifest, vec![d_snap], b"http-snap");

    let d_garbage = put_data_bytes(&store, b"http-unreferenced-garbage");

    let key_tpl_1 = format_key(&m_tpl_1).expect("key");
    let key_tpl_2 = format_key(&m_tpl_2).expect("key");
    let key_snap = format_key(&m_snap).expect("key");

    let (mut proc1, addr1) = spawn_registry_binary(&blob_dir, &state_dir, &addr_file_1);

    // 1. GET /healthz
    let (status, body) = http_request(addr1, "GET", "/healthz", None);
    assert_eq!(status, 200);
    assert_eq!(body, "ok\n");

    // 2. POST & GET /v1/templates/<name> (v1, then upgrade to v2 pinning v1)
    let (status, body) = http_request(
        addr1,
        "POST",
        "/v1/templates/alpine-py",
        Some(&format!(
            "{{\"manifest\":\"{key_tpl_1}\",\"schema_epoch\":1,\"shape_class\":5,\"min_build\":\"1.0.0\"}}"
        )),
    );
    assert_eq!(status, 200, "body: {body}");
    assert!(body.contains(&key_tpl_1));
    assert!(body.contains("\"shape_class\":5"));

    let (status, body) = http_request(
        addr1,
        "POST",
        "/v1/templates/alpine-py",
        Some(&format!(
            "{{\"manifest\":\"{key_tpl_2}\",\"schema_epoch\":2,\"shape_class\":5,\"min_build\":\"2.0.0\"}}"
        )),
    );
    assert_eq!(status, 200, "body: {body}");
    assert!(body.contains(&format!("\"current_manifest\":\"{key_tpl_2}\"")));
    assert!(body.contains(&key_tpl_1)); // v1 remains pinned!

    let (status, body) = http_request(addr1, "GET", "/v1/templates/alpine-py?epoch=1", None);
    assert_eq!(status, 200, "body: {body}");
    assert!(body.contains(&key_tpl_1));

    // 3. POST /v1/snapshots/<id>
    let (status, body) = http_request(
        addr1,
        "POST",
        "/v1/snapshots/snap-alpha",
        Some(&format!(
            "{{\"tenant_id\":9,\"manifest\":\"{key_snap}\",\"expires_unix_ms\":null}}"
        )),
    );
    assert_eq!(status, 200, "body: {body}");
    assert!(body.contains("\"tenant_id\":9"));

    // 4. Wait past grace period (50ms) and run GC via POST /v1/gc/run
    thread::sleep(Duration::from_millis(100));
    let (status, body) = http_request(addr1, "POST", "/v1/gc/run", None);
    assert_eq!(status, 200, "body: {body}");
    assert!(
        body.contains("\"deleted_count\":1"),
        "expected exactly 1 garbage blob deleted, got: {body}"
    );
    assert!(store.head(&d_garbage).unwrap().is_none());
    assert!(store.head(&d_tpl_1).unwrap().is_some());
    assert!(store.head(&d_tpl_2).unwrap().is_some());
    assert!(store.head(&d_snap).unwrap().is_some());

    // 5. DELETE /v1/snapshots/<id>, then run GC again -> snapshot blobs reclaimed!
    let (status, body) = http_request(addr1, "DELETE", "/v1/snapshots/snap-alpha", None);
    assert_eq!(status, 200, "body: {body}");
    assert!(body.contains("\"deleted\":true"));

    let (status, _) = http_request(addr1, "DELETE", "/v1/snapshots/snap-alpha", None);
    assert_eq!(status, 404);

    let (status, body) = http_request(addr1, "POST", "/v1/gc/run", None);
    assert_eq!(status, 200, "body: {body}");
    assert!(
        body.contains("\"deleted_count\":2"),
        "expected snapshot manifest+data deleted, got: {body}"
    );
    assert!(store.head(&m_snap).unwrap().is_none());
    assert!(store.head(&d_snap).unwrap().is_none());

    // 6. Terminate and restart binary on the same state_dir -> template state persists!
    proc1.terminate();

    let addr_file_2 = dir.path().join("addr2.txt");
    let (_proc2, addr2) = spawn_registry_binary(&blob_dir, &state_dir, &addr_file_2);

    let (status, body) = http_request(addr2, "GET", "/v1/templates/alpine-py", None);
    assert_eq!(status, 200, "body: {body}");
    assert!(body.contains(&format!("\"current_manifest\":\"{key_tpl_2}\"")));
    assert!(body.contains(&key_tpl_1));
    assert!(body.contains("\"shape_class\":5"));
}

// -----------------------------------------------------------------------------
// 11. Grace Period Boundary & Mark-Start Timestamp Ordering
// -----------------------------------------------------------------------------

struct ClockAdvancingLiveRootSource {
    clock: Arc<ManualClock>,
    advance_by_ms: u64,
}

impl rvisor_infra_registry::LiveRootSource for ClockAdvancingLiveRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        self.clock.advance(self.advance_by_ms);
        Ok(Vec::new())
    }
}

#[test]
fn grace_period_boundary_and_mark_start_before_root_scan() {
    let dir = TempDir::new("grace-boundary");
    let raw_store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let clock = Arc::new(ManualClock::new(10_000));
    let store = Arc::new(ManualClockBlobStore::new(raw_store, clock.clone()));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(ClockAdvancingLiveRootSource {
        clock: clock.clone(),
        advance_by_ms: 5_000, // advances clock DURING root enumeration
    });
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    let blob = put_data_bytes(&*store, b"grace-boundary-blob"); // written at t=10_000

    let cfg = GcConfig::new(10_000, 5_000, 1_000, 20_000).expect("valid config"); // G = 20_000
    let gc = GarbageCollector::new(
        cfg,
        registry,
        store.clone(),
        live_roots,
        volume_roots,
        clock.clone(),
    )
    .expect("gc");

    // Set clock to 30_000 (last_written + G == 30_000 >= mark_start_ms).
    // Even though live_job_roots() advances clock to 35_000 during mark, mark_start_ms MUST
    // have been recorded at 30_000 BEFORE listing roots, so the blob is STILL protected!
    clock.set(30_000);
    let r_at_boundary = gc.collect().expect("collect at boundary");
    assert_eq!(r_at_boundary.mark_start_unix_ms, 30_000);
    assert_eq!(r_at_boundary.skipped_fresh_count, 1);
    assert_eq!(r_at_boundary.deleted_count, 0);
    assert!(store.head(&blob).unwrap().is_some());

    // At mark_start_ms = 30_001 (last_written + G == 30_000 < 30_001), blob IS deleted!
    clock.set(30_001);
    let r_past = gc.collect().expect("collect past boundary");
    assert_eq!(r_past.mark_start_unix_ms, 30_001);
    assert_eq!(r_past.skipped_fresh_count, 0);
    assert_eq!(r_past.deleted_count, 1);
    assert!(store.head(&blob).unwrap().is_none());
}

// -----------------------------------------------------------------------------
// 12. Defensive Cycle Safety & Optional Index Digest Verification
// -----------------------------------------------------------------------------

#[test]
fn mark_handles_synthetic_cycles_and_verifies_tampered_index() {
    let dir = TempDir::new("cycle-and-verify");
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    // Synthetic cycle A -> B -> A using explicit index BlobIds (cannot happen naturally under SHA-256,
    // but BFS mark must still be cycle-safe).
    let id_a = hash_index(b"synthetic-node-a");
    let id_b = hash_index(b"synthetic-node-b");
    let leaf = put_data_bytes(&*store, b"cycle-leaf");

    let env_a = IndexEnvelope::new(IndexKind::ExtentTreeNode, vec![id_b], b"a".to_vec())
        .encode()
        .expect("encode a");
    let env_b = IndexEnvelope::new(IndexKind::ExtentTreeNode, vec![id_a, leaf], b"b".to_vec())
        .encode()
        .expect("encode b");
    store.put(&id_a, &env_a).expect("put a");
    store.put(&id_b, &env_b).expect("put b");

    live_roots.set_job_manifest(JobId::new(1, 7), id_a);
    clock.advance(30_000);

    // Without digest verification, synthetic cycle terminates cleanly and marks all 3 nodes.
    let gc_noverify = GarbageCollector::new(
        test_gc_config(),
        registry.clone(),
        store.clone(),
        live_roots.clone(),
        volume_roots.clone(),
        clock.clone(),
    )
    .expect("gc");
    let report = gc_noverify.collect().expect("cycle mark succeeds");
    assert_eq!(report.marked_count, 3);
    assert_eq!(report.deleted_count, 0);

    // With verify_index_blobs = true, tampered/mismatched index bytes are detected and abort!
    let mut cfg_verify = test_gc_config();
    cfg_verify.verify_index_blobs = true;
    let gc_verify =
        GarbageCollector::new(cfg_verify, registry, store, live_roots, volume_roots, clock)
            .expect("gc verify");
    let err = gc_verify
        .collect()
        .expect_err("tampered index blob must fail verification");
    assert!(matches!(err, RegistryError::MarkAborted { .. }));
}

// -----------------------------------------------------------------------------
// 13. Concurrent Unversioned Reservation-vs-GC Stress Test (A:F12 unversioned)
// -----------------------------------------------------------------------------

#[test]
fn unversioned_reservation_concurrent_stress() {
    let dir = TempDir::new("unversioned-stress");
    let raw_store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let store = Arc::new(UnversionedStore::new(raw_store));
    let clock = Arc::new(SystemClock);
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    // Short grace period so unreferenced blobs become deletable rapidly.
    let cfg = GcConfig::new(10, 40, 10, 80).expect("valid config");
    let gc = Arc::new(
        GarbageCollector::new(
            cfg.clone(),
            registry.clone(),
            store.clone(),
            live_roots.clone(),
            volume_roots.clone(),
            clock.clone(),
        )
        .expect("gc"),
    );

    // Seed old repeating blobs and age them past G!
    let pool: Arc<Vec<(BlobId, Vec<u8>)>> = Arc::new(
        (0..12u32)
            .map(|i| {
                let data = format!("unversioned-reusable-blob-{i}").into_bytes();
                let id = put_data_bytes(&*store, &data);
                (id, data)
            })
            .collect(),
    );
    thread::sleep(Duration::from_millis(cfg.grace_period_g_ms + 20));

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(4));

    let mut handles = Vec::new();
    for t_idx in 0..3usize {
        let store = store.clone();
        let registry = registry.clone();
        let live_roots = live_roots.clone();
        let pool = pool.clone();
        let stop = stop.clone();
        let barrier = barrier.clone();

        handles.push(thread::spawn(move || {
            barrier.wait();
            let mut seq = 0u64;
            while !stop.load(Ordering::Relaxed) {
                seq += 1;
                let job_id = JobId::new(10, t_idx as u64);
                let (reuse_id, reuse_bytes) = &pool[(seq as usize + t_idx) % pool.len()];

                // Unversioned protocol: reserve BEFORE checking head/reusing old blob!
                let res = registry
                    .reserve_blobs(&[*reuse_id], 5_000)
                    .expect("reserve");
                if store.head(reuse_id).expect("head").is_none() {
                    store.put(reuse_id, reuse_bytes).expect("put missing");
                }
                let unique = format!("unversioned-dirty-{t_idx}-{seq}");
                let dirty_id = put_data_bytes(&*store, unique.as_bytes());
                let manifest_id = put_index_opaque(
                    &*store,
                    IndexKind::Manifest,
                    vec![*reuse_id, dirty_id],
                    b"unv-manifest",
                );

                // Commit root BEFORE releasing reservation
                live_roots.set_job_manifest(job_id, manifest_id);
                registry.release_reservation(res).expect("release");

                if seq.is_multiple_of(11) {
                    live_roots.remove_job(job_id);
                }
                thread::sleep(Duration::from_millis(2));
            }
        }));
    }

    let gc_handle = {
        let gc = gc.clone();
        let store = store.clone();
        let live_roots = live_roots.clone();
        let stop = stop.clone();
        let barrier = barrier.clone();
        let deleted = Arc::new(AtomicUsize::new(0));
        let deleted_out = deleted.clone();

        let h = thread::spawn(move || {
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let report = gc.collect().expect("gc collect");
                assert!(
                    report.dangling_refs.is_empty(),
                    "dangling refs during unversioned stress: {:?}",
                    report.dangling_refs
                );
                deleted.fetch_add(report.deleted_count, Ordering::Relaxed);

                let roots: Vec<BlobId> = live_roots
                    .snapshot_all()
                    .into_iter()
                    .flat_map(|(_, r)| r)
                    .collect();
                let dangling = verify_reachable_closure(&*store, &roots).expect("verify");
                assert!(
                    dangling.is_empty(),
                    "dangling refs in live jobs during unversioned stress: {dangling:?}"
                );
                thread::sleep(Duration::from_millis(4));
            }
        });
        (h, deleted_out)
    };

    thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::Relaxed);

    for h in handles {
        h.join().expect("uploader thread");
    }
    gc_handle.0.join().expect("gc thread");

    thread::sleep(Duration::from_millis(cfg.grace_period_g_ms + 20));
    let final_report = gc.collect().expect("final gc");
    assert!(final_report.dangling_refs.is_empty());
    let total_deleted = gc_handle.1.load(Ordering::Relaxed) + final_report.deleted_count;
    assert!(total_deleted > 0, "expected unreferenced blobs reclaimed");
}

// -----------------------------------------------------------------------------
// 14. HTTP Error & Edge Cases (400/404/409 + Retire Pinned Epoch via HTTP)
// -----------------------------------------------------------------------------

#[test]
fn http_binary_error_codes_and_epoch_retirement() {
    let dir = TempDir::new("http-errors");
    let blob_dir = dir.path().join("blobs");
    let state_dir = dir.path().join("state");
    let addr_file = dir.path().join("addr.txt");

    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let d1 = put_data_bytes(&store, b"tpl-e1-bytes");
    let m1 = put_index_opaque(&store, IndexKind::Manifest, vec![d1], b"e1");
    let d2 = put_data_bytes(&store, b"tpl-e2-bytes");
    let m2 = put_index_opaque(&store, IndexKind::Manifest, vec![d2], b"e2");

    let (_guard, addr) = spawn_registry_binary(&blob_dir, &state_dir, &addr_file);

    // 404 on unknown endpoint / missing template / missing snapshot
    assert_eq!(http_request(addr, "GET", "/v1/does-not-exist", None).0, 404);
    assert_eq!(
        http_request(addr, "GET", "/v1/templates/missing", None).0,
        404
    );
    assert_eq!(
        http_request(addr, "GET", "/v1/snapshots/missing", None).0,
        404
    );

    // 400 on malformed JSON or invalid blob key
    assert_eq!(
        http_request(addr, "POST", "/v1/templates/bad", Some("not json")).0,
        400
    );
    assert_eq!(
        http_request(
            addr,
            "POST",
            "/v1/templates/bad",
            Some("{\"manifest\":\"invalid-key\",\"schema_epoch\":1}")
        )
        .0,
        400
    );

    // Register epoch 1, upgrade to epoch 2
    let k1 = format_key(&m1).unwrap();
    let k2 = format_key(&m2).unwrap();
    assert_eq!(
        http_request(
            addr,
            "POST",
            "/v1/templates/retire-me",
            Some(&format!("{{\"manifest\":\"{k1}\",\"schema_epoch\":1}}"))
        )
        .0,
        200
    );
    assert_eq!(
        http_request(
            addr,
            "POST",
            "/v1/templates/retire-me",
            Some(&format!("{{\"manifest\":\"{k2}\",\"schema_epoch\":2}}"))
        )
        .0,
        200
    );

    // Cannot retire active epoch 2 -> 400
    assert_eq!(
        http_request(addr, "DELETE", "/v1/templates/retire-me?epoch=2", None).0,
        400
    );

    // Retire pinned epoch 1 -> 200, then GC reclaims m1 + d1!
    assert_eq!(
        http_request(addr, "DELETE", "/v1/templates/retire-me?epoch=1", None).0,
        200
    );
    thread::sleep(Duration::from_millis(100));
    let (status, body) = http_request(addr, "POST", "/v1/gc/run", None);
    assert_eq!(status, 200, "body: {body}");
    assert!(body.contains("\"deleted_count\":2"), "body: {body}");
    assert!(store.head(&m1).unwrap().is_none());
    assert!(store.head(&m2).unwrap().is_some());

    // Point a template to a missing index blob -> POST /v1/gc/run aborts with 409 Conflict!
    let missing_manifest = hash_index(b"missing-manifest-for-http-409");
    let k_missing = format_key(&missing_manifest).unwrap();
    assert_eq!(
        http_request(
            addr,
            "POST",
            "/v1/templates/broken",
            Some(&format!(
                "{{\"manifest\":\"{k_missing}\",\"schema_epoch\":1}}"
            ))
        )
        .0,
        200
    );
    let (status, body) = http_request(addr, "POST", "/v1/gc/run", None);
    assert_eq!(
        status, 409,
        "expected 409 Conflict on missing index, got {body}"
    );
}

// -----------------------------------------------------------------------------
// 15. Per-Blob Stripe Serialization: delete_if_unreserved vs reserve_blobs
// -----------------------------------------------------------------------------

#[test]
fn delete_if_unreserved_serializes_against_concurrent_reserve() {
    let clock = Arc::new(ManualClock::new(1_000));
    let registry = Arc::new(ManifestRegistry::in_memory(clock));
    let target = hash_data(b"stripe-serialized-blob");

    let entered_delete = Arc::new(Barrier::new(2));
    let delete_finished = Arc::new(AtomicBool::new(false));

    let reg_del = registry.clone();
    let entered_del = entered_delete.clone();
    let finished_del = delete_finished.clone();
    let del_handle = thread::spawn(move || {
        reg_del
            .delete_if_unreserved(&target, || {
                entered_del.wait();
                thread::sleep(Duration::from_millis(40));
                finished_del.store(true, Ordering::SeqCst);
                Ok(true)
            })
            .expect("delete_if_unreserved")
    });

    // Wait until delete_if_unreserved is actively inside delete_fn holding the stripe lock
    entered_delete.wait();

    // reserve_blobs for the SAME blob must block until delete_fn finishes!
    let res = registry
        .reserve_blobs(&[target], 10_000)
        .expect("reserve after delete");
    assert!(
        delete_finished.load(Ordering::SeqCst),
        "reserve_blobs must not overtake an in-flight delete_if_unreserved on the same blob"
    );
    assert_eq!(del_handle.join().expect("join"), Some(true));

    // Conversely, while reserved, delete_if_unreserved skips without invoking delete_fn
    let ran = AtomicBool::new(false);
    let skipped = registry
        .delete_if_unreserved(&target, || {
            ran.store(true, Ordering::SeqCst);
            Ok(true)
        })
        .expect("delete skipped");
    assert_eq!(skipped, None);
    assert!(!ran.load(Ordering::SeqCst));

    registry.release_reservation(res).expect("release");
}

// -----------------------------------------------------------------------------
// 16. Deterministic Mark-vs-Release-Reservation Race Protection
// -----------------------------------------------------------------------------

#[test]
fn reservation_released_between_mark_and_sweep_protects_newly_committed_blob() {
    let dir = TempDir::new("mark-release-race");
    let raw_store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let timed_store = Arc::new(ManualClockBlobStore::new(raw_store, clock.clone()));
    let store = Arc::new(UnversionedStore::new(timed_store));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    let old_blob = put_data_bytes(&*store, b"old-blob-reused-mid-gc");
    let cfg = test_gc_config();
    let gc = GarbageCollector::new(
        cfg.clone(),
        registry.clone(),
        store.clone(),
        live_roots.clone(),
        volume_roots,
        clock.clone(),
    )
    .expect("gc");

    // Age blob past grace period G
    clock.advance(cfg.grace_period_g_ms + 5_000);

    // 1. GC starts and finishes mark() while old_blob is unreferenced and unreserved
    let mark = gc.mark().expect("mark");
    assert!(!mark.marked.contains(&old_blob));

    // 2. Uploader reserves old_blob, commits a live manifest referencing it, AND releases
    //    the reservation BEFORE GC runs sweep(&mark)!
    let res = registry
        .reserve_blobs(&[old_blob], 10_000)
        .expect("reserve");
    let manifest = put_index_opaque(&*store, IndexKind::Manifest, vec![old_blob], b"mid-gc");
    live_roots.set_job_manifest(JobId::new(1, 99), manifest);
    registry.release_reservation(res).expect("release");

    // 3. Stale sweep MUST NOT delete old_blob even though reservation was already released!
    let report = gc.sweep(&mark).expect("sweep");
    assert_eq!(report.skipped_reserved_count, 1);
    assert_eq!(report.deleted_count, 0);
    assert!(
        store.head(&old_blob).unwrap().is_some(),
        "old_blob must survive stale sweep after commit+release"
    );
    drop(mark);

    // 4. Once the job exits and a NEW GC cycle runs (past grace), old_blob IS reclaimed!
    live_roots.remove_job(JobId::new(1, 99));
    clock.advance(cfg.grace_period_g_ms + 5_000);
    let r2 = gc.collect().expect("second gc");
    assert_eq!(r2.deleted_count, 2); // manifest + old_blob
    assert!(store.head(&old_blob).unwrap().is_none());
}

#[test]
fn pre_upload_reservation_of_absent_blob_is_not_dangling_ref() {
    let dir = TempDir::new("pre-upload-res");
    let raw_store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let timed_store = Arc::new(ManualClockBlobStore::new(raw_store, clock.clone()));
    let store = Arc::new(UnversionedStore::new(timed_store));
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    // One existing aged blob, one present reserved index blob referencing an aged existing
    // child + an absent child, and two not-yet-uploaded blobs (data + index) reserved before upload.
    let existing_blob = put_data_bytes(&*store, b"already-present-and-reserved");
    let aged_child = put_data_bytes(&*store, b"aged-child-of-present-reserved-idx");
    let absent_data = hash_data(b"not-yet-uploaded-data-blob");
    let present_reserved_idx = put_index_opaque(
        &*store,
        IndexKind::ExtentTreeNode,
        vec![aged_child, absent_data],
        b"present-reserved-idx",
    );
    let absent_idx_env =
        IndexEnvelope::new(IndexKind::Manifest, vec![absent_data], b"pending".to_vec());
    let absent_idx = hash_index(&absent_idx_env.encode().unwrap());

    let cfg = test_gc_config();
    let gc = GarbageCollector::new(
        cfg.clone(),
        registry.clone(),
        store.clone(),
        live_roots.clone(),
        volume_roots,
        clock.clone(),
    )
    .expect("gc");

    clock.advance(cfg.grace_period_g_ms + 5_000);

    // Uploader acquires pre-upload reservations BEFORE checking head / putting absent blobs.
    let res = registry
        .reserve_blobs(
            &[existing_blob, present_reserved_idx, absent_data, absent_idx],
            10_000,
        )
        .expect("reserve");

    // GC runs right between reserve_blobs and store.put:
    // - Must NOT report false DanglingRef or abort mark on absent reserved blobs (#62 / #68)
    // - Must protect existing_blob AND transitively protect aged_child under present_reserved_idx!
    let report = gc.collect().expect("gc must succeed cleanly");
    assert!(
        report.dangling_refs.is_empty(),
        "pre-upload reservations must not trigger false dangling refs: {:?}",
        report.dangling_refs
    );
    assert_eq!(report.deleted_count, 0);
    assert!(store.head(&existing_blob).unwrap().is_some());
    assert!(store.head(&present_reserved_idx).unwrap().is_some());
    assert!(store.head(&aged_child).unwrap().is_some());

    // Conversely, if a COMMITTED root references an absent data blob (even if also reserved),
    // GC MUST still detect and report the genuine DanglingRef!
    let bad_manifest = put_index_opaque(&*store, IndexKind::Manifest, vec![absent_data], b"bad");
    live_roots.set_job_manifest(JobId::new(1, 77), bad_manifest);
    let report2 = gc.collect().expect("gc");
    assert_eq!(report2.dangling_refs.len(), 1);
    assert_eq!(report2.dangling_refs[0].missing, absent_data);
    assert_eq!(report2.dangling_refs[0].parent, Some(bad_manifest));
    assert_eq!(
        report2.dangling_refs[0].reason,
        DanglingReason::MissingDataBlob
    );

    // And if a COMMITTED root references an absent INDEX blob that is also reserved,
    // GC MUST still abort fail-closed (`MarkAborted`) rather than masking it!
    let bad_idx_manifest =
        put_index_opaque(&*store, IndexKind::Manifest, vec![absent_idx], b"bad-idx");
    live_roots.set_job_manifest(JobId::new(1, 77), bad_idx_manifest);
    let err = gc
        .collect()
        .expect_err("missing committed index blob must still abort even if reserved");
    match err {
        RegistryError::MarkAborted { dangling_refs } => {
            assert_eq!(dangling_refs.len(), 1);
            assert_eq!(dangling_refs[0].missing, absent_idx);
            assert_eq!(dangling_refs[0].parent, Some(bad_idx_manifest));
            assert_eq!(dangling_refs[0].reason, DanglingReason::MissingIndexBlob);
        }
        other => panic!("expected MarkAborted, got {other:?}"),
    }

    registry.release_reservation(res).expect("release");
}

type DeleteHook = Box<dyn FnOnce(&BlobId) + Send>;

/// Wrapper around a `BlobStore` that fires a synchronous hook right when `delete` executes
/// (while `ManifestRegistry::delete_if_unreserved_for_mark` holds the per-blob stripe lock).
struct DeleteHookStore<S> {
    inner: Arc<S>,
    on_delete: Arc<Mutex<Option<DeleteHook>>>,
}

impl<S: BlobStore> BlobStore for DeleteHookStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }
    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }
    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }
    fn list(&self, prefix: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(prefix)
    }
    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        if let Some(hook) = self.on_delete.lock().unwrap().take() {
            hook(id);
        }
        self.inner.delete(id, expected_version)
    }
}

/// Deterministic schedule-exploring test for all critical unversioned reservation-vs-GC
/// interleavings (zero sleeps, barrier/channel synchronized).
#[test]
fn reservation_protocol_deterministic_interleavings() {
    let dir = TempDir::new("det-interleavings");
    let raw_store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open store"));
    let t0 = SystemClock::current_unix_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let timed_store = Arc::new(ManualClockBlobStore::new(raw_store, clock.clone()));
    let unv_store = Arc::new(UnversionedStore::new(timed_store));
    let hook_slot: Arc<Mutex<Option<DeleteHook>>> = Arc::new(Mutex::new(None));
    let store = Arc::new(DeleteHookStore {
        inner: unv_store,
        on_delete: hook_slot.clone(),
    });
    let registry = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());
    let cfg = test_gc_config();
    let gc = Arc::new(
        GarbageCollector::new(
            cfg.clone(),
            registry.clone(),
            store.clone(),
            live_roots.clone(),
            volume_roots.clone(),
            clock.clone(),
        )
        .expect("gc"),
    );

    // Interleaving 1 (delete wins stripe before reserve_blobs):
    // GC starts sweep and enters `store.delete(blob)` under the per-blob stripe lock.
    // While delete is mid-flight, uploader calls `reserve_blobs(&[blob])`.
    // Because both acquire the same stripe lock, `reserve_blobs` MUST block until delete
    // finishes on disk, so uploader's subsequent `store.head(blob)` observes `None` and
    // re-uploads `blob` before committing!
    let payload1 = b"interleaving-1-delete-before-reserve";
    let blob1 = put_data_bytes(&*store, payload1);
    clock.advance(cfg.grace_period_g_ms + 5_000);
    let mark1 = gc.mark().expect("mark1");
    assert!(!mark1.marked.contains(&blob1));

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    *hook_slot.lock().unwrap() = Some(Box::new(move |_| {
        entered_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    }));

    let gc_for_sweep = gc.clone();
    let sweep_handle = thread::spawn(move || gc_for_sweep.sweep(&mark1).expect("sweep1"));
    // Wait until GC is inside `delete_if_unreserved_for_mark` holding the stripe lock.
    entered_rx.recv().unwrap();

    let reg_for_up = registry.clone();
    let store_for_up = store.clone();
    let (res_started_tx, res_started_rx) = std::sync::mpsc::channel::<()>();
    let (res_returned_tx, res_returned_rx) = std::sync::mpsc::channel::<()>();
    let up_handle = thread::spawn(move || {
        res_started_tx.send(()).unwrap();
        let res = reg_for_up.reserve_blobs(&[blob1], 10_000).expect("reserve");
        res_returned_tx.send(()).unwrap();
        // After reserve_blobs returns, delete MUST already have completed -> head is None!
        assert!(
            store_for_up.head(&blob1).unwrap().is_none(),
            "delete held stripe before reserve_blobs; head must observe deletion"
        );
        store_for_up.put(&blob1, payload1).expect("re-put");
        res
    });

    res_started_rx.recv().unwrap();
    // Verify `reserve_blobs` has NOT bypassed the stripe lock while delete is blocked.
    assert!(
        res_returned_rx
            .recv_timeout(Duration::from_millis(25))
            .is_err(),
        "reserve_blobs must block on stripe lock while delete is in flight"
    );

    // Let delete finish; reserve_blobs unblocks, observes None, re-uploads.
    release_tx.send(()).unwrap();
    let sweep_rep = sweep_handle.join().expect("sweep join");
    assert_eq!(sweep_rep.deleted_count, 1);
    let res1 = up_handle.join().expect("uploader join");
    let m1 = put_index_opaque(&*store, IndexKind::Manifest, vec![blob1], b"m1");
    live_roots.set_job_manifest(JobId::new(9, 1), m1);
    registry.release_reservation(res1).expect("release1");
    assert!(
        verify_reachable_closure(&*store, &[m1])
            .expect("verify1")
            .is_empty()
    );

    // Interleaving 2 (reserve wins stripe before delete, with template commit + release
    // while mark is active):
    // GC completes `mark` before uploader reserves; uploader reserves, confirms head == Some,
    // commits template into registry AND releases reservation before sweep runs.
    let blob2 = put_data_bytes(&*store, b"interleaving-2-template-commit-release");
    clock.advance(cfg.grace_period_g_ms + 5_000);
    let mark2 = gc.mark().expect("mark2");
    assert!(!mark2.marked.contains(&blob2));

    let res2 = registry.reserve_blobs(&[blob2], 10_000).expect("reserve2");
    assert!(store.head(&blob2).unwrap().is_some());
    let m2 = put_index_opaque(&*store, IndexKind::Manifest, vec![blob2], b"m2");
    registry
        .register_template("det-tpl", m2, 1)
        .expect("register_template");
    registry.release_reservation(res2).expect("release2");

    let sweep2 = gc.sweep(&mark2).expect("sweep2");
    assert!(sweep2.dangling_refs.is_empty());
    assert!(
        sweep2.skipped_reserved_count >= 1,
        "released_protection must shield blob2 from active mark2 sweep"
    );
    assert!(store.head(&blob2).unwrap().is_some());
    drop(mark2);

    // Subsequent GC cycle sees `det-tpl` directly and keeps both m2 and blob2 intact.
    clock.advance(cfg.grace_period_g_ms + 5_000);
    let rep3 = gc.collect().expect("gc3");
    assert!(rep3.dangling_refs.is_empty());
    assert!(
        verify_reachable_closure(&*store, &[m1, m2])
            .expect("verify3")
            .is_empty()
    );
}
