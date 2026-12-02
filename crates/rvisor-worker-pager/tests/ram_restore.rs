#![forbid(unsafe_code)]

//! End-to-end integration tests for [`rvisor_worker_pager::ram_restore`] against a real
//! [`PagerDaemon`] and counting [`PagerBlobStore`].

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_FETCH_UNIT, DEFAULT_LEAF_SIZE,
    EXTENT_PAGE_SIZE, ExtentRun, ExtentSource, ExtentTree, ExtentTreeNode, LeafManifest,
    LocalDirStore,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_ring::RingPair;
use rvisor_worker_pager::{
    FetchedImageRanges, PagerBlobStore, PagerClient, PagerConfig, PagerDaemon, PagerError,
    PagerRequest, PagerResponse, RamPiece, RamRegion, RamRestorePlan, RamRestoreResolver,
    RamRestoreRetryPolicy, SandboxRegistration, decode_request, default_pager_ring_config,
    encode_response, fetch_image_ranges,
};

// ---------------------------------------------------------------------------
// Test isolation & harness helpers
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-ram-restore-{label}-{pid}-{seq}"));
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

struct FailWindow {
    duration: Duration,
    started: Option<Instant>,
}

struct CountingStore<S> {
    inner: S,
    get_calls: AtomicU64,
    get_range_calls: AtomicU64,
    head_calls: AtomicU64,
    sidecar_get_calls: AtomicU64,
    bytes_read: AtomicU64,
    range_delay_ms: AtomicU64,
    ranges_fetched: Mutex<Vec<(BlobId, u64, usize)>>,
    fail_range_remaining: Mutex<HashMap<(BlobId, u64), usize>>,
    fail_range_window: Mutex<HashMap<(BlobId, u64), FailWindow>>,
}

impl<S> CountingStore<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            get_calls: AtomicU64::new(0),
            get_range_calls: AtomicU64::new(0),
            head_calls: AtomicU64::new(0),
            sidecar_get_calls: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            range_delay_ms: AtomicU64::new(0),
            ranges_fetched: Mutex::new(Vec::new()),
            fail_range_remaining: Mutex::new(HashMap::new()),
            fail_range_window: Mutex::new(HashMap::new()),
        }
    }

    fn set_range_delay(&self, delay: Duration) {
        self.range_delay_ms
            .store(delay.as_millis() as u64, Ordering::Relaxed);
    }

    fn fail_range_times(&self, blob_id: BlobId, offset: u64, times: usize) {
        self.fail_range_remaining
            .lock()
            .unwrap()
            .insert((blob_id, offset), times);
    }

    fn fail_range_for(&self, blob_id: BlobId, offset: u64, duration: Duration) {
        self.fail_range_window.lock().unwrap().insert(
            (blob_id, offset),
            FailWindow {
                duration,
                started: None,
            },
        );
    }

    fn reset_counters(&self) {
        self.get_calls.store(0, Ordering::Relaxed);
        self.get_range_calls.store(0, Ordering::Relaxed);
        self.head_calls.store(0, Ordering::Relaxed);
        self.sidecar_get_calls.store(0, Ordering::Relaxed);
        self.bytes_read.store(0, Ordering::Relaxed);
        self.ranges_fetched.lock().unwrap().clear();
    }

    fn total_fetch_calls(&self) -> u64 {
        self.get_calls.load(Ordering::Relaxed)
            + self.get_range_calls.load(Ordering::Relaxed)
            + self.head_calls.load(Ordering::Relaxed)
            + self.sidecar_get_calls.load(Ordering::Relaxed)
    }

    fn get_calls(&self) -> u64 {
        self.get_calls.load(Ordering::Relaxed)
    }

    fn get_range_calls(&self) -> u64 {
        self.get_range_calls.load(Ordering::Relaxed)
    }

    fn bytes_read(&self) -> u64 {
        self.bytes_read.load(Ordering::Relaxed)
    }

    fn ranges_fetched(&self) -> Vec<(BlobId, u64, usize)> {
        self.ranges_fetched.lock().unwrap().clone()
    }
}

impl<S: BlobStore> BlobStore for CountingStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.get_calls.fetch_add(1, Ordering::Relaxed);
        let bytes = self.inner.get(id)?;
        self.bytes_read
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let delay = self.range_delay_ms.load(Ordering::Relaxed);
        if delay > 0 {
            thread::sleep(Duration::from_millis(delay));
        }
        self.get_range_calls.fetch_add(1, Ordering::Relaxed);
        self.ranges_fetched.lock().unwrap().push((*id, offset, len));
        let should_fail = {
            let mut guard = self.fail_range_remaining.lock().unwrap();
            if let Some(rem) = guard.get_mut(&(*id, offset))
                && *rem > 0
            {
                *rem -= 1;
                true
            } else {
                false
            }
        } || {
            let mut guard = self.fail_range_window.lock().unwrap();
            if let Some(window) = guard.get_mut(&(*id, offset)) {
                let first = *window.started.get_or_insert_with(Instant::now);
                first.elapsed() < window.duration
            } else {
                false
            }
        };
        if should_fail {
            return Err(BlobError::Io(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "injected transient backing-store failure",
            )));
        }
        let bytes = self.inner.get_range(id, offset, len)?;
        self.bytes_read
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.head_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

impl<S: PagerBlobStore> PagerBlobStore for CountingStore<S> {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        self.sidecar_get_calls.fetch_add(1, Ordering::Relaxed);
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

#[derive(Clone, Debug, Eq, PartialEq)]
enum RecordedOp {
    MapPiece {
        image_offset: u64,
        file_offset: u64,
        len: u64,
    },
    Fill {
        image_offset: u64,
        len: u64,
    },
}

type MapPieceHook = Box<dyn FnMut(u64, u64) + Send>;

struct TestRamRegion {
    page_size: u64,
    inner: Mutex<(Vec<u8>, Vec<RecordedOp>)>,
    on_map_piece: Mutex<Option<MapPieceHook>>,
}

impl TestRamRegion {
    fn new(ram_bytes: usize, page_size: u64) -> Self {
        Self {
            page_size,
            inner: Mutex::new((vec![0u8; ram_bytes], Vec::new())),
            on_map_piece: Mutex::new(None),
        }
    }

    fn set_on_map_piece(&self, hook: impl FnMut(u64, u64) + Send + 'static) {
        *self.on_map_piece.lock().unwrap() = Some(Box::new(hook));
    }

    fn write_guest_bytes(&self, offset: usize, bytes: &[u8]) {
        let mut guard = self.inner.lock().unwrap();
        guard.0[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    fn image(&self) -> Vec<u8> {
        self.inner.lock().unwrap().0.clone()
    }

    fn ops(&self) -> Vec<RecordedOp> {
        self.inner.lock().unwrap().1.clone()
    }
}

impl RamRegion for TestRamRegion {
    fn map_piece(
        &self,
        image_offset: u64,
        file: BorrowedFd<'_>,
        file_offset: u64,
        len: u64,
    ) -> io::Result<()> {
        assert!(
            image_offset.is_multiple_of(self.page_size)
                && file_offset.is_multiple_of(self.page_size)
                && len.is_multiple_of(self.page_size),
            "map_piece alignment violation: img={image_offset} file={file_offset} len={len} page={}",
            self.page_size
        );
        let dup = File::from(file.try_clone_to_owned()?);
        let mut buf = vec![0u8; len as usize];
        dup.read_exact_at(&mut buf, file_offset)?;

        {
            let mut guard = self.inner.lock().unwrap();
            let start = image_offset as usize;
            let end = start + buf.len();
            if end > guard.0.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "map_piece out of region bounds",
                ));
            }
            guard.0[start..end].copy_from_slice(&buf);
            guard.1.push(RecordedOp::MapPiece {
                image_offset,
                file_offset,
                len,
            });
        }
        if let Some(hook) = self.on_map_piece.lock().unwrap().as_mut() {
            hook(image_offset, len);
        }
        Ok(())
    }

    fn fill(&self, image_offset: u64, bytes: &[u8]) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let start = image_offset as usize;
        let end = start + bytes.len();
        if end > guard.0.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fill out of region bounds",
            ));
        }
        guard.0[start..end].copy_from_slice(bytes);
        guard.1.push(RecordedOp::Fill {
            image_offset,
            len: bytes.len() as u64,
        });
        Ok(())
    }

    fn host_page_size(&self) -> u64 {
        self.page_size
    }
}

