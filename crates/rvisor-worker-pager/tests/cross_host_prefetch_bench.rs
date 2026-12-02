#![forbid(unsafe_code)]

//! Cross-host pager cold-fetch & `BlobProfile` (`RVBP`) prefetch regression tests and
//! local / remote multi-VM S3 comparator benchmark (Hardware Item 4 / `#139` / `#229`).
//!
//! Exercises two independent worker [`PagerDaemon`] instances sharing an S3 object store:
//! - **Worker A** executes a multi-blob working set, records a tenant-scoped [`BlobProfile`]
//!   (`RVBP`) via [`ProfileRecordingBlobStore`], and persists it to S3.
//! - **Worker B** starts with a brand-new empty local cache directory and separate Unix socket,
//!   prefetches Worker A's `BlobProfile` in parallel, and verifies zero post-prefetch S3
//!   `GetObject` calls and byte-for-byte identical data.
//!
//! # Running the 3-trial `--release` benchmark
//!
//! Local mode (default, `MockS3Server` with simulated WAN RTT via `RVISOR_PAGER_RTT_MS`,
//! default `15` ms):
//! ```sh
//! cargo test --release -p rvisor-worker-pager --test cross_host_prefetch_bench \
//!     -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Remote multi-VM / S3 mode (any S3, MinIO, RustFS, or AWS endpoint):
//! ```sh
//! RVISOR_PAGER_S3_ENDPOINT=https://s3.us-east-1.amazonaws.com \
//! RVISOR_PAGER_S3_BUCKET=my-bench-bucket \
//! RVISOR_PAGER_S3_ACCESS_KEY=... \
//! RVISOR_PAGER_S3_SECRET_KEY=... \
//! cargo test --release -p rvisor-worker-pager --test cross_host_prefetch_bench \
//!     -- --ignored --nocapture --test-threads=1
//! ```
//! Optional remote env vars: `RVISOR_PAGER_S3_REGION` (default `us-east-1`),
//! `RVISOR_PAGER_S3_PREFIX` (default `rvisor-pager-bench/`),
//! `RVISOR_PAGER_S3_PATH_STYLE` (default `true`), `RVISOR_PAGER_S3_SESSION_TOKEN`.
//! All remote objects are scoped under a unique per-run prefix `<prefix><random-hex>/` and
//! purged automatically by an RAII `Drop` guard (`S3Store::purge_prefix`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_LEAF_SIZE, ExtentTree, HttpRequest,
    HttpResponse, HttpTransport, IndexEnvelope, IndexKind, LeafManifest, MockS3Server,
    PlainHttpTransport, RustlsHttpTransport, S3Api, S3Config, S3RequestCounter, S3RequestCounts,
    S3Store, hash_data, hash_index, hex_encode,
};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};
use rvisor_worker_pager::{
    BlobProfile, BlobProfileKey, BlobProfileRecorder, HotSetHintIndex, PagerBlobStore, PagerClient,
    PagerClientBlobStore, PagerConfig, PagerDaemon, PagerError, ProfileRecordingBlobStore,
    ProfileTrigger, SandboxRegistration,
};

const TENANT_A: TenantId = 1001;
const TENANT_B: TenantId = 2002;
const WORKLOAD_KEY: &str = "fn:cross-host-cold-start";
const BENCH_TRIALS: usize = 3;
const BENCH_PREFETCH_WORKERS: usize = 8;

/// RAII temporary directory isolated per test process and atomic sequence number.
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-cross-host-pager-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create unique temp dir");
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

/// RAII guard owning an independent worker [`PagerDaemon`] and its isolated cache/socket directory.
///
/// Field declaration order guarantees `daemon` is shut down and all background threads are joined
/// before `_tmp` removes the cache directory and Unix socket.
struct WorkerDaemonGuard {
    daemon: PagerDaemon,
    sock_path: PathBuf,
    _tmp: TempDir,
}

impl WorkerDaemonGuard {
    fn start(
        label: &str,
        backing: Arc<dyn PagerBlobStore>,
        prefetch_workers: usize,
    ) -> Result<Self, PagerError> {
        let tmp = TempDir::new(label);
        let sock_path = tmp.path().join("pager.sock");
        let mut cfg = PagerConfig::new(tmp.path().join("cache"));
        cfg.fetch_unit_bytes = 256 * 1024;
        cfg.prefetch_workers = prefetch_workers;
        let daemon = PagerDaemon::new(cfg, backing)?;
        daemon.bind_unix(&sock_path)?;
        Ok(Self {
            daemon,
            sock_path,
            _tmp: tmp,
        })
    }

    fn daemon(&self) -> &PagerDaemon {
        &self.daemon
    }

    fn connect_sandbox(
        &self,
        job_id: JobId,
        tenant_id: TenantId,
    ) -> Result<PagerClientBlobStore, PagerError> {
        self.daemon.register_sandbox(SandboxRegistration::new(
            job_id,
            tenant_id,
            PlacementEpoch(1),
        ))?;
        let client = PagerClient::connect_unix(job_id, &self.sock_path)?;
        Ok(PagerClientBlobStore::new(client))
    }
}

