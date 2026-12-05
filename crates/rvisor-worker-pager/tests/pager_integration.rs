#![forbid(unsafe_code)]

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, BucketMountGrant, Codec, DEFAULT_LEAF_SIZE,
    ExternalPin, ExternalRangeStore, IndexEnvelope, IndexKind, LeafManifest, LocalDirStore,
    MemoryStore, MockS3Server, S3Config, S3Credentials, S3Store, encode_framed, hash_data,
};
use rvisor_protocol::{JobId, PlacementEpoch, ProjectId};
use rvisor_ring::{
    DEFAULT_SPIN_ITERS, MemfdRegion, RingConfig, RingPair, RingPairConfig, SpinPolicy,
};
use rvisor_worker_pager::{
    CacheAccountingMode, CacheConfig, ExternalRangeStoreFetcher, PAGER_CLIENT_SPIN_BUDGET,
    PAGER_PROTO_VERSION, PagerBlobStore, PagerCache, PagerCacheBlobStore, PagerClient, PagerConfig,
    PagerDaemon, PagerError, PrefetchRange, SandboxRegistration, VerifyMode, VolumeRelayBackend,
    WorkingSetList, WorkingSetRecorder, apply_working_set_prefetch, default_pager_ring_config,
    file_charge, run_pager_main,
};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Test isolation helpers (unique PID + atomic counter temp dirs, drop-cleaned)
// ---------------------------------------------------------------------------

/// A child that another test spawns holds copies of this process's descriptors until it execs, and
/// with them the shared lock on a blob file a test has just closed, so an eviction leaves that blob.
/// A spawn takes this for writing; a test that asserts an eviction holds it for reading throughout.
static SPAWN_LOCK: RwLock<()> = RwLock::new(());

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut state: u64 =
        0x9E37_79B9_7F4A_7C15 ^ u64::from(seed).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    for (i, b) in out.iter_mut().enumerate() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407 ^ (i as u64));
        *b = (state >> 56) as u8;
    }
    out
}

fn read_at_exact(file: &File, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    file.read_exact_at(&mut buf, offset).expect("read_exact_at");
    buf
}

// ---------------------------------------------------------------------------
// Counting / latency / tamper-injecting PagerBlobStore wrapper
// ---------------------------------------------------------------------------

struct PausedRange {
    offset: u64,
    entered: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

struct CountingStore<S> {
    pause_range: Mutex<Option<PausedRange>>,
    inner: S,
    put_calls: AtomicU64,
    get_calls: AtomicU64,
    get_range_calls: AtomicU64,
    head_calls: AtomicU64,
    sidecar_get_calls: AtomicU64,
    bytes_read: AtomicU64,
    range_delay_ms: AtomicU64,
    corrupt_byte_at: Mutex<Option<(BlobId, u64)>>,
}

impl<S> CountingStore<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            pause_range: Mutex::new(None),
            put_calls: AtomicU64::new(0),
            get_calls: AtomicU64::new(0),
            get_range_calls: AtomicU64::new(0),
            head_calls: AtomicU64::new(0),
            sidecar_get_calls: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            range_delay_ms: AtomicU64::new(0),
            corrupt_byte_at: Mutex::new(None),
        }
    }

    fn set_range_delay(&self, delay: Duration) {
        self.range_delay_ms
            .store(delay.as_millis() as u64, Ordering::Relaxed);
    }

    fn set_corrupt_byte(&self, target: Option<(BlobId, u64)>) {
        *self.corrupt_byte_at.lock().unwrap() = target;
    }

    fn reset_counters(&self) {
        self.put_calls.store(0, Ordering::Relaxed);
        self.get_calls.store(0, Ordering::Relaxed);
        self.get_range_calls.store(0, Ordering::Relaxed);
        self.head_calls.store(0, Ordering::Relaxed);
        self.sidecar_get_calls.store(0, Ordering::Relaxed);
        self.bytes_read.store(0, Ordering::Relaxed);
    }

    fn put_calls(&self) -> u64 {
        self.put_calls.load(Ordering::Relaxed)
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
}

impl<S: BlobStore> BlobStore for CountingStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.put_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.get_calls.fetch_add(1, Ordering::Relaxed);
        let mut bytes = self.inner.get(id)?;
        self.bytes_read
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        if let Some((cid, coff)) = *self.corrupt_byte_at.lock().unwrap()
            && cid == *id
            && (coff as usize) < bytes.len()
        {
            bytes[coff as usize] ^= 0xFF;
        }
        Ok(bytes)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let delay = self.range_delay_ms.load(Ordering::Relaxed);
        if delay > 0 {
            thread::sleep(Duration::from_millis(delay));
        }
        self.get_range_calls.fetch_add(1, Ordering::Relaxed);
        let mut bytes = self.inner.get_range(id, offset, len)?;
        self.bytes_read
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        if let Some((cid, coff)) = *self.corrupt_byte_at.lock().unwrap()
            && cid == *id
            && coff >= offset
            && coff < offset + (bytes.len() as u64)
        {
            bytes[(coff - offset) as usize] ^= 0xFF;
        }
        let pause = self
            .pause_range
            .lock()
            .unwrap()
            .take_if(|p| p.offset == offset);
        if let Some(pause) = pause {
            pause.entered.send(()).unwrap();
            pause.resume.recv().unwrap();
        }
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
        let res = self.inner.get_leaf_manifest_sidecar(id)?;
        if let Some(m) = &res {
            self.bytes_read
                .fetch_add(m.encode().len() as u64, Ordering::Relaxed);
        }
        Ok(res)
    }

    fn put_leaf_manifest_sidecar(
        &self,
        id: &BlobId,
        manifest: &LeafManifest,
    ) -> Result<(), BlobError> {
        self.inner.put_leaf_manifest_sidecar(id, manifest)
    }
}

fn seed_blob_with_sidecar(store: &dyn PagerBlobStore, data: &[u8]) -> BlobId {
    let (id, manifest) = LeafManifest::compute(BlobClass::Data, data, DEFAULT_LEAF_SIZE).unwrap();
    store.put(&id, data).unwrap();
    store.put_leaf_manifest_sidecar(&id, &manifest).unwrap();
    id
}

#[test]
fn verified_whole_get_persists_only_the_requested_unit_across_restart() {
    for mode in [VerifyMode::Eager, VerifyMode::Lazy] {
        let dir = tempfile::tempdir().expect("create test temp dir");
        let store = Arc::new(CountingStore::new(
            LocalDirStore::open(dir.path().join("store")).unwrap(),
        ));
        let unit = DEFAULT_LEAF_SIZE as usize;
        let data = deterministic_bytes(3 * unit + 17, 47);
        let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        store.put(&id, &data).unwrap();
        let mut config = CacheConfig::new(dir.path().join("cache"));
        config.fetch_unit_bytes = unit;
        config.verify_mode = mode;
        config.boot_id_override = Some("boot".into());
        let job = JobId::new(1, 20);
        let cache = PagerCache::open(config.clone(), store.clone()).unwrap();
        let resolved = cache.resolve(job, id, unit as u64, 4096).unwrap();
        assert_eq!(
            read_at_exact(&resolved.file, unit as u64, unit),
            data[unit..2 * unit]
        );
        for u in 0..4 {
            assert_eq!(cache.is_unit_present(&id, u), u == 1);
        }
        assert_eq!(cache.stats().accounted_bytes, unit as u64);
        assert_eq!((store.get_calls(), store.get_range_calls()), (1, 1));
        assert_eq!(store.bytes_read(), data.len() as u64 + 8192);
        assert_eq!(cache.stats().upstream_fetches, 0);

        store.reset_counters();
        drop(resolved);
        drop(cache);
        let cache = PagerCache::open(config, store.clone()).unwrap();
        assert_eq!(cache.stats().recovered_units, 1);
        let recovered = cache.resolve(job, id, unit as u64, 4096).unwrap();
        assert_eq!(
            read_at_exact(&recovered.file, unit as u64, unit),
            data[unit..2 * unit]
        );
        assert_eq!(store.get_calls() + store.get_range_calls(), 0);
        assert_eq!(store.head_calls.load(Ordering::Relaxed), 0);
        assert_eq!(store.sidecar_get_calls.load(Ordering::Relaxed), 0);

        let tail = cache.resolve(job, id, (3 * unit) as u64, 17).unwrap();
        assert_eq!(
            read_at_exact(&tail.file, (3 * unit) as u64, 17),
            data[3 * unit..]
        );
        assert_eq!((store.get_calls(), store.get_range_calls()), (0, 1));
        assert_eq!(store.bytes_read(), 17);
        assert_eq!(cache.stats().upstream_fetches, 1);
    }
}

#[test]
fn concurrent_resolves_share_verified_whole_get() {
    let dir = tempfile::tempdir().expect("create test temp dir");
    let store = Arc::new(CountingStore::new(
        LocalDirStore::open(dir.path().join("store")).unwrap(),
    ));
    let unit = DEFAULT_LEAF_SIZE as usize;
    let data = deterministic_bytes(4 * unit, 48);
    let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    store.put(&id, &data).unwrap();
    let mut config = CacheConfig::new(dir.path().join("cache"));
    config.fetch_unit_bytes = unit;
    config.verify_mode = VerifyMode::Lazy;
    let cache = PagerCache::open(config, store.clone()).unwrap();
    let resolve = |job, offset: usize, len: usize| {
        let resolved = cache
            .resolve(JobId::new(1, job), id, offset as u64, len as u64)
            .unwrap();
        assert_eq!(
            read_at_exact(&resolved.file, offset as u64, len),
            data[offset..offset + len]
        );
    };
    resolve(0, 0, unit);

    thread::scope(|scope| {
        // Quarantine unit 1 while the same resolve is still fetching unit 2.
        let (entered, fetching) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        *store.pause_range.lock().unwrap() = Some(PausedRange {
            offset: (2 * unit) as u64,
            entered,
            resume: paused,
        });
        store.set_corrupt_byte(Some((id, unit as u64)));
        scope.spawn(|| resolve(0, unit, 2 * unit));
        fetching.recv().unwrap();
        cache.flush_lazy_verifications();
        assert!(!cache.contains_blob(&id));
        store.set_corrupt_byte(None);
        store.reset_counters();
        let fills = cache.stats().upstream_fetches;

        // The fresh whole GET supplies unit 1, but its resolve cannot return until unit 2 resumes.
        let first = scope.spawn(|| resolve(1, unit, 2 * unit));
        while !cache.is_unit_present(&id, 1) {
            assert!(
                !first.is_finished(),
                "resolve returned before unit 1 was present"
            );
            thread::yield_now();
        }
        resolve(2, 0, unit);
        assert_eq!(cache.stats().upstream_fetches, fills);
        resume.send(()).unwrap();
    });
    assert_eq!((store.get_calls(), store.get_range_calls()), (1, 1));
    assert_eq!(store.bytes_read(), data.len() as u64 + 8192);
    for index in 0..4 {
        assert_eq!(cache.is_unit_present(&id, index), index < 3);
    }
    assert_eq!(cache.stats().accounted_bytes, (3 * unit) as u64);
    store.reset_counters();
    resolve(3, 3 * unit, unit);
    assert_eq!((store.get_calls(), store.get_range_calls()), (0, 1));
    assert_eq!(store.bytes_read(), unit as u64);
}

#[test]
fn sidecar_and_trusted_reads_fill_only_the_requested_unit() {
    let unit = DEFAULT_LEAF_SIZE as usize;
    let data = deterministic_bytes(3 * unit, 49);
    for mode in [VerifyMode::Eager, VerifyMode::SkipTrusted] {
        let dir = tempfile::tempdir().expect("create test temp dir");
        let store = Arc::new(CountingStore::new(
            LocalDirStore::open(dir.path().join("store")).unwrap(),
        ));
        let id = if mode == VerifyMode::Eager {
            seed_blob_with_sidecar(store.as_ref(), &data)
        } else {
            let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
            store.put(&id, &data).unwrap();
            id
        };
        let mut config = CacheConfig::new(dir.path().join("cache"));
        config.fetch_unit_bytes = unit;
        config.verify_mode = mode;
        let cache = PagerCache::open(config, store.clone()).unwrap();
        let resolved = cache
            .resolve(JobId::new(1, 22), id, unit as u64, 4096)
            .unwrap();
        assert_eq!(
            read_at_exact(&resolved.file, unit as u64, unit),
            data[unit..2 * unit]
        );
        assert!(!cache.is_unit_present(&id, 0));
        assert!(!cache.is_unit_present(&id, 2));
        assert_eq!(store.get_calls(), 0);
        assert_eq!(
            store.get_range_calls(),
            1 + u64::from(mode == VerifyMode::SkipTrusted)
        );
        assert_eq!(cache.stats().upstream_bytes_fetched, unit as u64);
        assert_eq!(cache.stats().accounted_bytes, unit as u64);
        store.reset_counters();
        let first = cache.resolve(JobId::new(1, 22), id, 0, 4096).unwrap();
        assert_eq!(read_at_exact(&first.file, 0, unit), data[..unit]);
        assert_eq!((store.get_calls(), store.get_range_calls()), (0, 1));
        assert_eq!(store.bytes_read(), unit as u64);
        assert!(!cache.is_unit_present(&id, 2));
    }
}

#[test]
fn corrupt_whole_get_leaves_no_entry_or_manifest() {
    let unit = DEFAULT_LEAF_SIZE as usize;
    let data = deterministic_bytes(3 * unit, 50);
    for mode in [VerifyMode::Eager, VerifyMode::Lazy] {
        let dir = tempfile::tempdir().expect("create test temp dir");
        let store = Arc::new(CountingStore::new(
            LocalDirStore::open(dir.path().join("store")).unwrap(),
        ));
        let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
        store.put(&id, &data).unwrap();
        store.set_corrupt_byte(Some((id, 2 * unit as u64)));
        let mut config = CacheConfig::new(dir.path().join("cache"));
        config.fetch_unit_bytes = unit;
        config.verify_mode = mode;
        let cache = PagerCache::open(config, store.clone()).unwrap();
        assert!(matches!(
            cache.resolve(JobId::new(1, 23), id, 0, 4096),
            Err(PagerError::VerificationFailed(_))
        ));
        assert_eq!((store.get_calls(), store.get_range_calls()), (1, 1));
        assert_eq!(cache.stats().verify_failures, 1);
        assert_eq!(cache.stats().accounted_bytes, 0);
        assert_eq!(cache.stats().metadata_entries, 0);
        assert_eq!(cache.stats().upstream_fetches, 0);
        assert_eq!(cache.job_charged_bytes(JobId::new(1, 23)), 0);
        for path in [
            cache.blob_file_path(&id),
            cache.presence_file_path(&id),
            cache.manifest_file_path(&id),
        ] {
            assert!(!path.unwrap().exists());
        }
    }
}