fn non_zero_pattern(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut state: u64 =
        0x9E37_79B9_7F4A_7C15 ^ u64::from(seed).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    for (i, b) in out.iter_mut().enumerate() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407 ^ (i as u64));
        let v = (state >> 56) as u8;
        *b = if v == 0 { 0x5A } else { v };
    }
    out
}

/// Write leaf-manifest sidecars for every data blob referenced by `tree` so the pager can fetch
/// individual units without downloading whole blobs to derive manifests.
fn attach_leaf_manifests(store: &dyn PagerBlobStore, tree: &ExtentTree) {
    let mut seen = HashSet::new();
    for run in tree.all_runs() {
        if let ExtentSource::Blob { blob_id, .. } = run.source
            && seen.insert(blob_id)
        {
            let data = store.get(&blob_id).expect("read data blob");
            let (computed_id, manifest) =
                LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE)
                    .expect("compute leaf manifest");
            assert_eq!(computed_id, blob_id);
            store
                .put_leaf_manifest_sidecar(&blob_id, &manifest)
                .expect("put sidecar");
        }
    }
}

fn setup_daemon(
    tmp: &TempDir,
    fetch_unit_bytes: usize,
) -> (
    Arc<CountingStore<LocalDirStore>>,
    PagerDaemon,
    PathBuf,
    JobId,
) {
    let store_dir = tmp.path().join("store");
    let cache_dir = tmp.path().join("cache");
    let sock_path = tmp.path().join("pager.sock");
    let backing = Arc::new(CountingStore::new(
        LocalDirStore::open(&store_dir).expect("open store"),
    ));
    let mut cfg = PagerConfig::new(&cache_dir);
    cfg.fetch_unit_bytes = fetch_unit_bytes;
    cfg.boot_id_override = Some("test-boot".into());
    let daemon = PagerDaemon::new(cfg, Arc::clone(&backing) as Arc<dyn PagerBlobStore>)
        .expect("start pager daemon");
    daemon.bind_unix(&sock_path).expect("bind unix");

    let job = JobId::new(42, 1);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 7, PlacementEpoch(1)))
        .expect("register sandbox");

    (backing, daemon, sock_path, job)
}

// ---------------------------------------------------------------------------
// 1. Fully resident RAM image (zero runs, data runs, multi-unit run)
// ---------------------------------------------------------------------------

#[test]
fn ram_restore_full_resident_over_real_daemon() {
    let tmp = TempDir::new("full-res");
    let unit = DEFAULT_FETCH_UNIT; // 256 KiB
    let (backing, daemon, sock_path, job) = setup_daemon(&tmp, unit);

    // 6 * 256 KiB = 1.5 MiB RAM image:
    // [0..256K): zero
    // [256K..288K): 32 KiB data run
    // [288K..512K): zero
    // [512K..1280K): 768 KiB (3 fetch units) data run
    // [1280K..1536K): zero
    let mut ram = vec![0u8; 6 * unit];
    ram[unit..unit + 32 * 1024].copy_from_slice(&non_zero_pattern(32 * 1024, 1));
    ram[2 * unit..5 * unit].copy_from_slice(&non_zero_pattern(3 * unit, 2));

    let (tree, _) = ExtentTree::write_full(backing.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);

    // Pre-warm every data run completely in the pager cache.
    for run in tree.all_runs() {
        if let ExtentSource::Blob {
            blob_id,
            blob_offset,
        } = run.source
        {
            daemon
                .cache()
                .prefetch_range(blob_id, u64::from(blob_offset), run.len)
                .unwrap();
        }
    }
    backing.reset_counters();

    let mut client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut client).unwrap();

    assert_eq!(plan.missing_bytes(), 0);
    assert!(plan.missing_ranges().is_empty());
    assert_eq!(plan.resident_pieces(), 2);
    assert_eq!(plan.resident_bytes(), (32 * 1024 + 3 * unit) as u64);
    assert_eq!(plan.zero_bytes(), ram.len() as u64 - plan.resident_bytes());
    // Exactly 2 query_present requests (one per data run); zero runs cause 0 requests.
    assert_eq!(plan.pager_requests(), 2);
    assert_eq!(backing.total_fetch_calls(), 0);

    let region = Arc::new(TestRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let applied = plan.apply_resident(&region).unwrap();
    assert_eq!(applied.bytes_mapped, plan.resident_bytes());
    assert_eq!(applied.bytes_filled, 0);
    assert_eq!(region.image(), ram);
    assert_eq!(backing.total_fetch_calls(), 0);

    // Faulting zero runs and already-resident runs issues 0 requests.
    let resolver =
        RamRestoreResolver::from_plan(tree, &plan, client, Arc::clone(&region), 32).unwrap();
    resolver.on_missing(0, unit as u64).unwrap();
    resolver.on_missing((5 * unit) as u64, unit as u64).unwrap();
    resolver
        .on_missing((2 * unit + 4096) as u64, EXTENT_PAGE_SIZE)
        .unwrap();
    let counters = resolver.counters();
    assert_eq!(counters.pager_requests, 2);
    assert_eq!(counters.faults_resolved, 0);
    assert_eq!(counters.bytes_fetched_by_faults, 0);
    assert!(resolver.first_touch_order().is_empty());
    assert_eq!(backing.total_fetch_calls(), 0);
}

// ---------------------------------------------------------------------------
// 2. Partly resident image: plan, zero-fetch apply, unit-granular demand faults
// ---------------------------------------------------------------------------