impl Drop for WorkerDaemonGuard {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

/// Optional latency-injecting [`HttpTransport`] wrapper for simulating WAN / cross-AZ S3 RTT
/// while keeping full HTTP/1.1 + AWS SigV4 framing intact.
struct DelayedTransport {
    inner: Arc<dyn HttpTransport>,
    rtt: Duration,
}

impl HttpTransport for DelayedTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        if !self.rtt.is_zero() {
            thread::sleep(self.rtt);
        }
        self.inner.send(req)
    }
}

/// Seeding wrapper that mirrors production pager uploads by persisting a verified [`LeafManifest`]
/// sidecar alongside every seeded blob in [`S3Store`].
struct SidecarSeedStore<'a>(&'a S3Store);

impl BlobStore for SidecarSeedStore<'_> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let meta = self.0.put(id, data)?;
        let (computed_id, manifest) =
            LeafManifest::compute(id.tag.class(), data, DEFAULT_LEAF_SIZE)?;
        if computed_id != *id {
            return Err(BlobError::BlobIdMismatch {
                expected: *id,
                actual: computed_id,
            });
        }
        self.0.put_leaf_manifest_sidecar(id, &manifest)?;
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.0.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.0.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.0.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.0.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.0.list(class)
    }
}

/// RAII cleanup guard that purges the per-run remote S3 prefix even if a test or benchmark panics.
struct RemotePrefixCleanupGuard {
    store: Option<S3Store>,
    prefix: String,
}

impl Drop for RemotePrefixCleanupGuard {
    fn drop(&mut self) {
        if let Some(store) = self.store.take() {
            match store.purge_prefix("") {
                Ok(deleted) => {
                    eprintln!(
                        "[cleanup] purged {deleted} object versions under remote prefix {:?}",
                        self.prefix
                    );
                }
                Err(err) => {
                    eprintln!(
                        "[cleanup] WARNING: failed to purge remote prefix {:?}: {err}",
                        self.prefix
                    );
                }
            }
        }
    }
}

/// Deterministic pseudo-random payload generator.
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

/// Generate a unique 16-hex-char suffix for remote S3 run isolation without external crates.
fn unique_run_hex() -> String {
    static RUN_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut seed = Vec::with_capacity(32);
    seed.extend_from_slice(&nanos.to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&seq.to_le_bytes());
    let id = hash_data(&seed);
    hex_encode(&id.digest[..8])
}

/// Multi-blob workload seeded into S3 with a scattered, non-contiguous working set.
struct SeededWorkload {
    truth: Vec<u8>,
    tree: ExtentTree,
    target_blob: BlobId,
    /// `(guest_offset, len)` ranges spanning non-contiguous 256 KiB fetch units across distinct
    /// 512 KiB backing blobs.
    working_set: Vec<(u64, u64)>,
}

fn seed_multi_blob_workload(
    s3_seed: &S3Store,
    num_blobs: usize,
    blob_size: usize,
    ws_blob_indices: &[usize],
    fetch_unit: usize,
    seed: u64,
) -> SeededWorkload {
    assert!(blob_size >= fetch_unit * 2);
    let total_size = num_blobs * blob_size;
    let truth = fill_pattern(total_size, seed);
    let seed_store = SidecarSeedStore(s3_seed);

    let (tree, _) = ExtentTree::write_full(&seed_store, &truth, blob_size, &[])
        .expect("seed multi-blob ExtentTree into S3");

    let env = IndexEnvelope::new(
        IndexKind::Manifest,
        vec![tree.root_blob()],
        b"cross-host-pager-workload".to_vec(),
    );
    let env_bytes = env.encode().expect("encode manifest envelope");
    let (target_blob, _) = LeafManifest::compute(BlobClass::Index, &env_bytes, DEFAULT_LEAF_SIZE)
        .expect("hash target manifest");
    seed_store
        .put(&target_blob, &env_bytes)
        .expect("put target manifest");

    // Pick alternating non-contiguous fetch units (first half on even entries, second half on odd
    // entries) across the selected blobs so every working-set read exercises partial-blob fetches.
    let working_set: Vec<(u64, u64)> = ws_blob_indices
        .iter()
        .enumerate()
        .map(|(idx, &blob_idx)| {
            let unit_in_blob = if idx % 2 == 0 { 0 } else { fetch_unit };
            let guest_off = (blob_idx * blob_size + unit_in_blob) as u64;
            (guest_off, fetch_unit as u64)
        })
        .collect();

    SeededWorkload {
        truth,
        tree,
        target_blob,
        working_set,
    }
}