#[test]
fn whole_get_respects_accounting_mode_and_cache_job_and_tenant_budgets() {
    let unit = DEFAULT_LEAF_SIZE as u64;
    let len = 3 * unit;
    let data = deterministic_bytes(len as usize, 51);
    let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    for mode in [
        CacheAccountingMode::FullBlob,
        CacheAccountingMode::PresentUnits,
    ] {
        // Enough capacity, or exactly one unit available in each of the three budgets.
        for (cache_limit, job_limit, tenant_limit) in [
            (2 * len, u64::MAX, u64::MAX),
            (unit, u64::MAX, u64::MAX),
            (2 * len, unit, u64::MAX),
            (2 * len, u64::MAX, unit),
        ] {
            let dir = tempfile::tempdir().expect("create test temp dir");
            let store = Arc::new(CountingStore::new(
                LocalDirStore::open(dir.path().join("store")).unwrap(),
            ));
            store.put(&id, &data).unwrap();
            let mut config = CacheConfig::new(dir.path().join("cache"));
            config.fetch_unit_bytes = unit as usize;
            config.accounting_mode = mode;
            config.max_cache_bytes = cache_limit;
            config.max_job_bytes = Some(job_limit);
            config.max_tenant_bytes = Some(tenant_limit);
            let cache = PagerCache::open(config, store.clone()).unwrap();
            let job = JobId::new(1, 24);
            cache.register_job_tenant(job, 9);
            let resolved = cache.resolve(job, id, unit, 4096);
            if mode == CacheAccountingMode::FullBlob && (job_limit == unit || tenant_limit == unit)
            {
                assert!(matches!(resolved, Err(PagerError::QuotaExceeded(_))));
                assert_eq!(cache.stats().cached_blobs, 0);
                assert_eq!(cache.job_charged_bytes(job), 0);
                assert_eq!(cache.tenant_bytes(9), 0);
                continue;
            }
            assert_eq!(
                read_at_exact(&resolved.unwrap().file, unit, 4096),
                data[unit as usize..unit as usize + 4096]
            );
            assert!(!cache.is_unit_present(&id, 0));
            assert!(cache.is_unit_present(&id, 1));
            assert!(!cache.is_unit_present(&id, 2));
            assert_eq!(cache.stats().accounted_bytes, unit);
            let charged = if mode == CacheAccountingMode::FullBlob {
                len
            } else {
                unit
            };
            let job_charge = if mode == CacheAccountingMode::FullBlob {
                file_charge(len, rvisor_worker_pager::JOB_CHARGE_UNIT)
            } else {
                charged
            };
            assert_eq!(cache.job_charged_bytes(job), job_charge);
            assert_eq!(cache.tenant_bytes(9), charged);
            assert_eq!((store.get_calls(), store.get_range_calls()), (1, 1));
            assert_eq!(cache.stats().upstream_fetches, 0);
        }
    }
}

#[test]
fn small_raw_blob_reuses_prefix_probe_without_whole_get() {
    for mode in [VerifyMode::Eager, VerifyMode::Lazy] {
        for (len, seed) in [(8usize, 60u8), (4096, 61), (8192, 62)] {
            let dir = tempfile::tempdir().expect("create test temp dir");
            let store = Arc::new(CountingStore::new(
                LocalDirStore::open(dir.path().join("store")).unwrap(),
            ));
            let data = deterministic_bytes(len, seed);
            let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
            store.put(&id, &data).unwrap();
            let mut config = CacheConfig::new(dir.path().join("cache"));
            config.verify_mode = mode;
            let cache = PagerCache::open(config, store.clone()).unwrap();

            let resolved = cache.resolve(JobId::new(1, 30), id, 0, len as u64).unwrap();
            assert_eq!(resolved.total_len, len as u64);
            assert_eq!(read_at_exact(&resolved.file, 0, len), data);
            assert!(cache.is_unit_present(&id, 0));
            assert_eq!((store.get_calls(), store.get_range_calls()), (0, 1));
            assert_eq!(store.bytes_read(), len as u64);
            assert_eq!(cache.stats().upstream_fetches, 0);
            assert_eq!(cache.stats().verify_failures, 0);
        }
    }
}

#[test]
fn small_raw_blob_with_rvfb_magic_reuses_prefix_probe_without_whole_get() {
    let mut raw_4k = b"RVFB-not-a-framed-header".to_vec();
    raw_4k.extend_from_slice(&deterministic_bytes(4096 - raw_4k.len(), 63));
    let mut raw_8k = b"RVFB".to_vec();
    raw_8k.extend_from_slice(&deterministic_bytes(8192 - raw_8k.len(), 64));
    let (_, _, nested_frame) = encode_framed(
        BlobClass::Data,
        &deterministic_bytes(512, 65),
        DEFAULT_LEAF_SIZE,
        Codec::Lz4,
    )
    .unwrap();
    assert!((8..=8192).contains(&nested_frame.len()));

    let payloads = [b"RVFB1234".to_vec(), raw_4k, raw_8k, nested_frame];
    for mode in [VerifyMode::Eager, VerifyMode::Lazy] {
        for data in &payloads {
            let dir = tempfile::tempdir().expect("create test temp dir");
            let store = Arc::new(CountingStore::new(
                LocalDirStore::open(dir.path().join("store")).unwrap(),
            ));
            let (id, _) = LeafManifest::compute(BlobClass::Data, data, DEFAULT_LEAF_SIZE).unwrap();
            store.put(&id, data).unwrap();
            let mut config = CacheConfig::new(dir.path().join("cache"));
            config.verify_mode = mode;
            let cache = PagerCache::open(config, store.clone()).unwrap();

            let resolved = cache
                .resolve(JobId::new(1, 31), id, 0, data.len() as u64)
                .unwrap();
            assert_eq!(resolved.total_len, data.len() as u64);
            assert_eq!(read_at_exact(&resolved.file, 0, data.len()), *data);
            assert!(cache.is_unit_present(&id, 0));
            assert_eq!((store.get_calls(), store.get_range_calls()), (0, 1));
            assert_eq!(store.bytes_read(), data.len() as u64);
            assert_eq!(cache.stats().upstream_fetches, 0);
            assert_eq!(cache.stats().verify_failures, 0);
        }
    }
}

#[test]
fn raw_blobs_outside_prefix_probe_window_still_use_whole_get() {
    for mode in [VerifyMode::Eager, VerifyMode::Lazy] {
        let dir = tempfile::tempdir().expect("create test temp dir");
        let store = Arc::new(CountingStore::new(
            LocalDirStore::open(dir.path().join("store")).unwrap(),
        ));
        let data_7 = deterministic_bytes(7, 66);
        let (id_7, _) = LeafManifest::compute(BlobClass::Data, &data_7, DEFAULT_LEAF_SIZE).unwrap();
        store.put(&id_7, &data_7).unwrap();

        let data_8193 = deterministic_bytes(8193, 67);
        let (id_8193, _) =
            LeafManifest::compute(BlobClass::Data, &data_8193, DEFAULT_LEAF_SIZE).unwrap();
        store.put(&id_8193, &data_8193).unwrap();

        let mut config = CacheConfig::new(dir.path().join("cache"));
        config.verify_mode = mode;
        let cache = PagerCache::open(config, store.clone()).unwrap();

        let resolved_7 = cache.resolve(JobId::new(1, 32), id_7, 0, 7).unwrap();
        assert_eq!(resolved_7.total_len, 7);
        assert_eq!(read_at_exact(&resolved_7.file, 0, 7), data_7);
        assert_eq!((store.get_calls(), store.get_range_calls()), (1, 0));
        assert_eq!(store.bytes_read(), 7);
        assert_eq!(cache.stats().upstream_fetches, 0);

        store.reset_counters();
        let resolved_8193 = cache.resolve(JobId::new(1, 32), id_8193, 0, 8193).unwrap();
        assert_eq!(resolved_8193.total_len, 8193);
        assert_eq!(read_at_exact(&resolved_8193.file, 0, 8193), data_8193);
        assert_eq!((store.get_calls(), store.get_range_calls()), (1, 1));
        assert_eq!(store.bytes_read(), 8192 + 8193);
        assert_eq!(cache.stats().upstream_fetches, 0);
    }
}