#[test]
fn ram_restore_partly_resident_over_real_daemon() {
    let tmp = TempDir::new("partly-res");
    let unit = DEFAULT_FETCH_UNIT; // 256 KiB
    let (backing, daemon, sock_path, job) = setup_daemon(&tmp, unit);

    // 7 * 256 KiB RAM image:
    // [0..256K): zero
    // [256K..320K): 64 KiB data run (cold)
    // [320K..512K): zero
    // [512K..1536K): 1 MiB (4 fetch units: unit 0 cold, unit 1 warm, unit 2 cold, unit 3 warm)
    // [1536K..1792K): zero
    let mut ram = vec![0u8; 7 * unit];
    ram[unit..unit + 64 * 1024].copy_from_slice(&non_zero_pattern(64 * 1024, 10));
    ram[2 * unit..6 * unit].copy_from_slice(&non_zero_pattern(4 * unit, 11));

    let (tree, _) = ExtentTree::write_full(backing.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);

    // Find the 4-unit run blob and pre-warm ONLY units 1 and 3.
    let multi_run = tree
        .all_runs()
        .into_iter()
        .find(|r| r.guest_offset == (2 * unit) as u64)
        .unwrap();
    let ExtentSource::Blob {
        blob_id: multi_blob,
        blob_offset: 0,
    } = multi_run.source
    else {
        panic!("expected 4-unit Blob run at blob_offset 0");
    };
    daemon
        .cache()
        .prefetch_range(multi_blob, unit as u64, unit as u64)
        .unwrap();
    daemon
        .cache()
        .prefetch_range(multi_blob, (3 * unit) as u64, unit as u64)
        .unwrap();
    backing.reset_counters();

    let mut client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut client).unwrap();

    // Verify exact piece layout:
    // Zero [0..256K), Missing [256K..320K), Zero [320K..512K),
    // Missing [512K..768K), Resident [768K..1024K), Missing [1024K..1280K),
    // Resident [1280K..1536K), Zero [1536K..1792K)
    let summary: Vec<(&str, u64, u64)> = plan
        .pieces()
        .iter()
        .map(|p| match p {
            RamPiece::Zero { image_offset, len } => ("zero", *image_offset, *len),
            RamPiece::Resident {
                image_offset, len, ..
            } => ("resident", *image_offset, *len),
            RamPiece::Missing { image_offset, len } => ("missing", *image_offset, *len),
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("zero", 0, unit as u64),
            ("missing", unit as u64, 64 * 1024),
            ("zero", (unit + 64 * 1024) as u64, (unit - 64 * 1024) as u64),
            ("missing", (2 * unit) as u64, unit as u64),
            ("resident", (3 * unit) as u64, unit as u64),
            ("missing", (4 * unit) as u64, unit as u64),
            ("resident", (5 * unit) as u64, unit as u64),
            ("zero", (6 * unit) as u64, unit as u64),
        ]
    );
    assert_eq!(plan.resident_pieces(), 2);
    assert_eq!(plan.resident_bytes(), (2 * unit) as u64);
    assert_eq!(plan.missing_bytes(), (64 * 1024 + 2 * unit) as u64);
    // Planning fetched NOTHING from the backing store!
    assert_eq!(backing.total_fetch_calls(), 0);

    // Applying resident pieces fetches NOTHING from the backing store!
    let region = Arc::new(TestRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let applied = plan.apply_resident(&region).unwrap();
    assert_eq!(applied.bytes_mapped, (2 * unit) as u64);
    assert_eq!(applied.bytes_filled, 0);
    assert_eq!(backing.total_fetch_calls(), 0);
    assert_eq!(
        &region.image()[3 * unit..4 * unit],
        &ram[3 * unit..4 * unit]
    );
    assert_eq!(
        &region.image()[5 * unit..6 * unit],
        &ram[5 * unit..6 * unit]
    );
    assert!(region.image()[2 * unit..3 * unit].iter().all(|&b| b == 0));
    assert!(region.image()[4 * unit..5 * unit].iter().all(|&b| b == 0));

    let plan_reqs = plan.pager_requests();
    let resolver =
        RamRestoreResolver::from_plan(tree, &plan, client, Arc::clone(&region), 16).unwrap();

    // Fault one 4 KiB page inside missing unit 0 of the 4-unit run ([512K..768K)).
    resolver
        .on_missing((2 * unit + 12 * 1024) as u64, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(backing.get_calls(), 0);
    assert_eq!(backing.get_range_calls(), 1);
    assert_eq!(backing.bytes_read(), unit as u64);
    assert_eq!(backing.ranges_fetched(), vec![(multi_blob, 0, unit)]);
    // The entire missing unit 0 is now populated in the region, while unit 2 is still absent.
    assert_eq!(
        &region.image()[2 * unit..3 * unit],
        &ram[2 * unit..3 * unit]
    );
    assert!(region.image()[4 * unit..5 * unit].iter().all(|&b| b == 0));

    // Second fault in the same unit makes NO pager request and NO store fetch.
    let reqs_after_first = resolver.counters().pager_requests;
    resolver
        .on_missing((2 * unit + 200 * 1024) as u64, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(resolver.counters().pager_requests, reqs_after_first);
    assert_eq!(backing.get_range_calls(), 1);

    // Fault the remaining two missing pieces via resolve_in_order.
    resolver
        .resolve_in_order(&[
            ((4 * unit + 4096) as u64, EXTENT_PAGE_SIZE),
            ((unit + 8192) as u64, EXTENT_PAGE_SIZE),
        ])
        .unwrap();

    assert_eq!(region.image(), ram);
    let c = resolver.counters();
    assert_eq!(c.resident_pieces_at_plan, 2);
    assert_eq!(c.resident_bytes_at_plan, (2 * unit) as u64);
    assert_eq!(c.bytes_fetched_by_faults, plan.missing_bytes());
    assert_eq!(c.bytes_mapped, plan.resident_bytes() + plan.missing_bytes());
    assert_eq!(c.bytes_filled, 0);
    assert_eq!(c.faults_resolved, 3);
    assert_eq!(c.pager_requests, plan_reqs + 3);
    assert_eq!(
        resolver.first_touch_order(),
        vec![
            ((2 * unit + 12 * 1024) as u64, EXTENT_PAGE_SIZE),
            ((4 * unit + 4096) as u64, EXTENT_PAGE_SIZE),
            ((unit + 8192) as u64, EXTENT_PAGE_SIZE),
        ]
    );
}

// ---------------------------------------------------------------------------
// 3. Concurrency against real PagerDaemon: colliding + random faults
// ---------------------------------------------------------------------------

#[test]
fn ram_restore_concurrent_faults_over_real_daemon() {
    let tmp = TempDir::new("concurrent");
    let unit = 64 * 1024; // 64 KiB fetch unit (= DEFAULT_LEAF_SIZE)
    let (backing, _daemon, sock_path, job) = setup_daemon(&tmp, unit);

    let num_units = 12usize;
    let ram = non_zero_pattern(num_units * unit, 23);
    let (tree, _) = ExtentTree::write_full(backing.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);
    backing.reset_counters();
    backing.set_range_delay(Duration::from_millis(5));

    let client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let region = Arc::new(TestRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (plan, resolver) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, client, Arc::clone(&region), 64)
            .unwrap();
    assert_eq!(plan.missing_bytes(), ram.len() as u64);
    let resolver = Arc::new(resolver);

    let threads = 8usize;
    let barrier = Arc::new(Barrier::new(threads));
    let deadline = Instant::now() + Duration::from_secs(15);

    let handles: Vec<_> = (0..threads)
        .map(|tid| {
            let res = Arc::clone(&resolver);
            let reg = Arc::clone(&region);
            let bar = Arc::clone(&barrier);
            let expected = ram.clone();
            thread::spawn(move || {
                bar.wait();
                // All 8 threads simultaneously fault unit 0 at different page offsets.
                let off0 = ((tid * 4096) % unit) as u64;
                res.on_missing(off0, 4096).unwrap();
                assert!(Instant::now() < deadline, "bounded wait exceeded on unit 0");
                assert_eq!(
                    &reg.image()[off0 as usize..off0 as usize + 4096],
                    &expected[off0 as usize..off0 as usize + 4096]
                );

                // Pseudo-random faults across all 12 units.
                let mut state = (tid as u64 + 17).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                for step in 0..40u64 {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407 ^ step);
                    let page_idx = (state as usize) % (expected.len() / 4096);
                    let off = (page_idx * 4096) as u64;
                    res.on_missing(off, 4096).unwrap();
                    assert!(Instant::now() < deadline, "bounded wait exceeded");
                    assert_eq!(
                        &reg.image()[off as usize..off as usize + 4096],
                        &expected[off as usize..off as usize + 4096]
                    );
                }
                // Touch every unit once so the full image is guaranteed resolved.
                for u in 0..num_units {
                    res.on_missing((u * unit) as u64, 4096).unwrap();
                }
            })
        })
        .collect();

    for h in handles {
        h.join().expect("fault thread panicked");
    }

    assert_eq!(region.image(), ram);
    assert_eq!(backing.get_calls(), 0);
    // Every fetch unit in the single data blob was fetched from the backing store EXACTLY once.
    assert_eq!(backing.get_range_calls(), num_units as u64);
    let mut offsets: Vec<u64> = backing
        .ranges_fetched()
        .into_iter()
        .map(|(_, off, _)| off)
        .collect();
    offsets.sort_unstable();
    let expected_offsets: Vec<u64> = (0..num_units).map(|u| (u * unit) as u64).collect();
    assert_eq!(offsets, expected_offsets);

    let c = resolver.counters();
    assert_eq!(c.bytes_fetched_by_faults, ram.len() as u64);
    assert_eq!(c.bytes_mapped, ram.len() as u64);
    assert_eq!(c.bytes_filled, 0);
    assert!(c.total_blocked > Duration::ZERO);
}

// ---------------------------------------------------------------------------
// 4. 16 KiB host page size against real PagerDaemon
// ---------------------------------------------------------------------------

#[test]
fn ram_restore_16k_host_page_over_real_daemon() {
    let tmp = TempDir::new("page-16k");
    let unit = 64 * 1024;
    let page16k = 16 * 1024u64;
    let (backing, daemon, sock_path, job) = setup_daemon(&tmp, unit);

    let mut ram = vec![0u8; 4 * unit];
    // Run 1: aligned [0..32 KiB) -> resident -> map_piece
    ram[0..32 * 1024].copy_from_slice(&non_zero_pattern(32 * 1024, 31));
    // Run 2: unaligned [64 KiB + 4 KiB .. 64 KiB + 12 KiB) (8 KiB at +4 KiB) -> resident -> fill
    ram[unit + 4096..unit + 12 * 1024].copy_from_slice(&non_zero_pattern(8192, 32));
    // Run 3: aligned [128 KiB .. 192 KiB) (64 KiB) -> missing -> fault via map_piece
    ram[2 * unit..3 * unit].copy_from_slice(&non_zero_pattern(unit, 33));
    // Run 4: aligned start 192 KiB, unaligned len 12 KiB -> missing -> fault via fill
    ram[3 * unit..3 * unit + 12 * 1024].copy_from_slice(&non_zero_pattern(12 * 1024, 34));

    let (tree, _) = ExtentTree::write_full(backing.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);

    // Pre-warm runs 1 and 2 only.
    for run in tree.all_runs() {
        if run.guest_offset < (2 * unit) as u64
            && let ExtentSource::Blob {
                blob_id,
                blob_offset,
            } = run.source
        {
            daemon
                .cache()
                .prefetch_range(blob_id, u64::from(blob_offset), run.len)
                .unwrap();
        }
    }
    backing.reset_counters();

    let client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let region = Arc::new(TestRamRegion::new(ram.len(), page16k));
    let (plan, resolver) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, client, Arc::clone(&region), 16)
            .unwrap();
    assert_eq!(backing.total_fetch_calls(), 0);
    assert_eq!(plan.resident_bytes(), (32 * 1024 + 8192) as u64);
    assert_eq!(plan.missing_bytes(), (unit + 12 * 1024) as u64);

    // Fault runs 3 and 4.
    resolver
        .on_missing((2 * unit) as u64, EXTENT_PAGE_SIZE)
        .unwrap();
    resolver
        .on_missing((3 * unit) as u64, EXTENT_PAGE_SIZE)
        .unwrap();

    assert_eq!(region.image(), ram);
    let ops = region.ops();
    assert!(ops.contains(&RecordedOp::MapPiece {
        image_offset: 0,
        file_offset: 0,
        len: 32 * 1024,
    }));
    assert!(ops.contains(&RecordedOp::Fill {
        image_offset: (unit + 4096) as u64,
        len: 8192,
    }));
    assert!(ops.contains(&RecordedOp::MapPiece {
        image_offset: (2 * unit) as u64,
        file_offset: 0,
        len: unit as u64,
    }));
    assert!(ops.contains(&RecordedOp::Fill {
        image_offset: (3 * unit) as u64,
        len: 12 * 1024,
    }));

    let c = resolver.counters();
    assert_eq!(c.bytes_mapped, (32 * 1024 + unit) as u64);
    assert_eq!(c.bytes_filled, (8192 + 12 * 1024) as u64);
}

