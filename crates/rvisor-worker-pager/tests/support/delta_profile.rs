use std::fs;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobError, BlobId, BlobMeta, BlobStore, ExtentSource, ExtentTree, HttpRequest, HttpResponse,
    HttpTransport, PlainHttpTransport,
};
use rvisor_protocol::JobId;
use rvisor_worker_pager::{PagerBlobStore, PagerCache, PlainBlobStore};

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rv-i100-pager-{label}-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp dir");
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

/// Counting + latency-injecting `HttpTransport` wrapping `PlainHttpTransport` for realistic
/// object-store RTT measurements without mocking away HTTP/SigV4/S3 framing.
pub struct DelayedCountingTransport {
    pub inner: PlainHttpTransport,
    pub rtt: Duration,
    pub requests: Arc<AtomicU64>,
}

impl HttpTransport for DelayedCountingTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if !self.rtt.is_zero() {
            thread::sleep(self.rtt);
        }
        self.inner.send(req)
    }
}

/// Counting `BlobStore` wrapper measuring exact upstream `get`/`get_range`/`head` counts on local
/// disk or S3 backends.
pub struct CountingPagerStore<S: BlobStore> {
    pub inner: PlainBlobStore<S>,
    pub reads: Arc<AtomicU64>,
}

impl<S: BlobStore> CountingPagerStore<S> {
    pub fn new(inner: S) -> (Self, Arc<AtomicU64>) {
        let reads = Arc::new(AtomicU64::new(0));
        (
            Self {
                inner: PlainBlobStore(inner),
                reads: Arc::clone(&reads),
            },
            reads,
        )
    }
}

impl<S: BlobStore> BlobStore for CountingPagerStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(
        &self,
        class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

impl<S: BlobStore> PagerBlobStore for CountingPagerStore<S> {}

pub fn fill_pseudo(buf: &mut [u8], seed: u64) {
    let mut s = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for (i, b) in buf.iter_mut().enumerate() {
        if i % 8 == 0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
        }
        *b = ((s >> ((i & 7) * 8)) & 0xff) as u8;
    }
}

pub fn median_f64(mut vals: Vec<f64>) -> (f64, f64, f64) {
    vals.sort_by(|a, b| a.total_cmp(b));
    let min = vals[0];
    let max = *vals.last().unwrap();
    let mid = vals[vals.len() / 2];
    (min, mid, max)
}

/// Fault a working set of logical `(guest_offset, len)` ranges through `PagerCache` against `tree`
/// and return `(elapsed_ms, upstream_reads, bytes_verified)`.
pub fn fault_working_set_via_cache(
    cache: &PagerCache,
    job_id: JobId,
    tree: &ExtentTree,
    working_set: &[(u64, u64)],
    reads_counter: &AtomicU64,
) -> (f64, u64, u64) {
    let r0 = reads_counter.load(Ordering::Relaxed);
    let t0 = Instant::now();
    let mut total_bytes = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    for &(off, len) in working_set {
        let runs = tree.resolve_range(off, len).unwrap();
        for run in runs {
            if let ExtentSource::Blob {
                blob_id,
                blob_offset,
            } = run.source
            {
                let mut done = 0u64;
                while done < run.len {
                    let b_off = u64::from(blob_offset) + done;
                    let want = (run.len - done).min(buf.len() as u64);
                    let res = cache.resolve(job_id, blob_id, b_off, want).unwrap();
                    res.file
                        .read_exact_at(&mut buf[..want as usize], b_off)
                        .unwrap();
                    done += want;
                    total_bytes += want;
                }
            }
        }
    }
    let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let r1 = reads_counter.load(Ordering::Relaxed);
    (dt_ms, r1 - r0, total_bytes)
}