#[test]
fn corrupt_small_raw_blob_prefix_probe_fails_verification() {
    for mode in [VerifyMode::Eager, VerifyMode::Lazy] {
        for (len, corrupt_off, seed) in [(8usize, 7u64, 68u8), (4096, 1234, 69), (8192, 8191, 70)] {
            let dir = tempfile::tempdir().expect("create test temp dir");
            let store = Arc::new(CountingStore::new(
                LocalDirStore::open(dir.path().join("store")).unwrap(),
            ));
            let data = deterministic_bytes(len, seed);
            let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
            store.put(&id, &data).unwrap();
            store.set_corrupt_byte(Some((id, corrupt_off)));
            let mut config = CacheConfig::new(dir.path().join("cache"));
            config.verify_mode = mode;
            let cache = PagerCache::open(config, store.clone()).unwrap();

            assert!(matches!(
                cache.resolve(JobId::new(1, 33), id, 0, len as u64),
                Err(PagerError::VerificationFailed(_))
            ));
            assert_eq!((store.get_calls(), store.get_range_calls()), (0, 1));
            assert_eq!(cache.stats().verify_failures, 1);
            assert_eq!(cache.stats().accounted_bytes, 0);
            assert_eq!(cache.stats().metadata_entries, 0);
            assert_eq!(cache.stats().upstream_fetches, 0);
            assert_eq!(cache.job_charged_bytes(JobId::new(1, 33)), 0);
            for path in [
                cache.blob_file_path(&id),
                cache.presence_file_path(&id),
                cache.manifest_file_path(&id),
            ] {
                assert!(!path.unwrap().exists());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 1. M4 Demo 1 & 2: Cold lazy fault-fetch + two sandboxes sharing 1 host inode
// ---------------------------------------------------------------------------

#[test]
fn demo_1_and_2_cold_lazy_fetch_and_shared_host_inode() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store_dir = tmp.path().join("store");
    let cache_dir = tmp.path().join("cache");
    let sock_path = tmp.path().join("pager.sock");

    let backing = Arc::new(CountingStore::new(LocalDirStore::open(&store_dir).unwrap()));

    // 2 MiB blob = 8 fetch units of 256 KiB (32 leaves of 64 KiB).
    let total_len = 2 * 1024 * 1024;
    let blob_data = deterministic_bytes(total_len, 0x11);
    let blob_id = seed_blob_with_sidecar(backing.as_ref(), &blob_data);

    // Also store a 1 MiB LZ4-framed (RVFB) blob WITHOUT a sidecar to verify lazy RVFB reads.
    let mut compressible = Vec::with_capacity(1024 * 1024);
    for chunk_idx in 0u32..16 {
        compressible.extend_from_slice(&vec![(chunk_idx as u8).wrapping_mul(7); 64 * 1024]);
    }
    let (framed_id, _framed_manifest, framed_bytes) = encode_framed(
        BlobClass::Data,
        &compressible,
        DEFAULT_LEAF_SIZE,
        Codec::Lz4,
    )
    .unwrap();
    backing.put(&framed_id, &framed_bytes).unwrap();
    backing.reset_counters();

    let mut cfg = PagerConfig::new(&cache_dir);
    cfg.fetch_unit_bytes = 256 * 1024;
    let daemon = PagerDaemon::new(cfg, Arc::clone(&backing) as Arc<dyn PagerBlobStore>).unwrap();
    daemon.bind_unix(&sock_path).unwrap();

    let job_a = JobId::new(1, 100);
    let job_b = JobId::new(1, 101);
    daemon
        .register_sandbox(SandboxRegistration::new(job_a, 10, PlacementEpoch(1)))
        .unwrap();
    daemon
        .register_sandbox(SandboxRegistration::new(job_b, 20, PlacementEpoch(1)))
        .unwrap();

    let mut client_a = PagerClient::connect_unix(job_a, &sock_path).unwrap();
    let mut client_b = PagerClient::connect_unix(job_b, &sock_path).unwrap();
    assert_eq!(client_a.negotiated_version(), PAGER_PROTO_VERSION);

    // Sandbox A faults a single 4 KiB page inside unit 3 (offset 768 KiB + 4 KiB).
    let fault_off = 3 * 256 * 1024 + 4096;
    let res_a = client_a.resolve_blob(blob_id, fault_off, 4096).unwrap();
    assert_eq!(res_a.present_offset, 3 * 256 * 1024);
    assert_eq!(res_a.present_len, 256 * 1024);
    assert_eq!(res_a.total_len, total_len as u64);

    // Verify lazy fetch: fetched ONLY 1 fetch unit (256 KiB) + small sidecar (~1 KiB), NOT 2 MiB!
    assert_eq!(backing.get_calls(), 0, "must not full-download raw blob");
    assert_eq!(backing.get_range_calls(), 1);
    let bytes_fetched = backing.bytes_read();
    assert!(
        bytes_fetched < 270 * 1024,
        "expected ~257 KiB fetched vs 2 MiB total, got {bytes_fetched} bytes"
    );

    // Read verified bytes from the returned read-only fd.
    let got_a = read_at_exact(&res_a.file, fault_off, 4096);
    assert_eq!(
        got_a,
        blob_data[fault_off as usize..fault_off as usize + 4096]
    );

    // Sandbox B (different tenant!) resolves the same range -> cache hit, 0 upstream reads,
    // AND identical host inode!
    let fetches_before_b = backing.get_range_calls();
    let res_b = client_b.resolve_blob(blob_id, fault_off, 4096).unwrap();
    assert_eq!(backing.get_range_calls(), fetches_before_b);
    assert_eq!(
        res_a.file.metadata().unwrap().ino(),
        res_b.file.metadata().unwrap().ino(),
        "both sandboxes must share the exact same host sparse cache file inode"
    );
    let got_b = read_at_exact(
        &res_b.file,
        res_b.present_offset,
        res_b.present_len as usize,
    );
    assert_eq!(
        got_b,
        blob_data
            [res_b.present_offset as usize..(res_b.present_offset + res_b.present_len) as usize]
    );

    // Verify lazy RVFB compressed fetch (fetches header + 1 compressed unit, zero full get).
    backing.reset_counters();
    let res_framed = client_a.resolve_blob(framed_id, 512 * 1024, 4096).unwrap();
    assert_eq!(backing.get_calls(), 0);
    assert_eq!(res_framed.present_offset, 512 * 1024);
    assert_eq!(res_framed.present_len, 256 * 1024);
    assert_eq!(res_framed.total_len, compressible.len() as u64);
    assert!(
        backing.bytes_read() < 32 * 1024,
        "LZ4 RVFB range fetch should transfer far less than 256 KiB, got {}",
        backing.bytes_read()
    );
    let got_framed = read_at_exact(&res_framed.file, 512 * 1024, 256 * 1024);
    assert_eq!(got_framed, compressible[512 * 1024..768 * 1024]);
}

// ---------------------------------------------------------------------------
// 2. M4 Demo 3: WorkingSetRecorder -> WorkingSetList -> Cold-Cache Prefetch
// ---------------------------------------------------------------------------

#[test]
fn demo_3_working_set_record_envelope_and_cold_prefetch() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let cache_a = tmp.path().join("cache-a");
    let cache_b = tmp.path().join("cache-b");

    let store = Arc::new(CountingStore::new(MemoryStore::new()));
    let b1 = seed_blob_with_sidecar(store.as_ref(), &deterministic_bytes(512 * 1024, 1));
    let b2 = seed_blob_with_sidecar(store.as_ref(), &deterministic_bytes(512 * 1024, 2));
    let b3 = seed_blob_with_sidecar(store.as_ref(), &deterministic_bytes(512 * 1024, 3));

    // Worker A: record faults during template warm-up.
    let daemon_a = PagerDaemon::new(
        PagerConfig {
            fetch_unit_bytes: 256 * 1024,
            ..PagerConfig::new(&cache_a)
        },
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    let job_template = JobId::new(2, 1);
    daemon_a
        .register_sandbox(SandboxRegistration::new(job_template, 1, PlacementEpoch(1)))
        .unwrap();
    daemon_a.start_recording(job_template);

    let (client_ep, server_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon_a.attach_session(job_template, server_ep).unwrap();
    let mut client_a = PagerClient::connect_endpoint(job_template, client_ep).unwrap();

    // Touch specific ranges (with a deliberate duplicate touch to verify deduplication).
    client_a.resolve_blob(b2, 256 * 1024, 4096).unwrap();
    client_a.resolve_blob(b1, 0, 4096).unwrap();
    client_a.resolve_blob(b2, 256 * 1024, 4096).unwrap(); // duplicate
    client_a.resolve_blob(b3, 0, 8192).unwrap();

    let ws_list = daemon_a
        .stop_recording(job_template)
        .expect("working set recorded");
    assert_eq!(ws_list.entries.len(), 3);
    assert_eq!(ws_list.entries[0].blob_id, b2);
    assert_eq!(ws_list.entries[1].blob_id, b1);
    assert_eq!(ws_list.entries[2].blob_id, b3);

    // Also verify standalone WorkingSetRecorder matches.
    let mut standalone = WorkingSetRecorder::new();
    standalone.record(b2, 256 * 1024, 4096);
    standalone.record(b1, 0, 4096);
    standalone.record(b2, 256 * 1024, 4096);
    standalone.record(b3, 0, 8192);
    assert_eq!(standalone.finish(), ws_list);

    // Store WorkingSetList as an IndexEnvelope blob and verify `IndexEnvelope::parse_refs`.
    let (ws_blob_id, _) = ws_list.store_to(store.as_ref()).unwrap();
    let raw_ws = store.get(&ws_blob_id).unwrap();
    let (kind, refs) = IndexEnvelope::parse_refs(&raw_ws).unwrap();
    assert_eq!(kind, IndexKind::WorkingSetList);
    assert_eq!(refs, vec![b2, b1, b3]);
    assert_eq!(WorkingSetList::decode(&raw_ws).unwrap(), ws_list);

    // Worker B starts with a completely cold cache, applies working-set prefetch, then resolves.
    store.reset_counters();
    let daemon_b = PagerDaemon::new(
        PagerConfig {
            fetch_unit_bytes: 256 * 1024,
            ..PagerConfig::new(&cache_b)
        },
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    let handle =
        apply_working_set_prefetch(Arc::clone(daemon_b.cache()), store.as_ref(), &ws_blob_id)
            .unwrap();
    assert_eq!(handle.requested(), 3);
    let report = handle.wait();
    assert_eq!(report.succeeded, 3);
    assert_eq!(report.failed, 0);

    // Now spawn a clone on Worker B and resolve the exact working set -> 100% cache hits!
    let job_clone = JobId::new(2, 2);
    daemon_b
        .register_sandbox(SandboxRegistration::new(job_clone, 1, PlacementEpoch(1)))
        .unwrap();
    let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon_b.attach_session(job_clone, s_ep).unwrap();
    let mut client_b = PagerClient::connect_endpoint(job_clone, c_ep).unwrap();

    let fetches_before_clone = daemon_b.cache_stats().upstream_fetches;
    let hits_before_clone = daemon_b.cache_stats().cache_hits;

    let _ = client_b.resolve_blob(b2, 256 * 1024, 4096).unwrap();
    let _ = client_b.resolve_blob(b1, 0, 4096).unwrap();
    let _ = client_b.resolve_blob(b3, 0, 8192).unwrap();

    let stats_after = daemon_b.cache_stats();
    assert_eq!(
        stats_after.upstream_fetches, fetches_before_clone,
        "prefetched working-set ranges must hit cache with zero upstream fetches"
    );
    assert_eq!(stats_after.cache_hits, hits_before_clone + 3);

    // Also test RPC Prefetch path on another range (b1 unit 1).
    client_b
        .prefetch(&[PrefetchRange {
            blob_id: b1,
            offset: 256 * 1024,
            len: 4096,
        }])
        .unwrap();
    daemon_b.wait_prefetch_idle();
    let fetches_before = daemon_b.cache_stats().upstream_fetches;
    let _ = client_b.resolve_blob(b1, 256 * 1024, 4096).unwrap();
    assert_eq!(daemon_b.cache_stats().upstream_fetches, fetches_before);
}

// ---------------------------------------------------------------------------
// 3. M4 Demo 4: Kill/restart PagerDaemon under strict max_cache_bytes budget
// ---------------------------------------------------------------------------

#[test]
fn demo_4_restart_presence_recovery_pin_redeclare_and_budget_eviction() {
    let _no_spawn = SPAWN_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store_dir = tmp.path().join("store");
    let cache_dir = tmp.path().join("cache");
    let sock_path = tmp.path().join("pager.sock");

    let store = Arc::new(CountingStore::new(LocalDirStore::open(&store_dir).unwrap()));
    // Four 512 KiB blobs (each has two 256 KiB fetch units).
    let data1 = deterministic_bytes(512 * 1024, 0xA1);
    let data2 = deterministic_bytes(512 * 1024, 0xA2);
    let data3 = deterministic_bytes(512 * 1024, 0xA3);
    let data4 = deterministic_bytes(512 * 1024, 0xA4);
    let b1 = seed_blob_with_sidecar(store.as_ref(), &data1);
    let b2 = seed_blob_with_sidecar(store.as_ref(), &data2);
    let b3 = seed_blob_with_sidecar(store.as_ref(), &data3);
    let b4 = seed_blob_with_sidecar(store.as_ref(), &data4);

    // Strict budget: 512 KiB (= two 256 KiB units).
    let max_budget: u64 = 512 * 1024;
    let make_cfg = |boot_id: &str| {
        let mut cfg = PagerConfig::new(&cache_dir);
        cfg.max_cache_bytes = max_budget;
        cfg.max_job_bytes = Some(8 << 20);
        cfg.fetch_unit_bytes = 256 * 1024;
        cfg.boot_id_override = Some(boot_id.to_owned());
        cfg
    };

    let job_a = JobId::new(4, 1);
    let job_b = JobId::new(4, 2);

    // --- Phase 1: Start daemon #1 ---
    let daemon1 = PagerDaemon::new(
        make_cfg("boot-uuid-1"),
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    daemon1.bind_unix(&sock_path).unwrap();
    daemon1
        .register_sandbox(SandboxRegistration::new(job_a, 1, PlacementEpoch(1)))
        .unwrap();
    daemon1
        .register_sandbox(SandboxRegistration::new(job_b, 1, PlacementEpoch(1)))
        .unwrap();

    let mut client_a = PagerClient::connect_unix(job_a, &sock_path).unwrap();
    let mut client_b = PagerClient::connect_unix(job_b, &sock_path).unwrap();

    // Sandbox A resolves & pins b1 unit 0 (256 KiB), keeping its open File fd across restart.
    let res_a1_before = client_a.resolve_blob(b1, 0, 4096).unwrap();
    let b1_ino_before = res_a1_before.file.metadata().unwrap().ino();
    let b1_cache_path = daemon1.cache().blob_file_path(&b1).unwrap();

    // Sandbox B resolves b2 unit 0 (256 KiB), then exits (closing its descriptor) -> b2 becomes
    // unpinned and unheld in cache!
    let res_b2 = client_b.resolve_blob(b2, 0, 4096).unwrap();
    drop(res_b2);
    drop(client_b);
    // Wait briefly for daemon1 session thread to release job_b's pins.
    for _ in 0..50 {
        if !daemon1.cache().is_pinned(&b2) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!daemon1.cache().is_pinned(&b2));
    assert!(daemon1.cache().is_pinned(&b1));
    assert_eq!(daemon1.cache_stats().accounted_bytes, 512 * 1024);

    // Simulate a torn/uncommitted write to b1 unit 1 right before daemon crash:
    // write garbage bytes at offset 256 KiB in the sparse file while `.pres` still has bit 1 == 0!
    {
        let f = OpenOptions::new().write(true).open(&b1_cache_path).unwrap();
        f.write_all_at(&[0xDE; 256 * 1024], 256 * 1024).unwrap();
    }

    // --- Phase 2: Kill/drop daemon #1 ---
    drop(daemon1);

    // (a) Existing mapped/open fd stays 100% valid while pager daemon is dead!
    assert_eq!(
        read_at_exact(&res_a1_before.file, 0, 256 * 1024),
        data1[..256 * 1024]
    );

    // --- Phase 3: Restart daemon #2 against the SAME cache_dir & socket ---
    store.reset_counters();
    let daemon2 = PagerDaemon::new(
        make_cfg("boot-uuid-1"),
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    let boot_stats = daemon2.cache_stats();
    assert!(!boot_stats.boot_cache_discarded);
    assert_eq!(boot_stats.recovered_blobs, 2);
    assert_eq!(boot_stats.recovered_units, 2);
    // The torn unit is not present, but its bytes occupy disk and are accounted: 512 KiB for b1
    // plus 256 KiB for b2 is over budget, so opening evicts b2 (unpinned, unheld) right away,
    // while b1's still-open descriptor keeps it.
    assert_eq!(boot_stats.accounted_bytes, 512 * 1024);
    assert_eq!(boot_stats.evictions, 1);
    assert!(!daemon2.cache().contains_blob(&b2));

    daemon2.bind_unix(&sock_path).unwrap();
    daemon2
        .register_sandbox(SandboxRegistration::new(job_a, 1, PlacementEpoch(1)))
        .unwrap();

    // Sandbox A reconnects and automatically sends RedeclarePins([b1])!
    client_a.reconnect_and_redeclare().unwrap();
    assert!(daemon2.cache().is_pinned(&b1));
    assert!(!daemon2.cache().is_pinned(&b2));

    // (b1) Completed unit 0 of b1 is NOT re-fetched from upstream, and keeps the EXACT same inode!
    let res_a1_u0_after = client_a.resolve_blob(b1, 0, 4096).unwrap();
    assert_eq!(
        store.get_range_calls(),
        0,
        "unit 0 must be recovered, not re-fetched"
    );
    assert_eq!(
        res_a1_u0_after.file.metadata().unwrap().ino(),
        b1_ino_before
    );

    // (b2) Torn/uncommitted unit 1 of b1 IS re-fetched, verified, and overwrites torn bytes in place!
    let res_a1_u1_after = client_a.resolve_blob(b1, 256 * 1024, 4096).unwrap();
    assert_eq!(store.get_range_calls(), 1, "torn unit 1 must be re-fetched");
    assert_eq!(
        res_a1_u1_after.file.metadata().unwrap().ino(),
        b1_ino_before
    );
    // Even the OLD pre-restart File handle sees the verified bytes of unit 1!
    assert_eq!(
        read_at_exact(&res_a1_before.file, 256 * 1024, 256 * 1024),
        data1[256 * 1024..]
    );

    // (c & d) Budget held: unpinned b2 was evicted at open (both blob file and .pres unlinked),
    // while pinned b1 survived, and re-fetching its torn unit added no disk bytes!
    assert!(daemon2.cache().contains_blob(&b1));
    assert!(!daemon2.cache().contains_blob(&b2));
    assert!(!daemon2.cache().blob_file_path(&b2).unwrap().exists());
    assert!(!daemon2.cache().presence_file_path(&b2).unwrap().exists());
    assert_eq!(daemon2.cache_stats().accounted_bytes, 512 * 1024);
    assert_eq!(daemon2.cache_stats().evictions, 1);

    // Resolve b3 (256 KiB) and unpin it, then resolve b4 (256 KiB):
    // pinned b1 (512 KiB) is NEVER evicted; unpinned b3 IS evicted when b4 arrives!
    let _ = client_a.resolve_blob(b3, 0, 4096).unwrap();
    client_a.unpin_blob(b3).unwrap();
    // Unpinning b3 while over budget (768 KiB > 512 KiB) immediately evicts b3!
    assert!(!daemon2.cache().contains_blob(&b3));
    assert!(daemon2.cache().contains_blob(&b1));
    assert_eq!(daemon2.cache_stats().accounted_bytes, 512 * 1024);

    // Fetch b4, unpin b1 -> now b1 (old LRU) can be evicted once unpinned!
    let _ = client_a.resolve_blob(b4, 0, 4096).unwrap();
    assert!(daemon2.cache().contains_blob(&b1));
    assert!(daemon2.cache().contains_blob(&b4));

    // (e) Verify zero duplicate files in `<cache_dir>/blobs/` (only b1 and b4 exist).
    let blob_files: Vec<_> = fs::read_dir(cache_dir.join("blobs"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(blob_files.len(), 2);

    // Unpinned but still mapped, b1 is not unlinked: that would free nothing and store it twice.
    client_a.unpin_blob(b1).unwrap();
    assert!(daemon2.cache().contains_blob(&b1));

    // Sandbox A drops its b1 descriptors -> b1 (512 KiB, LRU) is evicted on the next eviction
    // pass, leaving b4 (256 KiB) <= 512 KiB!
    drop((res_a1_before, res_a1_u0_after, res_a1_u1_after));
    daemon2.cache().evict_to_budget();
    assert!(!daemon2.cache().contains_blob(&b1));
    assert!(daemon2.cache().contains_blob(&b4));
    assert_eq!(daemon2.cache_stats().accounted_bytes, 256 * 1024);

    drop(client_a);
    drop(daemon2);

    // --- Phase 4: Simulated host reboot (new boot_id) discards stale cache automatically ---
    let daemon3 = PagerDaemon::new(
        make_cfg("boot-uuid-2-after-reboot"),
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    let reboot_stats = daemon3.cache_stats();
    assert!(reboot_stats.boot_cache_discarded);
    assert_eq!(reboot_stats.recovered_blobs, 0);
    assert_eq!(reboot_stats.accounted_bytes, 0);
}

fn budget_cfg(cache_dir: &Path, max_cache_bytes: u64) -> PagerConfig {
    let mut cfg = PagerConfig::new(cache_dir);
    cfg.max_cache_bytes = max_cache_bytes;
    cfg.fetch_unit_bytes = 256 * 1024;
    cfg.boot_id_override = Some("boot-held".to_owned());
    cfg
}

#[test]
fn held_blobs_may_exceed_budget_until_their_descriptors_close() {
    let _no_spawn = SPAWN_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    let blobs: Vec<BlobId> = (0..3)
        .map(|i| seed_blob_with_sidecar(store.as_ref(), &deterministic_bytes(512 * 1024, 0xC0 + i)))
        .collect();
    let budget = 512 * 1024;
    let mut cfg = budget_cfg(&tmp.path().join("cache"), budget);
    cfg.max_job_bytes = Some(8 << 20);
    let daemon = PagerDaemon::new(cfg, store).unwrap();
    let cache = daemon.cache();
    let job = JobId::new(5, 1);

    let mut held: Vec<File> = blobs
        .iter()
        .map(|b| cache.resolve(job, *b, 0, 512 * 1024).unwrap().file)
        .collect();
    for b in &blobs {
        cache.unpin_blob(job, *b);
    }

    let s = cache.stats();
    assert_eq!(s.accounted_bytes, 3 * 512 * 1024);
    assert!(s.accounted_bytes > s.max_cache_bytes);
    assert_eq!((s.held_blobs, s.held_bytes), (3, 3 * 512 * 1024));
    assert_eq!(s.evictions, 0);
    for (b, f) in blobs.iter().zip(&held) {
        assert!(f.metadata().unwrap().nlink() > 0, "held blob unlinked");
        let again = cache.resolve(job, *b, 0, 4096).unwrap();
        assert_eq!(
            again.file.metadata().unwrap().ino(),
            f.metadata().unwrap().ino()
        );
        cache.unpin_blob(job, *b);
    }

    let last = held.pop().unwrap();
    drop(held);
    cache.evict_to_budget();
    let s = cache.stats();
    assert_eq!(s.accounted_bytes, budget);
    assert_eq!((s.held_blobs, s.held_bytes), (0, 0));
    assert!(cache.contains_blob(&blobs[2]));

    drop(last);
    cache.evict_to_budget();
    assert!(cache.stats().accounted_bytes <= budget);
}

#[test]
fn eviction_and_recovery_keep_a_blob_whose_file_cannot_be_probed() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let cache_dir = tmp.path().join("cache");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    let blob = seed_blob_with_sidecar(store.as_ref(), &deterministic_bytes(512 * 1024, 0xD1));
    let job = JobId::new(5, 2);

    let daemon = PagerDaemon::new(
        quota_cfg(&cache_dir, 256 * 1024, 8 << 20),
        Arc::clone(&store),
    )
    .unwrap();
    let cache = daemon.cache();
    drop(cache.resolve(job, blob, 0, 512 * 1024).unwrap());
    // A self-referential symlink makes open fail with ELOOP: not NotFound, so it proves nothing.
    let path = cache.blob_file_path(&blob).unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&path, &path).unwrap();

    cache.unpin_blob(job, blob);
    assert!(cache.contains_blob(&blob));
    assert_eq!(cache.stats().held_blobs, 1);
    drop(daemon);

    let daemon = PagerDaemon::new(budget_cfg(&cache_dir, 256 * 1024), store).unwrap();
    assert!(!daemon.cache().contains_blob(&blob));
    assert!(
        fs::symlink_metadata(&path).is_ok(),
        "recovery removed an unprobed blob file"
    );
}

#[test]
fn second_pager_on_one_cache_dir_is_refused() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let cache_dir = tmp.path().join("cache");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    let first = PagerDaemon::new(budget_cfg(&cache_dir, 1 << 20), Arc::clone(&store)).unwrap();
    let second = PagerDaemon::new(budget_cfg(&cache_dir, 1 << 20), Arc::clone(&store));
    assert!(matches!(second, Err(PagerError::InvalidConfig(_))));
    drop(first);
    PagerDaemon::new(budget_cfg(&cache_dir, 1 << 20), store).unwrap();
}

/// A descriptor of the lock file can outlive its pager briefly (a forked child that has not
/// reached `exec` yet). A pager started in that window waits for the lock instead of failing.
#[test]
fn pager_start_waits_out_a_briefly_held_cache_dir_lock() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let cache_dir = tmp.path().join("cache");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    drop(PagerDaemon::new(budget_cfg(&cache_dir, 1 << 20), Arc::clone(&store)).unwrap());

    let straggler = File::open(cache_dir.join(".lock")).unwrap();
    straggler.try_lock().unwrap();
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        drop(straggler);
    });

    PagerDaemon::new(budget_cfg(&cache_dir, 1 << 20), store).unwrap();
    release.join().unwrap();
}

const HALF_MIB: u64 = 512 * 1024;

/// What one cache file of a `len`-byte blob costs a job under `budget_cfg`'s 256 KiB units.
fn cost(len: u64) -> u64 {
    file_charge(len, 256 * 1024)
}

fn quota_cfg(cache_dir: &Path, max_cache_bytes: u64, max_job_bytes: u64) -> PagerConfig {
    let mut cfg = budget_cfg(cache_dir, max_cache_bytes);
    cfg.max_job_bytes = Some(max_job_bytes);
    cfg
}

fn half_mib_blobs(store: &dyn PagerBlobStore, count: u8, seed: u8) -> Vec<BlobId> {
    (0..count)
        .map(|i| seed_blob_with_sidecar(store, &deterministic_bytes(HALF_MIB as usize, seed + i)))
        .collect()
}

#[test]
fn a_job_keeping_every_descriptor_cannot_pass_its_bound() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    let blobs = half_mib_blobs(store.as_ref(), 8, 0x10);
    let (budget, bound) = (HALF_MIB, 2 * cost(HALF_MIB));
    let daemon =
        PagerDaemon::new(quota_cfg(&tmp.path().join("cache"), budget, bound), store).unwrap();
    let cache = daemon.cache();
    let job = JobId::new(6, 1);

    let mut held = Vec::new();
    for b in &blobs {
        if let Ok(resolved) = cache.resolve(job, *b, 0, HALF_MIB) {
            held.push(resolved.file);
        }
        cache.unpin_blob(job, *b);
    }
    let s = cache.stats();
    assert!(
        s.accounted_bytes <= budget + bound,
        "one job holds the cache at {} bytes, past budget {budget} + bound {bound}",
        s.accounted_bytes
    );
    assert_eq!(held.len(), 2);
    assert_eq!(s.quota_denials, 6);
    assert_eq!(cache.job_charged_bytes(job), bound);
    assert!(matches!(
        cache.resolve(job, blobs[2], 0, HALF_MIB),
        Err(PagerError::QuotaExceeded(_))
    ));

    // What it already holds keeps working, and closing it buys nothing back: the pager cannot
    // tell a closed descriptor from one whose lock was dropped.
    assert!(cache.resolve(job, blobs[0], 0, 4096).is_ok());
    cache.unpin_blob(job, blobs[0]);
    drop(held);
    cache.evict_to_budget();
    assert!(cache.resolve(job, blobs[2], 0, HALF_MIB).is_err());
    assert_eq!(cache.job_charged_bytes(job), bound);

    // A sandbox's blob store sees the bound as its own error kind, not as a generic I/O error.
    let err = PagerCacheBlobStore::new(Arc::clone(cache), job)
        .get_range(&blobs[2], 0, 4096)
        .unwrap_err();
    assert!(matches!(err, BlobError::Io(e) if e.kind() == std::io::ErrorKind::QuotaExceeded));
}

#[test]
fn a_job_at_its_bound_leaves_other_jobs_alone() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    let blobs = half_mib_blobs(store.as_ref(), 3, 0x20);
    let bound = 2 * cost(HALF_MIB);
    let daemon =
        PagerDaemon::new(quota_cfg(&tmp.path().join("cache"), 8 << 20, bound), store).unwrap();
    let cache = daemon.cache();
    let (greedy, other) = (JobId::new(6, 2), JobId::new(6, 3));

    let _held: Vec<File> = blobs[..2]
        .iter()
        .map(|b| cache.resolve(greedy, *b, 0, HALF_MIB).unwrap().file)
        .collect();
    assert!(cache.resolve(greedy, blobs[2], 0, HALF_MIB).is_err());

    // A blob shared with the job at its bound, then the one that job was refused.
    for b in [blobs[0], blobs[2]] {
        let resolved = cache.resolve(other, b, 0, HALF_MIB).unwrap();
        let (id, _) = LeafManifest::compute(
            BlobClass::Data,
            &read_at_exact(&resolved.file, 0, HALF_MIB as usize),
            DEFAULT_LEAF_SIZE,
        )
        .unwrap();
        assert_eq!(id, b);
    }
    assert_eq!(cache.job_charged_bytes(other), bound);
    assert_eq!(cache.job_charged_bytes(greedy), bound);

    // Sharing is not free: the refused blob stays refused once another job has cached it.
    assert!(matches!(
        cache.resolve(greedy, blobs[2], 0, 4096),
        Err(PagerError::QuotaExceeded(_))
    ));
    assert!(cache.resolve(greedy, blobs[1], 0, 4096).is_ok());
    assert_eq!(cache.stats().quota_denials, 2);
}

#[test]
fn a_job_charge_outlives_its_session_and_ends_with_its_registration() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    let blobs = half_mib_blobs(store.as_ref(), 4, 0x30);
    let bound = 2 * cost(HALF_MIB);
    let daemon =
        PagerDaemon::new(quota_cfg(&tmp.path().join("cache"), 8 << 20, bound), store).unwrap();
    let job = JobId::new(6, 4);
    let connect = || {
        daemon
            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
            .unwrap();
        let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
        daemon.attach_session(job, s_ep).unwrap();
        PagerClient::connect_endpoint(job, c_ep).unwrap()
    };

    let mut client = connect();
    let _held: Vec<File> = blobs[..2]
        .iter()
        .map(|b| client.resolve_blob(*b, 0, HALF_MIB).unwrap().file)
        .collect();
    assert!(matches!(
        client.resolve_blob(blobs[2], 0, HALF_MIB),
        Err(PagerError::QuotaExceeded(_))
    ));

    // A session that ends gives up its pins, not its charge: the descriptors may still be open.
    drop(client);
    for _ in 0..400 {
        if !daemon.cache().is_pinned(&blobs[0]) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!daemon.cache().is_pinned(&blobs[0]));
    assert_eq!(daemon.cache().job_charged_bytes(job), bound);
    let mut client = connect();
    assert!(matches!(
        client.resolve_blob(blobs[2], 0, HALF_MIB),
        Err(PagerError::QuotaExceeded(_))
    ));

    daemon.unregister_sandbox(job);
    assert_eq!(daemon.cache().job_charged_bytes(job), 0);
    let mut client = connect();
    for b in &blobs[2..] {
        client.resolve_blob(*b, 0, HALF_MIB).unwrap();
    }
    assert_eq!(daemon.cache().job_charged_bytes(job), bound);
}

#[test]
fn a_cache_file_is_charged_once_and_its_successor_again() {
    let _no_spawn = SPAWN_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let cache_dir = tmp.path().join("cache");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    let blobs = half_mib_blobs(store.as_ref(), 2, 0x40);
    let daemon = PagerDaemon::new(
        quota_cfg(&cache_dir, HALF_MIB, 8 * cost(HALF_MIB)),
        Arc::clone(&store),
    )
    .unwrap();
    let cache = daemon.cache();
    let job = JobId::new(6, 5);

    let first = cache.resolve(job, blobs[0], 0, HALF_MIB).unwrap().file;
    cache.unpin_blob(job, blobs[0]);
    drop(cache.resolve(job, blobs[0], 0, 4096).unwrap());
    assert_eq!(cache.job_charged_bytes(job), cost(HALF_MIB));

    // Evicted and fetched again, it is a second file: the job may hold both.
    cache.unpin_blob(job, blobs[0]);
    drop(first);
    drop(cache.resolve(job, blobs[1], 0, HALF_MIB).unwrap());
    assert!(!cache.contains_blob(&blobs[0]));
    drop(cache.resolve(job, blobs[0], 0, HALF_MIB).unwrap());
    assert_eq!(cache.job_charged_bytes(job), 3 * cost(HALF_MIB));

    // A restarted pager knows no charges until the job re-declares what it holds. A re-declared
    // pin is charged like a resolve: past the bound it is refused, and so is a blob not cached.
    drop(daemon);
    let absent = half_mib_blobs(store.as_ref(), 1, 0x48)[0];
    let daemon = PagerDaemon::new(quota_cfg(&cache_dir, 8 << 20, cost(HALF_MIB)), store).unwrap();
    let cache = daemon.cache();
    cache.redeclare_pins(job, &[absent, blobs[0], blobs[1]]);
    assert_eq!(cache.job_charged_bytes(job), cost(HALF_MIB));
    assert!(cache.is_pinned(&blobs[0]));
    assert!(!cache.is_pinned(&blobs[1]) && !cache.is_pinned(&absent));
    assert!(cache.resolve(job, blobs[0], 0, 4096).is_ok());
}

#[test]
fn tiny_blobs_cost_a_fetch_unit_each() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let cache_dir = tmp.path().join("cache");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    let tiny: Vec<BlobId> = (0..64u64)
        .map(|i| seed_blob_with_sidecar(store.as_ref(), &i.to_le_bytes()))
        .collect();
    let big = half_mib_blobs(store.as_ref(), 1, 0x50)[0];
    let bound = 5 * cost(8);
    let daemon = PagerDaemon::new(quota_cfg(&cache_dir, 8 << 20, bound), store).unwrap();
    let cache = daemon.cache();
    let job = JobId::new(6, 6);

    let mut held: Vec<File> = tiny[..4]
        .iter()
        .map(|b| cache.resolve(job, *b, 0, 8).unwrap().file)
        .collect();
    // Room for one more small file, not for this one: refused, and its manifest goes with it.
    assert!(matches!(
        cache.resolve(job, big, 0, 4096),
        Err(PagerError::QuotaExceeded(_))
    ));
    assert!(!cache.contains_blob(&big));
    held.extend(
        tiny[4..]
            .iter()
            .filter_map(|b| cache.resolve(job, *b, 0, 8).ok())
            .map(|r| r.file),
    );

    let s = cache.stats();
    assert_eq!(held.len(), 5);
    assert_eq!(s.pinned_blobs, 5);
    assert_eq!(s.quota_denials, 60);
    assert_eq!(cache.job_charged_bytes(job), bound);
    assert_eq!(
        fs::read_dir(cache_dir.join("manifests")).unwrap().count(),
        5
    );
}