/// Read every `(guest_offset, len)` range in `ranges` through `store` and assert byte-for-byte
/// equality with `truth`.
fn read_and_verify_ranges<S: BlobStore>(
    store: &S,
    tree: &ExtentTree,
    truth: &[u8],
    ranges: &[(u64, u64)],
) -> u64 {
    let mut total_bytes = 0u64;
    for &(off, len) in ranges {
        let len_usize = usize::try_from(len).expect("range len fits usize");
        let got = tree
            .read_bytes(store, off, len_usize)
            .expect("read working-set range");
        let start = usize::try_from(off).expect("offset fits usize");
        assert_eq!(
            got.as_slice(),
            &truth[start..start + len_usize],
            "byte mismatch at guest offset {off} len {len}"
        );
        total_bytes += len;
    }
    total_bytes
}

fn build_http_transport(endpoint: &str, rtt: Duration) -> Arc<dyn HttpTransport> {
    let base: Arc<dyn HttpTransport> = if endpoint.starts_with("https://") {
        Arc::new(RustlsHttpTransport::new(
            Duration::from_secs(10),
            Duration::from_secs(60),
        ))
    } else {
        Arc::new(PlainHttpTransport::new(
            Duration::from_secs(10),
            Duration::from_secs(60),
        ))
    };
    if rtt.is_zero() {
        base
    } else {
        Arc::new(DelayedTransport { inner: base, rtt })
    }
}

fn open_s3_store(
    config: &S3Config,
    rtt: Duration,
    counter: Option<Arc<S3RequestCounter>>,
) -> S3Store {
    let transport = build_http_transport(&config.endpoint, rtt);
    let store = S3Store::with_transport(config.clone(), transport).expect("open S3Store");
    match counter {
        Some(c) => store.with_request_counter(c),
        None => store,
    }
}

fn format_s3_counts(c: S3RequestCounts) -> String {
    format!(
        "GET={} HEAD={} PUT={} (total={})",
        c.get(S3Api::GetObject),
        c.get(S3Api::HeadObject),
        c.get(S3Api::PutObject),
        c.total()
    )
}

fn median_min_max(mut vals: Vec<f64>) -> (f64, f64, f64) {
    vals.sort_by(|a, b| a.total_cmp(b));
    let min = vals[0];
    let max = *vals.last().expect("non-empty");
    let med = vals[vals.len() / 2];
    (med, min, max)
}

// ============================================================================
// 1. Default (non-ignored) smoke & correctness tests (< 2s total)
// ============================================================================

