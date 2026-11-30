#![forbid(unsafe_code)]

//! Integration tests for [`ExternalCache`] global/per-tenant byte budgets, startup scan,
//! lock-aware LRU eviction, and `O_NONBLOCK` lease-stall isolation.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// Serializes `Command::spawn()` (`fork` + `execve`) against tests that rely on `drop(File)`
/// immediately releasing a shared `flock` for eviction. Even though Rust sets `O_CLOEXEC`, a
/// concurrent `fork()` in another test thread briefly duplicates every open file description in
/// the process until `execve()` finishes; if `drop(File)` + eviction probe land inside that
/// window, the pre-`execve` child still holds the shared `flock`.
static FORK_FLOCK_LOCK: RwLock<()> = RwLock::new(());

fn spawn_python_lease_helper(py_script: &str, path: &Path) -> std::io::Result<Child> {
    let _fork_guard = FORK_FLOCK_LOCK.write().unwrap_or_else(|e| e.into_inner());
    Command::new("python3")
        .args(["-c", py_script])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

use rvisor_blob::{BlobError, BucketMountGrant, ExternalPin, MemoryStore, S3Credentials};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};
use rvisor_worker_pager::{
    ExternalCache, ExternalFetcher, PagerConfig, PagerDaemon, PagerError, PlainBlobStore,
    SandboxRegistration,
};

struct UniqueTempDir(PathBuf);

impl UniqueTempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-ext-budget-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for UniqueTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn child_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child still alive")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Deterministic in-memory [`ExternalFetcher`] with fetch counters and failure injection.
struct MockExternalFetcher {
    objects: Mutex<HashMap<(String, String), Vec<u8>>>,
    fail_key: Mutex<Option<String>>,
    head_calls: AtomicUsize,
    range_calls: AtomicUsize,
}

impl MockExternalFetcher {
    fn new() -> Self {
        Self {
            objects: Mutex::new(HashMap::new()),
            fail_key: Mutex::new(None),
            head_calls: AtomicUsize::new(0),
            range_calls: AtomicUsize::new(0),
        }
    }

    fn insert(&self, bucket: &str, key: &str, data: Vec<u8>) {
        self.objects
            .lock()
            .unwrap()
            .insert((bucket.to_owned(), key.to_owned()), data);
    }

    fn set_fail_key(&self, key: Option<&str>) {
        *self.fail_key.lock().unwrap() = key.map(str::to_owned);
    }

    fn range_calls(&self) -> usize {
        self.range_calls.load(Ordering::Relaxed)
    }
}

impl ExternalFetcher for MockExternalFetcher {
    fn head_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        _pin: &ExternalPin,
    ) -> Result<Option<u64>, BlobError> {
        self.head_calls.fetch_add(1, Ordering::Relaxed);
        let guard = self.objects.lock().unwrap();
        let bytes = guard
            .get(&(grant.bucket.clone(), key.to_owned()))
            .ok_or_else(|| BlobError::ExternalNotFound {
                bucket: grant.bucket.clone(),
                key: key.to_owned(),
            })?;
        Ok(Some(bytes.len() as u64))
    }

    fn get_range_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError> {
        self.range_calls.fetch_add(1, Ordering::Relaxed);
        if self.fail_key.lock().unwrap().as_deref() == Some(key) {
            return Err(BlobError::ExternalContentChanged {
                bucket: grant.bucket.clone(),
                key: key.to_owned(),
                expected_pin: pin.to_string(),
            });
        }
        let guard = self.objects.lock().unwrap();
        let bytes = guard
            .get(&(grant.bucket.clone(), key.to_owned()))
            .ok_or_else(|| BlobError::ExternalNotFound {
                bucket: grant.bucket.clone(),
                key: key.to_owned(),
            })?;
        let start = offset as usize;
        let end = start.saturating_add(len).min(bytes.len());
        Ok(bytes[start..end].to_vec())
    }
}

fn make_reg(job_seq: u64, tenant_id: TenantId, grant_id: u32, bucket: &str) -> SandboxRegistration {
    let grant = BucketMountGrant {
        grant_id,
        tenant_id,
        bucket: bucket.to_owned(),
        prefix: String::new(),
        region: "us-east-1".to_owned(),
        endpoint: "http://127.0.0.1:1".to_owned(),
        credentials: S3Credentials::new("ak", "sk"),
        read_only: true,
    };
    SandboxRegistration::new(
        JobId {
            shard: 1,
            sequence: job_seq,
        },
        tenant_id,
        PlacementEpoch(1),
    )
    .with_bucket_grants(vec![grant])
}