#[test]
fn flock_facts_the_pager_relies_on() {
    let _no_spawn = SPAWN_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let path = tmp.path().join("f");
    fs::write(&path, b"x").unwrap();
    let open = || File::open(&path).unwrap();

    // A read-only descriptor takes the exclusive lock. The lock belongs to the open file
    // description, which a duplicate (what `SCM_RIGHTS` delivers) shares and a fresh open does not.
    let a = open();
    a.try_lock().unwrap();
    let dup = a.try_clone().unwrap();
    drop(a);
    let b = open();
    assert!(b.try_lock_shared().is_err());
    drop(dup);
    b.try_lock_shared().unwrap();

    // A waiting exclusive lock holds back no new shared one, and is granted the moment no shared
    // lock is left; from then on every shared lock waits.
    let (tx, rx) = mpsc::channel();
    let waiter = open();
    let thread = thread::spawn(move || {
        waiter.lock().unwrap();
        tx.send(()).unwrap();
        waiter
    });
    thread::sleep(Duration::from_millis(100));
    let c = open();
    c.try_lock_shared().unwrap();
    drop((b, c));
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let waiter = thread.join().unwrap();
    assert!(open().try_lock_shared().is_err());
    drop(waiter);

    // A failed non-blocking upgrade drops the holder's own shared lock.
    let d = open();
    let e = open();
    d.try_lock_shared().unwrap();
    e.try_lock_shared().unwrap();
    assert!(d.try_lock().is_err());
    drop(e);
    open().try_lock().unwrap();
}

#[test]
fn a_job_locking_its_descriptor_stalls_no_other_job() {
    let _no_spawn = SPAWN_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    let blob = half_mib_blobs(store.as_ref(), 1, 0x60)[0];
    let daemon = PagerDaemon::new(
        quota_cfg(&tmp.path().join("cache"), 256 * 1024, 8 << 20),
        store,
    )
    .unwrap();
    let connect = |job| {
        daemon
            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
            .unwrap();
        let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
        daemon.attach_session(job, s_ep).unwrap();
        PagerClient::connect_endpoint(job, c_ep).unwrap()
    };
    let (attacker, victim) = (JobId::new(7, 1), JobId::new(7, 2));
    let mut a = connect(attacker);
    let mut v = connect(victim);

    // Its only holder, the attacker upgrades its read-only descriptor to the exclusive lock.
    let held = a.resolve_blob(blob, 0, 4096).unwrap().file;
    held.try_lock().unwrap();

    // A warm resolve of the same file (unit 0) and a cold one (unit 1).
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        for off in [0, 256 * 1024] {
            let _ = tx.send(v.resolve_blob(blob, off, 4096).map(|r| r.file));
        }
        v
    });
    let got: Vec<_> = (0..2)
        .map(|_| rx.recv_timeout(Duration::from_secs(10)))
        .collect();
    if got.iter().any(Result::is_err) {
        drop(held);
        panic!("another job's resolve waits on the attacker's lock");
    }
    let files: Vec<File> = got.into_iter().map(|r| r.unwrap().unwrap()).collect();
    let mut v = worker.join().unwrap();

    // Handed out unlocked, the victim's descriptors still keep the file once the attacker lets go
    // and nothing is pinned, until the victim's registration ends.
    drop(held);
    a.unpin_blob(blob).unwrap();
    v.unpin_blob(blob).unwrap();
    daemon.cache().evict_to_budget();
    assert!(daemon.cache().contains_blob(&blob));
    for f in &files {
        assert!(f.metadata().unwrap().nlink() > 0);
    }
    drop((files, v));
    daemon.unregister_sandbox(victim);
    daemon.cache().evict_to_budget();
    assert!(!daemon.cache().contains_blob(&blob));
}

/// A `python3` child that holds `file` as its fd 1 and either tries a lease on it (`w` or `r`)
/// or checks what reading it does (`read`). The lease lasts until the child is dropped.
const LEASE_HOLDER: &str = r#"
import fcntl, mmap, os, signal, sys
signal.signal(signal.SIGIO, signal.SIG_IGN)
if sys.argv[1] == "read":
    n = os.fstat(1).st_size
    nonblock = fcntl.fcntl(1, fcntl.F_GETFL) & os.O_NONBLOCK != 0
    os.fsync(1)
    os.posix_fadvise(1, 0, 0, os.POSIX_FADV_DONTNEED)
    a = os.pread(1, n, 0)
    os.posix_fadvise(1, 0, 0, os.POSIX_FADV_DONTNEED)
    b = mmap.mmap(1, n, prot=mmap.PROT_READ)[:]
    c = open(sys.argv[2], "rb").read()
    os.write(2, b"%d %d\n" % (nonblock, len(a) == n and a == b == c))
    sys.exit(0)
