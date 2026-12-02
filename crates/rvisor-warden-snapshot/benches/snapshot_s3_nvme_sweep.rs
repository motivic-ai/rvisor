#![forbid(unsafe_code)]

//! Reproducible S3 + NVMe parameter sweep benchmark for Open Decision #4 (M3 Decision 3 / M4).
//!
//! Run with:
//! `cargo bench -p rvisor-warden-snapshot --bench snapshot_s3_nvme_sweep`
//!
//! Environment variables:
//! - `RVISOR_BENCH_NVME_DIR`: optional directory for `LocalDirStore` (defaults to a fresh
//!   unique subdirectory under `std::env::temp_dir()`, cleaned up on drop).
//! - `RVISOR_BENCH_WORKING_SET_MIB`: working-set size in MiB (default `64`, minimum `4`).
//! - `RVISOR_S3_BUCKET`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`
//!   (+ optional `AWS_SESSION_TOKEN`):
//!   - If `RVISOR_S3_BUCKET` is unset, `AWS S3` is reported as `empty, not run: RVISOR_S3_BUCKET unset`
//!     and `LocalDirStore` + `MockS3` run cleanly.
//!   - If `RVISOR_S3_BUCKET` is set, all three of `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
//!     and `AWS_REGION` are required; missing variables fail fast with a clear message.
//!   - All AWS S3 objects are uploaded under a random prefix `rvisor-bench/<16-hex>/`, tracked,
//!     and deleted in an RAII `Drop` guard. Bucket names, endpoints, keys, tokens, and AWS
//!     request IDs are never printed.
//!
//! Sweeps (all three enabled backends in the same invocation):
//! 1. **Suite 1 — `blob_cap` sweep (`2 MiB`, `4 MiB`, `8 MiB`, `16 MiB`):**
//!    Full snapshot of `W MiB` (75% unique patterned + 12.5% zero-folded + 12.5% repeated 2 MiB
//!    blocks) followed by a `5%` dirty Delta snapshot.
//! 2. **Suite 2 — `fetch_unit` sweep (`64 KiB` through the default `8 MiB` blob cap):**
//!    Cold ascending and descending (up to `16 MiB`) and random (`256`-page) 4 KiB page faults via
//!    `SnapshotExtentBacking` (`page_in`) against the `8 MiB` `blob_cap` Full snapshot.
//! 3. **Suite 3 — `BlobProfile` `max_gap_bytes` coalescing sweep (`0`, `64 KiB`, `256 KiB`):**
//!    Strided working sets (up to 256 4 KiB pages spaced at `16 KiB`, `32 KiB`, and `128 KiB` gaps)
//!    preloaded via `WarmPageCache::preload_from_profile_with_gap`.
//!
//! The S3 columns also report wire-level request counts (`S3RequestCounter`): requests per
//! Full and Delta commit (Suite 1d) and `GetObject` count per preload (Suite 3), so the cost
//! of a real-S3 round trip can be multiplied out before rented hardware is available.
//! Each invocation runs every cell once; spread comes from repeated invocations.

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, LocalDirStore, MockS3Server,
    PlainHttpTransport, RustlsHttpTransport, S3Api, S3Config, S3RequestCounter, S3RequestCounts,
    S3Store, hex_encode,
};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, MapSource, Platform, PlatformCaps,
    PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{QuiescenceDomain, TableSet};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    BlobProfile, CaptureInput, CaptureOptions, ExtentTreeReader, LogicalPageRange, RestoreInput,
    RestoreOptions, SchemaRegistry, SnapshotEngine, SnapshotError, SnapshotLineage, WarmPageCache,
    address_space_object_id,
};

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;
const MIB: usize = 1024 * 1024;
const KIB: usize = 1024;
const DEFAULT_WORKING_SET_MIB: usize = 64;
const GUEST_VA: u64 = 0x1000_0000;
const GUEST_BASE_PAGE: u64 = GUEST_VA / PAGE_SIZE_U64;

const BLOB_CAPS_MIB: [usize; 4] = [2, 4, 8, 16];
const FETCH_UNITS_PAGES: [u32; 6] = [16, 64, 128, 256, 1024, 2048];
const STRIDE_GAPS_KIB: [usize; 3] = [16, 32, 128];
const MAX_GAP_THRESHOLDS_BYTES: [u32; 3] = [0, 64 * 1024, 256 * 1024];

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(60);

// ===========================================================================
// Safe (#![forbid(unsafe_code)]) BenchHost + BenchPlatform
// ===========================================================================

#[repr(C, align(4096))]
struct AtomicPage([AtomicU8; PAGE_SIZE]);

impl AtomicPage {
    fn new_zeroed() -> Self {
        Self([const { AtomicU8::new(0) }; PAGE_SIZE])
    }

    fn snapshot_bytes(&self) -> [u8; PAGE_SIZE] {
        let mut out = [0u8; PAGE_SIZE];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.0[i].load(Ordering::Relaxed);
        }
        out
    }
}

struct RegionEntry {
    pages: Arc<Vec<AtomicPage>>,
    baseline: Vec<[u8; PAGE_SIZE]>,
}

struct BenchHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, RegionEntry>>,
    start: Instant,
    rng: AtomicU64,
}

impl BenchHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
            rng: AtomicU64::new(0xfeed_face_cafe_babe),
        }
    }
}

impl Host for BenchHost {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let count = len.div_ceil(PAGE_SIZE);
        let mut pages = Vec::with_capacity(count);
        for _ in 0..count {
            pages.push(AtomicPage::new_zeroed());
        }
        let arc = Arc::new(pages);
        let base = arc.as_ptr().expose_provenance();
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(
            id,
            RegionEntry {
                pages: arc,
                baseline: vec![[0u8; PAGE_SIZE]; count],
            },
        );
        Ok(HostRegion {
            id,
            base,
            len: count * PAGE_SIZE,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions.lock().unwrap().remove(&region);
        Ok(())
    }

    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        bitmap_out.fill(0);
        let mut guard = self.regions.lock().unwrap();
        let entry = guard.get_mut(&region).ok_or(HostError::NotFound)?;
        let mut dirty = 0usize;
        for i in 0..page_count {
            let p = page_offset + i;
            if p >= entry.pages.len() {
                break;
            }
            let cur = entry.pages[p].snapshot_bytes();
            if cur != entry.baseline[p] {
                bitmap_out[i / 64] |= 1u64 << (i % 64);
                entry.baseline[p] = cur;
                dirty += 1;
            }
        }
        Ok(dirty)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        let mut x = self.rng.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        for chunk in buf.chunks_mut(8) {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            chunk.copy_from_slice(&x.to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_760_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _: &[u8]) {}
}

struct BenchPlatform {
    caps: PlatformCaps,
    layout: AddressSpaceLayout,
    next_space: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, RwLock<BTreeMap<u64, Prot>>>>,
}

impl BenchPlatform {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            caps: PlatformCaps {
                arch: ArchKind::Arm64,
                cpu_feature_masking: false,
                native_dirty_tracking: false,
                precise_fault_access: true,
                device_mapping: false,
                vcpu_thread_movable: true,
                fp_state: Arm64::DEFAULT_FP_LAYOUT,
            },
            layout: ARM64_LAYOUT,
            next_space: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
        })
    }
}