fn read_all(file: &mut File) -> Vec<u8> {
    let mut out = Vec::new();
    file.read_to_end(&mut out).expect("read cached file");
    out
}

#[test]
fn startup_scan_counts_preexisting_files_and_evicts_on_growth() {
    let _no_fork = FORK_FLOCK_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let tmp = UniqueTempDir::new("startup-scan");
    let ext_t1 = tmp.path().join("ext").join("101");
    let ext_t2 = tmp.path().join("ext").join("202");
    fs::create_dir_all(&ext_t1).unwrap();
    fs::create_dir_all(&ext_t2).unwrap();

    // Seed pre-existing cache files across two tenants (plus an ignored dotfile).
    let old_file_t1 =
        ext_t1.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let old_file_t2 =
        ext_t2.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    fs::write(&old_file_t1, vec![0x11u8; 4096]).unwrap();
    fs::write(&old_file_t2, vec![0x22u8; 2048]).unwrap();
    fs::write(ext_t1.join(".tmp-stale"), vec![0x99u8; 1024]).unwrap();

    let fetcher = Arc::new(MockExternalFetcher::new());
    fetcher.insert("bkt", "fresh.bin", vec![0x33u8; 4096]);

    // Global cap is 8192 bytes; startup already has 4096 + 2048 = 6144 bytes.
    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        Some(8192),
        None,
        Arc::clone(&fetcher) as Arc<dyn ExternalFetcher>,
    )
    .unwrap();

    let s = cache.stats();
    assert_eq!(s.recovered_objects, 2);
    assert_eq!(s.recovered_bytes, 6144);
    assert_eq!(s.cached_objects, 2);
    assert_eq!(s.accounted_bytes, 6144);
    assert_eq!(cache.tenant_bytes(101), 4096);
    assert_eq!(cache.tenant_bytes(202), 2048);

    // Resolving a new 4096-byte object requires 6144 + 4096 = 10240 > 8192, so at least one
    // pre-existing recovered file must be evicted.
    let reg = make_reg(1, 101, 1, "bkt");
    let pin = ExternalPin::Etag("e1".into());
    let mut resolved = cache.resolve(&reg, 1, "fresh.bin", &pin, 0, 4096).unwrap();
    assert_eq!(read_all(&mut resolved.file), vec![0x33u8; 4096]);

    let s2 = cache.stats();
    assert!(s2.evictions >= 1);
    assert!(s2.accounted_bytes <= 8192);
    assert!(
        !old_file_t1.exists() || !old_file_t2.exists(),
        "expected at least one pre-existing file to be unlinked by LRU eviction"
    );
}

#[test]
fn global_budget_evicts_lru_unlocked_and_preserves_mru() {
    let _no_fork = FORK_FLOCK_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let tmp = UniqueTempDir::new("global-lru");
    let fetcher = Arc::new(MockExternalFetcher::new());
    fetcher.insert("bkt", "a.bin", vec![0xA1u8; 4096]);
    fetcher.insert("bkt", "b.bin", vec![0xB2u8; 4096]);
    fetcher.insert("bkt", "c.bin", vec![0xC3u8; 4096]);

    // Budget holds exactly 2 objects (8192 bytes).
    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        Some(8192),
        None,
        Arc::clone(&fetcher) as Arc<dyn ExternalFetcher>,
    )
    .unwrap();

    let reg = make_reg(1, 10, 1, "bkt");
    let pin = ExternalPin::Etag("v1".into());

    // Resolve A then B, dropping descriptors so both are unlocked.
    let path_a = {
        let r = cache.resolve(&reg, 1, "a.bin", &pin, 0, 4096).unwrap();
        r.cache_path
    };
    let path_b = {
        let r = cache.resolve(&reg, 1, "b.bin", &pin, 0, 4096).unwrap();
        r.cache_path
    };
    assert_eq!(cache.stats().accounted_bytes, 8192);

    // Touch A so A becomes MRU and B becomes LRU.
    {
        let _r = cache.resolve(&reg, 1, "a.bin", &pin, 0, 4096).unwrap();
    }
    assert!(cache.stats().hits >= 1);

    // Resolve C -> must evict B (LRU) and keep A (MRU).
    let path_c = {
        let r = cache.resolve(&reg, 1, "c.bin", &pin, 0, 4096).unwrap();
        r.cache_path
    };

    assert!(path_a.exists(), "MRU object A must be preserved");
    assert!(
        !path_b.exists(),
        "LRU object B must be evicted and unlinked"
    );
    assert!(path_c.exists(), "new object C must exist");

    let stats = cache.stats();
    assert_eq!(stats.cached_objects, 2);
    assert_eq!(stats.accounted_bytes, 8192);
    assert_eq!(stats.evictions, 1);
    assert_eq!(stats.evicted_bytes, 4096);
}