try:
    fcntl.fcntl(1, fcntl.F_SETLEASE, fcntl.F_WRLCK if sys.argv[1] == "w" else fcntl.F_RDLCK)
    os.write(2, b"0\n")
except OSError as e:
    os.write(2, b"%d\n" % e.errno)
sys.stdin.readline()
"#;

struct LeaseHolder {
    child: Child,
}

impl LeaseHolder {
    fn spawn(file: File, args: &[&str]) -> (Self, String) {
        let spawning = SPAWN_LOCK.write().unwrap_or_else(|e| e.into_inner());
        let mut child = Command::new("python3")
            .args(["-I", "-c", LEASE_HOLDER])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(file))
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn python3");
        drop(spawning);
        let mut line = String::new();
        BufReader::new(child.stderr.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        (Self { child }, line.trim().to_owned())
    }

    /// Take a write (`w`) or read (`r`) lease through `file`: the holder, or the errno.
    fn take(file: File, kind: &str) -> Result<Self, i32> {
        let (holder, line) = Self::spawn(file, &[kind]);
        match line.parse().expect("lease holder reply") {
            0 => Ok(holder),
            errno => Err(errno),
        }
    }

    /// Whether `file` (opened from `path`) is `O_NONBLOCK`, and whether `pread` and `mmap` of all
    /// of it, with its pages dropped from the page cache first, read what a plain `read` does.
    fn read_check(file: File, path: &Path) -> String {
        Self::spawn(file, &["read", path.to_str().unwrap()]).1
    }
}

impl Drop for LeaseHolder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Run `f` on its own thread and return what it returns, or `None` if that takes over 10 s.
fn within_10s<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(10)).ok()
}

#[test]
fn lease_facts_the_pager_relies_on() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let path = tmp.path().join("f");
    let data = deterministic_bytes(1 << 20, 0xE1);
    fs::write(&path, &data).unwrap();
    let nonblocking = |write: bool| {
        OpenOptions::new()
            .read(true)
            .write(write)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
    };
    let break_time = fs::read_to_string("/proc/sys/fs/lease-break-time").unwrap();
    println!("lease-break-time: {} s", break_time.trim());

    // The file's owner takes a write lease through a read-only descriptor when that is the file's
    // only open file description. Every other open then waits for the lease to go (at most
    // lease-break-time), unless it is O_NONBLOCK: that one fails at once.
    let lease = LeaseHolder::take(File::open(&path).unwrap(), "w").unwrap();
    let start = Instant::now();
    assert_eq!(
        nonblocking(false).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    let (tx, rx) = mpsc::channel();
    let p = path.clone();
    let waiter = thread::spawn(move || tx.send(File::open(&p).map(drop)).unwrap());
    assert!(
        rx.recv_timeout(Duration::from_secs(2)).is_err(),
        "a blocking open went through a write lease"
    );
    drop(lease);
    rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    waiter.join().unwrap();

    // Neither `stat` nor `unlink` waits for a lease.
    let lease = LeaseHolder::take(File::open(&path).unwrap(), "w").unwrap();
    let start = Instant::now();
    fs::metadata(&path).unwrap();
    fs::remove_file(&path).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    drop(lease);
    fs::write(&path, &data).unwrap();

    // A write lease is refused while another description is open, a read lease while one is open
    // for writing.
    let other = File::open(&path).unwrap();
    assert_eq!(
        LeaseHolder::take(File::open(&path).unwrap(), "w").err(),
        Some(libc::EAGAIN)
    );
    drop(other);
    let writer = OpenOptions::new().write(true).open(&path).unwrap();
    assert_eq!(
        LeaseHolder::take(File::open(&path).unwrap(), "r").err(),
        Some(libc::EAGAIN)
    );
    drop(writer);

    // A read lease, which any number of readers can hold, lets read-only opens through and stops
    // opens for writing.
    let lease = LeaseHolder::take(File::open(&path).unwrap(), "r").unwrap();
    let _reader = File::open(&path).unwrap();
    nonblocking(false).unwrap();
    assert_eq!(nonblocking(true).unwrap_err().kind(), ErrorKind::WouldBlock);
    drop(lease);

    // Only the file's owner (or a holder of CAP_LEASE) takes a lease.
    let mine = fs::metadata(&path).unwrap().uid();
    if mine != 0
        && let Ok(theirs) = fs::metadata("/etc/passwd")
        && theirs.uid() != mine
    {
        assert_eq!(
            LeaseHolder::take(File::open("/etc/passwd").unwrap(), "r").err(),
            Some(libc::EACCES)
        );
    }

    // O_NONBLOCK stays on the description, and changes nothing for `pread` or `mmap` of a regular
    // file, even with its pages dropped from the page cache.
    assert_eq!(
        LeaseHolder::read_check(nonblocking(false).unwrap(), &path),
        "1 1"
    );
}

#[test]
fn a_job_lease_on_its_descriptor_stalls_no_other_job() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store: Arc<dyn PagerBlobStore> = Arc::new(MemoryStore::new());
    let data: Vec<Vec<u8>> = (0..3)
        .map(|i| deterministic_bytes(HALF_MIB as usize, 0x64 + i))
        .collect();
    let blobs: [BlobId; 3] =
        std::array::from_fn(|i| seed_blob_with_sidecar(store.as_ref(), &data[i]));
    let daemon = PagerDaemon::new(
        quota_cfg(&tmp.path().join("cache"), HALF_MIB, 8 << 20),
        store,
    )
    .unwrap();
    let cache = Arc::clone(daemon.cache());
    let (attacker, victim) = (JobId::new(7, 4), JobId::new(7, 5));
    let unit = 256 * 1024;

    // The only holder of blob 0's file, the attacker takes a write lease on it. The victim then
    // takes the cache past its budget, so the attacker's unpin probes the leased file for
    // eviction under the state lock.
    let held = cache.resolve(attacker, blobs[0], 0, 4096).unwrap().file;
    let attackers = held.try_clone().unwrap();
    let lease = LeaseHolder::take(held, "w").unwrap();
    drop(cache.resolve(victim, blobs[1], 0, HALF_MIB).unwrap());
    let c = Arc::clone(&cache);
    let unpinned = within_10s(move || c.unpin_blob(attacker, blobs[0]));
    assert!(unpinned.is_some(), "the eviction probe waits on the lease");
    assert!(cache.contains_blob(&blobs[0]));

    // A warm resolve of the leased file gets a copy of its own, and the attacker keeps reading
    // the file it leased.
    let c = Arc::clone(&cache);
    let Some(resolved) = within_10s(move || c.resolve(victim, blobs[0], 0, 4096)) else {
        panic!("a warm resolve waits on another job's write lease");
    };
    let copy = resolved.unwrap().file;
    assert_ne!(
        copy.metadata().unwrap().ino(),
        attackers.metadata().unwrap().ino()
    );
    assert_eq!(read_at_exact(&copy, 0, unit), data[0][..unit]);
    assert_eq!(read_at_exact(&attackers, 0, unit), data[0][..unit]);
    drop(lease);

    // A read lease stops the writes of a cold unit into the file, which is then fetched afresh.
    let held = cache.resolve(attacker, blobs[2], 0, 4096).unwrap().file;
    let lease = LeaseHolder::take(held, "r").unwrap();
    let c = Arc::clone(&cache);
    let Some(resolved) = within_10s(move || c.resolve(victim, blobs[2], unit as u64, 4096)) else {
        panic!("a cold resolve waits on another job's read lease");
    };
    let copy = resolved.unwrap().file;
    assert_eq!(read_at_exact(&copy, unit as u64, unit), data[2][unit..]);
    drop(lease);

    // Resolving another unit of the detached replacement file reuses the same inode and charges
    // the victim once for blobs[2] (never twice).
    let again = cache.resolve(victim, blobs[2], 0, 4096).unwrap().file;
    assert_eq!(
        again.metadata().unwrap().ino(),
        copy.metadata().unwrap().ino()
    );
    assert_eq!(read_at_exact(&again, 0, unit), data[2][..unit]);

    // Each of the victim's blobs is charged once, and what it was handed reads as plain files.
    assert_eq!(cache.job_charged_bytes(victim), 3 * cost(HALF_MIB));
    let path = cache.blob_file_path(&blobs[2]).unwrap();
    assert_eq!(LeaseHolder::read_check(copy, &path), "1 1");
}

#[test]
fn failed_resolves_reach_upstream_at_a_bounded_rate_per_job() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store = Arc::new(CountingStore::new(MemoryStore::new()));
    let blob = half_mib_blobs(store.as_ref(), 1, 0x68)[0];
    let daemon = PagerDaemon::new(
        quota_cfg(&tmp.path().join("cache"), 8 << 20, 8 << 20),
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    let cache = daemon.cache();
    let (job, other) = (JobId::new(7, 6), JobId::new(7, 7));
    let requests = || {
        store.sidecar_get_calls.load(Ordering::Relaxed)
            + store.head_calls.load(Ordering::Relaxed)
            + store.get_calls()
            + store.get_range_calls()
    };
    store.reset_counters();

    // Past the end of a blob nobody caches: each attempt that loads its manifest asks upstream
    // twice (sidecar and head). Eight failures go through at once, then one a second.
    let start = Instant::now();
    let refused = (0..64)
        .filter(|_| {
            matches!(
                cache.resolve(job, blob, HALF_MIB, 1),
                Err(PagerError::QuotaExceeded(_))
            )
        })
        .count() as u64;
    let allowed = 8 + start.elapsed().as_secs() + 1;
    assert!(
        requests() <= 2 * allowed,
        "{} upstream requests",
        requests()
    );
    assert!(refused >= 64 - allowed, "{refused} refused");

    // Another job is not held back, nor is a resolve the first job's failures do not reach.
    cache.resolve(other, blob, 0, 4096).unwrap();
    cache.resolve(job, blob, 0, 4096).unwrap();
}

/// A store whose `head` claims every blob is far larger than a file can be.
struct HugeHeadStore(MemoryStore);

impl BlobStore for HugeHeadStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.0.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.0.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.0.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        Ok(self.0.head(id)?.map(|m| BlobMeta {
            size: u64::MAX,
            ..m
        }))
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.0.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.0.list(class)
    }
}

impl PagerBlobStore for HugeHeadStore {}

#[test]
fn a_first_unit_that_cannot_be_written_leaves_no_blob_file() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let cache_dir = tmp.path().join("cache");
    let store = HugeHeadStore(MemoryStore::new());
    let blob = seed_blob_with_sidecar(&store, &deterministic_bytes(HALF_MIB as usize, 0x6C));
    let mut cfg = budget_cfg(&cache_dir, 8 << 20);
    cfg.verify_mode = VerifyMode::SkipTrusted;
    let daemon = PagerDaemon::new(cfg, Arc::new(store)).unwrap();

    // The cache file is created, then cannot be sized to the length the store claims.
    assert!(daemon.cache().prefetch_range(blob, 0, 4096).is_err());
    assert!(!daemon.cache().contains_blob(&blob));
    assert_eq!(fs::read_dir(cache_dir.join("blobs")).unwrap().count(), 0);
}

#[test]
fn failed_resolves_and_prefetches_leave_no_daemon_state() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let cache_dir = tmp.path().join("cache");
    let store = Arc::new(CountingStore::new(MemoryStore::new()));
    let blobs = half_mib_blobs(store.as_ref(), 3, 0x70);
    let data = deterministic_bytes(HALF_MIB as usize, 0x7F);
    let (wide, manifest) = LeafManifest::compute(BlobClass::Data, &data, 1 << 20).unwrap();
    store.put(&wide, &data).unwrap();
    store.put_leaf_manifest_sidecar(&wide, &manifest).unwrap();
    let daemon = PagerDaemon::new(
        quota_cfg(&cache_dir, 8 << 20, 8 << 20),
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    let cache = daemon.cache();
    let job = JobId::new(7, 3);
    let state = || {
        let manifests = fs::read_dir(cache_dir.join("manifests")).unwrap().count();
        let s = cache.stats();
        (s.metadata_entries, manifests, s.cached_blobs)
    };
    let before = state();

    assert!(matches!(
        cache.resolve(job, blobs[0], HALF_MIB, 1),
        Err(PagerError::OutOfBounds { .. })
    ));
    assert!(cache.prefetch_range(blobs[1], 0, HALF_MIB + 1).is_err());
    assert!(matches!(
        cache.resolve(job, wide, 0, 4096),
        Err(PagerError::InvalidConfig(_))
    ));
    store.set_corrupt_byte(Some((blobs[2], 0)));
    assert!(matches!(
        cache.resolve(job, blobs[2], 0, 4096),
        Err(PagerError::VerificationFailed(_))
    ));

    assert_eq!(state(), before);
}

// ---------------------------------------------------------------------------
// 4. In-flight deduplication: 8 concurrent resolvers -> exactly 1 upstream fetch
// ---------------------------------------------------------------------------

#[test]
fn inflight_dedupe_eight_concurrent_resolvers_single_upstream_fetch() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store = Arc::new(CountingStore::new(MemoryStore::new()));
    let data = deterministic_bytes(512 * 1024, 0x55);
    let blob_id = seed_blob_with_sidecar(store.as_ref(), &data);
    store.reset_counters();
    // Inject latency on range reads so all 8 resolvers collide while the leader is in flight.
    store.set_range_delay(Duration::from_millis(80));

    let daemon = Arc::new(
        PagerDaemon::new(
            PagerConfig::new(tmp.path().join("cache")),
            Arc::clone(&store) as Arc<dyn PagerBlobStore>,
        )
        .unwrap(),
    );
    let sock = tmp.path().join("pager.sock");
    daemon.bind_unix(&sock).unwrap();

    const N: usize = 8;
    let barrier = Arc::new(Barrier::new(N));
    let mut handles = Vec::with_capacity(N);

    for idx in 0..N {
        let job = JobId::new(5, idx as u64 + 1);
        daemon
            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
            .unwrap();
        let sock_clone = sock.clone();
        let b_clone = Arc::clone(&barrier);
        let expected = data[..256 * 1024].to_vec();
        handles.push(thread::spawn(move || {
            let mut client = PagerClient::connect_unix(job, &sock_clone).unwrap();
            b_clone.wait();
            let resolved = client.resolve_blob(blob_id, 4096, 4096).unwrap();
            let ino = resolved.file.metadata().unwrap().ino();
            let bytes = read_at_exact(&resolved.file, 0, 256 * 1024);
            assert_eq!(bytes, expected);
            ino
        }));
    }

    let inos: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(
        inos.iter().all(|&ino| ino == inos[0]),
        "all 8 concurrent resolvers must share the exact same cache file inode"
    );
    assert_eq!(
        store.get_range_calls(),
        1,
        "8 concurrent resolvers for the same cold unit must coalesce into exactly 1 upstream fetch"
    );
    let stats = daemon.cache_stats();
    assert_eq!(stats.upstream_fetches, 1);
    assert!(
        stats.inflight_coalesced >= 1,
        "expected inflight coalescing > 0, got {}",
        stats.inflight_coalesced
    );
}

// ---------------------------------------------------------------------------
// 5. Tamper detection: Eager rejects before cache entry; Lazy fires hook & quarantines
// ---------------------------------------------------------------------------