#[test]
fn cross_host_worker_a_records_profile_and_worker_b_prefetches_cold_cache() {
    let mock_s3 =
        MockS3Server::start_with_bucket("cross-host-smoke", false).expect("start MockS3Server");
    let base_cfg = S3Config::new(
        mock_s3.endpoint(),
        "us-east-1",
        "cross-host-smoke",
        "AKIAEXAMPLE",
        "SECRETEXAMPLE",
    );

    // 16 x 512 KiB = 8 MiB total, 16 x 256 KiB = 4 MiB working set across non-contiguous fetch
    // units in scattered blob order.
    let ws_order = [15, 0, 8, 3, 12, 1, 10, 5, 14, 2, 9, 6, 13, 4, 11, 7];
    let seed_s3 = open_s3_store(&base_cfg, Duration::ZERO, None);
    let workload =
        seed_multi_blob_workload(&seed_s3, 16, 512 * 1024, &ws_order, 256 * 1024, 0xC055_0001);

    // ------------------------------------------------------------------------
    // Worker A: cold execution recording BlobProfile (RVBP) + HotSetHintIndex
    //           and persisting them to the shared S3Store via PagerDaemon A.
    // ------------------------------------------------------------------------
    let worker_a_counter = Arc::new(S3RequestCounter::default());
    let worker_a_s3 = Arc::new(open_s3_store(
        &base_cfg,
        Duration::ZERO,
        Some(Arc::clone(&worker_a_counter)),
    ));
    let worker_a =
        WorkerDaemonGuard::start("worker-a", worker_a_s3, 4).expect("start Worker A daemon");
    let store_a = worker_a
        .connect_sandbox(JobId::new(10, 1), TENANT_A)
        .expect("connect Worker A sandbox");

    let recorder = ProfileRecordingBlobStore::for_function_boot(
        store_a,
        workload.target_blob,
        WORKLOAD_KEY,
        TENANT_A,
    )
    .with_memory_tree(&workload.tree);
    assert!(recorder.is_recording());

    let bytes_a = read_and_verify_ranges(
        &recorder,
        &workload.tree,
        &workload.truth,
        &workload.working_set,
    );
    assert_eq!(bytes_a, 4 * 1024 * 1024);

    let artifacts = recorder
        .finish_and_store_with_hot_set(recorder.inner(), &workload.tree, 4 * 1024 * 1024)
        .expect("Worker A persist BlobProfile + HotSetHintIndex to shared S3");
    assert!(!recorder.is_recording());
    assert_eq!(artifacts.profile.ranges.len(), workload.working_set.len());
    assert_eq!(artifacts.profile.key.tenant_id, TENANT_A);
    assert!(
        worker_a_counter.snapshot().get(S3Api::PutObject) > 0,
        "Worker A must have persisted RVBP profile blobs to S3"
    );

    // Verify Worker A's recorded profile is readable directly from shared S3.
    let s3_profile = BlobProfile::load_from(&seed_s3, &artifacts.profile_blob_id)
        .expect("load RVBP profile directly from S3");
    assert_eq!(s3_profile, artifacts.profile);

    // Explicitly shut down Worker A before starting Worker B to prove full cross-host independence.
    drop(recorder);
    drop(worker_a);

    // ------------------------------------------------------------------------
    // Worker B: brand-new empty cache dir + separate Unix socket, prefetches
    //           Worker A's RVBP profile and resolves the 4 MiB working set
    //           with ZERO post-prefetch S3 GetObject calls!
    // ------------------------------------------------------------------------
    let worker_b_counter = Arc::new(S3RequestCounter::default());
    let worker_b_s3 = Arc::new(open_s3_store(
        &base_cfg,
        Duration::ZERO,
        Some(Arc::clone(&worker_b_counter)),
    ));
    let worker_b =
        WorkerDaemonGuard::start("worker-b", worker_b_s3, 4).expect("start Worker B daemon");
    let store_b = worker_b
        .connect_sandbox(JobId::new(20, 1), TENANT_A)
        .expect("connect Worker B sandbox");

    let loaded_profile = BlobProfile::load_from(&store_b, &artifacts.profile_blob_id)
        .expect("Worker B load RVBP profile");
    assert_eq!(loaded_profile.key.tenant_id, TENANT_A);
    let enqueued = store_b
        .prefetch_blob_profile(&loaded_profile, &workload.tree, None)
        .expect("Worker B prefetch_blob_profile");
    assert_eq!(enqueued, workload.working_set.len());
    worker_b.daemon().wait_prefetch_idle();

    let s3_after_prefetch = worker_b_counter.snapshot();
    let cache_after_prefetch = worker_b.daemon().cache_stats();
    assert!(
        s3_after_prefetch.get(S3Api::GetObject) >= workload.working_set.len() as u64,
        "Worker B prefetch must have fetched working-set units from S3 (got {})",
        s3_after_prefetch.get(S3Api::GetObject)
    );

    // Post-prefetch resolve phase: read the full 4 MiB working set and verify every byte.
    let bytes_b = read_and_verify_ranges(
        &store_b,
        &workload.tree,
        &workload.truth,
        &workload.working_set,
    );
    assert_eq!(bytes_b, 4 * 1024 * 1024);

    let s3_resolve_delta = worker_b_counter.snapshot().since(&s3_after_prefetch);
    let cache_after_resolve = worker_b.daemon().cache_stats();
    assert_eq!(
        s3_resolve_delta.get(S3Api::GetObject),
        0,
        "Worker B post-prefetch resolve must issue 0 S3 GetObject calls (got {})",
        format_s3_counts(s3_resolve_delta)
    );
    assert_eq!(
        s3_resolve_delta.get(S3Api::HeadObject),
        0,
        "Worker B post-prefetch resolve must issue 0 S3 HeadObject calls"
    );
    assert_eq!(
        cache_after_resolve.cache_misses - cache_after_prefetch.cache_misses,
        0,
        "Worker B post-prefetch resolve must suffer 0 pager cache misses"
    );
    assert!(
        cache_after_resolve.cache_hits > cache_after_prefetch.cache_hits,
        "Worker B post-prefetch resolve must be served from local cache hits"
    );

    // ------------------------------------------------------------------------
    // Tenant isolation: TENANT_B cannot merge into or validate TENANT_A's
    //                   profile or hot-set hint.
    // ------------------------------------------------------------------------
    let tenant_b_profile = BlobProfileRecorder::new(
        BlobProfileKey::new(workload.target_blob, WORKLOAD_KEY, TENANT_B),
        ProfileTrigger::FunctionBootToServed,
    )
    .finish();
    let mut tenant_a_copy = loaded_profile.clone();
    assert!(
        matches!(
            tenant_a_copy.merge_refinement(&tenant_b_profile, 64),
            Err(PagerError::Unauthorized(_))
        ),
        "cross-tenant profile merge must be rejected with Unauthorized"
    );

    let hint_id = artifacts
        .hot_set_hint_blob_id
        .expect("hot set hint persisted");
    let loaded_hint = HotSetHintIndex::load_from(&seed_s3, &hint_id).expect("load HotSetHintIndex");
    loaded_hint
        .validate_for(workload.target_blob, TENANT_A, workload.truth.len() as u64)
        .expect("owning tenant validates hot-set hint");
    assert!(
        matches!(
            loaded_hint.validate_for(workload.target_blob, TENANT_B, workload.truth.len() as u64),
            Err(PagerError::Unauthorized(_))
        ),
        "cross-tenant hot-set hint validation must be rejected with Unauthorized"
    );
}