#[test]
fn per_tenant_budget_isolates_tenant_a_churn_from_tenant_b() {
    let _no_fork = FORK_FLOCK_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let tmp = UniqueTempDir::new("per-tenant-cap");
    let fetcher = Arc::new(MockExternalFetcher::new());
    fetcher.insert("bkt", "t1-a.bin", vec![0x11u8; 4096]);
    fetcher.insert("bkt", "t1-b.bin", vec![0x12u8; 4096]);
    fetcher.insert("bkt", "t1-c.bin", vec![0x13u8; 4096]);
    fetcher.insert("bkt", "t2-keep.bin", vec![0x22u8; 4096]);

    // Global cap = 32 KiB (plenty of room), per-tenant cap = 4 KiB (1 object per tenant).
    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        Some(32 * 1024),
        Some(4096),
        Arc::clone(&fetcher) as Arc<dyn ExternalFetcher>,
    )
    .unwrap();

    let reg_a = make_reg(1, 1, 1, "bkt");
    let reg_b = make_reg(2, 2, 1, "bkt");
    let pin = ExternalPin::Etag("e1".into());

    // Tenant B caches its object first (oldest globally!).
    let path_b = {
        let r = cache
            .resolve(&reg_b, 1, "t2-keep.bin", &pin, 0, 4096)
            .unwrap();
        r.cache_path
    };

    // Tenant A churns through 3 objects; each new one must evict Tenant A's own prior object,
    // NEVER touching Tenant B's cached object even though Tenant B's object is older globally.
    let path_a1 = {
        let r = cache.resolve(&reg_a, 1, "t1-a.bin", &pin, 0, 4096).unwrap();
        r.cache_path
    };
    let path_a2 = {
        let r = cache.resolve(&reg_a, 1, "t1-b.bin", &pin, 0, 4096).unwrap();
        r.cache_path
    };
    let path_a3 = {
        let r = cache.resolve(&reg_a, 1, "t1-c.bin", &pin, 0, 4096).unwrap();
        r.cache_path
    };

    assert!(
        path_b.exists(),
        "Tenant B's object must survive Tenant A's churn"
    );
    assert!(!path_a1.exists());
    assert!(!path_a2.exists());
    assert!(path_a3.exists());
    assert_eq!(cache.tenant_bytes(1), 4096);
    assert_eq!(cache.tenant_bytes(2), 4096);
    assert_eq!(cache.stats().accounted_bytes, 8192);
    assert_eq!(cache.stats().evictions, 2);

    // Tenant B's object is still a warm cache hit (zero additional upstream range fetches).
    let calls_before = fetcher.range_calls();
    let mut r_b = cache
        .resolve(&reg_b, 1, "t2-keep.bin", &pin, 0, 4096)
        .unwrap();
    assert_eq!(fetcher.range_calls(), calls_before);
    assert_eq!(read_all(&mut r_b.file), vec![0x22u8; 4096]);
}

#[test]
fn eviction_skips_locked_files_and_refuses_with_quota_exceeded_without_orphans() {
    let _no_fork = FORK_FLOCK_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let tmp = UniqueTempDir::new("locked-quota");
    let fetcher = Arc::new(MockExternalFetcher::new());
    fetcher.insert("bkt", "obj1.bin", vec![0x01u8; 4096]);
    fetcher.insert("bkt", "obj2.bin", vec![0x02u8; 4096]);
    fetcher.insert("bkt", "obj3.bin", vec![0x03u8; 4096]);

    // Global cap holds 2 objects (8192 bytes).
    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        Some(8192),
        None,
        Arc::clone(&fetcher) as Arc<dyn ExternalFetcher>,
    )
    .unwrap();

    let reg = make_reg(1, 42, 1, "bkt");
    let pin = ExternalPin::Etag("e1".into());

    // Keep both resolved descriptors alive (they hold shared flocks).
    let held1 = cache.resolve(&reg, 1, "obj1.bin", &pin, 0, 4096).unwrap();
    let held2 = cache.resolve(&reg, 1, "obj2.bin", &pin, 0, 4096).unwrap();
    let calls_before = fetcher.range_calls();

    // Resolving obj3 cannot evict either locked file -> must fail cleanly with QuotaExceeded
    // BEFORE fetching or creating any file on disk.
    let err = cache
        .resolve(&reg, 1, "obj3.bin", &pin, 0, 4096)
        .expect_err("all cached objects locked -> QuotaExceeded");
    assert!(
        matches!(err, PagerError::QuotaExceeded(_)),
        "expected QuotaExceeded, got {err:?}"
    );
    assert_eq!(
        fetcher.range_calls(),
        calls_before,
        "must fail before upstream range fetch"
    );

    let obj3_path = cache.object_cache_path(42, "bkt", "obj3.bin", &pin);
    assert!(!obj3_path.exists(), "must leave no orphan file on disk");
    assert!(held1.cache_path.exists());
    assert!(held2.cache_path.exists());
    assert_eq!(cache.stats().accounted_bytes, 8192);
    assert_eq!(cache.tenant_bytes(42), 8192);
    assert_eq!(cache.stats().quota_denials, 1);

    // Drop held1 -> obj1's shared flock is released; now obj3 must evict obj1 (NOT locked obj2)!
    let obj1_path = held1.cache_path.clone();
    drop(held1);
    let held3 = cache.resolve(&reg, 1, "obj3.bin", &pin, 0, 4096).unwrap();
    assert!(!obj1_path.exists(), "unlocked obj1 should be evicted");
    assert!(
        held2.cache_path.exists(),
        "still-locked obj2 must be skipped"
    );
    assert!(held3.cache_path.exists());
    assert_eq!(cache.stats().accounted_bytes, 8192);
    assert_eq!(cache.stats().evictions, 1);
}