impl Platform for BenchPlatform {
    fn caps(&self) -> PlatformCaps {
        self.caps
    }
    fn layout(&self) -> AddressSpaceLayout {
        self.layout
    }
    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let id = SpaceId(self.next_space.fetch_add(1, Ordering::Relaxed));
        self.spaces
            .write()
            .unwrap()
            .insert(id, RwLock::new(BTreeMap::new()));
        Ok(id)
    }
    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        self.spaces.write().unwrap().remove(&space);
        Ok(())
    }
    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Ok(cfg.id)
    }
    fn destroy_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        _: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let spaces = self.spaces.read().unwrap();
        let s = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = s.write().unwrap();
        for i in 0..(at.len / self.layout.page_size) {
            pages.insert(at.start + i * self.layout.page_size, prot);
        }
        Ok(())
    }
    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let spaces = self.spaces.read().unwrap();
        let s = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = s.write().unwrap();
        for i in 0..(at.len / self.layout.page_size) {
            if let Some(p) = pages.get_mut(&(at.start + i * self.layout.page_size)) {
                *p = prot;
            }
        }
        Ok(())
    }
    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let spaces = self.spaces.read().unwrap();
        let s = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = s.write().unwrap();
        for i in 0..(at.len / self.layout.page_size) {
            pages.remove(&(at.start + i * self.layout.page_size));
        }
        Ok(())
    }
    fn run(&self, _: VcpuId, _: SpaceId, _: &mut Regs) -> Result<Exit, PlatformError> {
        Ok(Exit::Syscall)
    }
    fn get_fp_state(&self, _: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        out.fill(0);
        Ok(())
    }
    fn set_fp_state(&self, _: VcpuId, _: &[u8]) -> Result<(), PlatformError> {
        Ok(())
    }
    fn kick(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }
    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

// ===========================================================================
// Isolation, Redaction & RAII Cleanup Guards
// ===========================================================================

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new_under(parent: &Path, label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("rvisor-s3-nvme-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn random_run_prefix() -> String {
    let mut bytes = [0u8; 8];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .expect("read /dev/urandom");
    format!("rvisor-bench/{}", hex_encode(&bytes))
}

/// Scrub all account, bucket, endpoint, key, token, and AWS request/host IDs from errors.
fn scrub_blob_error(e: &BlobError) -> String {
    match e {
        BlobError::HttpStatus { status, message } => {
            let code: String = message
                .rsplit('(')
                .next()
                .unwrap_or("")
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .take(64)
                .collect();
            format!("HTTP {status} {code}")
        }
        BlobError::Io(io) => format!("I/O error ({:?})", io.kind()),
        BlobError::NotFound(_) => "NotFound".into(),
        BlobError::VersionMismatch { .. } => "VersionMismatch".into(),
        BlobError::InvalidConfig(_) => "InvalidConfig (details withheld)".into(),
        _ => "BlobError (details withheld)".into(),
    }
}

/// Blob errors are scrubbed; variants that can only carry local kernel state keep their
/// detail; every other variant (which may embed text derived from a remote response) is
/// reduced to its variant name.
fn scrub_snapshot_error(e: &SnapshotError) -> String {
    match e {
        SnapshotError::Blob(b) => scrub_blob_error(b),
        SnapshotError::Host(_)
        | SnapshotError::Frame(_)
        | SnapshotError::Mm(_)
        | SnapshotError::InvalidParts(_)
        | SnapshotError::IncompatibleBuild { .. } => format!("SnapshotError::{e:?}"),
        other => {
            let dbg = format!("{other:?}");
            let name = dbg.split(['(', '{', ' ']).next().unwrap_or("Unknown");
            format!("SnapshotError::{name} (details withheld)")
        }
    }
}

/// Wrapper around any `BlobStore` that tracks unique stored blobs/bytes and uploaded keys
/// (used for accurate dedupe accounting and explicit AWS cleanup tracking).
struct TrackedStore {
    inner: Arc<dyn BlobStore>,
    unique_blobs: Mutex<HashMap<BlobId, usize>>,
    uploaded_keys: Option<Arc<Mutex<Vec<String>>>>,
    key_prefix: String,
}

impl TrackedStore {
    fn new(inner: Arc<dyn BlobStore>) -> Self {
        Self {
            inner,
            unique_blobs: Mutex::new(HashMap::new()),
            uploaded_keys: None,
            key_prefix: String::new(),
        }
    }

    fn with_key_tracker(
        inner: Arc<dyn BlobStore>,
        uploaded_keys: Arc<Mutex<Vec<String>>>,
        sub_prefix: String,
    ) -> Self {
        Self {
            inner,
            unique_blobs: Mutex::new(HashMap::new()),
            uploaded_keys: Some(uploaded_keys),
            key_prefix: sub_prefix,
        }
    }

    fn unique_stats(&self) -> (usize, u64) {
        let guard = self.unique_blobs.lock().unwrap();
        let count = guard.len();
        let bytes: u64 = guard.values().map(|&n| n as u64).sum();
        (count, bytes)
    }
}

impl BlobStore for TrackedStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let meta = self.inner.put(id, data)?;
        self.unique_blobs.lock().unwrap().insert(*id, data.len());
        if let Some(ref tracker) = self.uploaded_keys
            && let Ok(rel) = rvisor_blob::format_key(id)
        {
            let key = if self.key_prefix.is_empty() {
                rel
            } else {
                format!("{}{rel}", self.key_prefix)
            };
            tracker.lock().unwrap().push(key);
        }
        Ok(meta)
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
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

/// RAII cleanup guard for real AWS S3: deletes all tracked uploaded keys and runs a
/// retrying `purge_prefix("")` sweep under `rvisor-bench/<16-hex>/` on Drop.
struct AwsCleanupGuard {
    root_store: Arc<S3Store>,
    uploaded_keys: Arc<Mutex<Vec<String>>>,
    prefix: String,
}

impl Drop for AwsCleanupGuard {
    fn drop(&mut self) {
        let mut keys = self.uploaded_keys.lock().unwrap().clone();
        keys.sort();
        keys.dedup();
        if !keys.is_empty() {
            let batch: Vec<(String, Option<String>)> =
                keys.into_iter().map(|k| (k, None)).collect();
            if let Err(e) = self.root_store.delete_objects(&batch) {
                eprintln!(
                    "AWS S3 cleanup: batch delete of {} tracked keys failed ({}); falling back to prefix purge",
                    batch.len(),
                    scrub_blob_error(&e)
                );
            }
        }
        let mut last_err = String::new();
        for attempt in 0..4u64 {
            if attempt > 0 {
                thread::sleep(Duration::from_secs(3 * attempt));
            }
            match self.root_store.purge_prefix("") {
                Ok(n) => {
                    println!(
                        "AWS S3 cleanup: purged {} remaining objects under {}/",
                        n, self.prefix
                    );
                    return;
                }
                Err(e) => last_err = scrub_blob_error(&e),
            }
        }
        eprintln!(
            "AWS S3 cleanup warning: purge under {}/ failed: {}",
            self.prefix, last_err
        );
    }
}

// ===========================================================================
// Backend Factory (LocalDirStore | MockS3 | AWS S3)
// ===========================================================================

struct AwsEnvConfig {
    region: String,
    bucket: String,
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
}

enum AwsAvailability {
    Disabled(&'static str),
    Enabled(AwsEnvConfig),
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn parse_aws_env() -> Result<AwsAvailability, String> {
    let Some(bucket) = non_empty_env("RVISOR_S3_BUCKET") else {
        return Ok(AwsAvailability::Disabled("RVISOR_S3_BUCKET unset"));
    };
    let required = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_REGION"];
    let missing: Vec<&str> = required
        .into_iter()
        .filter(|k| non_empty_env(k).is_none())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "RVISOR_S3_BUCKET is set, but required AWS environment variable(s) are missing: {}",
            missing.join(", ")
        ));
    }
    Ok(AwsAvailability::Enabled(AwsEnvConfig {
        region: non_empty_env("AWS_REGION").unwrap(),
        bucket,
        access_key_id: non_empty_env("AWS_ACCESS_KEY_ID").unwrap(),
        secret_access_key: non_empty_env("AWS_SECRET_ACCESS_KEY").unwrap(),
        session_token: non_empty_env("AWS_SESSION_TOKEN"),
    }))
}

