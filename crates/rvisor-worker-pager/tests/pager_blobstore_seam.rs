#![forbid(unsafe_code)]

//! End-to-end integration tests for [`PagerClientBlobStore`] (over real `PagerDaemon` +
//! `rvisor-ring` shared-memory IPC) and [`PagerCacheBlobStore`], verifying transparent
//! interoperability with `rvisor-blob` (`ExtentTree`, `SnapshotManifest`, `FamilyArenaStore`,
//! `FamilyOverlayStore`) and `rvisor-worker-pager` (`BlobProfile`, `HotSetHintIndex`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{
    BlobError, BlobStore, DEFAULT_BLOB_CAP, ExtentTree, FamilyArenaStore, FamilyId,
    FamilyOverlayStore, LocalDirStore, SnapshotKind, SnapshotManifest, SnapshotMode, SnapshotParts,
    hash_data,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    BlobProfile, BlobProfileKey, BlobProfileRecorder, CacheConfig, HotSetHintIndex, PagerBlobStore,
    PagerCache, PagerCacheBlobStore, PagerClient, PagerClientBlobStore, PagerConfig, PagerDaemon,
    ProfileTrigger, SandboxRegistration,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-pager-adapter-{label}-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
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

fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ (u64::from(seed) << 40);
    for (i, b) in out.iter_mut().enumerate() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407 ^ (i as u64));
        *b = (state >> 56) as u8;
    }
    out
}

#[test]
fn pager_client_blobstore_roundtrip_and_local_span_hit_caching() {
    let tmp = TempDir::new("client-rt");
    let store_dir = tmp.path().join("store");
    let cache_dir = tmp.path().join("cache");
    let sock_path = tmp.path().join("pager.sock");

    let backing = Arc::new(LocalDirStore::open(&store_dir).expect("open backing"));
    let mut cfg = PagerConfig::new(&cache_dir);
    cfg.fetch_unit_bytes = 256 * 1024;
    let daemon = PagerDaemon::new(cfg, Arc::clone(&backing) as Arc<dyn PagerBlobStore>)
        .expect("start daemon");
    daemon.bind_unix(&sock_path).expect("bind unix");

    let job_id = JobId::new(1, 10);
    daemon
        .register_sandbox(SandboxRegistration::new(job_id, 1, PlacementEpoch(1)))
        .expect("register sandbox");
    let client = PagerClient::connect_unix(job_id, &sock_path).expect("connect");
    let pager_store = PagerClientBlobStore::new(client);

    // 1. Upload via `BlobStore::put` -> `PagerClient::put_memfd` (`SCM_RIGHTS`).
    let payload_512k = pattern_bytes(512 * 1024, 7);
    let blob_id = hash_data(&payload_512k);
    let meta = pager_store
        .put(&blob_id, &payload_512k)
        .expect("put 512 KiB");
    assert_eq!(meta.size, payload_512k.len() as u64);

    // Wrong BlobId MUST be rejected with BlobIdMismatch.
    let wrong_id = hash_data(b"different content");
    assert!(matches!(
        pager_store.put(&wrong_id, &payload_512k),
        Err(BlobError::BlobIdMismatch { .. })
    ));

    // 2. Read 64 sequential 4 KiB pages inside the first 256 KiB fetch unit:
    //    only the FIRST page should issue a ring `ResolveBlob` IPC; the other 63 must hit
    //    the locally cached open FD + verified span directly (zero extra ring IPCs!).
    for page in 0..64usize {
        let off = (page * 4096) as u64;
        let got = pager_store
            .get_range(&blob_id, off, 4096)
            .expect("get_range 4K");
        assert_eq!(got, &payload_512k[off as usize..off as usize + 4096]);
    }
    let st = pager_store.stats();
    assert_eq!(
        st.pager_resolves, 1,
        "all 64 4 KiB reads inside one 256 KiB fetch unit must use exactly 1 pager IPC"
    );
    assert_eq!(st.local_span_hits, 63);

    // 3. Full `get()` fetches the remaining 256 KiB unit and returns the exact 512 KiB blob.
    let full = pager_store.get(&blob_id).expect("get full 512 KiB");
    assert_eq!(full, payload_512k);
    assert_eq!(
        pager_store.stats().pager_resolves,
        2,
        "only the second 256 KiB unit needed one more resolve IPC"
    );

    // 4. Subsequent `get()` and `head()` hit local span cache with ZERO new IPCs!
    let full2 = pager_store.get(&blob_id).expect("cached full get");
    assert_eq!(full2, payload_512k);
    let head = pager_store.head(&blob_id).expect("head").expect("exists");
    assert_eq!(head.size, payload_512k.len() as u64);
    assert_eq!(pager_store.stats().pager_resolves, 2);

    // 5. Missing blob returns `NotFound` / `head == Ok(None)`.
    let missing = hash_data(b"does-not-exist-in-pager");
    assert!(matches!(
        pager_store.get(&missing),
        Err(BlobError::NotFound(_))
    ));
    assert_eq!(pager_store.head(&missing).expect("head missing"), None);

    // 6. Out-of-bounds read returns `OutOfBounds`.
    assert!(matches!(
        pager_store.get_range(&blob_id, 512 * 1024, 4096),
        Err(BlobError::OutOfBounds { .. })
    ));

    // 7. Warden sandbox client cannot delete or list cluster blobs.
    assert!(matches!(
        pager_store.delete(&blob_id, None),
        Err(BlobError::Unauthorized(_))
    ));
    assert!(matches!(
        pager_store.list(None),
        Err(BlobError::Unauthorized(_))
    ));

    pager_store.unpin_blob(blob_id).expect("unpin");
    daemon.shutdown();
}