#[test]
fn single_object_larger_than_budget_fails_fast_with_quota_exceeded() {
    let tmp = UniqueTempDir::new("oversized-object");
    let fetcher = Arc::new(MockExternalFetcher::new());
    fetcher.insert("bkt", "huge.bin", vec![0x77u8; 16 * 1024]);
    fetcher.insert("bkt", "small.bin", vec![0x11u8; 2048]);

    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        Some(8192),
        Some(4096),
        Arc::clone(&fetcher) as Arc<dyn ExternalFetcher>,
    )
    .unwrap();

    let reg = make_reg(1, 7, 1, "bkt");
    let pin = ExternalPin::Etag("e1".into());

    // First cache a small object to confirm it is NOT evicted when an oversized object is rejected.
    let small_path = {
        let r = cache.resolve(&reg, 1, "small.bin", &pin, 0, 2048).unwrap();
        r.cache_path
    };
    let calls_before = fetcher.range_calls();

    let err = cache
        .resolve(&reg, 1, "huge.bin", &pin, 0, 4096)
        .expect_err("oversized object must be rejected");
    assert!(matches!(err, PagerError::QuotaExceeded(_)));
    assert_eq!(fetcher.range_calls(), calls_before);
    assert!(
        small_path.exists(),
        "existing cached object must not be evicted for an impossible request"
    );
    assert!(!cache.object_cache_path(7, "bkt", "huge.bin", &pin).exists());
    assert_eq!(cache.stats().accounted_bytes, 2048);
    assert_eq!(cache.tenant_bytes(7), 2048);
}

#[test]
fn upstream_failure_leaves_exact_accounting_and_no_orphan_file() {
    let tmp = UniqueTempDir::new("upstream-fail");
    let fetcher = Arc::new(MockExternalFetcher::new());
    fetcher.insert("bkt", "flaky.bin", vec![0x55u8; 4096]);
    fetcher.set_fail_key(Some("flaky.bin"));

    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        Some(4096),
        Some(4096),
        Arc::clone(&fetcher) as Arc<dyn ExternalFetcher>,
    )
    .unwrap();

    let reg = make_reg(1, 99, 1, "bkt");
    let pin = ExternalPin::Etag("e1".into());

    let err = cache
        .resolve(&reg, 1, "flaky.bin", &pin, 0, 4096)
        .expect_err("injected upstream failure");
    assert!(matches!(err, PagerError::ExternalContentChanged(_)));
    assert_eq!(cache.stats().accounted_bytes, 0);
    assert_eq!(cache.tenant_bytes(99), 0);
    assert!(
        !cache
            .object_cache_path(99, "bkt", "flaky.bin", &pin)
            .exists()
    );

    // Subsequent resolve once upstream recovers must succeed within the exact 4096-byte budget.
    fetcher.set_fail_key(None);
    let mut ok = cache.resolve(&reg, 1, "flaky.bin", &pin, 0, 4096).unwrap();
    assert_eq!(read_all(&mut ok.file), vec![0x55u8; 4096]);
    assert_eq!(cache.stats().accounted_bytes, 4096);
    assert_eq!(cache.tenant_bytes(99), 4096);
}