fn parse_working_set_mib() -> usize {
    match non_empty_env("RVISOR_BENCH_WORKING_SET_MIB") {
        None => DEFAULT_WORKING_SET_MIB,
        Some(raw) => {
            let n: usize = raw
                .replace('_', "")
                .parse()
                .unwrap_or_else(|_| panic!("RVISOR_BENCH_WORKING_SET_MIB must be an integer"));
            assert!(
                n >= 4,
                "RVISOR_BENCH_WORKING_SET_MIB must be >= 4 (got {n})"
            );
            n
        }
    }
}

enum BackendKind {
    LocalDir {
        _root_guard: TempDirGuard,
        root_dir: PathBuf,
    },
    MockS3 {
        server: MockS3Server,
        transport: Arc<PlainHttpTransport>,
        counter: Arc<S3RequestCounter>,
        run_prefix: String,
    },
    AwsS3 {
        cfg: AwsEnvConfig,
        transport: Arc<RustlsHttpTransport>,
        counter: Arc<S3RequestCounter>,
        run_prefix: String,
        uploaded_keys: Arc<Mutex<Vec<String>>>,
        _cleanup_guard: AwsCleanupGuard,
    },
}

impl BackendKind {
    /// Wire-level S3 request counts so far (`None` for `LocalDirStore`).
    fn s3_counts(&self) -> Option<S3RequestCounts> {
        match self {
            BackendKind::LocalDir { .. } => None,
            BackendKind::MockS3 { counter, .. } | BackendKind::AwsS3 { counter, .. } => {
                Some(counter.snapshot())
            }
        }
    }

    fn open_cap_store(&self, cap_mib: usize) -> Result<Arc<TrackedStore>, String> {
        let sub = format!("cap-{cap_mib}m/");
        match self {
            BackendKind::LocalDir { root_dir, .. } => {
                let dir = root_dir.join(format!("cap-{cap_mib}m"));
                fs::create_dir_all(&dir).map_err(|e| format!("create cap dir: {:?}", e.kind()))?;
                let store = LocalDirStore::open(&dir).map_err(|e| scrub_blob_error(&e))?;
                Ok(Arc::new(TrackedStore::new(Arc::new(store))))
            }
            BackendKind::MockS3 {
                server,
                transport,
                counter,
                run_prefix,
            } => {
                let mut cfg = S3Config::new(
                    server.endpoint(),
                    "us-east-1",
                    "bench-bucket",
                    "bench-ak",
                    "bench-sk",
                );
                cfg.versioned = false;
                cfg.prefix = Some(format!("{run_prefix}/{sub}"));
                let s3 = S3Store::with_transport(cfg, Arc::clone(transport) as _)
                    .map_err(|e| scrub_blob_error(&e))?
                    .with_request_counter(Arc::clone(counter));
                Ok(Arc::new(TrackedStore::new(Arc::new(s3))))
            }
            BackendKind::AwsS3 {
                cfg,
                transport,
                counter,
                run_prefix,
                uploaded_keys,
                ..
            } => {
                let mut s3_cfg = S3Config::aws(
                    cfg.region.clone(),
                    cfg.bucket.clone(),
                    cfg.access_key_id.clone(),
                    cfg.secret_access_key.clone(),
                );
                s3_cfg.session_token = cfg.session_token.clone();
                s3_cfg.versioned = false;
                s3_cfg.connect_timeout = CONNECT_TIMEOUT;
                s3_cfg.io_timeout = IO_TIMEOUT;
                s3_cfg.prefix = Some(format!("{run_prefix}/{sub}"));
                let s3 = S3Store::with_transport(s3_cfg, Arc::clone(transport) as _)
                    .map_err(|e| scrub_blob_error(&e))?
                    .with_request_counter(Arc::clone(counter));
                Ok(Arc::new(TrackedStore::with_key_tracker(
                    Arc::new(s3),
                    Arc::clone(uploaded_keys),
                    sub,
                )))
            }
        }
    }
}

// ===========================================================================
// Workload Generation & Metrics Structs
// ===========================================================================

