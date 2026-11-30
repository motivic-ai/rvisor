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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
        if let Ok(child) = Command::new("python3")
            .args(["-c", py_script])
            .arg(&leased_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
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