#[test]
fn nonblock_open_does_not_stall_on_exclusive_flock_or_lease() {
    let tmp = UniqueTempDir::new("nonblock-lease");
    let fetcher = Arc::new(MockExternalFetcher::new());
    fetcher.insert("bkt", "leased.bin", vec![0xABu8; 4096]);
    fetcher.insert("bkt", "other.bin", vec![0xCDu8; 4096]);

    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        Some(4096),
        None,
        Arc::clone(&fetcher) as Arc<dyn ExternalFetcher>,
    )
    .unwrap();

    let reg = make_reg(1, 55, 1, "bkt");
    let pin = ExternalPin::Etag("e1".into());

    // 1. Upgrade a handed-out descriptor to LOCK_EX: another resolve must NOT block!
    let r1 = cache.resolve(&reg, 1, "leased.bin", &pin, 0, 4096).unwrap();
    r1.file
        .try_lock()
        .expect("upgrade handed-out fd to LOCK_EX");

    let start = Instant::now();
    let mut r2 = cache.resolve(&reg, 1, "leased.bin", &pin, 0, 4096).unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "resolve must never stall on LOCK_EX holder"
    );
    assert_eq!(read_all(&mut r2.file), vec![0xABu8; 4096]);
    drop(r2);
    let leased_path = r1.cache_path.clone();
    drop(r1);

    // 2. Acquire a real Linux F_SETLEASE(F_WRLCK) in a child process and verify that resolving
    //    the leased file completes promptly by detaching the leased path and allocating a fresh
    //    inode (instead of stalling for 45s lease-break-time).
    #[cfg(target_os = "linux")]
    {
        let old_ino = fs::metadata(&leased_path).unwrap().ino();
        let py_script = r#"
import fcntl, os, sys
path = sys.argv[1]
fd = os.open(path, os.O_RDWR)
try:
    fcntl.fcntl(fd, fcntl.F_SETLEASE, fcntl.F_WRLCK)
except OSError as e:
    print(f"SKIP:{e.errno}", flush=True)
    sys.exit(0)
print("LEASED", flush=True)
sys.stdin.readline()
os.close(fd)
"#;
        if let Ok(child) = spawn_python_lease_helper(py_script, &leased_path) {
            let mut guard = ChildGuard::new(child);
            let mut reader = BufReader::new(guard.child_mut().stdout.take().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);

            if line.trim() == "LEASED" {
                let t0 = Instant::now();
                let mut fresh = cache.resolve(&reg, 1, "leased.bin", &pin, 0, 4096).unwrap();
                let elapsed = t0.elapsed();
                assert!(
                    elapsed < Duration::from_secs(2),
                    "O_NONBLOCK resolve must not stall for lease-break-time (took {elapsed:?})"
                );
                assert_eq!(read_all(&mut fresh.file), vec![0xABu8; 4096]);
                let new_ino = fresh.file.metadata().unwrap().ino();
                assert_ne!(
                    new_ino, old_ino,
                    "leased path must be detached and replaced with a fresh inode"
                );
                assert!(
                    cache.stats().lease_detachments >= 1,
                    "expected lease_detachments counter to increment"
                );
                assert_eq!(cache.stats().accounted_bytes, 4096);

                if let Some(mut stdin) = guard.child_mut().stdin.take() {
                    let _ = writeln!(stdin, "done");
                }
            }
        }
    }
}

#[test]
fn pager_config_wires_external_cache_budgets() {
    let _no_fork = FORK_FLOCK_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let tmp = UniqueTempDir::new("pager-cfg-wire");
    let mut cfg = PagerConfig::new(tmp.path().join("cache"));
    cfg.max_ext_cache_bytes = Some(16 * 1024);
    cfg.max_ext_tenant_bytes = Some(8 * 1024);

    let store = Arc::new(PlainBlobStore(MemoryStore::new()));
    let daemon = PagerDaemon::new(cfg, store).unwrap();
    assert_eq!(daemon.external_cache().max_cache_bytes(), Some(16 * 1024));
    assert_eq!(daemon.external_cache().max_tenant_bytes(), Some(8 * 1024));
    assert_eq!(
        daemon.external_cache().stats().max_cache_bytes,
        Some(16 * 1024)
    );
    assert_eq!(
        daemon.external_cache().stats().max_tenant_bytes,
        Some(8 * 1024)
    );
}

/// Fetcher that synchronizes two concurrent resolvers of the same key on different units so tests
/// can deterministically order failure-first and commit-first interleavings.
struct CoordinatedFetcher {
    objects: Mutex<HashMap<(String, String), Vec<u8>>>,
    barrier: Arc<std::sync::Barrier>,
    release_unit1: Arc<(Mutex<bool>, std::sync::Condvar)>,
    fail_unit0: bool,
    hold_unit0: bool,
    release_unit0: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl ExternalFetcher for CoordinatedFetcher {
    fn head_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        _pin: &ExternalPin,
    ) -> Result<Option<u64>, BlobError> {
        let guard = self.objects.lock().unwrap();
        let bytes = guard
            .get(&(grant.bucket.clone(), key.to_owned()))
            .ok_or_else(|| BlobError::ExternalNotFound {
                bucket: grant.bucket.clone(),
                key: key.to_owned(),
            })?;
        Ok(Some(bytes.len() as u64))
    }