fn fill_page(seed_a: u64, page: u64, dst: &mut [u8; PAGE_SIZE]) {
    let mut x = seed_a
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(page.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        ^ 0x55aa_55aa_aa55_aa55;
    for chunk in dst.as_chunks_mut::<8>().0 {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        *chunk = x.to_le_bytes();
    }
}

fn rw_prot() -> Prot {
    Prot::READ.union(Prot::WRITE)
}

fn percentile_us(sorted_us: &[f64], pct: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_us.len() as f64 - 1.0) * pct).round() as usize;
    sorted_us[idx.min(sorted_us.len() - 1)]
}

#[derive(Clone, Debug)]
struct Suite1Row {
    blob_cap_mib: usize,
    logical_bytes: u64,
    stored_bytes: u64,
    dedupe_ratio: f64,
    data_blobs: u64,
    unique_blobs: usize,
    full_ms: f64,
    upload_mib_s: f64,
    dirty_bytes: u64,
    delta_ms: f64,
    delta_write_amp: f64,
    full_reqs: Option<S3RequestCounts>,
    delta_reqs: Option<S3RequestCounts>,
}

#[derive(Clone, Debug)]
struct Suite2Row {
    fetch_unit_pages: u32,
    /// `RestoreOptions::blob_aligned_fetch`.
    aligned: bool,
    seq_ms: f64,
    seq_blob_reads: u64,
    seq_read_amp: f64,
    desc_ms: f64,
    desc_blob_reads: u64,
    desc_read_amp: f64,
    rand_p50_us: f64,
    rand_p95_us: f64,
    rand_total_ms: f64,
    rand_blob_reads: u64,
    rand_read_amp: f64,
}

#[derive(Clone, Debug)]
struct Suite3Row {
    stride_gap_kib: usize,
    max_gap_bytes: u32,
    range_gets: u64,
    bytes_fetched: u64,
    preload_ms: f64,
    s3_gets: Option<u64>,
}

struct BackendResults {
    suite1: Vec<Suite1Row>,
    suite2: Vec<Suite2Row>,
    suite3: Vec<Suite3Row>,
}

/// Populate a `W MiB` address space:
/// - `[0 .. 75%)`: unique patterned pages (also targeted by Suite 2 & Suite 3)
/// - `[75% .. 87.5%)`: repeated 2 MiB patterned block (tests content-addressed dedupe)
/// - `[87.5% .. 100%)`: all-zero pages (tests zero-page folding)
fn populate_guest_space(
    mm: &MmManager<BenchPlatform>,
    as_h: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::AddressSpace>,
    total_pages: usize,
) -> usize {
    let unique_pages = (total_pages * 3) / 4;
    let repeat_pages = total_pages / 8;
    let block_2m_pages = (2 * MIB) / PAGE_SIZE;

    let mut buf = [0u8; PAGE_SIZE];
    for p in 0..unique_pages {
        fill_page(1, p as u64, &mut buf);
        mm.copy_out(as_h, GUEST_VA + (p as u64) * PAGE_SIZE_U64, &buf)
            .unwrap();
    }
    for i in 0..repeat_pages {
        let p = unique_pages + i;
        let template_page = (i % block_2m_pages) as u64;
        fill_page(777, template_page, &mut buf);
        mm.copy_out(as_h, GUEST_VA + (p as u64) * PAGE_SIZE_U64, &buf)
            .unwrap();
    }
    buf.fill(0);
    for p in (unique_pages + repeat_pages)..total_pages {
        mm.copy_out(as_h, GUEST_VA + (p as u64) * PAGE_SIZE_U64, &buf)
            .unwrap();
    }
    unique_pages
}