#[test]
fn extent_tree_snapshot_manifest_blob_profile_and_family_overlay_over_pager_client() {
    let tmp = TempDir::new("snap-pager");
    let arena = FamilyArenaStore::open(tmp.path().join("arena")).expect("open arena");
    let cache_dir = tmp.path().join("cache");
    let sock_path = tmp.path().join("pager.sock");

    // 1. Write a full snapshot (1 MiB logical guest memory) into the shared store.
    let mut mem = vec![0u8; 1024 * 1024];
    for p in 0..256usize {
        if p % 2 == 0 {
            let page = pattern_bytes(4096, (p & 0xFF) as u8);
            mem[p * 4096..(p + 1) * 4096].copy_from_slice(&page);
        }
    }
    let (fs_root, _) = arena
        .shared_store()
        .put_data(b"fake-rootfs-index")
        .expect("put fs");
    let (base_tree, _) =
        ExtentTree::write_full(&*arena.shared_store(), &mem, DEFAULT_BLOB_CAP, &[])
            .expect("write_full");
    let base_manifest = SnapshotManifest {
        parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
        mode: SnapshotMode::Full,
        kind: SnapshotKind::Durable,
        family_id: None,
        parent_snapshot: None,
        base_image: None,
        fs_root,
        memory_tree_root: Some(base_tree.root_blob()),
        memory_size: mem.len() as u64,
        gpu_tree_root: None,
        gpu_size: 0,
        schema_epoch: 1,
        arch: 2,
        created_unix_ms: 1_700_000_000_000,
    };
    let (base_snap_id, _) = base_manifest
        .store_to(&*arena.shared_store())
        .expect("store base manifest");

    // 2. Write a delta snapshot into family 42's arena overlay modifying 4 pages.
    let overlay_write = arena
        .overlay_store(FamilyId::new(42))
        .expect("overlay write");
    let dirty_p10 = pattern_bytes(4096, 201);
    let dirty_p200 = pattern_bytes(4096, 202);
    let (delta_tree, _) = base_tree
        .write_delta(
            &*overlay_write,
            &[(10 * 4096, &dirty_p10), (200 * 4096, &dirty_p200)],
            None,
            DEFAULT_BLOB_CAP,
        )
        .expect("write_delta");
    let delta_manifest = SnapshotManifest {
        parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
        mode: SnapshotMode::Delta,
        kind: SnapshotKind::Durable,
        family_id: Some(FamilyId::new(42)),
        parent_snapshot: Some(base_snap_id),
        base_image: None,
        fs_root,
        memory_tree_root: Some(delta_tree.root_blob()),
        memory_size: mem.len() as u64,
        gpu_tree_root: None,
        gpu_size: 0,
        schema_epoch: 1,
        arch: 2,
        created_unix_ms: 1_700_000_005_000,
    };
    let (delta_snap_id, _) = delta_manifest
        .store_to(&*overlay_write)
        .expect("store delta manifest");

    // 3. Build a tenant-isolated BlobProfile + HotSetHintIndex for the delta snapshot.
    let mut rec = BlobProfileRecorder::new(
        BlobProfileKey::new(delta_snap_id, "func-worker", 7),
        ProfileTrigger::SnapshotRestoreToQuiet,
    );
    rec.record_memory(10 * 4096, 4096);
    rec.record_memory(200 * 4096, 4096);
    rec.record_memory(0, 4096);
    let profile = rec.finish();
    let (profile_id, _) = profile
        .store_to(&*arena.shared_store())
        .expect("store profile");
    let (hint_id, _hint) = HotSetHintIndex::build_and_store(
        &*overlay_write,
        &*arena.shared_store(),
        delta_snap_id,
        &delta_tree,
        &profile,
        1024 * 1024,
    )
    .expect("build hot hint")
    .expect("non-empty hot set");

    // 4. Restore the delta snapshot through a real PagerDaemon + PagerClientBlobStore (for
    //    shared base blobs) combined with FamilyOverlayStore (for family 42 delta blobs)!
    let daemon = PagerDaemon::new(
        PagerConfig::new(&cache_dir),
        arena.shared_store() as Arc<dyn PagerBlobStore>,
    )
    .expect("start daemon");
    daemon.bind_unix(&sock_path).expect("bind unix");

    let job_id = JobId::new(2, 99);
    daemon
        .register_sandbox(SandboxRegistration::new(job_id, 7, PlacementEpoch(1)))
        .expect("register sandbox");
    let client = PagerClient::connect_unix(job_id, &sock_path).expect("connect");
    let pager_shared = Arc::new(PagerClientBlobStore::new(client));
    let family_local = arena.family_store(FamilyId::new(42)).expect("family local");
    let restore_store = FamilyOverlayStore::new(
        family_local as Arc<dyn BlobStore>,
        Arc::clone(&pager_shared) as Arc<dyn BlobStore>,
    );

    let loaded_manifest =
        SnapshotManifest::load_from(&restore_store, &delta_snap_id).expect("load delta manifest");
    let loaded_tree = ExtentTree::load(
        &restore_store,
        loaded_manifest.memory_tree_root.expect("mem root"),
        loaded_manifest.memory_size,
    )
    .expect("load delta tree");

    // Load BlobProfile and prefetch via PagerClientBlobStore!
    let loaded_profile =
        BlobProfile::load_from(&*pager_shared, &profile_id).expect("load profile via pager");
    let prefetched = pager_shared
        .prefetch_blob_profile(&loaded_profile, &base_tree, Some(1024 * 1024))
        .expect("prefetch profile");
    assert!(prefetched > 0);

    // Load HotSetHintIndex via PagerClientBlobStore and verify delta + base bytes match!
    let loaded_hint =
        HotSetHintIndex::load_from(&*pager_shared, &hint_id).expect("load hint via pager");
    loaded_hint
        .validate_for(delta_snap_id, 7, loaded_manifest.memory_size)
        .expect("validate tenant");
    assert_eq!(
        loaded_tree
            .read_bytes(&restore_store, 10 * 4096, 4096)
            .expect("read p10"),
        dirty_p10
    );
    assert_eq!(
        loaded_tree
            .read_bytes(&restore_store, 200 * 4096, 4096)
            .expect("read p200"),
        dirty_p200
    );
    assert_eq!(
        loaded_tree
            .read_bytes(&restore_store, 0, 4096)
            .expect("read p0"),
        &mem[0..4096]
    );
    assert_eq!(
        loaded_tree
            .read_bytes(&restore_store, 4096, 4096)
            .expect("read zero p1"),
        vec![0u8; 4096]
    );

    assert!(pager_shared.stats().pager_resolves > 0);
    assert!(pager_shared.stats().prefetch_requests > 0);
    daemon.shutdown();
}