// ---------------------------------------------------------------------------
// 5. Validation errors & protocol v1/v2 mismatch behavior
// ---------------------------------------------------------------------------

#[test]
fn ram_restore_rejects_peer_size_mismatch_oob_and_v1_mismatch() {
    let tmp = TempDir::new("errors");
    let (backing, _daemon, sock_path, job) = setup_daemon(&tmp, 64 * 1024);

    let ram = non_zero_pattern(16 * 1024, 41);
    let (tree, _) = ExtentTree::write_full(backing.as_ref(), &ram, 64 * 1024, &[]).unwrap();

    let mut client = PagerClient::connect_unix(job, &sock_path).unwrap();
    // Mismatched ram_bytes refused.
    assert!(matches!(
        RamRestorePlan::build(&tree, ram.len() as u64 + 4096, &mut client),
        Err(PagerError::InvalidRequest(_))
    ));

    // Peer run refused.
    let peer_leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![ExtentRun {
            guest_offset: 0,
            len: 4096,
            source: ExtentSource::Peer {
                worker_id: 1,
                job_id: job,
                placement_epoch: PlacementEpoch(1),
                src_offset: 0,
            },
        }],
    };
    let (peer_root, _) = backing
        .put_index(&peer_leaf.to_envelope().unwrap())
        .unwrap();
    let peer_tree = ExtentTree::load(backing.as_ref(), peer_root, 4096).unwrap();
    assert!(matches!(
        RamRestorePlan::build(&peer_tree, 4096, &mut client),
        Err(PagerError::InvalidRequest(ref msg)) if msg.contains("Peer")
    ));

    // Fault outside the image returns OutOfBounds, never panics.
    let region = Arc::new(TestRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (_plan, resolver) =
        RamRestoreResolver::prepare(tree.clone(), ram.len() as u64, client, region, 8).unwrap();
    assert!(matches!(
        resolver.on_missing(ram.len() as u64, 4096),
        Err(PagerError::OutOfBounds { .. })
    ));

    // Mismatched protocol peer: v2 PagerClient advertises only v2 and refuses a peer that
    // replies with negotiated_version = 1 (or a v1 frame) with UnsupportedVersion.
    let (client_ep, mut server_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    let server = thread::spawn(move || {
        let mut rx = Vec::new();
        server_ep
            .recv_blocking(&mut rx, Some(Duration::from_secs(5)))
            .unwrap();
        let hello = decode_request(&rx).unwrap();
        assert_eq!(hello.version, 2);
        assert!(matches!(
            hello.request,
            PagerRequest::Hello {
                min_version: 2,
                max_version: 2,
                ..
            }
        ));
        let ack = encode_response(
            2,
            hello.req_id,
            &PagerResponse::HelloAck {
                negotiated_version: 1,
            },
        )
        .unwrap();
        server_ep
            .send_blocking(&ack, Some(Duration::from_secs(5)))
            .unwrap();
    });

    assert!(matches!(
        PagerClient::connect_endpoint(job, client_ep),
        Err(PagerError::UnsupportedVersion {
            found: 1,
            min: 2,
            max: 2
        })
    ));
    server.join().expect("mock v1 peer thread panicked");
}

// ---------------------------------------------------------------------------
// 6. Shared data blob with blob_offset > 0 & unit clipping over real PagerDaemon
// ---------------------------------------------------------------------------

#[test]
fn ram_restore_shared_blob_nonzero_offsets_over_real_daemon() {
    let tmp = TempDir::new("shared-blob");
    let unit = 64 * 1024usize;
    let (backing, daemon, sock_path, job) = setup_daemon(&tmp, unit);

    let ram_len = 8 * unit; // 512 KiB
    let mut ram = vec![0u8; ram_len];
    let layouts: [(usize, usize, u8); 7] = [
        (0, 16 * 1024, 51),
        (64 * 1024, 20 * 1024, 52),
        (192 * 1024, 64 * 1024, 53),
        (320 * 1024, 28 * 1024, 54),
        (384 * 1024, 20 * 1024, 55),
        (448 * 1024, 28 * 1024, 56),
        (480 * 1024, 16 * 1024, 57),
    ];
    for &(off, len, seed) in &layouts {
        ram[off..off + len].copy_from_slice(&non_zero_pattern(len, seed));
    }
    let hot_ranges: Vec<(u64, u64)> = layouts
        .iter()
        .map(|&(off, len, _)| (off as u64, len as u64))
        .collect();

    let (tree, _) =
        ExtentTree::write_full(backing.as_ref(), &ram, 4 * 1024 * 1024, &hot_ranges).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);

    let runs = tree.all_runs();
    assert_eq!(runs.len(), 7);
    let ExtentSource::Blob {
        blob_id: shared_blob,
        blob_offset: 0,
    } = runs[0].source
    else {
        panic!("expected shared Blob run");
    };
    assert!(
        runs.iter()
            .skip(1)
            .all(|r| matches!(r.source, ExtentSource::Blob { blob_id, blob_offset } if blob_id == shared_blob && blob_offset > 0)),
        "all subsequent runs must share one blob with blob_offset > 0"
    );

    // Pre-warm ONLY unit 0 ([0..64K)) in the real daemon cache.
    daemon
        .cache()
        .prefetch_range(shared_blob, 0, unit as u64)
        .unwrap();
    backing.reset_counters();

    let mut client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let mut plan = RamRestorePlan::build(&tree, ram_len as u64, &mut client).unwrap();
    assert_eq!(backing.total_fetch_calls(), 0);

    let resident: Vec<(u64, u64, u64)> = plan
        .pieces()
        .iter()
        .filter_map(|p| match *p {
            RamPiece::Resident {
                image_offset,
                file_offset,
                len,
                ..
            } => Some((image_offset, file_offset, len)),
            _ => None,
        })
        .collect();
    assert_eq!(
        resident,
        vec![
            (0, 0, 16 * 1024),
            (64 * 1024, 16 * 1024, 20 * 1024),
            (192 * 1024, 36 * 1024, 28 * 1024),
        ]
    );

    let region = Arc::new(TestRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
    let applied = plan.apply_resident(&region).unwrap();
    assert_eq!(applied.bytes_mapped, (16 + 20 + 28) * 1024);
    assert_eq!(backing.total_fetch_calls(), 0);
    assert!(region.image()[220 * 1024..ram_len].iter().all(|&b| b == 0));

    let resolver =
        RamRestoreResolver::from_plan(tree, &plan, client, Arc::clone(&region), 16).unwrap();

    // Fault one page inside Run F (blob [148K..176K), interior to unit 2 [128K..192K)).
    resolver
        .on_missing(448 * 1024 + 8192, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(backing.get_range_calls(), 1);
    assert_eq!(
        backing.ranges_fetched(),
        vec![(shared_blob, (2 * unit) as u64, unit)]
    );
    let img = region.image();
    assert_eq!(&img[448 * 1024..476 * 1024], &ram[448 * 1024..476 * 1024]);
    // Neighboring runs E and G in the same fetch unit must remain zero until faulted.
    assert!(img[384 * 1024..448 * 1024].iter().all(|&b| b == 0));
    assert!(img[476 * 1024..ram_len].iter().all(|&b| b == 0));

    // Faulting Run E and Run G hits the already-cached unit 2 with 0 new backing store fetches.
    resolver
        .on_missing(384 * 1024 + 4096, EXTENT_PAGE_SIZE)
        .unwrap();
    resolver
        .on_missing(480 * 1024 + 4096, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(backing.get_range_calls(), 1);

    // Fault Run C's missing tail ([220K..256K), blob [64K..100K)) and Run D ([320K..348K)).
    resolver
        .on_missing(220 * 1024 + 4096, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(backing.get_range_calls(), 2);
    assert!(
        region.image()[320 * 1024..348 * 1024]
            .iter()
            .all(|&b| b == 0)
    );

    resolver
        .on_missing(320 * 1024 + 4096, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(backing.get_range_calls(), 2);
    assert_eq!(region.image(), ram);
}

// ---------------------------------------------------------------------------
// 7. Deduplicated runs and multi-unit/multi-run/zero-gap fault over real PagerDaemon
// ---------------------------------------------------------------------------

#[test]
fn ram_restore_dedup_runs_and_multi_run_zero_gap_over_real_daemon() {
    let tmp = TempDir::new("dedup-multi");
    let unit = 64 * 1024usize;
    let (backing, daemon, sock_path, job) = setup_daemon(&tmp, unit);

    // Part A: Two adjacent deduplicated runs pointing to the exact same (blob_id, blob_offset = 16K).
    let mut blob_bytes = vec![0u8; unit];
    blob_bytes[0..16 * 1024].copy_from_slice(&non_zero_pattern(16 * 1024, 61));
    let shared_slice = non_zero_pattern(32 * 1024, 62);
    blob_bytes[16 * 1024..48 * 1024].copy_from_slice(&shared_slice);
    blob_bytes[48 * 1024..64 * 1024].copy_from_slice(&non_zero_pattern(16 * 1024, 63));
    let (dedup_blob, _) = backing.put_data(&blob_bytes).unwrap();

    let dedup_len = 96 * 1024usize;
    let dedup_leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![
            ExtentRun {
                guest_offset: 0,
                len: 32 * 1024,
                source: ExtentSource::Blob {
                    blob_id: dedup_blob,
                    blob_offset: 16 * 1024,
                },
            },
            ExtentRun {
                guest_offset: 32 * 1024,
                len: 32 * 1024,
                source: ExtentSource::Blob {
                    blob_id: dedup_blob,
                    blob_offset: 16 * 1024,
                },
            },
        ],
    };
    let (dedup_root, _) = backing
        .put_index(&dedup_leaf.to_envelope().unwrap())
        .unwrap();
    let dedup_tree = ExtentTree::load(backing.as_ref(), dedup_root, dedup_len as u64).unwrap();
    attach_leaf_manifests(backing.as_ref(), &dedup_tree);

    let mut expected_dedup = vec![0u8; dedup_len];
    expected_dedup[0..32 * 1024].copy_from_slice(&shared_slice);
    expected_dedup[32 * 1024..64 * 1024].copy_from_slice(&shared_slice);

    // Cold fault: only 1 backing range fetch, each run resolved at its own guest offset.
    backing.reset_counters();
    let client_cold = PagerClient::connect_unix(job, &sock_path).unwrap();
    let region_cold = Arc::new(TestRamRegion::new(dedup_len, EXTENT_PAGE_SIZE));
    let (_plan_cold, res_cold) = RamRestoreResolver::prepare(
        dedup_tree.clone(),
        dedup_len as u64,
        client_cold,
        Arc::clone(&region_cold),
        8,
    )
    .unwrap();
    res_cold.on_missing(4096, EXTENT_PAGE_SIZE).unwrap();
    assert_eq!(backing.get_range_calls(), 1);
    assert_eq!(&region_cold.image()[0..32 * 1024], &shared_slice[..]);
    assert!(region_cold.image()[32 * 1024..].iter().all(|&b| b == 0));

    res_cold
        .on_missing(32 * 1024 + 4096, EXTENT_PAGE_SIZE)
        .unwrap();
    assert_eq!(backing.get_range_calls(), 1);
    assert_eq!(region_cold.image(), expected_dedup);
    drop(res_cold);

    // Warm plan: blob is now cached in daemon; adjacent deduplicated runs MUST NOT coalesce.
    backing.reset_counters();
    let mut client_warm = PagerClient::connect_unix(job, &sock_path).unwrap();
    let mut plan_warm =
        RamRestorePlan::build(&dedup_tree, dedup_len as u64, &mut client_warm).unwrap();
    assert_eq!(backing.total_fetch_calls(), 0);
    assert_eq!(plan_warm.resident_pieces(), 2);
    let files: Vec<&Arc<File>> = plan_warm
        .pieces()
        .iter()
        .filter_map(|piece| match piece {
            RamPiece::Resident { file, .. } => Some(file),
            _ => None,
        })
        .collect();
    assert!(Arc::ptr_eq(files[0], files[1]));
    let region_warm = Arc::new(TestRamRegion::new(dedup_len, EXTENT_PAGE_SIZE));
    plan_warm.apply_resident(&region_warm).unwrap();
    assert_eq!(region_warm.image(), expected_dedup);
    drop(client_warm);

    // Part B: Single on_missing spanning multiple fetch units, multiple adjacent runs, and a zero gap.
    let b1_data = non_zero_pattern(2 * unit, 64);
    let (b1, _) = backing.put_data(&b1_data).unwrap();
    let b2_data = non_zero_pattern(unit, 65);
    let (b2, _) = backing.put_data(&b2_data).unwrap();
    let b3_data = non_zero_pattern(unit, 66);
    let (b3, _) = backing.put_data(&b3_data).unwrap();

    let multi_len = 320 * 1024usize;
    let multi_leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![
            ExtentRun {
                guest_offset: 0,
                len: (2 * unit) as u64,
                source: ExtentSource::Blob {
                    blob_id: b1,
                    blob_offset: 0,
                },
            },
            ExtentRun {
                guest_offset: (2 * unit) as u64,
                len: 32 * 1024,
                source: ExtentSource::Blob {
                    blob_id: b2,
                    blob_offset: 16 * 1024,
                },
            },
            ExtentRun {
                guest_offset: 224 * 1024,
                len: unit as u64,
                source: ExtentSource::Blob {
                    blob_id: b3,
                    blob_offset: 0,
                },
            },
        ],
    };
    let (multi_root, _) = backing
        .put_index(&multi_leaf.to_envelope().unwrap())
        .unwrap();
    let multi_tree = ExtentTree::load(backing.as_ref(), multi_root, multi_len as u64).unwrap();
    attach_leaf_manifests(backing.as_ref(), &multi_tree);

    let mut expected_multi = vec![0u8; multi_len];
    expected_multi[0..2 * unit].copy_from_slice(&b1_data);
    expected_multi[2 * unit..2 * unit + 32 * 1024].copy_from_slice(&b2_data[16 * 1024..48 * 1024]);
    expected_multi[224 * 1024..288 * 1024].copy_from_slice(&b3_data);

    // Keep daemon alive explicitly across both sub-tests.
    let _ = daemon.cache().stats();
    backing.reset_counters();
    let client_multi = PagerClient::connect_unix(job, &sock_path).unwrap();
    let region_multi = Arc::new(TestRamRegion::new(multi_len, EXTENT_PAGE_SIZE));
    let (_plan_multi, res_multi) = RamRestoreResolver::prepare(
        multi_tree,
        multi_len as u64,
        client_multi,
        Arc::clone(&region_multi),
        8,
    )
    .unwrap();

    res_multi.on_missing(4096, 260 * 1024).unwrap();
    assert_eq!(region_multi.image(), expected_multi);
    let c = res_multi.counters();
    assert_eq!(c.faults_resolved, 1);
    let expected_bytes = (2 * unit + 32 * 1024 + unit) as u64;
    assert_eq!(c.bytes_fetched_by_faults, expected_bytes);
    assert_eq!(c.bytes_mapped + c.bytes_filled, expected_bytes);
    assert_eq!(backing.get_calls(), 0);
}

// ---------------------------------------------------------------------------
// 8. Pager daemon restart between faults & during a fault, and transient store errors
// ---------------------------------------------------------------------------

fn start_daemon_on(
    cache_dir: &Path,
    sock_path: &Path,
    fetch_unit_bytes: usize,
    backing: Arc<CountingStore<LocalDirStore>>,
    job: JobId,
) -> PagerDaemon {
    let mut cfg = PagerConfig::new(cache_dir);
    cfg.fetch_unit_bytes = fetch_unit_bytes;
    cfg.boot_id_override = Some("test-boot".into());
    let daemon =
        PagerDaemon::new(cfg, backing as Arc<dyn PagerBlobStore>).expect("start pager daemon");
    daemon
        .register_sandbox(SandboxRegistration::new(job, 7, PlacementEpoch(1)))
        .expect("register sandbox");
    daemon.bind_unix(sock_path).expect("bind unix");
    daemon
}

#[test]
fn ram_restore_pager_restart_between_faults() {
    let tmp = TempDir::new("restart-between");
    let unit = 64 * 1024usize;
    let store_dir = tmp.path().join("store");
    let cache_dir = tmp.path().join("cache");
    let sock_path = tmp.path().join("pager.sock");
    let backing = Arc::new(CountingStore::new(
        LocalDirStore::open(&store_dir).expect("open store"),
    ));
    let job = JobId::new(42, 10);
    let daemon1 = start_daemon_on(&cache_dir, &sock_path, unit, Arc::clone(&backing), job);

    // Three distinct blobs across a 4-unit RAM image:
    // - b0 (1 unit, guest [0..64K)): warm at plan time
    // - b1 (1 unit, guest [64K..128K)): faulted before pager restart
    // - b2 (2 units, guest [128K..256K)): faulted after pager restart
    let b0_data = non_zero_pattern(unit, 81);
    let b1_data = non_zero_pattern(unit, 82);
    let b2_data = non_zero_pattern(2 * unit, 83);
    let (b0, _) = backing.put_data(&b0_data).unwrap();
    let (b1, _) = backing.put_data(&b1_data).unwrap();
    let (b2, _) = backing.put_data(&b2_data).unwrap();

    let ram_len = 4 * unit;
    let leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![
            ExtentRun {
                guest_offset: 0,
                len: unit as u64,
                source: ExtentSource::Blob {
                    blob_id: b0,
                    blob_offset: 0,
                },
            },
            ExtentRun {
                guest_offset: unit as u64,
                len: unit as u64,
                source: ExtentSource::Blob {
                    blob_id: b1,
                    blob_offset: 0,
                },
            },
            ExtentRun {
                guest_offset: (2 * unit) as u64,
                len: (2 * unit) as u64,
                source: ExtentSource::Blob {
                    blob_id: b2,
                    blob_offset: 0,
                },
            },
        ],
    };
    let (root, _) = backing.put_index(&leaf.to_envelope().unwrap()).unwrap();
    let tree = ExtentTree::load(backing.as_ref(), root, ram_len as u64).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);

    // Pre-warm b0 only.
    daemon1.cache().prefetch_range(b0, 0, unit as u64).unwrap();
    let b0_path = daemon1.cache().blob_file_path(&b0).unwrap();
    let b0_ino_before = fs::metadata(&b0_path).unwrap().ino();
    backing.reset_counters();

    let client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let region = Arc::new(TestRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
    let (plan, resolver) =
        RamRestoreResolver::prepare(tree, ram_len as u64, client, Arc::clone(&region), 16).unwrap();
    let resolver = resolver.with_retry_policy(RamRestoreRetryPolicy {
        max_elapsed: Duration::from_secs(5),
        retry_delay: Duration::from_millis(15),
        ..RamRestoreRetryPolicy::default()
    });
    assert_eq!(plan.resident_bytes(), unit as u64);

    // Fault 1 on daemon1 (brings in b1 and pins it).
    resolver.on_missing(unit as u64, EXTENT_PAGE_SIZE).unwrap();
    assert!(daemon1.cache().is_pinned(&b0));
    assert!(daemon1.cache().is_pinned(&b1));
    let b1_path = daemon1.cache().blob_file_path(&b1).unwrap();
    let b1_ino_before = fs::metadata(&b1_path).unwrap().ino();

    // Simulate guest writes into already-in-place b0 and b1 so we can prove neither is placed again.
    let dirty_b0 = vec![0xA1u8; 4096];
    let dirty_b1 = vec![0xB2u8; 4096];
    region.write_guest_bytes(4096, &dirty_b0);
    region.write_guest_bytes(unit + 4096, &dirty_b1);
    let ops_before_restart = region.ops().len();

    // Shut down daemon1 completely, then start daemon2 on a background thread after a short delay
    // so the fault thread observes the pager down and reconnects when daemon2 comes up.
    daemon1.shutdown();
    drop(daemon1);

    let cache_dir2 = cache_dir.clone();
    let sock_path2 = sock_path.clone();
    let backing2 = Arc::clone(&backing);
    let restart_handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        start_daemon_on(&cache_dir2, &sock_path2, unit, backing2, job)
    });

    // Fault 2 triggers reconnect + pin redeclaration against daemon2.
    resolver
        .on_missing((2 * unit) as u64, EXTENT_PAGE_SIZE)
        .unwrap();
    let daemon2 = restart_handle.join().expect("daemon2 restart thread");

    // Pins held before restart (b0 and b1) were redeclared on daemon2, and b2 is now pinned too.
    assert!(
        daemon2.cache().is_pinned(&b0),
        "b0 pin must be redeclared after pager restart"
    );
    assert!(
        daemon2.cache().is_pinned(&b1),
        "b1 pin must be redeclared after pager restart"
    );
    assert!(daemon2.cache().is_pinned(&b2));
    assert!(
        resolver.counters().retries >= 1,
        "expected >= 1 retry across pager restart"
    );

    // Cache file inodes for recovered blobs stayed identical across the restart.
    assert_eq!(fs::metadata(&b0_path).unwrap().ino(), b0_ino_before);
    assert_eq!(fs::metadata(&b1_path).unwrap().ino(), b1_ino_before);

    // Fault remaining unit of b2.
    resolver
        .on_missing((3 * unit) as u64, EXTENT_PAGE_SIZE)
        .unwrap();

    // Nothing already in place was placed again; guest writes survived intact.
    assert_eq!(
        &region.ops()[ops_before_restart..],
        &[
            RecordedOp::MapPiece {
                image_offset: (2 * unit) as u64,
                file_offset: 0,
                len: unit as u64,
            },
            RecordedOp::MapPiece {
                image_offset: (3 * unit) as u64,
                file_offset: unit as u64,
                len: unit as u64,
            },
        ]
    );
    let img = region.image();
    assert_eq!(&img[0..4096], &b0_data[0..4096]);
    assert_eq!(&img[4096..8192], &dirty_b0[..]);
    assert_eq!(&img[8192..unit], &b0_data[8192..unit]);
    assert_eq!(&img[unit..unit + 4096], &b1_data[0..4096]);
    assert_eq!(&img[unit + 4096..unit + 8192], &dirty_b1[..]);
    assert_eq!(&img[unit + 8192..2 * unit], &b1_data[8192..unit]);
    assert_eq!(&img[2 * unit..4 * unit], &b2_data[..]);

    drop(resolver);
    daemon2.shutdown();
}

