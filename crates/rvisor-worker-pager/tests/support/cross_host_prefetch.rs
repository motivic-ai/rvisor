use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_LEAF_SIZE, ExtentTree, HttpRequest,
    HttpResponse, HttpTransport, IndexEnvelope, IndexKind, LeafManifest, PlainHttpTransport,
    RustlsHttpTransport, S3Api, S3Config, S3RequestCounter, S3RequestCounts, S3Store, hash_data,
    hex_encode,
};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};
use rvisor_worker_pager::{
    PagerBlobStore, PagerClient, PagerClientBlobStore, PagerConfig, PagerDaemon, PagerError,
    SandboxRegistration,
};

pub const TENANT_A: TenantId = 1001;
pub const TENANT_B: TenantId = 2002;
pub const WORKLOAD_KEY: &str = "fn:cross-host-cold-start";
pub const BENCH_TRIALS: usize = 3;
pub const BENCH_PREFETCH_WORKERS: usize = 8;

/// RAII temporary directory isolated per test process and atomic sequence number.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-cross-host-pager-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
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
pub struct WorkerDaemonGuard {
    pub daemon: PagerDaemon,
    pub sock_path: PathBuf,
    pub _tmp: TempDir,
}

impl WorkerDaemonGuard {
    pub fn start(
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

    pub fn daemon(&self) -> &PagerDaemon {
        &self.daemon
    }

    pub fn connect_sandbox(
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
pub struct DelayedTransport {
    pub inner: Arc<dyn HttpTransport>,
    pub rtt: Duration,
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
pub struct SidecarSeedStore<'a>(pub &'a S3Store);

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
pub struct RemotePrefixCleanupGuard {
    pub store: Option<S3Store>,
    pub prefix: String,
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
pub fn fill_pattern(len: usize, seed: u64) -> Vec<u8> {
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
pub fn unique_run_hex() -> String {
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
pub struct SeededWorkload {
    pub truth: Vec<u8>,
    pub tree: ExtentTree,
    pub target_blob: BlobId,
    /// `(guest_offset, len)` ranges spanning non-contiguous 256 KiB fetch units across distinct
    /// 512 KiB backing blobs.
    pub working_set: Vec<(u64, u64)>,
}

pub fn seed_multi_blob_workload(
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
pub fn read_and_verify_ranges<S: BlobStore>(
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

pub fn build_http_transport(endpoint: &str, rtt: Duration) -> Arc<dyn HttpTransport> {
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

pub fn open_s3_store(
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

pub fn format_s3_counts(c: S3RequestCounts) -> String {
    format!(
        "GET={} HEAD={} PUT={} (total={})",
        c.get(S3Api::GetObject),
        c.get(S3Api::HeadObject),
        c.get(S3Api::PutObject),
        c.total()
    )
}

pub fn median_min_max(mut vals: Vec<f64>) -> (f64, f64, f64) {
    vals.sort_by(|a, b| a.total_cmp(b));
    let min = vals[0];
    let max = *vals.last().expect("non-empty");
    let med = vals[vals.len() / 2];
    (med, min, max)
}

// ============================================================================
// 1. Default (non-ignored) smoke & correctness tests (< 2s total)
// ============================================================================