#[test]
fn tamper_detection_eager_and_lazy_verification() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store = Arc::new(CountingStore::new(MemoryStore::new()));
    let data = deterministic_bytes(256 * 1024, 0x77);
    let blob_id = seed_blob_with_sidecar(store.as_ref(), &data);
    // Corrupt 1 byte in the upstream ranged read while keeping the LeafManifest sidecar valid!
    store.set_corrupt_byte(Some((blob_id, 70_000)));

    // --- Arm A: VerifyMode::Eager (default) ---
    {
        let mut cfg = PagerConfig::new(tmp.path().join("cache-eager"));
        cfg.verify_mode = VerifyMode::Eager;
        let daemon = PagerDaemon::new(cfg, Arc::clone(&store) as Arc<dyn PagerBlobStore>).unwrap();
        let job = JobId::new(6, 1);
        daemon
            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
            .unwrap();
        let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
        daemon.attach_session(job, s_ep).unwrap();
        let mut client = PagerClient::connect_endpoint(job, c_ep).unwrap();

        let err = client.resolve_blob(blob_id, 0, 4096).unwrap_err();
        assert!(
            matches!(err, PagerError::VerificationFailed(_)),
            "expected VerificationFailed, got {err:?}"
        );

        // Tampered bytes MUST NEVER enter the shared cache or leave a file/pin behind!
        assert!(!daemon.cache().contains_blob(&blob_id));
        assert!(!daemon.cache().is_pinned(&blob_id));
        assert!(!daemon.cache().blob_file_path(&blob_id).unwrap().exists());
        assert!(
            !daemon
                .cache()
                .presence_file_path(&blob_id)
                .unwrap()
                .exists()
        );
        assert_eq!(daemon.cache_stats().accounted_bytes, 0);
        assert!(daemon.cache_stats().verify_failures >= 1);
    }

    // --- Arm B: VerifyMode::Lazy ---
    {
        type AlertLog = Arc<Mutex<Vec<(BlobId, Vec<JobId>)>>>;
        let alerted: AlertLog = Arc::new(Mutex::new(Vec::new()));
        let alerted_cb = Arc::clone(&alerted);

        let mut cfg = PagerConfig::new(tmp.path().join("cache-lazy"));
        cfg.verify_mode = VerifyMode::Lazy;
        cfg.lazy_verify_failure_hook = Some(Arc::new(move |id, jobs| {
            alerted_cb.lock().unwrap().push((id, jobs));
        }));

        let daemon = PagerDaemon::new(cfg, Arc::clone(&store) as Arc<dyn PagerBlobStore>).unwrap();
        let job = JobId::new(6, 2);
        daemon
            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
            .unwrap();
        let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
        daemon.attach_session(job, s_ep).unwrap();
        let mut client = PagerClient::connect_endpoint(job, c_ep).unwrap();

        // Lazy mode returns immediately and verifies on background thread.
        let _ = client.resolve_blob(blob_id, 0, 4096).unwrap();
        daemon.flush_lazy_verifications();

        assert_eq!(daemon.cache_stats().lazy_verify_failures, 1);
        assert!(
            !daemon.cache().contains_blob(&blob_id),
            "corrupted blob must be quarantined from cache after lazy mismatch"
        );
        let events = alerted.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, blob_id);
        assert_eq!(events[0].1, vec![job]);
    }
}

// ---------------------------------------------------------------------------
// 6. PutMemfd private-copy anti-TOCTOU & freshness window F
// ---------------------------------------------------------------------------

#[test]
fn put_memfd_private_copy_concurrent_mutation_and_freshness_window_f() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store = Arc::new(CountingStore::new(MemoryStore::new()));

    // Deterministic fake clock starting at real wall time so MemoryStore timestamps align.
    let clock_ms = Arc::new(AtomicU64::new(rvisor_worker_pager::system_now_unix_ms()));
    let clock_fn = {
        let c = Arc::clone(&clock_ms);
        Arc::new(move || c.load(Ordering::Relaxed))
    };

    let mut cfg = PagerConfig::new(tmp.path().join("cache"));
    cfg.freshness_window_f_ms = 30_000; // F = 30 seconds
    cfg.clock = Some(clock_fn);

    let daemon = PagerDaemon::new(cfg, Arc::clone(&store) as Arc<dyn PagerBlobStore>).unwrap();
    let job = JobId::new(7, 1);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon.attach_session(job, s_ep).unwrap();
    let mut client = PagerClient::connect_endpoint(job, c_ep).unwrap();

    // --- Part A: Concurrent mutation race ---
    let memfd = MemfdRegion::create("dirty-extent", 128 * 1024).unwrap();
    let writer_fd = memfd.try_clone_fd().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_w = Arc::clone(&stop);

    let mutator = thread::spawn(move || {
        let writer = MemfdRegion::from_fd(writer_fd).unwrap();
        let pat_a = vec![0xAAu8; 128 * 1024];
        let pat_b = vec![0x55u8; 128 * 1024];
        let mut flip = false;
        while !stop_w.load(Ordering::Relaxed) {
            let _ = writer.write_at(0, if flip { &pat_a } else { &pat_b });
            flip = !flip;
        }
    });

    for _ in 0..24 {
        let (blob_id, meta) = client
            .put_memfd(BlobClass::Data, &memfd, 0, 128 * 1024)
            .unwrap();
        assert_eq!(meta.size, 128 * 1024);
        // CRITICAL INVARIANT: Stored bytes in backing store MUST ALWAYS match returned BlobId!
        let stored = store.get(&blob_id).unwrap();
        assert_eq!(
            hash_data(&stored),
            blob_id,
            "compromised warden mutating memfd MUST NEVER corrupt content-addressed blob!"
        );
    }

    stop.store(true, Ordering::Relaxed);
    mutator.join().unwrap();

    // Concurrent truncation check: truncated memfd returns clean error, never SIGBUS.
    let trunc_fd = MemfdRegion::create("trunc-test", 4096).unwrap();
    trunc_fd.set_len(1024).unwrap();
    let err = client
        .put_memfd(BlobClass::Data, &trunc_fd, 0, 4096)
        .unwrap_err();
    assert!(matches!(err, PagerError::InvalidRequest(_)));

    // --- Part B: Freshness window F ---
    store.reset_counters();
    let uploads_before = daemon.upload_stats().uploads;
    let cache_hits_before = daemon.upload_stats().dedup_cache_hits;
    let payload = deterministic_bytes(64 * 1024, 0xCC);
    let upload_fd = MemfdRegion::create("fresh-test", payload.len()).unwrap();
    upload_fd.write_at(0, &payload).unwrap();

    // 1. Cold upload -> writes to store (puts == 1).
    let (id1, meta1) = client
        .put_memfd(BlobClass::Data, &upload_fd, 0, payload.len() as u64)
        .unwrap();
    assert_eq!(store.put_calls(), 1);
    assert_eq!(daemon.upload_stats().uploads, uploads_before + 1);

    // 2. Second upload within F (+10s < 30s) -> skipped by existence cache (puts still == 1)!
    clock_ms.fetch_add(10_000, Ordering::Relaxed);
    let (id2, meta2) = client
        .put_memfd(BlobClass::Data, &upload_fd, 0, payload.len() as u64)
        .unwrap();
    assert_eq!(id1, id2);
    assert_eq!(meta2.version_id, meta1.version_id);
    assert_eq!(store.put_calls(), 1);
    assert_eq!(
        daemon.upload_stats().dedup_cache_hits,
        cache_hits_before + 1
    );

    // 3. Advance clock past F (+31s total >= 30s) -> stale! Must re-upload & refresh version!
    clock_ms.fetch_add(25_000, Ordering::Relaxed);
    store.inner.set_clock_offset_ms(35_000);
    let (id3, meta3) = client
        .put_memfd(BlobClass::Data, &upload_fd, 0, payload.len() as u64)
        .unwrap();
    assert_eq!(id3, id1);
    assert_eq!(
        store.put_calls(),
        2,
        "stale blob older than F must be re-uploaded"
    );
    assert_ne!(
        meta3.version_id, meta1.version_id,
        "re-upload must refresh version_id"
    );

    // 4. Restart daemon with empty in-memory existence cache while blob in store is still fresh:
    //    `store.head()` observes fresh timestamp (< F) and skips upload!
    drop(client);
    drop(daemon);

    let mut cfg2 = PagerConfig::new(tmp.path().join("cache-2"));
    cfg2.freshness_window_f_ms = 30_000;
    let c2 = Arc::clone(&clock_ms);
    cfg2.clock = Some(Arc::new(move || c2.load(Ordering::Relaxed)));
    let daemon2 = PagerDaemon::new(cfg2, Arc::clone(&store) as Arc<dyn PagerBlobStore>).unwrap();
    daemon2
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let (c_ep2, s_ep2) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon2.attach_session(job, s_ep2).unwrap();
    let mut client2 = PagerClient::connect_endpoint(job, c_ep2).unwrap();

    let (id4, _) = client2
        .put_memfd(BlobClass::Data, &upload_fd, 0, payload.len() as u64)
        .unwrap();
    assert_eq!(id4, id1);
    assert_eq!(
        store.put_calls(),
        2,
        "fresh store.head() should skip re-upload"
    );
    assert_eq!(daemon2.upload_stats().dedup_head_hits, 1);

    // 5. Pre-seeded stale blob in store (older than F) MUST NOT be skipped by `store.head()`!
    let stale_payload = deterministic_bytes(64 * 1024, 0xDD);
    store.inner.set_clock_offset_ms(-120_000);
    let (stale_id, stale_meta_old) = store.inner.put_data(&stale_payload).unwrap();
    store.inner.set_clock_offset_ms(35_000);
    let stale_fd = MemfdRegion::create("stale-preseed", stale_payload.len()).unwrap();
    stale_fd.write_at(0, &stale_payload).unwrap();
    let (id5, stale_meta_new) = client2
        .put_memfd(BlobClass::Data, &stale_fd, 0, stale_payload.len() as u64)
        .unwrap();
    assert_eq!(id5, stale_id);
    assert_eq!(
        store.put_calls(),
        3,
        "stale pre-existing blob older than F must be re-uploaded to refresh timestamp/version"
    );
    assert_ne!(stale_meta_new.version_id, stale_meta_old.version_id);
}

// ---------------------------------------------------------------------------
// 11. Edge cases: 0-byte blob, multi-unit boundary crossing, OutOfBounds,
//     unregistered sandbox rejection, and SkipTrusted mode
// ---------------------------------------------------------------------------

#[test]
fn edge_cases_empty_blob_multi_unit_bounds_and_unregistered_rejection() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store = Arc::new(CountingStore::new(MemoryStore::new()));
    let empty_id = seed_blob_with_sidecar(store.as_ref(), &[]);
    let multi_data = deterministic_bytes(600 * 1024, 0xE1); // 3 units (256K + 256K + 88K)
    let multi_id = seed_blob_with_sidecar(store.as_ref(), &multi_data);

    let sock = tmp.path().join("pager.sock");
    let daemon = PagerDaemon::new(
        PagerConfig {
            fetch_unit_bytes: 256 * 1024,
            ..PagerConfig::new(tmp.path().join("cache"))
        },
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    daemon.bind_unix(&sock).unwrap();

    // Unregistered sandbox rejected at Hello.
    let unreg_job = JobId::new(12, 999);
    let err = PagerClient::connect_unix(unreg_job, &sock).unwrap_err();
    assert!(matches!(err, PagerError::Unauthorized(_)));

    let job = JobId::new(12, 1);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let mut client = PagerClient::connect_unix(job, &sock).unwrap();

    // 0-byte blob resolves cleanly.
    let r_empty = client.resolve_blob(empty_id, 0, 0).unwrap();
    assert_eq!(r_empty.present_offset, 0);
    assert_eq!(r_empty.present_len, 0);
    assert_eq!(r_empty.total_len, 0);

    // Range crossing unit 0 -> unit 1 -> unit 2 boundary fetches all covered units cleanly.
    let r_cross = client
        .resolve_blob(multi_id, 250 * 1024, 300 * 1024)
        .unwrap();
    assert_eq!(r_cross.present_offset, 0);
    assert_eq!(r_cross.present_len, 600 * 1024);
    assert_eq!(r_cross.total_len, 600 * 1024);
    assert_eq!(read_at_exact(&r_cross.file, 0, 600 * 1024), multi_data);

    // Out-of-bounds range rejected cleanly.
    let err = client.resolve_blob(multi_id, 599 * 1024, 4096).unwrap_err();
    assert!(matches!(
        err,
        PagerError::Remote {
            code: rvisor_worker_pager::ErrorCode::OutOfBounds,
            ..
        } | PagerError::OutOfBounds { .. }
    ));

    // VerifyMode::SkipTrusted works without fetching sidecar.
    let mut skip_cfg = PagerConfig::new(tmp.path().join("cache-skip"));
    skip_cfg.fetch_unit_bytes = 256 * 1024;
    skip_cfg.verify_mode = VerifyMode::SkipTrusted;
    let daemon_skip =
        PagerDaemon::new(skip_cfg, Arc::clone(&store) as Arc<dyn PagerBlobStore>).unwrap();
    daemon_skip
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon_skip.attach_session(job, s_ep).unwrap();
    let mut c_skip = PagerClient::connect_endpoint(job, c_ep).unwrap();
    let r_skip = c_skip.resolve_blob(multi_id, 0, 4096).unwrap();
    assert_eq!(
        read_at_exact(&r_skip.file, 0, 256 * 1024),
        multi_data[..256 * 1024]
    );
}

// ---------------------------------------------------------------------------
// 7. External bucket authorization, tenant isolation, & overwrite detection
// ---------------------------------------------------------------------------