fn run_backend_suites(
    backend: &BackendKind,
    working_set_mib: usize,
) -> Result<BackendResults, String> {
    let total_pages = (working_set_mib * MIB) / PAGE_SIZE;
    let logical_bytes = (working_set_mib * MIB) as u64;
    let dirty_pages = (total_pages / 20).max(1); // 5% dirty
    let dirty_bytes = (dirty_pages * PAGE_SIZE) as u64;

    let mut suite1 = Vec::with_capacity(BLOB_CAPS_MIB.len());
    let mut default_cap_store: Option<Arc<dyn BlobStore>> = None;
    let mut default_cap_manifest: Option<BlobId> = None;
    let mut unique_pages_count = 0usize;

    // -----------------------------------------------------------------------
    // Suite 1: blob_cap sweep (2 MiB, 4 MiB, 8 MiB, 16 MiB)
    // -----------------------------------------------------------------------
    for &cap_mib in &BLOB_CAPS_MIB {
        let tracked = backend.open_cap_store(cap_mib)?;
        let store: Arc<dyn BlobStore> = Arc::clone(&tracked) as _;

        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
        let stw = StopTheWorldCoordinator::new();
        let mm = MmManager::new(
            &ts,
            Arc::new(ExtentPool::new()),
            BenchPlatform::new(),
            MmConfig::default(),
        )
        .unwrap();
        let reg = q.register();

        let as_h = mm.create_address_space(&reg).unwrap();
        mm.mmap_anonymous(
            &reg,
            as_h,
            GUEST_VA,
            logical_bytes,
            rw_prot(),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
        unique_pages_count = populate_guest_space(&mm, as_h, total_pages);

        let input = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q,
            clock_rebase: None,
            mm: Some(&mm),
            address_spaces: &[(1, as_h)],
            file_contents: &[],
            tables: &[],
            secrets_provider: None,
        };
        let mut lineage = SnapshotLineage::new();

        let mut full_opts = CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64);
        full_opts.blob_cap = cap_mib * MIB;

        let c0 = backend.s3_counts();
        let t0 = Instant::now();
        let full =
            SnapshotEngine::capture_snapshot(&input, &store, full_opts, &mut lineage, |_| {})
                .map_err(|e| scrub_snapshot_error(&e))?;
        let full_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let full_reqs = backend
            .s3_counts()
            .zip(c0)
            .map(|(now, before)| now.since(&before));

        let (unique_blobs, stored_bytes) = tracked.unique_stats();
        let dedupe_ratio = if stored_bytes > 0 {
            (logical_bytes as f64) / (stored_bytes as f64)
        } else {
            0.0
        };
        let upload_mib_s = if full_ms > 0.0 {
            ((stored_bytes as f64) / (MIB as f64)) / (full_ms / 1_000.0)
        } else {
            0.0
        };

        // Mutate 5% of pages (contiguous in unique region) and capture Delta snapshot.
        let mut buf = [0u8; PAGE_SIZE];
        for p in 0..dirty_pages {
            fill_page(99, p as u64, &mut buf);
            mm.copy_out(as_h, GUEST_VA + (p as u64) * PAGE_SIZE_U64, &buf)
                .unwrap();
        }

        let mut delta_opts = CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64);
        delta_opts.blob_cap = cap_mib * MIB;

        let c1 = backend.s3_counts();
        let t1 = Instant::now();
        let delta =
            SnapshotEngine::capture_snapshot(&input, &store, delta_opts, &mut lineage, |_| {})
                .map_err(|e| scrub_snapshot_error(&e))?;
        let delta_ms = t1.elapsed().as_secs_f64() * 1_000.0;
        let delta_reqs = backend
            .s3_counts()
            .zip(c1)
            .map(|(now, before)| now.since(&before));

        let delta_written = delta.stats.data_bytes_written + delta.stats.index_bytes_written;
        let delta_write_amp = (delta_written as f64) / (dirty_bytes as f64);

        mm.destroy_address_space(&reg, as_h).unwrap();

        suite1.push(Suite1Row {
            blob_cap_mib: cap_mib,
            logical_bytes,
            stored_bytes,
            dedupe_ratio,
            data_blobs: full.stats.memory_data_blobs_written,
            unique_blobs,
            full_ms,
            upload_mib_s,
            dirty_bytes,
            delta_ms,
            delta_write_amp,
            full_reqs,
            delta_reqs,
        });

        if cap_mib == 8 {
            default_cap_store = Some(store);
            default_cap_manifest = Some(full.manifest_id);
        }
    }

    let store = default_cap_store.expect("8 MiB blob_cap snapshot must be captured");
    let manifest_id = default_cap_manifest.expect("8 MiB manifest_id must be present");

    // -----------------------------------------------------------------------
    // Suite 2: fetch_unit sweep up to one full-sized blob
    // -----------------------------------------------------------------------
    let seq_pages = ((16 * MIB) / PAGE_SIZE).min(unique_pages_count);
    let seq_bytes = (seq_pages * PAGE_SIZE) as f64;
    let rand_count = 256usize.min(unique_pages_count);
    let rand_pages: Vec<u64> = {
        let mut x = 0x1234_5678_9abc_def0u64;
        let mut out = Vec::with_capacity(rand_count);
        for _ in 0..rand_count {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            out.push((x >> 16) % (unique_pages_count as u64));
        }
        out
    };

    let rand_touched_bytes = rand_pages.iter().collect::<HashSet<_>>().len() * PAGE_SIZE;
    let mut suite2 = Vec::with_capacity(FETCH_UNITS_PAGES.len());
    let mut page_out = [0u8; PAGE_SIZE];

    let unit_cases = [false, true]
        .into_iter()
        .flat_map(|aligned| FETCH_UNITS_PAGES.iter().map(move |&unit| (aligned, unit)));
    for (aligned, fetch_unit_pages) in unit_cases {
        // Sequential fault pass, ascending then descending
        let mut seq_passes = [(0.0, 0, 0); 2];
        for (descending, pass) in [false, true].into_iter().zip(&mut seq_passes) {
            *pass = {
                let q = QuiescenceDomain::new();
                let ts = TableSet::new(Arc::clone(&q));
                let mm = MmManager::new(
                    &ts,
                    Arc::new(ExtentPool::new()),
                    BenchPlatform::new(),
                    MmConfig::default(),
                )
                .unwrap();
                let reg = q.register();
                let sr = SchemaRegistry::new();
                let clk = ClockRebase::new();

                let mut r_opts = RestoreOptions::resume(1);
                r_opts.fetch_unit_pages = fetch_unit_pages;
                r_opts.blob_aligned_fetch = aligned;
                let rest = {
                    let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget;
                        0] = [];
                    let mut r_in = RestoreInput {
                        schema_registry: &sr,
                        clock_rebase: &clk,
                        tasks: None,
                        mm: Some(&mm),
                        thread: Some(&reg),
                        deferred: None,
                        tables: &mut empty_tables,
                        resource_rebuilders: &[],
                        identity_hook: None,
                        clone_hooks: &[],
                    };
                    SnapshotEngine::restore_snapshot(&store, &manifest_id, r_opts, &mut r_in)
                        .map_err(|e| scrub_snapshot_error(&e))?
                };
                let ras = rest.restored_spaces[0].1;

                let t0 = Instant::now();
                for i in 0..seq_pages {
                    let p = if descending { seq_pages - 1 - i } else { i };
                    mm.copy_in(ras, GUEST_VA + (p as u64) * PAGE_SIZE_U64, &mut page_out)
                        .map_err(|e| format!("seq copy_in failed: {e:?}"))?;
                }
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;

                let reads: u64 = rest.backings.iter().map(|b| b.stats().blob_reads).sum();
                let bytes: u64 = rest.backings.iter().map(|b| b.stats().bytes_read).sum();

                let _ = mm.destroy_address_space(&reg, ras);
                for fc in rest.lazy_backing_files {
                    let _ = mm.destroy_file_content(&reg, fc);
                }
                (elapsed_ms, reads, bytes)
            };
        }
        let [
            (seq_ms, seq_blob_reads, seq_bytes_read),
            (desc_ms, desc_blob_reads, desc_bytes_read),
        ] = seq_passes;

        // Random 256-page fault pass
        let (rand_p50_us, rand_p95_us, rand_total_ms, rand_blob_reads, rand_bytes_read) = {
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let mm = MmManager::new(
                &ts,
                Arc::new(ExtentPool::new()),
                BenchPlatform::new(),
                MmConfig::default(),
            )
            .unwrap();
            let reg = q.register();
            let sr = SchemaRegistry::new();
            let clk = ClockRebase::new();

            let mut r_opts = RestoreOptions::resume(1);
            r_opts.fetch_unit_pages = fetch_unit_pages;
            r_opts.blob_aligned_fetch = aligned;
            let rest = {
                let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] =
                    [];
                let mut r_in = RestoreInput {
                    schema_registry: &sr,
                    clock_rebase: &clk,
                    tasks: None,
                    mm: Some(&mm),
                    thread: Some(&reg),
                    deferred: None,
                    tables: &mut empty_tables,
                    resource_rebuilders: &[],
                    identity_hook: None,
                    clone_hooks: &[],
                };
                SnapshotEngine::restore_snapshot(&store, &manifest_id, r_opts, &mut r_in)
                    .map_err(|e| scrub_snapshot_error(&e))?
            };
            let ras = rest.restored_spaces[0].1;

            let mut latencies_us = Vec::with_capacity(rand_pages.len());
            for &p in &rand_pages {
                let t0 = Instant::now();
                mm.copy_in(ras, GUEST_VA + p * PAGE_SIZE_U64, &mut page_out)
                    .map_err(|e| format!("rand copy_in failed: {e:?}"))?;
                latencies_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            }
            let total_ms = latencies_us.iter().sum::<f64>() / 1_000.0;
            latencies_us.sort_by(|a, b| a.total_cmp(b));
            let p50 = percentile_us(&latencies_us, 0.50);
            let p95 = percentile_us(&latencies_us, 0.95);
            let reads: u64 = rest.backings.iter().map(|b| b.stats().blob_reads).sum();
            let bytes: u64 = rest.backings.iter().map(|b| b.stats().bytes_read).sum();

            let _ = mm.destroy_address_space(&reg, ras);
            for fc in rest.lazy_backing_files {
                let _ = mm.destroy_file_content(&reg, fc);
            }
            (p50, p95, total_ms, reads, bytes)
        };

        suite2.push(Suite2Row {
            fetch_unit_pages,
            aligned,
            seq_ms,
            seq_blob_reads,
            seq_read_amp: (seq_bytes_read as f64) / seq_bytes,
            desc_ms,
            desc_blob_reads,
            desc_read_amp: (desc_bytes_read as f64) / seq_bytes,
            rand_p50_us,
            rand_p95_us,
            rand_total_ms,
            rand_blob_reads,
            rand_read_amp: rand_bytes_read as f64 / rand_touched_bytes as f64,
        });
    }

    // -----------------------------------------------------------------------
    // Suite 3: BlobProfile max_gap_bytes coalescing sweep (0, 64 KiB, 256 KiB)
    // -----------------------------------------------------------------------
    let manifest = rvisor_warden_snapshot::SnapshotManifest::load(store.as_ref(), &manifest_id)
        .map_err(|e| scrub_snapshot_error(&e))?;
    let tree_root = manifest
        .memory_tree_root
        .ok_or_else(|| "manifest missing memory_tree_root".to_owned())?;
    let tree = ExtentTreeReader::new(Arc::clone(&store), tree_root);

    let mut suite3 = Vec::with_capacity(STRIDE_GAPS_KIB.len() * MAX_GAP_THRESHOLDS_BYTES.len());
    let obj_id = address_space_object_id(1);

    for &gap_kib in &STRIDE_GAPS_KIB {
        let gap_pages = (gap_kib * KIB) / PAGE_SIZE;
        let stride_pages = gap_pages + 1;
        let max_fit = unique_pages_count / stride_pages;
        let ws_pages = 256usize.min(max_fit).max(1);
        let entries: Vec<LogicalPageRange> = (0..ws_pages)
            .map(|i| LogicalPageRange::new(obj_id, GUEST_BASE_PAGE + (i * stride_pages) as u64, 1))
            .collect();
        let profile = BlobProfile::new(format!("sweep:gap-{gap_kib}k"), entries);

        for &max_gap_bytes in &MAX_GAP_THRESHOLDS_BYTES {
            let cache = WarmPageCache::new();
            let c0 = backend.s3_counts();
            let t0 = Instant::now();
            let report = cache
                .preload_from_profile_with_gap(
                    store.as_ref(),
                    &tree,
                    &profile,
                    usize::MAX,
                    max_gap_bytes,
                )
                .map_err(|e| scrub_snapshot_error(&e))?;
            let preload_ms = t0.elapsed().as_secs_f64() * 1_000.0;
            let s3_gets = backend
                .s3_counts()
                .zip(c0)
                .map(|(now, before)| now.since(&before).get(S3Api::GetObject));

            suite3.push(Suite3Row {
                stride_gap_kib: gap_kib,
                max_gap_bytes,
                range_gets: report.blob_reads,
                bytes_fetched: report.bytes_read,
                preload_ms,
                s3_gets,
            });
        }
    }

    Ok(BackendResults {
        suite1,
        suite2,
        suite3,
    })
}