    fn get_range_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError> {
        if key == "shared.bin" {
            self.barrier.wait();
            if offset == 0 {
                if self.fail_unit0 {
                    return Err(BlobError::ExternalContentChanged {
                        bucket: grant.bucket.clone(),
                        key: key.to_owned(),
                        expected_pin: pin.to_string(),
                    });
                }
                if self.hold_unit0 {
                    let (lock, cv) = &*self.release_unit0;
                    let mut ready = lock.lock().unwrap();
                    while !*ready {
                        ready = cv.wait(ready).unwrap();
                    }
                }
            } else {
                let (lock, cv) = &*self.release_unit1;
                let mut ready = lock.lock().unwrap();
                while !*ready {
                    ready = cv.wait(ready).unwrap();
                }
            }
        }
        let guard = self.objects.lock().unwrap();
        let bytes = guard
            .get(&(grant.bucket.clone(), key.to_owned()))
            .ok_or_else(|| BlobError::ExternalNotFound {
                bucket: grant.bucket.clone(),
                key: key.to_owned(),
            })?;
        let start = offset as usize;
        let end = start.saturating_add(len).min(bytes.len());
        Ok(bytes[start..end].to_vec())
    }
}

#[test]
fn concurrent_resolves_same_key_one_fails_one_commits_no_budget_overflow_or_double_count() {
    // Sub-test 1: T1 fails while T2 is still fetching the same key; T2's reservation must remain
    // active so a third key cannot steal the budget and overflow the cap.
    {
        let tmp = UniqueTempDir::new("concurrent-fail-first");
        let mut objects = HashMap::new();
        let mut shared_data = vec![0xAAu8; 4096];
        shared_data.extend_from_slice(&[0xBBu8; 4096]);
        objects.insert(("bkt".to_owned(), "shared.bin".to_owned()), shared_data);
        objects.insert(
            ("bkt".to_owned(), "other.bin".to_owned()),
            vec![0xCCu8; 8192],
        );

        let release_unit1 = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let fetcher = Arc::new(CoordinatedFetcher {
            objects: Mutex::new(objects),
            barrier: Arc::new(std::sync::Barrier::new(2)),
            release_unit1: Arc::clone(&release_unit1),
            fail_unit0: true,
            hold_unit0: false,
            release_unit0: Arc::new((Mutex::new(true), std::sync::Condvar::new())),
        });

        let cache = Arc::new(
            ExternalCache::with_budgets(
                tmp.path(),
                4096,
                Some(8192),
                Some(8192),
                Arc::clone(&fetcher) as Arc<dyn ExternalFetcher>,
            )
            .unwrap(),
        );

        let reg = make_reg(1, 77, 1, "bkt");
        let pin = ExternalPin::Etag("e1".into());

        let c1 = Arc::clone(&cache);
        let r1 = reg.clone();
        let p1 = pin.clone();
        let t1 = std::thread::spawn(move || c1.resolve(&r1, 1, "shared.bin", &p1, 0, 4096));

        let c2 = Arc::clone(&cache);
        let r2 = reg.clone();
        let p2 = pin.clone();
        let t2 = std::thread::spawn(move || c2.resolve(&r2, 1, "shared.bin", &p2, 4096, 4096));

        // T1 must fail first while T2 is still paused inside get_range_pinned.
        let err1 = t1.join().unwrap().expect_err("T1 injected failure");
        assert!(matches!(err1, PagerError::ExternalContentChanged(_)));

        // T3 attempting to reserve 8192 bytes for another key must fail with QuotaExceeded
        // because T2's reservation for shared.bin is still active.
        let err3 = cache
            .resolve(&reg, 1, "other.bin", &pin, 0, 8192)
            .expect_err("T2 reservation must block T3 from overflowing cap");
        assert!(
            matches!(err3, PagerError::QuotaExceeded(_)),
            "expected QuotaExceeded, got {err3:?}"
        );

        // Unblock T2 and verify exact accounting with no overflow.
        {
            let (lock, cv) = &*release_unit1;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let mut ok2 = t2.join().unwrap().expect("T2 must succeed");
        let data2 = read_all(&mut ok2.file);
        assert_eq!(&data2[4096..8192], &[0xBBu8; 4096]);
        assert_eq!(cache.stats().accounted_bytes, 8192);
        assert_eq!(cache.tenant_bytes(77), 8192);
    }

    // Sub-test 2: T2 commits while T1 is still in flight; total charge for shared.bin must stay
    // 8192 (zero double-counting), allowing a second 8192-byte key to fit cleanly in a 16 KiB cap.
    {
        let tmp = UniqueTempDir::new("concurrent-commit-first");
        let mut objects = HashMap::new();
        let mut shared_data = vec![0xAAu8; 4096];
        shared_data.extend_from_slice(&[0xBBu8; 4096]);
        objects.insert(("bkt".to_owned(), "shared.bin".to_owned()), shared_data);
        objects.insert(
            ("bkt".to_owned(), "other.bin".to_owned()),
            vec![0xCCu8; 8192],
        );

        let release_unit0 = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let fetcher = Arc::new(CoordinatedFetcher {
            objects: Mutex::new(objects),
            barrier: Arc::new(std::sync::Barrier::new(2)),
            release_unit1: Arc::new((Mutex::new(true), std::sync::Condvar::new())),
            fail_unit0: false,
            hold_unit0: true,
            release_unit0: Arc::clone(&release_unit0),
        });

        let cache = Arc::new(
            ExternalCache::with_budgets(
                tmp.path(),
                4096,
                Some(16 * 1024),
                Some(16 * 1024),
                Arc::clone(&fetcher) as Arc<dyn ExternalFetcher>,
            )
            .unwrap(),
        );

        let reg = make_reg(2, 88, 1, "bkt");
        let pin = ExternalPin::Etag("e1".into());

        let c1 = Arc::clone(&cache);
        let r1 = reg.clone();
        let p1 = pin.clone();
        let t1 = std::thread::spawn(move || c1.resolve(&r1, 1, "shared.bin", &p1, 0, 4096));

        let c2 = Arc::clone(&cache);
        let r2 = reg.clone();
        let p2 = pin.clone();
        let t2 = std::thread::spawn(move || c2.resolve(&r2, 1, "shared.bin", &p2, 4096, 4096));

        // T2 commits shared.bin (8192 bytes) while T1 is still paused in get_range_pinned.
        let held2 = t2.join().unwrap().expect("T2 commits first");
        assert_eq!(cache.stats().accounted_bytes, 8192);

        // With zero double-counting, other.bin (8192 bytes) must fit in the 16 KiB cap with no
        // evictions and no QuotaExceeded even while held2 is locked and T1 is still active.
        let held3 = cache
            .resolve(&reg, 1, "other.bin", &pin, 0, 8192)
            .expect("other.bin must fit without double-counting shared.bin");
        assert_eq!(cache.stats().evictions, 0);

        {
            let (lock, cv) = &*release_unit0;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let mut ok1 = t1.join().unwrap().expect("T1 completes");
        let data1 = read_all(&mut ok1.file);
        assert_eq!(&data1[0..4096], &[0xAAu8; 4096]);
        assert_eq!(&data1[4096..8192], &[0xBBu8; 4096]);

        drop(held2);
        drop(held3);
        assert_eq!(cache.stats().accounted_bytes, 16 * 1024);
        assert_eq!(cache.tenant_bytes(88), 16 * 1024);
    }
}

#[test]
fn fetch_unit_vs_lease_detachment_never_serves_sparse_zeroes() {
    let tmp = UniqueTempDir::new("fetch-vs-lease");
    let fetcher = Arc::new(MockExternalFetcher::new());
    let mut payload = vec![0x11u8; 4096];
    payload.extend_from_slice(&[0x22u8; 4096]);
    fetcher.insert("bkt", "multi.bin", payload.clone());

    let cache = Arc::new(
        ExternalCache::with_budgets(
            tmp.path(),
            4096,
            Some(8192),
            Some(8192),
            Arc::clone(&fetcher) as Arc<dyn ExternalFetcher>,
        )
        .unwrap(),
    );

    let reg = make_reg(1, 66, 1, "bkt");
    let pin = ExternalPin::Etag("e1".into());

    // Populate unit 0 so inode I1 exists with present_units = {0}.
    let path = {
        let r = cache.resolve(&reg, 1, "multi.bin", &pin, 0, 4096).unwrap();
        r.cache_path
    };

    // On Linux with F_SETLEASE support, lease I1 and resolve [0..8192] (multi-unit) so unit 0
    // hits I1, unit 1 hits WouldBlock mid-loop, detaches I1, creates I2, and re-resolves both
    // units cleanly with exact accounting (never leaving accounted_bytes == 0 or sparse zeroes).
    #[cfg(target_os = "linux")]
    {
        let old_ino = fs::metadata(&path).unwrap().ino();
        let py_script = r#"
import fcntl, os, sys
path = sys.argv[1]
fd = os.open(path, os.O_RDWR)
try:
    fcntl.fcntl(fd, fcntl.F_SETLEASE, fcntl.F_WRLCK)
except OSError as e:
    print(f"SKIP:{e.errno}", flush=True)
    sys.exit(0)
print("LEASED", flush=True)
sys.stdin.readline()
os.close(fd)
"#;
        if let Ok(child) = spawn_python_lease_helper(py_script, &path) {
            let mut guard = ChildGuard::new(child);
            let mut reader = BufReader::new(guard.child_mut().stdout.take().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);

            if line.trim() == "LEASED" {
                let mut resolved = cache.resolve(&reg, 1, "multi.bin", &pin, 0, 8192).unwrap();
                let new_ino = resolved.file.metadata().unwrap().ino();
                assert_ne!(new_ino, old_ino, "I1 must be detached and replaced by I2");
                assert_eq!(
                    read_all(&mut resolved.file),
                    payload,
                    "I2 must contain both units, never sparse zeroes"
                );
                assert_eq!(cache.stats().accounted_bytes, 8192);
                assert_eq!(cache.tenant_bytes(66), 8192);

                if let Some(mut stdin) = guard.child_mut().stdin.take() {
                    let _ = writeln!(stdin, "done");
                }
            }
        }
    }

    // Even when F_SETLEASE is unavailable, verify concurrent resolves across both units always
    // return complete non-zero data and exact accounting.
    let mut final_res = cache.resolve(&reg, 1, "multi.bin", &pin, 0, 8192).unwrap();
    assert_eq!(read_all(&mut final_res.file), payload);
    assert_eq!(cache.stats().accounted_bytes, 8192);
    assert_eq!(cache.tenant_bytes(66), 8192);
}

/// Fetcher that reports an impossibly large object size (`i64::MAX`) so `File::set_len` fails
/// with `EFBIG` / `EINVAL` after creating the brand-new cache file on disk.
struct ImpossibleSizeFetcher;

impl ExternalFetcher for ImpossibleSizeFetcher {
    fn head_pinned(
        &self,
        _grant: &BucketMountGrant,
        _key: &str,
        _pin: &ExternalPin,
    ) -> Result<Option<u64>, BlobError> {
        Ok(Some(i64::MAX as u64))
    }

    fn get_range_pinned(
        &self,
        _grant: &BucketMountGrant,
        _key: &str,
        _pin: &ExternalPin,
        _offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError> {
        Ok(vec![0x5Au8; len])
    }
}

#[test]
fn set_len_failure_leaves_zero_orphan_files_on_disk() {
    let tmp = UniqueTempDir::new("set-len-orphan");
    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        None,
        None,
        Arc::new(ImpossibleSizeFetcher),
    )
    .unwrap();

    let reg = make_reg(1, 123, 1, "bkt");
    let pin = ExternalPin::Etag("e1".into());
    let cache_path = cache.object_cache_path(123, "bkt", "huge-fail.bin", &pin);

    // 1. Trigger set_len failure inside `fetch_unit` on a brand-new file.
    let err = cache
        .resolve(&reg, 1, "huge-fail.bin", &pin, 0, 4096)
        .expect_err("set_len(i64::MAX) must fail");
    assert!(
        matches!(err, PagerError::Io(_)),
        "expected Io error from set_len, got {err:?}"
    );
    assert!(
        !cache_path.exists(),
        "failed set_len must unlink newly created file and leave zero orphans"
    );
    assert_eq!(cache.stats().cached_objects, 0);
    assert_eq!(cache.stats().accounted_bytes, 0);
    assert_eq!(cache.tenant_bytes(123), 0);

    // 2. Also trigger set_len failure on the empty-range (`len == 0 && offset == total_len`) path.
    let err2 = cache
        .resolve(&reg, 1, "huge-fail.bin", &pin, i64::MAX as u64, 0)
        .expect_err("set_len(i64::MAX) on empty-range path must fail");
    assert!(matches!(err2, PagerError::Io(_)));
    assert!(
        !cache_path.exists(),
        "empty-range set_len failure must leave zero orphans"
    );
    assert_eq!(cache.stats().cached_objects, 0);
    assert_eq!(cache.stats().accounted_bytes, 0);

    let tenant_dir = tmp.path().join("ext").join("123");
    let entries: Vec<_> = fs::read_dir(&tenant_dir)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        entries.is_empty(),
        "expected zero orphan files in tenant cache dir, found {entries:?}"
    );
}