#[test]
fn ram_restore_pager_restart_during_fault() {
    let tmp = TempDir::new("restart-during");
    let unit = 64 * 1024usize;
    let store_dir = tmp.path().join("store");
    let cache_dir = tmp.path().join("cache");
    let sock_path = tmp.path().join("pager.sock");
    let backing = Arc::new(CountingStore::new(
        LocalDirStore::open(&store_dir).expect("open store"),
    ));
    let job = JobId::new(42, 11);
    let daemon1 = start_daemon_on(&cache_dir, &sock_path, unit, Arc::clone(&backing), job);

    // Three 1-unit runs:
    // - b0 at [0..64K): resident at plan time
    // - b1 at [64K..128K) and b2 at [128K..192K): resolved together in ONE on_missing call;
    //   daemon1 is shut down and restarted as daemon2 right after b1 is mapped, mid-fault!
    let b0_data = non_zero_pattern(unit, 91);
    let b1_data = non_zero_pattern(unit, 92);
    let b2_data = non_zero_pattern(unit, 93);
    let (b0, _) = backing.put_data(&b0_data).unwrap();
    let (b1, _) = backing.put_data(&b1_data).unwrap();
    let (b2, _) = backing.put_data(&b2_data).unwrap();

    let ram_len = 3 * unit;
    let leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![
            ExtentRun {
                guest_offset: 0,
                len: unit as u64,
                source: ExtentSource::Blob {
                    blob_id: b0,
                    blob_offset: 0,
                },
            },
            ExtentRun {
                guest_offset: unit as u64,
                len: unit as u64,
                source: ExtentSource::Blob {
                    blob_id: b1,
                    blob_offset: 0,
                },
            },
            ExtentRun {
                guest_offset: (2 * unit) as u64,
                len: unit as u64,
                source: ExtentSource::Blob {
                    blob_id: b2,
                    blob_offset: 0,
                },
            },
        ],
    };
    let (root, _) = backing.put_index(&leaf.to_envelope().unwrap()).unwrap();
    let tree = ExtentTree::load(backing.as_ref(), root, ram_len as u64).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);

    daemon1.cache().prefetch_range(b0, 0, unit as u64).unwrap();
    backing.reset_counters();

    let client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let region = Arc::new(TestRamRegion::new(ram_len, EXTENT_PAGE_SIZE));
    let (_plan, resolver) =
        RamRestoreResolver::prepare(tree, ram_len as u64, client, Arc::clone(&region), 16).unwrap();
    let resolver = resolver.with_retry_policy(RamRestoreRetryPolicy {
        max_elapsed: Duration::from_secs(5),
        retry_delay: Duration::from_millis(15),
        ..RamRestoreRetryPolicy::default()
    });

    let (trigger_tx, trigger_rx) = mpsc::channel::<()>();
    let (down_tx, down_rx) = mpsc::channel::<()>();
    let cache_dir2 = cache_dir.clone();
    let sock_path2 = sock_path.clone();
    let backing2 = Arc::clone(&backing);
    let restarter = thread::spawn(move || {
        trigger_rx.recv().expect("wait for mid-fault trigger");
        daemon1.shutdown();
        drop(daemon1);
        // Signal that daemon1 is completely gone before b2's resolve_blob runs.
        down_tx.send(()).unwrap();
        // Keep the socket absent briefly so reconnect retries before daemon2 binds.
        thread::sleep(Duration::from_millis(60));
        start_daemon_on(&cache_dir2, &sock_path2, unit, backing2, job)
    });

    let mut fired = false;
    region.set_on_map_piece(move |image_offset, _len| {
        if image_offset == unit as u64 && !fired {
            fired = true;
            trigger_tx.send(()).unwrap();
            down_rx.recv().unwrap();
        }
    });

    // One on_missing covering both b1 and b2: b1 resolves on daemon1, daemon1 restarts into
    // daemon2 mid-fault, and b2 resolves after reconnect without re-placing b0 or b1.
    resolver.on_missing(unit as u64, (2 * unit) as u64).unwrap();
    let daemon2 = restarter.join().expect("restarter thread");

    assert!(daemon2.cache().is_pinned(&b0));
    assert!(daemon2.cache().is_pinned(&b1));
    assert!(daemon2.cache().is_pinned(&b2));
    assert!(
        resolver.counters().retries >= 1,
        "expected >= 1 retry across mid-fault pager restart"
    );

    let mut expected = vec![0u8; ram_len];
    expected[0..unit].copy_from_slice(&b0_data);
    expected[unit..2 * unit].copy_from_slice(&b1_data);
    expected[2 * unit..3 * unit].copy_from_slice(&b2_data);
    assert_eq!(region.image(), expected);

    // Exactly 3 placements total: b0 at plan apply, b1 before restart, b2 after restart.
    assert_eq!(
        region.ops(),
        vec![
            RecordedOp::MapPiece {
                image_offset: 0,
                file_offset: 0,
                len: unit as u64,
            },
            RecordedOp::MapPiece {
                image_offset: unit as u64,
                file_offset: 0,
                len: unit as u64,
            },
            RecordedOp::MapPiece {
                image_offset: (2 * unit) as u64,
                file_offset: 0,
                len: unit as u64,
            },
        ]
    );

    drop(resolver);
    daemon2.shutdown();
}