#[test]
fn external_bucket_authorization_tenant_isolation_and_overwrite_error() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let server = MockS3Server::start().unwrap();
    server.create_bucket("shared-ext", false); // unversioned (ETag pinned)
    server.create_bucket("ver-ext", true); // versioned (VersionId pinned)

    let v1_bytes = deterministic_bytes(512 * 1024, 0x31);
    let v2_bytes = deterministic_bytes(512 * 1024, 0x32);
    let (etag_v1, _) = server
        .put_raw_object("shared-ext", "team/data.bin", v1_bytes.clone())
        .unwrap();
    let (_, ver_v1) = server
        .put_raw_object("ver-ext", "models/weights.bin", v1_bytes.clone())
        .unwrap();
    let ver_v1 = ver_v1.expect("versioned bucket returns version_id");

    let ext_store = Arc::new(ExternalRangeStore::new());
    let fetcher = Arc::new(ExternalRangeStoreFetcher::new(Arc::clone(&ext_store)));

    let mut cfg = PagerConfig::new(tmp.path().join("cache"));
    cfg.fetch_unit_bytes = 256 * 1024;
    let backing = Arc::new(MemoryStore::new());
    let daemon = PagerDaemon::with_external_fetcher(cfg, backing, fetcher).unwrap();

    let job_t1 = JobId::new(8, 1);
    let job_t2 = JobId::new(8, 2);

    let grant_t1_unver = BucketMountGrant {
        tenant_id: 100,
        grant_id: 1,
        bucket: "shared-ext".into(),
        prefix: "team/".into(),
        endpoint: server.endpoint(),
        region: "us-east-1".into(),
        credentials: S3Credentials::new("t1-ak", "t1-sk"),
        read_only: true,
    };
    let grant_t1_ver = BucketMountGrant {
        tenant_id: 100,
        grant_id: 2,
        bucket: "ver-ext".into(),
        prefix: "models/".into(),
        endpoint: server.endpoint(),
        region: "us-east-1".into(),
        credentials: S3Credentials::new("t1-ak", "t1-sk"),
        read_only: true,
    };
    let grant_t2_unver = BucketMountGrant {
        tenant_id: 200,
        grant_id: 1,
        bucket: "shared-ext".into(),
        prefix: "team/".into(),
        endpoint: server.endpoint(),
        region: "us-east-1".into(),
        credentials: S3Credentials::new("t2-ak", "t2-sk"),
        read_only: true,
    };

    daemon
        .register_sandbox(
            SandboxRegistration::new(job_t1, 100, PlacementEpoch(1))
                .with_bucket_grants(vec![grant_t1_unver, grant_t1_ver]),
        )
        .unwrap();
    daemon
        .register_sandbox(
            SandboxRegistration::new(job_t2, 200, PlacementEpoch(1))
                .with_bucket_grants(vec![grant_t2_unver]),
        )
        .unwrap();

    let (c1_ep, s1_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    let (c2_ep, s2_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon.attach_session(job_t1, s1_ep).unwrap();
    daemon.attach_session(job_t2, s2_ep).unwrap();

    let mut client1 = PagerClient::connect_endpoint(job_t1, c1_ep).unwrap();
    let mut client2 = PagerClient::connect_endpoint(job_t2, c2_ep).unwrap();

    // 1. Unauthorized grant_id rejected.
    let err = client1
        .resolve_external(
            999,
            "team/data.bin",
            ExternalPin::Etag(etag_v1.clone()),
            0,
            4096,
        )
        .unwrap_err();
    assert!(matches!(err, PagerError::Unauthorized(_)));

    // 2. Prefix escape & traversal rejected.
    let err = client1
        .resolve_external(
            1,
            "team/../other/secret.bin",
            ExternalPin::Etag(etag_v1.clone()),
            0,
            4096,
        )
        .unwrap_err();
    assert!(matches!(err, PagerError::Unauthorized(_)));

    // 3. Tenant 100 and Tenant 200 resolve the SAME (bucket, key, pin):
    //    MUST get strictly separate tenant-scoped cache files (different inodes) & separate fetches!
    server.reset_request_count();
    let r1 = client1
        .resolve_external(
            1,
            "team/data.bin",
            ExternalPin::Etag(etag_v1.clone()),
            0,
            4096,
        )
        .unwrap();
    let reqs_after_t1 = server.request_count();
    assert!(reqs_after_t1 >= 2); // HEAD + ranged GET

    let r2 = client2
        .resolve_external(
            1,
            "team/data.bin",
            ExternalPin::Etag(etag_v1.clone()),
            0,
            4096,
        )
        .unwrap();
    assert!(
        server.request_count() > reqs_after_t1,
        "tenant 200 must NOT hit tenant 100's external cache"
    );
    assert_ne!(
        r1.file.metadata().unwrap().ino(),
        r2.file.metadata().unwrap().ino(),
        "two tenants must have strictly separate external cache files"
    );
    assert_eq!(
        read_at_exact(&r1.file, 0, 256 * 1024),
        v1_bytes[..256 * 1024]
    );
    assert_eq!(
        read_at_exact(&r2.file, 0, 256 * 1024),
        v1_bytes[..256 * 1024]
    );

    // Verify files exist strictly under `<cache_dir>/ext/100/` and `<cache_dir>/ext/200/`.
    let p1 = daemon.external_cache().object_cache_path(
        100,
        "shared-ext",
        "team/data.bin",
        &ExternalPin::Etag(etag_v1.clone()),
    );
    let p2 = daemon.external_cache().object_cache_path(
        200,
        "shared-ext",
        "team/data.bin",
        &ExternalPin::Etag(etag_v1.clone()),
    );
    assert!(p1.exists());
    assert!(p2.exists());
    assert_ne!(p1, p2);

    // 4. Overwrite the unversioned object mid-read -> requesting uncached unit 1 with old ETag
    //    returns clean `ExternalContentChanged` (HTTP 412), NEVER torn data!
    server
        .put_raw_object("shared-ext", "team/data.bin", v2_bytes.clone())
        .unwrap();
    let err = client1
        .resolve_external(
            1,
            "team/data.bin",
            ExternalPin::Etag(etag_v1),
            256 * 1024,
            4096,
        )
        .unwrap_err();
    assert!(
        matches!(err, PagerError::ExternalContentChanged(_)),
        "expected ExternalContentChanged on overwritten unversioned object, got {err:?}"
    );

    // 5. Overwrite the versioned object -> reading pinned `ver_v1` still succeeds with v1 bytes!
    let _ = client1
        .resolve_external(
            2,
            "models/weights.bin",
            ExternalPin::VersionId(ver_v1.clone()),
            0,
            4096,
        )
        .unwrap();
    server
        .put_raw_object("ver-ext", "models/weights.bin", v2_bytes)
        .unwrap();
    let r_ver_u1 = client1
        .resolve_external(
            2,
            "models/weights.bin",
            ExternalPin::VersionId(ver_v1),
            256 * 1024,
            4096,
        )
        .unwrap();
    assert_eq!(
        read_at_exact(&r_ver_u1.file, 256 * 1024, 256 * 1024),
        v1_bytes[256 * 1024..]
    );
}

// ---------------------------------------------------------------------------
// 8. Uncached live-migration peer ranges: serve -> pull -> release
// ---------------------------------------------------------------------------

#[test]
fn peer_serve_pull_release_uncached_and_tenant_isolated() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store = Arc::new(MemoryStore::new());
    let daemon = PagerDaemon::new(PagerConfig::new(tmp.path().join("cache")), store).unwrap();

    let src_job = JobId::new(9, 1);
    let dst_job = JobId::new(9, 2);
    let other_tenant_job = JobId::new(9, 3);

    daemon
        .register_sandbox(SandboxRegistration::new(src_job, 42, PlacementEpoch(1)))
        .unwrap();
    daemon
        .register_sandbox(SandboxRegistration::new(dst_job, 42, PlacementEpoch(2)))
        .unwrap();
    daemon
        .register_sandbox(SandboxRegistration::new(
            other_tenant_job,
            99,
            PlacementEpoch(1),
        ))
        .unwrap();

    let (src_c, src_s) = RingPair::create(default_pager_ring_config()).unwrap();
    let (dst_c, dst_s) = RingPair::create(default_pager_ring_config()).unwrap();
    let (oth_c, oth_s) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon.attach_session(src_job, src_s).unwrap();
    daemon.attach_session(dst_job, dst_s).unwrap();
    daemon.attach_session(other_tenant_job, oth_s).unwrap();

    let mut src_client = PagerClient::connect_endpoint(src_job, src_c).unwrap();
    let mut dst_client = PagerClient::connect_endpoint(dst_job, dst_c).unwrap();
    let mut oth_client = PagerClient::connect_endpoint(other_tenant_job, oth_c).unwrap();

    let payload = deterministic_bytes(512 * 1024, 0x99);
    let src_memfd = MemfdRegion::create("peer-src", payload.len()).unwrap();
    src_memfd.write_at(0, &payload).unwrap();

    src_client
        .peer_serve("move-job9-e2", &src_memfd, payload.len() as u64)
        .unwrap();
    assert_eq!(daemon.peers().len(), 1);

    // Cross-tenant peer pull MUST be rejected!
    let oth_memfd = MemfdRegion::create("peer-oth", 4096).unwrap();
    let err = oth_client
        .peer_pull("move-job9-e2", 0, &oth_memfd, 0, 4096)
        .unwrap_err();
    assert!(matches!(err, PagerError::Unauthorized(_)));

    // Same-tenant target pulls two non-contiguous slices into its destination memfd.
    let dst_memfd = MemfdRegion::create("peer-dst", 512 * 1024).unwrap();
    dst_client
        .peer_pull("move-job9-e2", 4096, &dst_memfd, 8192, 300 * 1024)
        .unwrap();
    let pulled = dst_memfd.read_at_private(8192, 300 * 1024).unwrap();
    assert_eq!(pulled, payload[4096..4096 + 300 * 1024]);

    // Peer ranges MUST remain strictly uncached!
    assert_eq!(daemon.cache_stats().cached_blobs, 0);
    assert_eq!(daemon.cache_stats().accounted_bytes, 0);

    // Target releases transfer key; subsequent pull fails with NotFound.
    dst_client.peer_release("move-job9-e2").unwrap();
    assert!(daemon.peers().is_empty());
    let err = dst_client
        .peer_pull("move-job9-e2", 0, &dst_memfd, 0, 4096)
        .unwrap_err();
    assert!(matches!(err, PagerError::NotFound(_)));
}

// ---------------------------------------------------------------------------
// 9. M9 V8 Volume Relay: allowlist enforcement & authoritative epoch stamping
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
struct RecordedRelayCall {
    job_id: JobId,
    tenant_id: ProjectId,
    epoch: PlacementEpoch,
    volume_id: u64,
    seq: u64,
    payload: Vec<u8>,
}

struct RecordingRelayBackend {
    calls: Mutex<Vec<RecordedRelayCall>>,
}

impl RecordingRelayBackend {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<RecordedRelayCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl VolumeRelayBackend for RecordingRelayBackend {
    fn forward(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        epoch: PlacementEpoch,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError> {
        self.calls.lock().unwrap().push(RecordedRelayCall {
            job_id,
            tenant_id,
            epoch,
            volume_id,
            seq,
            payload: payload.to_vec(),
        });
        let mut reply = format!("ack:{tenant_id}:{}:{volume_id}:{seq}:", epoch.0).into_bytes();
        reply.extend_from_slice(payload);
        Ok(reply)
    }
}

#[test]
fn volume_relay_allowlist_and_authoritative_epoch_stamping() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let backend = Arc::new(RecordingRelayBackend::new());
    let daemon = PagerDaemon::new(
        PagerConfig::new(tmp.path().join("cache")),
        Arc::new(MemoryStore::new()),
    )
    .unwrap()
    .with_volume_relay(Arc::clone(&backend) as Arc<dyn VolumeRelayBackend>);

    let job = JobId::new(10, 77);
    let tenant: ProjectId = 505;
    let epoch = PlacementEpoch(9);
    daemon
        .register_sandbox(
            SandboxRegistration::new(job, tenant, epoch).with_volume_allowlist(vec![1001, 1002]),
        )
        .unwrap();

    let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon.attach_session(job, s_ep).unwrap();
    let mut client = PagerClient::connect_endpoint(job, c_ep).unwrap();

    // Allowed volume succeeds and backend sees authoritative (job_id, tenant_id, epoch).
    let reply = client
        .volume_relay_call(1001, 42, b"publish-delta")
        .unwrap();
    assert_eq!(reply, b"ack:505:9:1001:42:publish-delta");

    let recorded = backend.calls();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0],
        RecordedRelayCall {
            job_id: job,
            tenant_id: tenant,
            epoch,
            volume_id: 1001,
            seq: 42,
            payload: b"publish-delta".to_vec(),
        }
    );

    // Disallowed volume is rejected BEFORE reaching backend!
    let err = client.volume_relay_call(9999, 43, b"hijack").unwrap_err();
    assert!(matches!(err, PagerError::Unauthorized(_)));
    assert_eq!(backend.calls().len(), 1);

    // Unregistering sandbox immediately revokes relay access.
    daemon.unregister_sandbox(job);
    let err = client.volume_relay_call(1001, 44, b"stale").unwrap_err();
    assert!(matches!(err, PagerError::Unauthorized(_)));
    assert_eq!(backend.calls().len(), 1);
}

// ---------------------------------------------------------------------------
// 10. Jailed-warden reverse-connect, S3Store integration, & run_pager_main CLI
// ---------------------------------------------------------------------------

#[test]
fn reverse_connect_s3_store_and_run_pager_main_cli() {
    let tmp = tempfile::tempdir().expect("create test temp dir");

    // 1. Test S3Store + MockS3Server + jailed-warden reverse connect.
    let s3_srv = MockS3Server::start_with_bucket("rvisor-blobs", true).unwrap();
    let s3_cfg = S3Config::new(s3_srv.endpoint(), "us-east-1", "rvisor-blobs", "ak", "sk");
    let s3_store = Arc::new(S3Store::new(s3_cfg).unwrap());
    let data = deterministic_bytes(300 * 1024, 0x42);
    let blob_id = seed_blob_with_sidecar(s3_store.as_ref(), &data);

    let mut cfg = PagerConfig::new(tmp.path().join("cache-s3"));
    cfg.fetch_unit_bytes = 256 * 1024;
    let daemon = PagerDaemon::new(cfg, Arc::clone(&s3_store) as Arc<dyn PagerBlobStore>).unwrap();
    let job = JobId::new(11, 1);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 7, PlacementEpoch(1)))
        .unwrap();

    // Warden binds its listening Unix socket; pager connects outbound to it.
    let warden_sock = tmp.path().join("warden.sock");
    let listener = UnixListener::bind(&warden_sock).unwrap();

    let daemon_sock = warden_sock.clone();
    let accept_thread =
        thread::spawn(move || PagerClient::accept_from_unix_listener(job, &listener).unwrap());
    daemon.connect_warden_unix(job, &daemon_sock).unwrap();
    let mut client = accept_thread.join().unwrap();

    let resolved = client.resolve_blob(blob_id, 256 * 1024, 1024).unwrap();
    assert_eq!(resolved.present_offset, 256 * 1024);
    assert_eq!(resolved.present_len, (300 - 256) * 1024);
    assert_eq!(
        read_at_exact(&resolved.file, 256 * 1024, (300 - 256) * 1024),
        data[256 * 1024..]
    );
    drop(client);
    drop(daemon);

    // 2. Test `SO_PEERCRED` enforcement rejects mismatched UID.
    let daemon_cred = PagerDaemon::new(
        PagerConfig::new(tmp.path().join("cache-cred")),
        Arc::new(MemoryStore::new()),
    )
    .unwrap();
    let cred_sock = tmp.path().join("cred.sock");
    daemon_cred.bind_unix(&cred_sock).unwrap();
    let job_bad_uid = JobId::new(11, 2);
    daemon_cred
        .register_sandbox(
            SandboxRegistration::new(job_bad_uid, 7, PlacementEpoch(1))
                .with_expected_peer_cred(Some(u32::MAX - 1), None),
        )
        .unwrap();
    let cred_err = PagerClient::connect_unix(job_bad_uid, &cred_sock).unwrap_err();
    assert!(matches!(cred_err, PagerError::Unauthorized(_)));
    drop(daemon_cred);

    // 3. Test `run_pager_main` CLI entry point (help, version, timed daemon run).
    run_pager_main(&["--help".into()]).unwrap();
    run_pager_main(&["--version".into()]).unwrap();
    let cli_cache = tmp.path().join("cli-cache");
    let cli_store = tmp.path().join("cli-store");
    let cli_sock = tmp.path().join("cli-pager.sock");
    run_pager_main(&[
        "--cache-dir".into(),
        cli_cache.to_string_lossy().into_owned(),
        "--store-dir".into(),
        cli_store.to_string_lossy().into_owned(),
        "--socket".into(),
        cli_sock.to_string_lossy().into_owned(),
        "--max-cache-bytes".into(),
        "1048576".into(),
        "--fetch-unit-bytes".into(),
        "262144".into(),
        "--verify-mode".into(),
        "eager".into(),
        "--freshness-window-ms".into(),
        "60000".into(),
        "--exit-after-ms".into(),
        "40".into(),
    ])
    .unwrap();
    assert!(cli_cache.join("boot_id").exists());
    // Ensure `Read` import used cleanly.
    let mut marker = String::new();
    File::open(cli_cache.join("boot_id"))
        .unwrap()
        .read_to_string(&mut marker)
        .unwrap();
    assert!(!marker.trim().is_empty());
}

// ---------------------------------------------------------------------------
// 12. Lead-review regression tests: raw blob starting with "RVFB", truncated
//     framed range read, and peer transfer cleanup on session disconnect
// ---------------------------------------------------------------------------

struct TruncatingRangeStore {
    inner: MemoryStore,
    truncate_after_header: AtomicBool,
}

impl BlobStore for TruncatingRangeStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }
    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let mut bytes = self.inner.get_range(id, offset, len)?;
        if offset > 0 && self.truncate_after_header.load(Ordering::Relaxed) && bytes.len() > 8 {
            bytes.truncate(bytes.len() / 2);
        }
        Ok(bytes)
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

impl PagerBlobStore for TruncatingRangeStore {}