#[test]
fn cross_host_worker_b_recovers_cleanly_when_profile_missing_or_partial() {
    let mock_s3 =
        MockS3Server::start_with_bucket("cross-host-recover", false).expect("start MockS3Server");
    let base_cfg = S3Config::new(
        mock_s3.endpoint(),
        "us-east-1",
        "cross-host-recover",
        "AKIAEXAMPLE",
        "SECRETEXAMPLE",
    );

    let ws_order = [0, 3, 6, 9, 12, 15, 2, 5, 8, 11, 14, 1, 4, 7, 10, 13];
    let seed_s3 = open_s3_store(&base_cfg, Duration::ZERO, None);
    let workload =
        seed_multi_blob_workload(&seed_s3, 16, 512 * 1024, &ws_order, 256 * 1024, 0xC055_0002);

    // ------------------------------------------------------------------------
    // Case 1: Missing profile — Worker B gets NotFound for an absent profile
    //         ID and cleanly demand-fetches the full 4 MiB working set.
    // ------------------------------------------------------------------------
    let missing_counter = Arc::new(S3RequestCounter::default());
    let missing_s3 = Arc::new(open_s3_store(
        &base_cfg,
        Duration::ZERO,
        Some(Arc::clone(&missing_counter)),
    ));
    let worker_b_missing = WorkerDaemonGuard::start("worker-b-missing", missing_s3, 4)
        .expect("start Worker B (missing profile)");
    let store_missing = worker_b_missing
        .connect_sandbox(JobId::new(30, 1), TENANT_A)
        .expect("connect Worker B (missing profile)");

    let bogus_profile_id = hash_index(b"nonexistent-rvbp-profile-blob");
    let missing_err = BlobProfile::load_from(&store_missing, &bogus_profile_id)
        .expect_err("loading a missing profile must fail");
    assert!(
        matches!(missing_err, PagerError::Blob(BlobError::NotFound(_))),
        "loading a missing profile must return NotFound (got {missing_err:?})"
    );

    let before_demand = missing_counter.snapshot();
    let bytes = read_and_verify_ranges(
        &store_missing,
        &workload.tree,
        &workload.truth,
        &workload.working_set,
    );
    assert_eq!(bytes, 4 * 1024 * 1024);
    let demand_delta = missing_counter.snapshot().since(&before_demand);
    assert!(
        demand_delta.get(S3Api::GetObject) >= workload.working_set.len() as u64,
        "missing profile must fall back cleanly to on-demand S3 fetches"
    );

    drop(store_missing);
    drop(worker_b_missing);

    // ------------------------------------------------------------------------
    // Case 2: Partial profile — Worker A records only the first half of the
    //         working set. Worker B prefetches that half (0 S3 GetObject on
    //         the cached half) and demand-fetches the remaining half cleanly.
    // ------------------------------------------------------------------------
    let mid = workload.working_set.len() / 2;
    let first_half = &workload.working_set[..mid];
    let second_half = &workload.working_set[mid..];

    let worker_a_s3 = Arc::new(open_s3_store(&base_cfg, Duration::ZERO, None));
    let worker_a = WorkerDaemonGuard::start("worker-a-partial", worker_a_s3, 4)
        .expect("start Worker A (partial)");
    let store_a = worker_a
        .connect_sandbox(JobId::new(31, 1), TENANT_A)
        .expect("connect Worker A (partial)");
    let recorder = ProfileRecordingBlobStore::for_function_boot(
        store_a,
        workload.target_blob,
        WORKLOAD_KEY,
        TENANT_A,
    )
    .with_memory_tree(&workload.tree);
    read_and_verify_ranges(&recorder, &workload.tree, &workload.truth, first_half);
    let (partial_profile_id, partial_profile) = recorder
        .finish_and_store_profile()
        .expect("store partial profile");
    assert_eq!(partial_profile.ranges.len(), first_half.len());
    drop(recorder);
    drop(worker_a);

    let partial_counter = Arc::new(S3RequestCounter::default());
    let partial_s3 = Arc::new(open_s3_store(
        &base_cfg,
        Duration::ZERO,
        Some(Arc::clone(&partial_counter)),
    ));
    let worker_b_partial = WorkerDaemonGuard::start("worker-b-partial", partial_s3, 4)
        .expect("start Worker B (partial)");
    let store_partial = worker_b_partial
        .connect_sandbox(JobId::new(32, 1), TENANT_A)
        .expect("connect Worker B (partial)");

    let loaded_partial = BlobProfile::load_from(&store_partial, &partial_profile_id)
        .expect("load partial profile on Worker B");
    let enqueued = store_partial
        .prefetch_blob_profile(&loaded_partial, &workload.tree, None)
        .expect("prefetch partial profile");
    assert_eq!(enqueued, first_half.len());
    worker_b_partial.daemon().wait_prefetch_idle();

    // Prefetched half: 0 S3 GetObject calls.
    let s3_before_first = partial_counter.snapshot();
    read_and_verify_ranges(&store_partial, &workload.tree, &workload.truth, first_half);
    let s3_first_delta = partial_counter.snapshot().since(&s3_before_first);
    assert_eq!(
        s3_first_delta.get(S3Api::GetObject),
        0,
        "prefetched half must hit Worker B local cache with 0 S3 GetObject calls"
    );

    // Remaining half: demand-fetched cleanly from S3, all bytes verified.
    let s3_before_second = partial_counter.snapshot();
    read_and_verify_ranges(&store_partial, &workload.tree, &workload.truth, second_half);
    let s3_second_delta = partial_counter.snapshot().since(&s3_before_second);
    assert!(
        s3_second_delta.get(S3Api::GetObject) >= second_half.len() as u64,
        "unprefetched half must demand-fetch cleanly from S3 (got {})",
        s3_second_delta.get(S3Api::GetObject)
    );
}