#[test]
fn ram_restore_transient_store_fetch_errors_over_real_daemon() {
    let tmp = TempDir::new("store-retry");
    let unit = 64 * 1024usize;
    let (backing, daemon, sock_path, job) = setup_daemon(&tmp, unit);

    let ram = non_zero_pattern(2 * unit, 95);
    let (tree, _) = ExtentTree::write_full(backing.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);
    let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
        panic!("expected Blob run");
    };
    backing.reset_counters();

    // Fail the first K = 3 upstream range fetches of unit 0, then succeed.
    backing.fail_range_times(blob_id, 0, 3);

    let client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let region = Arc::new(TestRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (_plan, resolver) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, client, Arc::clone(&region), 16)
            .unwrap();
    let resolver = resolver.with_retry_policy(RamRestoreRetryPolicy {
        max_elapsed: Duration::from_secs(5),
        retry_delay: Duration::from_millis(10),
        ..RamRestoreRetryPolicy::default()
    });

    resolver.on_missing(0, EXTENT_PAGE_SIZE).unwrap();
    assert_eq!(&region.image()[0..unit], &ram[0..unit]);
    assert_eq!(backing.get_range_calls(), 4);
    assert_eq!(resolver.counters().retries, 3);

    // Fault unit 1 cleanly too.
    resolver.on_missing(unit as u64, EXTENT_PAGE_SIZE).unwrap();
    assert_eq!(region.image(), ram);
    assert_eq!(backing.get_range_calls(), 5);

    drop(resolver);
    daemon.shutdown();
}