// ===========================================================================
// Formatting Helpers & Main
// ===========================================================================

fn fmt_opt<T>(opt: Option<&T>, f: impl Fn(&T) -> String) -> String {
    match opt {
        Some(v) => f(v),
        None => "—".to_owned(),
    }
}

fn main() {
    init_host(Box::leak(Box::new(BenchHost::new()))).expect("init_host");

    let working_set_mib = parse_working_set_mib();
    let nvme_env = non_empty_env("RVISOR_BENCH_NVME_DIR");
    let aws_env = match parse_aws_env() {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("ERROR: {msg}");
            std::process::exit(1);
        }
    };

    println!("=== rvisor-warden-snapshot S3 + NVMe Parameter Sweep (Open Decision #4) ===");
    println!(
        "Working set: {} MiB (75% unique, 12.5% repeated 2 MiB blocks, 12.5% zero-folded; 5% delta dirty)",
        working_set_mib
    );

    // 1. LocalDirStore
    let local_parent = match &nvme_env {
        Some(dir) => PathBuf::from(dir),
        None => std::env::temp_dir(),
    };
    let local_guard = TempDirGuard::new_under(&local_parent, "local");
    let local_dir = local_guard.path().to_path_buf();
    println!(
        "LocalDirStore: {}",
        if nvme_env.is_some() {
            "custom RVISOR_BENCH_NVME_DIR"
        } else {
            "temp_dir"
        }
    );
    let local_backend = BackendKind::LocalDir {
        _root_guard: local_guard,
        root_dir: local_dir,
    };

    // 2. MockS3
    let mock_prefix = random_run_prefix();
    let mock_server =
        MockS3Server::start_with_bucket("bench-bucket", false).expect("start MockS3Server");
    println!(
        "MockS3: embedded MockS3Server (127.0.0.1 ephemeral port, HTTP/1.1, prefix {mock_prefix}/)"
    );
    let mock_backend = BackendKind::MockS3 {
        server: mock_server,
        transport: Arc::new(PlainHttpTransport::new(CONNECT_TIMEOUT, IO_TIMEOUT)),
        counter: Arc::default(),
        run_prefix: mock_prefix,
    };

    // 3. AWS S3 (optional via env)
    let aws_backend: Option<BackendKind> = match aws_env {
        AwsAvailability::Disabled(reason) => {
            println!("AWS S3: empty, not run: {reason}");
            None
        }
        AwsAvailability::Enabled(cfg) => {
            let run_prefix = random_run_prefix();
            println!("AWS S3: enabled (HTTPS RustlsHttpTransport, prefix {run_prefix}/)");
            let transport = Arc::new(RustlsHttpTransport::new(CONNECT_TIMEOUT, IO_TIMEOUT));
            let counter = Arc::default();
            let uploaded_keys = Arc::new(Mutex::new(Vec::new()));

            let mut root_cfg = S3Config::aws(
                cfg.region.clone(),
                cfg.bucket.clone(),
                cfg.access_key_id.clone(),
                cfg.secret_access_key.clone(),
            );
            root_cfg.session_token = cfg.session_token.clone();
            root_cfg.versioned = false;
            root_cfg.connect_timeout = CONNECT_TIMEOUT;
            root_cfg.io_timeout = IO_TIMEOUT;
            root_cfg.prefix = Some(run_prefix.clone());
            let root_store = Arc::new(
                S3Store::with_transport(root_cfg, Arc::clone(&transport) as _)
                    .unwrap_or_else(|e| panic!("AWS S3 init failed: {}", scrub_blob_error(&e)))
                    .with_request_counter(Arc::clone(&counter)),
            );
            let cleanup_guard = AwsCleanupGuard {
                root_store,
                uploaded_keys: Arc::clone(&uploaded_keys),
                prefix: run_prefix.clone(),
            };
            Some(BackendKind::AwsS3 {
                cfg,
                transport,
                counter,
                run_prefix,
                uploaded_keys,
                _cleanup_guard: cleanup_guard,
            })
        }
    };

    let local_res = run_backend_suites(&local_backend, working_set_mib)
        .unwrap_or_else(|e| panic!("LocalDirStore sweep failed: {e}"));
    let mock_res = run_backend_suites(&mock_backend, working_set_mib)
        .unwrap_or_else(|e| panic!("MockS3 sweep failed: {e}"));
    let aws_res = aws_backend.as_ref().map(|b| {
        run_backend_suites(b, working_set_mib)
            .unwrap_or_else(|e| panic!("AWS S3 sweep failed: {e}"))
    });

    print_suite1(&local_res, &mock_res, aws_res.as_ref());
    print_suite2(&local_res, &mock_res, aws_res.as_ref(), working_set_mib);
    print_suite3(&local_res, &mock_res, aws_res.as_ref());

    // Drop backends explicitly so cleanup messages appear cleanly at the end.
    drop(aws_backend);
    drop(mock_backend);
    drop(local_backend);
}