// ============================================================================
// 2. Ignored --release 3-trial comparator benchmark (Local MockS3 & Remote S3)
// ============================================================================

struct BenchBackend {
    mode_label: String,
    s3_config: S3Config,
    /// Simulated per-HTTP-request RTT (0 ms for remote S3, `RVISOR_PAGER_RTT_MS` for local MockS3).
    rtt: Duration,
    _mock_s3: Option<MockS3Server>,
    _remote_cleanup: Option<RemotePrefixCleanupGuard>,
}

fn parse_bool_env(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

fn setup_bench_backend() -> BenchBackend {
    if let Ok(endpoint) = env::var("RVISOR_PAGER_S3_ENDPOINT")
        && !endpoint.trim().is_empty()
    {
        let bucket = env::var("RVISOR_PAGER_S3_BUCKET")
            .expect("RVISOR_PAGER_S3_BUCKET must be set when RVISOR_PAGER_S3_ENDPOINT is set");
        let access_key = env::var("RVISOR_PAGER_S3_ACCESS_KEY")
            .expect("RVISOR_PAGER_S3_ACCESS_KEY must be set when RVISOR_PAGER_S3_ENDPOINT is set");
        let secret_key = env::var("RVISOR_PAGER_S3_SECRET_KEY")
            .expect("RVISOR_PAGER_S3_SECRET_KEY must be set when RVISOR_PAGER_S3_ENDPOINT is set");
        let region = env::var("RVISOR_PAGER_S3_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let raw_prefix =
            env::var("RVISOR_PAGER_S3_PREFIX").unwrap_or_else(|_| "rvisor-pager-bench/".to_owned());
        let path_style = parse_bool_env("RVISOR_PAGER_S3_PATH_STYLE", true);
        let session_token = env::var("RVISOR_PAGER_S3_SESSION_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty());

        let base_prefix = if raw_prefix.ends_with('/') {
            raw_prefix
        } else {
            format!("{raw_prefix}/")
        };
        let run_prefix = format!("{base_prefix}{}/", unique_run_hex());

        let mut cfg = S3Config::new(endpoint.trim(), region, bucket, access_key, secret_key);
        cfg.prefix = Some(run_prefix.clone());
        cfg.path_style = path_style;
        cfg.session_token = session_token;
        cfg.connect_timeout = Duration::from_secs(10);
        cfg.io_timeout = Duration::from_secs(60);

        let cleanup_store = open_s3_store(&cfg, Duration::ZERO, None);
        let mode_label = format!(
            "remote-s3 (endpoint={}, bucket={}, prefix={}, path_style={})",
            cfg.endpoint, cfg.bucket, run_prefix, cfg.path_style
        );
        return BenchBackend {
            mode_label,
            s3_config: cfg,
            rtt: Duration::ZERO,
            _mock_s3: None,
            _remote_cleanup: Some(RemotePrefixCleanupGuard {
                store: Some(cleanup_store),
                prefix: run_prefix,
            }),
        };
    }

    let rtt_ms: u64 = env::var("RVISOR_PAGER_RTT_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(15);
    let mock_s3 = MockS3Server::start_with_bucket("cross-host-bench", false)
        .expect("start MockS3Server for bench");
    let cfg = S3Config::new(
        mock_s3.endpoint(),
        "us-east-1",
        "cross-host-bench",
        "AKIAEXAMPLE",
        "SECRETEXAMPLE",
    );
    BenchBackend {
        mode_label: format!("local-mock-s3 (simulated_rtt={rtt_ms}ms)"),
        s3_config: cfg,
        rtt: Duration::from_millis(rtt_ms),
        _mock_s3: Some(mock_s3),
        _remote_cleanup: None,
    }
}

#[test]
#[ignore = "bench: run via cargo test --release -p rvisor-worker-pager --test cross_host_prefetch_bench -- --ignored --nocapture --test-threads=1"]
fn bench_cross_host_pager_cold_vs_profile_prefetch() {
    let backend = setup_bench_backend();
    println!(
        "\n=== M4 CROSS-HOST PAGER COLD-FETCH VS RVBP PROFILE PREFETCH ({BENCH_TRIALS} TRIALS) ==="
    );
    println!("backend          : {}", backend.mode_label);
    println!(
        "workload         : 32 x 512 KiB blobs (16 MiB total), 16 x 256 KiB working set (4 MiB)"
    );
    println!("prefetch_workers : {BENCH_PREFETCH_WORKERS}");

    // Seed 32 x 512 KiB = 16 MiB total into S3 with 0ms artificial delay.
    // Working set: 16 x 256 KiB = 4 MiB scattered across 16 distinct blobs (every second blob).
    let ws_blobs = [30, 0, 16, 4, 24, 2, 20, 8, 28, 6, 18, 12, 26, 10, 22, 14];
    let seed_s3 = open_s3_store(&backend.s3_config, Duration::ZERO, None);
    let workload =
        seed_multi_blob_workload(&seed_s3, 32, 512 * 1024, &ws_blobs, 256 * 1024, 0xBE4C_0004);

    // Worker A runs once to record & upload the tenant-scoped RVBP BlobProfile to S3.
    let worker_a_s3 = Arc::new(open_s3_store(&backend.s3_config, Duration::ZERO, None));
    let worker_a = WorkerDaemonGuard::start("bench-worker-a", worker_a_s3, BENCH_PREFETCH_WORKERS)
        .expect("start Worker A");
    let store_a = worker_a
        .connect_sandbox(JobId::new(100, 1), TENANT_A)
        .expect("connect Worker A");
    let recorder = ProfileRecordingBlobStore::for_function_boot(
        store_a,
        workload.target_blob,
        WORKLOAD_KEY,
        TENANT_A,
    )
    .with_memory_tree(&workload.tree);
    read_and_verify_ranges(
        &recorder,
        &workload.tree,
        &workload.truth,
        &workload.working_set,
    );
    let (profile_blob_id, _profile) = recorder
        .finish_and_store_profile()
        .expect("Worker A persist RVBP profile");
    drop(recorder);
    drop(worker_a);

    let mut cold_times_ms = Vec::with_capacity(BENCH_TRIALS);
    let mut prefetch_total_ms = Vec::with_capacity(BENCH_TRIALS);
    let mut prefetch_phase_ms = Vec::with_capacity(BENCH_TRIALS);
    let mut prefetch_resolve_ms = Vec::with_capacity(BENCH_TRIALS);
    let mut warm_times_ms = Vec::with_capacity(BENCH_TRIALS);

    let mut last_cold_s3 = S3RequestCounts::default();
    let mut last_prefetch_s3 = S3RequestCounts::default();
    let mut last_resolve_s3 = S3RequestCounts::default();
    let mut last_warm_s3 = S3RequestCounts::default();

    for trial in 0..BENCH_TRIALS {
        // --------------------------------------------------------------------
        // Variant 1: Worker B cold (no profile, on-demand)
        // --------------------------------------------------------------------
        let cold_counter = Arc::new(S3RequestCounter::default());
        let cold_s3 = Arc::new(open_s3_store(
            &backend.s3_config,
            backend.rtt,
            Some(Arc::clone(&cold_counter)),
        ));
        let cold_worker = WorkerDaemonGuard::start("bench-b-cold", cold_s3, BENCH_PREFETCH_WORKERS)
            .expect("start cold Worker B");
        let cold_store = cold_worker
            .connect_sandbox(JobId::new(200, trial as u64 + 1), TENANT_A)
            .expect("connect cold Worker B");

        let c0 = cold_counter.snapshot();
        let t0 = Instant::now();
        let cold_bytes = read_and_verify_ranges(
            &cold_store,
            &workload.tree,
            &workload.truth,
            &workload.working_set,
        );
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cold_delta = cold_counter.snapshot().since(&c0);
        assert_eq!(cold_bytes, 4 * 1024 * 1024);
        cold_times_ms.push(cold_ms);
        last_cold_s3 = cold_delta;
        drop(cold_store);
        drop(cold_worker);

        // --------------------------------------------------------------------
        // Variant 2: Worker B cold + RVBP profile prefetch (parallel prefetch + warm resolve)
        // --------------------------------------------------------------------
        let pf_counter = Arc::new(S3RequestCounter::default());
        let pf_s3 = Arc::new(open_s3_store(
            &backend.s3_config,
            backend.rtt,
            Some(Arc::clone(&pf_counter)),
        ));
        let pf_worker = WorkerDaemonGuard::start("bench-b-prefetch", pf_s3, BENCH_PREFETCH_WORKERS)
            .expect("start prefetch Worker B");
        let pf_store = pf_worker
            .connect_sandbox(JobId::new(300, trial as u64 + 1), TENANT_A)
            .expect("connect prefetch Worker B");

        let p0 = pf_counter.snapshot();
        let t_total = Instant::now();
        let loaded_profile = BlobProfile::load_from(&pf_store, &profile_blob_id)
            .expect("load RVBP profile on Worker B");
        pf_store
            .prefetch_blob_profile(&loaded_profile, &workload.tree, None)
            .expect("prefetch RVBP profile");
        pf_worker.daemon().wait_prefetch_idle();
        let pf_ms = t_total.elapsed().as_secs_f64() * 1000.0;

        let p_after_pf = pf_counter.snapshot();
        let t_resolve = Instant::now();
        let pf_bytes = read_and_verify_ranges(
            &pf_store,
            &workload.tree,
            &workload.truth,
            &workload.working_set,
        );
        let res_ms = t_resolve.elapsed().as_secs_f64() * 1000.0;
        let tot_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        let pf_total_delta = pf_counter.snapshot().since(&p0);
        let pf_resolve_delta = pf_counter.snapshot().since(&p_after_pf);

        assert_eq!(pf_bytes, 4 * 1024 * 1024);
        assert_eq!(
            pf_resolve_delta.get(S3Api::GetObject),
            0,
            "post-prefetch resolve must issue 0 S3 GetObject calls"
        );
        prefetch_total_ms.push(tot_ms);
        prefetch_phase_ms.push(pf_ms);
        prefetch_resolve_ms.push(res_ms);
        last_prefetch_s3 = pf_total_delta;
        last_resolve_s3 = pf_resolve_delta;
        drop(pf_store);

        // --------------------------------------------------------------------
        // Variant 3: Worker B warm cache (local hit via fresh sandbox session)
        // --------------------------------------------------------------------
        let warm_store = pf_worker
            .connect_sandbox(JobId::new(400, trial as u64 + 1), TENANT_A)
            .expect("connect warm Worker B sandbox");
        let w0 = pf_counter.snapshot();
        let t_warm = Instant::now();
        let warm_bytes = read_and_verify_ranges(
            &warm_store,
            &workload.tree,
            &workload.truth,
            &workload.working_set,
        );
        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        let warm_delta = pf_counter.snapshot().since(&w0);
        assert_eq!(warm_bytes, 4 * 1024 * 1024);
        assert_eq!(
            warm_delta.get(S3Api::GetObject),
            0,
            "warm local cache hit must issue 0 S3 GetObject calls"
        );
        warm_times_ms.push(warm_ms);
        last_warm_s3 = warm_delta;
        drop(warm_store);
        drop(pf_worker);

        println!(
            "trial {}: cold={:.2}ms | cold+prefetch={:.2}ms (prefetch={:.2}ms + resolve={:.2}ms) | warm={:.2}ms",
            trial + 1,
            cold_ms,
            tot_ms,
            pf_ms,
            res_ms,
            warm_ms
        );
    }

    let (cold_med, cold_min, cold_max) = median_min_max(cold_times_ms);
    let (pf_med, pf_min, pf_max) = median_min_max(prefetch_total_ms);
    let (pf_phase_med, _, _) = median_min_max(prefetch_phase_ms);
    let (pf_res_med, _, _) = median_min_max(prefetch_resolve_ms);
    let (warm_med, warm_min, warm_max) = median_min_max(warm_times_ms);

    let prefetch_speedup = cold_med / pf_med.max(0.001);
    let warm_speedup = cold_med / warm_med.max(0.001);

    println!(
        "\n{:<42} | {:>24} | {:>9} | S3 requests",
        "variant", "wall_ms med [min..max]", "speedup"
    );
    println!("{:-<42}-+-{:-<24}-+-{:-<9}-+-{:-<36}", "", "", "", "");
    println!(
        "{:<42} | {:>6.2} [{:>6.2}..{:>6.2}] | {:>8.2}x | {}",
        "Worker B cold (no profile, on-demand)",
        cold_med,
        cold_min,
        cold_max,
        1.0,
        format_s3_counts(last_cold_s3)
    );
    println!(
        "{:<42} | {:>6.2} [{:>6.2}..{:>6.2}] | {:>8.2}x | {} (resolve: {})",
        "Worker B cold + RVBP profile prefetch",
        pf_med,
        pf_min,
        pf_max,
        prefetch_speedup,
        format_s3_counts(last_prefetch_s3),
        format_s3_counts(last_resolve_s3)
    );
    println!(
        "  (breakdown: parallel prefetch={:.2}ms + warm resolve={:.2}ms)",
        pf_phase_med, pf_res_med
    );
    println!(
        "{:<42} | {:>6.2} [{:>6.2}..{:>6.2}] | {:>8.2}x | {}",
        "Worker B warm cache (local hit)",
        warm_med,
        warm_min,
        warm_max,
        warm_speedup,
        format_s3_counts(last_warm_s3)
    );
}