#[test]
fn ram_restore_store_outage_window_stays_below_pager_failure_limiter() {
    let tmp = TempDir::new("store-outage-window");
    let unit = 64 * 1024usize;
    let (backing, daemon, sock_path, job) = setup_daemon(&tmp, unit);

    let ram = non_zero_pattern(2 * unit, 96);
    let (tree, _) = ExtentTree::write_full(backing.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);
    let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
        panic!("expected Blob run");
    };
    backing.reset_counters();

    // Fail upstream range fetches for unit 0 for 1.2 s from the first attempt, then succeed.
    // This is comfortably above the ~0.4 s cliff where a fixed 50 ms retry exhausts the pager's
    // per-job failed-resolve burst (8 tokens, refill 1/s) and comfortably inside the 5 s default
    // retry bound (~3.45 s headroom after the ~1.55 s recovery attempt).
    let outage_window = Duration::from_millis(1_200);
    backing.fail_range_for(blob_id, 0, outage_window);

    let client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let region = Arc::new(TestRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (_plan, resolver) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, client, Arc::clone(&region), 16)
            .unwrap();
    assert_eq!(resolver.retry_policy(), RamRestoreRetryPolicy::default());

    let started = Instant::now();
    let res = resolver.on_missing(0, EXTENT_PAGE_SIZE);
    let elapsed = started.elapsed();
    let stats_after_fault = daemon.cache_stats();
    if let Err(err) = res {
        panic!(
            "on_missing failed during {outage_window:?} store outage after {elapsed:?} \
             (retries={}, get_range_calls={}, quota_denials={}): {err:?}",
            resolver.counters().retries,
            backing.get_range_calls(),
            stats_after_fault.quota_denials,
        );
    }

    assert_eq!(
        stats_after_fault.quota_denials, 0,
        "pager must never answer QuotaExceeded during a recoverable store outage"
    );
    assert!(
        elapsed >= outage_window,
        "fault returned before outage window elapsed ({elapsed:?} < {outage_window:?})"
    );
    assert_eq!(&region.image()[0..unit], &ram[0..unit]);
    let retries = resolver.counters().retries;
    assert!(retries >= 1, "expected >= 1 retry across outage window");
    assert_eq!(backing.get_range_calls(), retries + 1);
    println!(
        "outage_window={outage_window:?} elapsed={elapsed:?} retries={retries} quota_denials={}",
        stats_after_fault.quota_denials
    );

    // Fault unit 1 cleanly afterward and verify the full guest image.
    resolver.on_missing(unit as u64, EXTENT_PAGE_SIZE).unwrap();
    assert_eq!(region.image(), ram);
    assert_eq!(daemon.cache_stats().quota_denials, 0);

    drop(resolver);
    daemon.shutdown();
}