fn cap_label(cap_mib: usize) -> String {
    format!("{cap_mib} MiB")
}

fn fetch_unit_label(pages: u32) -> String {
    let bytes = pages as usize * PAGE_SIZE;
    if bytes >= MIB {
        format!("{} MiB / {pages}p", bytes / MIB)
    } else {
        format!("{} KiB / {pages}p", bytes / KIB)
    }
}

fn read_from_label(aligned: bool) -> &'static str {
    if aligned { "blob unit" } else { "fault" }
}

fn fmt_reqs(c: &S3RequestCounts) -> String {
    format!(
        "{} (PUT {} GET {} HEAD {})",
        c.total(),
        c.get(S3Api::PutObject),
        c.get(S3Api::GetObject),
        c.get(S3Api::HeadObject)
    )
}

fn print_suite1(local: &BackendResults, mock: &BackendResults, aws: Option<&BackendResults>) {
    println!(
        "\n--- Suite 1a: blob_cap storage and dedupe (LocalDirStore; content-addressed, same on every backend) ---"
    );
    println!(
        "{:<8} | {:>10} | {:>10} | {:>7} | {:>9} | {:>11} | {:>10} | {:>8}",
        "blob_cap",
        "Logical",
        "Stored",
        "Dedupe",
        "DataBlobs",
        "UniqueBlobs",
        "DeltaDirty",
        "DeltaAmp"
    );
    println!(
        "{:-<8}-+-{:-<10}-+-{:-<10}-+-{:-<7}-+-{:-<9}-+-{:-<11}-+-{:-<10}-+-{:-<8}",
        "", "", "", "", "", "", "", ""
    );
    for r in &local.suite1 {
        println!(
            "{:<8} | {:>6.1} MiB | {:>6.2} MiB | {:>6.2}x | {:>9} | {:>11} | {:>6.2} MiB | {:>7.3}x",
            cap_label(r.blob_cap_mib),
            (r.logical_bytes as f64) / (MIB as f64),
            (r.stored_bytes as f64) / (MIB as f64),
            r.dedupe_ratio,
            r.data_blobs,
            r.unique_blobs,
            (r.dirty_bytes as f64) / (MIB as f64),
            r.delta_write_amp,
        );
    }

    println!(
        "\n--- Suite 1b: blob_cap Full commit wall time (effective upload MiB/s of stored bytes) ---"
    );
    println!(
        "{:<8} | {:<27} | {:<27} | {:<27}",
        "blob_cap", "LocalDirStore", "MockS3", "AWS S3"
    );
    println!("{:-<8}-+-{:-<27}-+-{:-<27}-+-{:-<27}", "", "", "", "");
    let fmt_full = |r: &Suite1Row| format!("{:>8.2} ms ({:>7.1} MiB/s)", r.full_ms, r.upload_mib_s);
    for (i, l) in local.suite1.iter().enumerate() {
        println!(
            "{:<8} | {:<27} | {:<27} | {:<27}",
            cap_label(l.blob_cap_mib),
            fmt_full(l),
            fmt_full(&mock.suite1[i]),
            fmt_opt(aws.map(|r| &r.suite1[i]), fmt_full),
        );
    }

    println!("\n--- Suite 1c: blob_cap 5% dirty Delta commit wall time ---");
    println!(
        "{:<8} | {:>16} | {:>16} | {:>16}",
        "blob_cap", "LocalDirStore", "MockS3", "AWS S3"
    );
    println!("{:-<8}-+-{:-<16}-+-{:-<16}-+-{:-<16}", "", "", "", "");
    let fmt_delta = |r: &Suite1Row| format!("{:>13.2} ms", r.delta_ms);
    for (i, l) in local.suite1.iter().enumerate() {
        println!(
            "{:<8} | {:>16} | {:>16} | {:>16}",
            cap_label(l.blob_cap_mib),
            fmt_delta(l),
            fmt_delta(&mock.suite1[i]),
            fmt_opt(aws.map(|r| &r.suite1[i]), fmt_delta),
        );
    }

    println!(
        "\n--- Suite 1d: S3 requests per commit (wire-level S3RequestCounter; no LocalDirStore column) ---"
    );
    println!(
        "{:<8} | {:<30} | {:<30} | {:<30} | {:<30}",
        "blob_cap", "MockS3 Full", "MockS3 Delta", "AWS S3 Full", "AWS S3 Delta"
    );
    println!(
        "{:-<8}-+-{:-<30}-+-{:-<30}-+-{:-<30}-+-{:-<30}",
        "", "", "", "", ""
    );
    for (i, m) in mock.suite1.iter().enumerate() {
        let a = aws.map(|r| &r.suite1[i]);
        println!(
            "{:<8} | {:<30} | {:<30} | {:<30} | {:<30}",
            cap_label(m.blob_cap_mib),
            fmt_opt(m.full_reqs.as_ref(), fmt_reqs),
            fmt_opt(m.delta_reqs.as_ref(), fmt_reqs),
            fmt_opt(a.and_then(|r| r.full_reqs.as_ref()), fmt_reqs),
            fmt_opt(a.and_then(|r| r.delta_reqs.as_ref()), fmt_reqs),
        );
    }
}