#[test]
fn pager_cache_blobstore_direct_in_process_roundtrip() {
    let tmp = TempDir::new("cache-rt");
    let backing = Arc::new(LocalDirStore::open(tmp.path().join("store")).expect("open"));
    let cache = Arc::new(
        PagerCache::open(
            CacheConfig {
                fetch_unit_bytes: 256 * 1024,
                ..CacheConfig::new(tmp.path().join("cache"))
            },
            Arc::clone(&backing) as Arc<dyn PagerBlobStore>,
        )
        .expect("open cache"),
    );
    let adapter = PagerCacheBlobStore::new(Arc::clone(&cache), JobId::new(3, 7));

    let payload = pattern_bytes(300 * 1024, 55);
    let id = hash_data(&payload);
    adapter.put(&id, &payload).expect("put");

    let slice = adapter.get_range(&id, 8192, 4096).expect("get_range");
    assert_eq!(slice, &payload[8192..12288]);
    let full = adapter.get(&id).expect("get full");
    assert_eq!(full, payload);
    assert!(cache.is_pinned(&id));

    adapter.release_all_pins();
    assert!(!cache.is_pinned(&id));
    assert!(adapter.stats().pager_resolves >= 2);

    // Invalid BlobTag must fail with InvalidBlobTag rather than Io.
    let bad_id = rvisor_blob::BlobId::from_bytes([0xFF; 33]);
    assert!(matches!(
        adapter.get(&bad_id),
        Err(BlobError::InvalidBlobTag(_))
    ));
    assert!(matches!(
        adapter.get_range(&bad_id, 0, 4),
        Err(BlobError::InvalidBlobTag(_))
    ));
}