#[test]
fn ram_restore_pager_restart_with_different_fetch_unit() {
    let tmp = TempDir::new("restart-unit-change");
    let old_unit = 64 * 1024usize;
    let new_unit = 256 * 1024usize;
    let store_dir = tmp.path().join("store");
    let cache_dir = tmp.path().join("cache");
    let sock_path = tmp.path().join("pager.sock");
    let backing = Arc::new(CountingStore::new(
        LocalDirStore::open(&store_dir).expect("open store"),
    ));
    let job = JobId::new(42, 12);
    let daemon1 = start_daemon_on(&cache_dir, &sock_path, old_unit, Arc::clone(&backing), job);

    // One 256 KiB blob run: warm [0..64K) under old_unit = 64 KiB, then restart pager with
    // new_unit = 256 KiB. Recover resets presence to empty while keeping the inode; faulting
    // [64K..68K) fetches the full 256 KiB unit and returns [0..256K), and on_missing must place
    // ONLY [64K..256K) without touching guest writes in [0..64K).
    let ram = non_zero_pattern(new_unit, 99);
    let (tree, _) = ExtentTree::write_full(backing.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);
    let ExtentSource::Blob { blob_id, .. } = tree.all_runs()[0].source else {
        panic!("expected Blob run");
    };

    daemon1
        .cache()
        .prefetch_range(blob_id, 0, old_unit as u64)
        .unwrap();
    let blob_path = daemon1.cache().blob_file_path(&blob_id).unwrap();
    let ino_before = fs::metadata(&blob_path).unwrap().ino();
    backing.reset_counters();

    let client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let region = Arc::new(TestRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    let (plan, resolver) =
        RamRestoreResolver::prepare(tree, ram.len() as u64, client, Arc::clone(&region), 16)
            .unwrap();
    assert_eq!(plan.resident_bytes(), old_unit as u64);

    let guest_dirty = vec![0xE7u8; 4096];
    region.write_guest_bytes(4096, &guest_dirty);
    let ops_before = region.ops().len();

    daemon1.shutdown();
    drop(daemon1);
    let daemon2 = start_daemon_on(&cache_dir, &sock_path, new_unit, Arc::clone(&backing), job);

    resolver
        .on_missing(old_unit as u64, EXTENT_PAGE_SIZE)
        .unwrap();

    // Same cache file inode kept across fetch_unit_bytes change.
    assert_eq!(fs::metadata(&blob_path).unwrap().ino(), ino_before);
    assert!(daemon2.cache().is_pinned(&blob_id));
    assert_eq!(resolver.counters().retries, 1);
    // Only the missing [64K..256K) tail was placed; [0..64K) was not re-placed or overwritten.
    assert_eq!(
        &region.ops()[ops_before..],
        &[RecordedOp::MapPiece {
            image_offset: old_unit as u64,
            file_offset: old_unit as u64,
            len: (new_unit - old_unit) as u64,
        }]
    );
    let img = region.image();
    assert_eq!(&img[0..4096], &ram[0..4096]);
    assert_eq!(&img[4096..8192], &guest_dirty[..]);
    assert_eq!(&img[8192..old_unit], &ram[8192..old_unit]);
    assert_eq!(&img[old_unit..new_unit], &ram[old_unit..new_unit]);

    drop(resolver);
    daemon2.shutdown();
}

#[test]
fn fetched_image_ranges_are_resident_in_the_plan_over_real_daemon() {
    let tmp = TempDir::new("fetch-ranges");
    let unit = DEFAULT_FETCH_UNIT;
    let (backing, daemon, sock_path, job) = setup_daemon(&tmp, unit);

    // [0..256K) zero, [256K..320K) data, [320K..512K) zero, [512K..1536K) data (4 fetch units),
    // [1536K..1792K) zero.
    let mut ram = vec![0u8; 7 * unit];
    ram[unit..unit + 64 * 1024].copy_from_slice(&non_zero_pattern(64 * 1024, 20));
    ram[2 * unit..6 * unit].copy_from_slice(&non_zero_pattern(4 * unit, 21));
    let (tree, _) = ExtentTree::write_full(backing.as_ref(), &ram, 4 * 1024 * 1024, &[]).unwrap();
    attach_leaf_manifests(backing.as_ref(), &tree);
    let multi_run = tree
        .all_runs()
        .into_iter()
        .find(|r| r.guest_offset == (2 * unit) as u64)
        .unwrap();
    let ExtentSource::Blob {
        blob_id: multi_blob,
        blob_offset: 0,
    } = multi_run.source
    else {
        panic!("expected 4-unit Blob run at blob_offset 0");
    };
    backing.reset_counters();

    // One page in the third unit of the 4-unit run, and a zero page.
    let mut client = PagerClient::connect_unix(job, &sock_path).unwrap();
    let ranges = [
        ((4 * unit) as u64 + 8192, EXTENT_PAGE_SIZE),
        (0, EXTENT_PAGE_SIZE),
    ];
    let fetched = fetch_image_ranges(&tree, &ranges, &mut client).unwrap();
    assert_eq!(
        fetched,
        FetchedImageRanges {
            requests: 1,
            blob_bytes: EXTENT_PAGE_SIZE
        }
    );
    assert_eq!(backing.get_calls(), 0);
    assert_eq!(
        backing.ranges_fetched(),
        vec![(multi_blob, (2 * unit) as u64, unit)]
    );
    assert!(client.held_pins().contains(&multi_blob));
    assert!(daemon.cache().is_pinned(&multi_blob));

    let mut plan = RamRestorePlan::build(&tree, ram.len() as u64, &mut client).unwrap();
    assert_eq!(plan.resident_bytes(), unit as u64);
    assert_eq!(
        plan.missing_ranges(),
        vec![
            (unit as u64, 64 * 1024),
            ((2 * unit) as u64, (2 * unit) as u64),
            ((5 * unit) as u64, unit as u64),
        ]
    );
    assert_eq!(backing.get_calls(), 0);
    assert_eq!(backing.get_range_calls(), 1);

    let region = Arc::new(TestRamRegion::new(ram.len(), EXTENT_PAGE_SIZE));
    plan.apply_resident(&region).unwrap();
    assert_eq!(
        &region.image()[4 * unit..5 * unit],
        &ram[4 * unit..5 * unit]
    );
}

#[path = "vivid_snapshot/restore.rs"]
mod vivid_snapshot;