fn print_suite2(
    local: &BackendResults,
    mock: &BackendResults,
    aws: Option<&BackendResults>,
    working_set_mib: usize,
) {
    let seq_mib = (((16 * MIB) / PAGE_SIZE).min((working_set_mib * MIB * 3) / (4 * PAGE_SIZE))
        * PAGE_SIZE) as f64
        / (MIB as f64);
    println!(
        "\n--- Suite 2a: fetch_unit sequential {seq_mib:.1} MiB cold fault (8 MiB blob_cap Full; BlobReads/ReadAmp from LocalDirStore) ---"
    );
    let seq_header = || {
        println!(
            "{:<15} | {:<10} | {:>9} | {:>7} | {:>16} | {:>16} | {:>16}",
            "fetch_unit", "read from", "BlobReads", "ReadAmp", "LocalDirStore", "MockS3", "AWS S3"
        );
        println!(
            "{:-<15}-+-{:-<10}-+-{:-<9}-+-{:-<7}-+-{:-<16}-+-{:-<16}-+-{:-<16}",
            "", "", "", "", "", "", ""
        );
    };
    seq_header();
    let fmt_seq = |r: &Suite2Row| format!("{:>13.2} ms", r.seq_ms);
    for (i, l) in local.suite2.iter().enumerate() {
        println!(
            "{:<15} | {:<10} | {:>9} | {:>6.2}x | {:>16} | {:>16} | {:>16}",
            fetch_unit_label(l.fetch_unit_pages),
            read_from_label(l.aligned),
            l.seq_blob_reads,
            l.seq_read_amp,
            fmt_seq(l),
            fmt_seq(&mock.suite2[i]),
            fmt_opt(aws.map(|r| &r.suite2[i]), fmt_seq),
        );
    }

    println!(
        "\n--- Suite 2c: fetch_unit descending {seq_mib:.1} MiB cold fault, last page first (BlobReads/ReadAmp from LocalDirStore) ---"
    );
    seq_header();
    let fmt_desc = |r: &Suite2Row| format!("{:>13.2} ms", r.desc_ms);
    for (i, l) in local.suite2.iter().enumerate() {
        println!(
            "{:<15} | {:<10} | {:>9} | {:>6.2}x | {:>16} | {:>16} | {:>16}",
            fetch_unit_label(l.fetch_unit_pages),
            read_from_label(l.aligned),
            l.desc_blob_reads,
            l.desc_read_amp,
            fmt_desc(l),
            fmt_desc(&mock.suite2[i]),
            fmt_opt(aws.map(|r| &r.suite2[i]), fmt_desc),
        );
    }

    println!(
        "\n--- Suite 2b: fetch_unit random 256-page cold fault p50 / p95 per 4 KiB fault, total for the pass (BlobReads and fetched / distinct touched bytes from LocalDirStore) ---"
    );
    println!(
        "{:<15} | {:<10} | {:>9} | {:>7} | {:<29} | {:<29} | {:<29}",
        "fetch_unit", "read from", "BlobReads", "ReadAmp", "LocalDirStore", "MockS3", "AWS S3"
    );
    println!(
        "{:-<15}-+-{:-<10}-+-{:-<9}-+-{:-<7}-+-{:-<29}-+-{:-<29}-+-{:-<29}",
        "", "", "", "", "", "", ""
    );
    let fmt_lat = |r: &Suite2Row| {
        format!(
            "{:>6.1} / {:>6.1} us, {:>6.2} ms",
            r.rand_p50_us, r.rand_p95_us, r.rand_total_ms
        )
    };
    for (i, l) in local.suite2.iter().enumerate() {
        println!(
            "{:<15} | {:<10} | {:>9} | {:>6.2}x | {:<29} | {:<29} | {:<29}",
            fetch_unit_label(l.fetch_unit_pages),
            read_from_label(l.aligned),
            l.rand_blob_reads,
            l.rand_read_amp,
            fmt_lat(l),
            fmt_lat(&mock.suite2[i]),
            fmt_opt(aws.map(|r| &r.suite2[i]), fmt_lat),
        );
    }
}

fn print_suite3(local: &BackendResults, mock: &BackendResults, aws: Option<&BackendResults>) {
    println!(
        "\n--- Suite 3: BlobProfile max_gap_bytes coalescing (256 strided 4 KiB pages; RangeGETs/Fetched from LocalDirStore) ---"
    );
    println!(
        "{:<9} | {:<8} | {:>9} | {:>10} | {:>8} | {:>16} | {:>16} | {:>16}",
        "StrideGap",
        "max_gap",
        "RangeGETs",
        "Fetched",
        "S3 GETs",
        "LocalDirStore",
        "MockS3",
        "AWS S3"
    );
    println!(
        "{:-<9}-+-{:-<8}-+-{:-<9}-+-{:-<10}-+-{:-<8}-+-{:-<16}-+-{:-<16}-+-{:-<16}",
        "", "", "", "", "", "", "", ""
    );
    let fmt_ms = |r: &Suite3Row| format!("{:>13.2} ms", r.preload_ms);
    for (i, l) in local.suite3.iter().enumerate() {
        let m = &mock.suite3[i];
        let gap_label = if l.max_gap_bytes == 0 {
            "0".to_owned()
        } else {
            format!("{} KiB", l.max_gap_bytes / 1024)
        };
        println!(
            "{:<9} | {:<8} | {:>9} | {:>6.2} MiB | {:>8} | {:>16} | {:>16} | {:>16}",
            format!("{} KiB", l.stride_gap_kib),
            gap_label,
            l.range_gets,
            (l.bytes_fetched as f64) / (MIB as f64),
            fmt_opt(m.s3_gets.as_ref(), u64::to_string),
            fmt_ms(l),
            fmt_ms(m),
            fmt_opt(aws.map(|r| &r.suite3[i]), fmt_ms),
        );
    }
}