#[test]
fn review_fixes_rvfb_magic_raw_blob_truncated_framed_and_peer_disconnect() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let store = Arc::new(TruncatingRangeStore {
        inner: MemoryStore::new(),
        truncate_after_header: AtomicBool::new(false),
    });

    // 1. Raw (unframed) blob whose content happens to begin with b"RVFB" (no sidecar).
    let mut raw_rvfb = b"RVFB-not-actually-a-framed-header!".to_vec();
    raw_rvfb.extend_from_slice(&deterministic_bytes(8192, 0x33));
    let raw_rvfb_id = hash_data(&raw_rvfb);
    store.put(&raw_rvfb_id, &raw_rvfb).unwrap();

    // 1b. Raw blob whose content is a whole, valid frame of other bytes (no sidecar): a file a
    //     guest wrote. Its id is the digest of these bytes, not of what the frame decodes to.
    let (_, _, nested) = encode_framed(
        BlobClass::Data,
        &deterministic_bytes(64 * 1024, 0x55),
        DEFAULT_LEAF_SIZE,
        Codec::Lz4,
    )
    .unwrap();
    let nested_id = hash_data(&nested);
    store.put(&nested_id, &nested).unwrap();

    // 2. Genuine RVFB framed blob for truncated-range testing.
    let framed_plain = deterministic_bytes(256 * 1024, 0x44);
    let (framed_id, _, framed_bytes) = encode_framed(
        BlobClass::Data,
        &framed_plain,
        DEFAULT_LEAF_SIZE,
        Codec::Lz4,
    )
    .unwrap();
    store.put(&framed_id, &framed_bytes).unwrap();

    let daemon = PagerDaemon::new(
        PagerConfig::new(tmp.path().join("cache-eager")),
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    let job = JobId::new(13, 1);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon.attach_session(job, s_ep).unwrap();
    let mut client = PagerClient::connect_endpoint(job, c_ep).unwrap();

    // Raw blob starting with "RVFB" resolves cleanly in Eager mode!
    let res = client.resolve_blob(raw_rvfb_id, 0, 1024).unwrap();
    assert_eq!(res.total_len, raw_rvfb.len() as u64);
    assert_eq!(read_at_exact(&res.file, 0, raw_rvfb.len()), raw_rvfb);
    let res = client.resolve_blob(nested_id, 0, 1024).unwrap();
    assert_eq!(res.total_len, nested.len() as u64);
    assert_eq!(read_at_exact(&res.file, 0, nested.len()), nested);

    // Truncated upstream framed range returns VerificationFailed (never panics).
    store.truncate_after_header.store(true, Ordering::Relaxed);
    let err = client.resolve_blob(framed_id, 0, 4096).unwrap_err();
    assert!(
        matches!(err, PagerError::VerificationFailed(_)),
        "truncated framed range must fail cleanly with VerificationFailed, got {err:?}"
    );
    store.truncate_after_header.store(false, Ordering::Relaxed);

    // PeerServe transfer is automatically released when the serving session disconnects!
    let peer_fd = MemfdRegion::create("peer-disconnect", 4096).unwrap();
    peer_fd.write_at(0, &[0xAB; 4096]).unwrap();
    client
        .peer_serve("disconnect-leak-check", &peer_fd, 4096)
        .unwrap();
    assert_eq!(daemon.peers().len(), 1);
    drop(client);
    for _ in 0..50 {
        if daemon.peers().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        daemon.peers().is_empty(),
        "peer transfers owned by a disconnected session must be released automatically"
    );

    // Raw blob starting with "RVFB" also resolves cleanly in SkipTrusted mode!
    let mut skip_cfg = PagerConfig::new(tmp.path().join("cache-skip"));
    skip_cfg.verify_mode = VerifyMode::SkipTrusted;
    let daemon_skip = PagerDaemon::new(skip_cfg, store as Arc<dyn PagerBlobStore>).unwrap();
    daemon_skip
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let (c2, s2) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon_skip.attach_session(job, s2).unwrap();
    let mut client2 = PagerClient::connect_endpoint(job, c2).unwrap();
    let res2 = client2.resolve_blob(raw_rvfb_id, 0, 1024).unwrap();
    assert_eq!(res2.total_len, raw_rvfb.len() as u64);
    assert_eq!(read_at_exact(&res2.file, 0, raw_rvfb.len()), raw_rvfb);
    let res2 = client2.resolve_blob(nested_id, 0, 1024).unwrap();
    assert_eq!(res2.total_len, nested.len() as u64);
    assert_eq!(read_at_exact(&res2.file, 0, nested.len()), nested);
}

struct FramedProbeStore {
    inner: MemoryStore,
    sidecar: Option<LeafManifest>,
    /// Longest reply to a range read that starts at 0.
    header_limit: usize,
    header_reads: AtomicU64,
}

impl BlobStore for FramedProbeStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }
    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        if offset == 0 {
            self.header_reads.fetch_add(1, Ordering::Relaxed);
        }
        let mut bytes = self.inner.get_range(id, offset, len)?;
        if offset == 0 {
            bytes.truncate(self.header_limit);
        }
        Ok(bytes)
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

impl PagerBlobStore for FramedProbeStore {
    fn get_leaf_manifest_sidecar(&self, _id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        Ok(self.sidecar.clone())
    }
}

/// Resolve all of `id` through a fresh daemon over `store` in `mode`.
fn resolve_framed(
    tmp: &TempDir,
    case: &str,
    store: Arc<FramedProbeStore>,
    mode: VerifyMode,
    id: BlobId,
    len: usize,
) -> Result<Vec<u8>, PagerError> {
    let mut cfg = PagerConfig::new(tmp.path().join(case));
    cfg.verify_mode = mode;
    let daemon = PagerDaemon::new(cfg, store as Arc<dyn PagerBlobStore>).unwrap();
    let job = JobId::new(14, 1);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let (c_ep, s_ep) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon.attach_session(job, s_ep).unwrap();
    let mut client = PagerClient::connect_endpoint(job, c_ep).unwrap();
    let res = client.resolve_blob(id, 0, len as u64)?;
    assert_eq!(res.total_len, len as u64);
    Ok(read_at_exact(&res.file, 0, len))
}

#[test]
fn framed_blob_whose_manifest_ends_past_the_probe_resolves_in_every_verify_mode() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    // With 4 KiB leaves, 256 put the end of the embedded manifest past the 8 KiB probe; 160 put
    // the end of the header past it and the manifest inside it.
    for (leaves, header_reads) in [(256usize, 3), (160, 2)] {
        let plain = deterministic_bytes(leaves * 4096, leaves as u8);
        let (id, manifest, framed) =
            encode_framed(BlobClass::Data, &plain, 4096, Codec::Lz4).unwrap();
        assert_ne!(framed.len(), plain.len());
        for sidecar in [None, Some(manifest)] {
            for (m, mode) in [VerifyMode::Eager, VerifyMode::Lazy, VerifyMode::SkipTrusted]
                .into_iter()
                .enumerate()
            {
                let store = Arc::new(FramedProbeStore {
                    inner: MemoryStore::new(),
                    sidecar: sidecar.clone(),
                    header_limit: usize::MAX,
                    header_reads: AtomicU64::new(0),
                });
                store.put(&id, &framed).unwrap();
                let case = format!("{leaves}-{}-{m}", sidecar.is_some());
                let got = resolve_framed(&tmp, &case, Arc::clone(&store), mode, id, plain.len())
                    .unwrap_or_else(|err| panic!("{case}: {err:?}"));
                assert!(got == plain, "{case}: the raw bytes");
                assert_eq!(
                    store.header_reads.load(Ordering::Relaxed),
                    header_reads,
                    "{case}: range reads from offset 0"
                );
            }
        }
    }
}

#[test]
fn framed_header_read_stops_at_the_stored_length_and_at_a_short_reply() {
    let tmp = tempfile::tempdir().expect("create test temp dir");
    let plain = deterministic_bytes(256 * 4096, 0x71);
    let (id, _, framed) = encode_framed(BlobClass::Data, &plain, 4096, Codec::Lz4).unwrap();

    // The stored blob ends inside the manifest its prefix announces: nothing past the probe.
    let cut = Arc::new(FramedProbeStore {
        inner: MemoryStore::new(),
        sidecar: None,
        header_limit: usize::MAX,
        header_reads: AtomicU64::new(0),
    });
    cut.put(&id, &framed[..8200]).unwrap();
    let err = resolve_framed(
        &tmp,
        "cut",
        Arc::clone(&cut),
        VerifyMode::Eager,
        id,
        plain.len(),
    )
    .unwrap_err();
    assert!(matches!(err, PagerError::VerificationFailed(_)), "{err:?}");
    assert_eq!(cut.header_reads.load(Ordering::Relaxed), 1);

    // The store never returns more than the probe's length from offset 0: one more read, no loop.
    let short = Arc::new(FramedProbeStore {
        inner: MemoryStore::new(),
        sidecar: None,
        header_limit: 8192,
        header_reads: AtomicU64::new(0),
    });
    short.put(&id, &framed).unwrap();
    let err = resolve_framed(
        &tmp,
        "short",
        Arc::clone(&short),
        VerifyMode::Eager,
        id,
        plain.len(),
    )
    .unwrap_err();
    assert!(matches!(err, PagerError::VerificationFailed(_)), "{err:?}");
    assert_eq!(short.header_reads.load(Ordering::Relaxed), 2);
}

#[test]
fn pager_client_applies_spin_budget_on_connect_and_reconnect() {
    let expected = (
        SpinPolicy::Duration(PAGER_CLIENT_SPIN_BUDGET),
        SpinPolicy::Duration(PAGER_CLIENT_SPIN_BUDGET),
    );
    assert_eq!(PAGER_CLIENT_SPIN_BUDGET, Duration::from_micros(20));

    // `default_pager_ring_config` stays at the ring crate's default iteration spin.
    let default_cfg = default_pager_ring_config();
    assert_eq!(default_cfg.req.spin, SpinPolicy::Iters(DEFAULT_SPIN_ITERS));
    assert_eq!(default_cfg.resp.spin, SpinPolicy::Iters(DEFAULT_SPIN_ITERS));

    let tmp = tempfile::tempdir().expect("create test temp dir");
    let sock_path = tmp.path().join("pager.sock");
    let store = Arc::new(MemoryStore::new());
    let relay_backend = Arc::new(RecordingRelayBackend::new());
    let daemon1 = PagerDaemon::new(
        PagerConfig::new(tmp.path().join("cache")),
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap()
    .with_volume_relay(Arc::clone(&relay_backend) as Arc<dyn VolumeRelayBackend>);
    daemon1.bind_unix(&sock_path).unwrap();

    let job_unix = JobId::new(14, 1);
    let job_unix_cfg = JobId::new(14, 2);
    let job_ep = JobId::new(14, 3);
    let job_accept = JobId::new(14, 4);
    daemon1
        .register_sandbox(
            SandboxRegistration::new(job_unix, 1, PlacementEpoch(1))
                .with_volume_allowlist(vec![1001]),
        )
        .unwrap();
    for job in [job_unix_cfg, job_ep, job_accept] {
        daemon1
            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
            .unwrap();
    }

    // 1. `connect_unix`
    let mut c_unix = PagerClient::connect_unix(job_unix, &sock_path).unwrap();
    assert_eq!(c_unix.spin_policy(), expected);

    // Always-slow calls (`put_memfd`, `volume_relay_call`) temporarily use the ring default
    // and restore the client's spin budget on both Ok and Err returns.
    let upload_memfd = MemfdRegion::create("spin-budget-upload", 4096).unwrap();
    upload_memfd
        .write_at(0, &deterministic_bytes(4096, 0x5A))
        .unwrap();
    let _ = c_unix
        .put_memfd(BlobClass::Data, &upload_memfd, 0, 4096)
        .unwrap();
    assert_eq!(c_unix.spin_policy(), expected);

    let reply = c_unix
        .volume_relay_call(1001, 1, b"spin-budget-check")
        .unwrap();
    assert_eq!(reply, b"ack:1:1:1001:1:spin-budget-check");
    assert_eq!(c_unix.spin_policy(), expected);

    let denied = c_unix
        .volume_relay_call(9999, 2, b"spin-budget-denied")
        .unwrap_err();
    assert!(matches!(denied, PagerError::Unauthorized(_)));
    assert_eq!(c_unix.spin_policy(), expected);

    // 2. `connect_unix_with_config` with a custom RingPairConfig
    let custom_cfg = RingPairConfig::symmetric(RingConfig::new(64 * 1024, 32 * 1024).unwrap());
    let c_unix_cfg =
        PagerClient::connect_unix_with_config(job_unix_cfg, &sock_path, custom_cfg).unwrap();
    assert_eq!(c_unix_cfg.spin_policy(), expected);
    drop(c_unix_cfg);

    // 3. `connect_endpoint` (client halves get the budget even if preset differently;
    //    the daemon's half stays untouched at DEFAULT_SPIN_ITERS)
    let (mut c_ep_raw, s_ep_raw) = RingPair::create(default_pager_ring_config()).unwrap();
    c_ep_raw.tx_mut().set_spin_policy(SpinPolicy::Iters(0));
    c_ep_raw.rx_mut().set_spin_policy(SpinPolicy::Iters(0));
    assert_eq!(
        (s_ep_raw.tx().spin_policy(), s_ep_raw.rx().spin_policy()),
        (
            SpinPolicy::Iters(DEFAULT_SPIN_ITERS),
            SpinPolicy::Iters(DEFAULT_SPIN_ITERS),
        )
    );
    daemon1.attach_session(job_ep, s_ep_raw).unwrap();
    let mut c_ep = PagerClient::connect_endpoint(job_ep, c_ep_raw).unwrap();
    assert_eq!(c_ep.spin_policy(), expected);

    // Explicit post-connect override (used by spin benchmarks) applies cleanly.
    let iter_default = SpinPolicy::Iters(DEFAULT_SPIN_ITERS);
    c_ep.set_spin_policy(iter_default);
    assert_eq!(c_ep.spin_policy(), (iter_default, iter_default));

    // 4. `accept_from_unix_listener`
    let warden_sock = tmp.path().join("warden-accept.sock");
    let listener = UnixListener::bind(&warden_sock).unwrap();
    let accept_handle = thread::spawn(move || {
        PagerClient::accept_from_unix_listener(job_accept, &listener).unwrap()
    });
    daemon1
        .connect_warden_unix(job_accept, &warden_sock)
        .unwrap();
    let c_accept = accept_handle.join().unwrap();
    assert_eq!(c_accept.spin_policy(), expected);
    drop(c_accept);

    // 5. Restart daemon and verify `reconnect_and_redeclare` and `reconnect_endpoint_and_redeclare`
    //    both restore `SpinPolicy::Duration(PAGER_CLIENT_SPIN_BUDGET)` on both halves.
    c_unix.set_spin_policy(SpinPolicy::Iters(0));
    assert_eq!(
        c_unix.spin_policy(),
        (SpinPolicy::Iters(0), SpinPolicy::Iters(0))
    );
    drop(daemon1);

    let daemon2 = PagerDaemon::new(
        PagerConfig::new(tmp.path().join("cache")),
        Arc::clone(&store) as Arc<dyn PagerBlobStore>,
    )
    .unwrap();
    daemon2.bind_unix(&sock_path).unwrap();
    daemon2
        .register_sandbox(SandboxRegistration::new(job_unix, 1, PlacementEpoch(1)))
        .unwrap();
    daemon2
        .register_sandbox(SandboxRegistration::new(job_ep, 1, PlacementEpoch(1)))
        .unwrap();

    c_unix.reconnect_and_redeclare().unwrap();
    assert_eq!(c_unix.spin_policy(), expected);

    let (c_ep_new, s_ep_new) = RingPair::create(default_pager_ring_config()).unwrap();
    daemon2.attach_session(job_ep, s_ep_new).unwrap();
    c_ep.reconnect_endpoint_and_redeclare(c_ep_new).unwrap();
    assert_eq!(c_ep.spin_policy(), expected);

    c_unix.close();
    c_ep.close();
    daemon2.shutdown();
}
