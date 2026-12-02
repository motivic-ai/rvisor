#![forbid(unsafe_code)]

//! What the pager cache's fill unit costs: 256 KiB, 4 MiB and one blob (8 MiB), on the
//! production cache behind its store adapter.
//!
//! `cargo bench -p rvisor-worker-pager --bench fill_unit`
//!
//! Each unit runs in its own process (so its peak memory is its own) against an upstream that
//! answers at once and one that charges a delay per request and per byte, a stand-in for a cold
//! remote miss that anyone can run. The upstream counts the payload ranges it is asked for.
//! Every byte returned is checked. `-- --unit <bytes>` runs one unit in this process;
//! `-- --repeats <n>` changes the three repeats.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_BLOB_CAP, DEFAULT_LEAF_SIZE,
    LeafManifest, MemoryStore,
};
use rvisor_protocol::JobId;
use rvisor_worker_pager::{
    CacheConfig, PagerBlobStore, PagerCache, PagerCacheBlobStore, file_charge,
};

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
const PAGE: usize = 4 * KIB;
const UNITS: [usize; 3] = [256 * KIB, 4 * MIB, DEFAULT_BLOB_CAP];
const FULL_BLOBS: usize = 6;
const SHORT_BLOBS: usize = 64;
const SHORT_LEN: usize = 100 * KIB;
/// A packed blob whose last unit is short at every unit size.
const TAIL_LEN: usize = 5 * MIB + 12 * KIB;
const SCATTERED_TOUCHES: usize = 256;
const WAITERS: usize = 8;
/// The delayed upstream: a round trip, and a link of about 250 MB/s.
const DELAY_PER_REQUEST: Duration = Duration::from_millis(5);
const DELAY_NS_PER_BYTE: u64 = 4;

/// An upstream that counts the payload ranges read from it and may charge a delay for each.
struct Upstream {
    inner: MemoryStore,
    delayed: bool,
    requests: AtomicU64,
    bytes: AtomicU64,
    ranges: Mutex<Vec<(BlobId, u64, u64)>>,
}

impl Upstream {
    fn payload(&self, id: &BlobId, offset: u64, len: u64) {
        if id.tag.class() != BlobClass::Data {
            return;
        }
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(len, Ordering::Relaxed);
        self.ranges.lock().unwrap().push((*id, offset, len));
        if self.delayed {
            thread::sleep(DELAY_PER_REQUEST + Duration::from_nanos(len * DELAY_NS_PER_BYTE));
        }
    }

    /// `(requests, bytes, bytes asked for more than once)` since the last call.
    fn take(&self) -> (u64, u64, u64) {
        let mut ranges = std::mem::take(&mut *self.ranges.lock().unwrap());
        ranges.sort_unstable_by_key(|(id, offset, _)| (id.digest, *offset));
        let (mut again, mut last): (u64, Option<(BlobId, u64)>) = (0, None);
        for (id, offset, len) in ranges {
            let end = offset + len;
            match last {
                Some((prev, covered)) if prev == id => {
                    again += covered.min(end).saturating_sub(offset);
                    last = Some((id, covered.max(end)));
                }
                _ => last = Some((id, end)),
            }
        }
        (
            self.requests.swap(0, Ordering::Relaxed),
            self.bytes.swap(0, Ordering::Relaxed),
            again,
        )
    }
}

impl BlobStore for Upstream {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let data = self.inner.get(id)?;
        self.payload(id, 0, data.len() as u64);
        Ok(data)
    }
    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let data = self.inner.get_range(id, offset, len)?;
        self.payload(id, offset, data.len() as u64);
        Ok(data)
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

impl PagerBlobStore for Upstream {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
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

struct Blob {
    id: BlobId,
    bytes: Arc<Vec<u8>>,
}

fn blob(upstream: &Upstream, seed: u64, len: usize) -> Blob {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let bytes: Vec<u8> = (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    let (id, manifest) =
        LeafManifest::compute(BlobClass::Data, &bytes, DEFAULT_LEAF_SIZE).expect("manifest");
    upstream.inner.put(&id, &bytes).expect("put");
    upstream
        .inner
        .put_leaf_manifest_sidecar(&id, &manifest)
        .expect("sidecar");
    Blob {
        id,
        bytes: Arc::new(bytes),
    }
}

struct Fixture {
    upstream: Arc<Upstream>,
    full: Vec<Blob>,
    short: Vec<Blob>,
    tail: Blob,
}

fn fixture(delayed: bool) -> Fixture {
    let upstream = Arc::new(Upstream {
        inner: MemoryStore::new(),
        delayed,
        requests: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        ranges: Mutex::new(Vec::new()),
    });
    Fixture {
        full: (0..FULL_BLOBS)
            .map(|i| blob(&upstream, 1 + i as u64, DEFAULT_BLOB_CAP))
            .collect(),
        short: (0..SHORT_BLOBS)
            .map(|i| blob(&upstream, 1000 + i as u64, SHORT_LEN))
            .collect(),
        tail: blob(&upstream, 5000, TAIL_LEN),
        upstream,
    }
}

/// A fresh cache with room for everything, so no row measures eviction.
fn open(fx: &Fixture, dir: &Path, unit: usize, label: &str) -> PagerCacheBlobStore {
    let mut config = CacheConfig::new(dir.join(label));
    config.fetch_unit_bytes = unit;
    config.max_cache_bytes = 8 << 30;
    let cache = PagerCache::open(config, Arc::clone(&fx.upstream) as Arc<dyn PagerBlobStore>)
        .expect("open cache");
    PagerCacheBlobStore::new(Arc::new(cache), JobId::new(1, 1))
}

fn read(store: &PagerCacheBlobStore, blob: &Blob, offset: usize, len: usize) {
    let got = store
        .get_range(&blob.id, offset as u64, len)
        .expect("get_range");
    assert!(
        got[..] == blob.bytes[offset..offset + len],
        "bytes differ at {offset}"
    );
}

/// One read: a blob, an offset in it and a length.
type Touch<'a> = (&'a Blob, usize, usize);

/// What one pass asked of the upstream and how long it took.
#[derive(Clone, Copy, Default)]
struct Pass {
    requests: u64,
    upstream_bytes: u64,
    asked_again: u64,
    returned: u64,
    distinct: u64,
    first_ms: f64,
    total_ms: f64,
    p95_ms: f64,
}

/// Runs `touches` in order, timing each.
fn pass(store: &PagerCacheBlobStore, fx: &Fixture, touches: &[Touch<'_>]) -> Pass {
    fx.upstream.take();
    let mut each = Vec::with_capacity(touches.len());
    let mut pages = BTreeSet::new();
    let started = Instant::now();
    for &(blob, offset, len) in touches {
        let t = Instant::now();
        read(store, blob, offset, len);
        each.push(t.elapsed().as_secs_f64() * 1e3);
        for page in offset / PAGE..(offset + len).div_ceil(PAGE) {
            pages.insert((blob.id.digest, page));
        }
    }
    let total_ms = started.elapsed().as_secs_f64() * 1e3;
    let (requests, upstream_bytes, asked_again) = fx.upstream.take();
    let first_ms = each.first().copied().unwrap_or(0.0);
    each.sort_by(f64::total_cmp);
    Pass {
        requests,
        upstream_bytes,
        asked_again,
        returned: touches.iter().map(|t| t.2 as u64).sum(),
        distinct: (pages.len() * PAGE) as u64,
        first_ms,
        total_ms,
        p95_ms: each[(each.len() * 95 / 100).min(each.len() - 1)],
    }
}

/// `threads` readers released together, each making its one touch on a cold cache.
fn together(store: &PagerCacheBlobStore, fx: &Fixture, touches: &[(&Blob, usize)]) -> Pass {
    fx.upstream.take();
    let before = store.cache().stats().inflight_coalesced;
    let barrier = Barrier::new(touches.len());
    let started = Instant::now();
    thread::scope(|scope| {
        for &(blob, offset) in touches {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                read(store, blob, offset, PAGE);
            });
        }
    });
    let total_ms = started.elapsed().as_secs_f64() * 1e3;
    let (requests, upstream_bytes, asked_again) = fx.upstream.take();
    Pass {
        requests,
        upstream_bytes,
        asked_again,
        returned: (touches.len() * PAGE) as u64,
        // Reused for the count of waiters that joined a fill already in flight.
        distinct: store.cache().stats().inflight_coalesced - before,
        first_ms: total_ms,
        total_ms,
        p95_ms: total_ms,
    }
}

fn spread(values: &mut [f64]) -> String {
    values.sort_by(f64::total_cmp);
    format!(
        "{:.2} ({:.2}-{:.2})",
        values[values.len() / 2],
        values[0],
        values[values.len() - 1]
    )
}

fn report(unit: usize, upstream: &str, row: &str, passes: &[Pass], waiters: bool) {
    let p = passes[0];
    // Counts are the same in every repeat; a difference is a finding, not noise.
    let steady = passes.iter().all(|q| {
        (q.requests, q.upstream_bytes, q.asked_again)
            == (p.requests, p.upstream_bytes, p.asked_again)
    });
    let ms = |f: fn(&Pass) -> f64| spread(&mut passes.iter().map(f).collect::<Vec<_>>());
    let tail = if waiters {
        format!("joined_in_flight={}", p.distinct)
    } else {
        format!(
            "distinct_bytes={} upstream_over_distinct={:.2} first_ms={} p95_ms={}",
            p.distinct,
            p.upstream_bytes as f64 / p.distinct.max(1) as f64,
            ms(|q| q.first_ms),
            ms(|q| q.p95_ms)
        )
    };
    println!(
        "unit={unit} upstream={upstream} row={row} requests={} upstream_bytes={} asked_again_bytes={} returned_bytes={} counts_same_in_every_repeat={steady} total_ms={} {tail}",
        p.requests,
        p.upstream_bytes,
        p.asked_again,
        p.returned,
        ms(|q| q.total_ms),
    );
}

fn run_unit(unit: usize, repeats: usize, dir: &Path) {
    let mut state = 0x1234_5678_9abc_def0u64;
    // The offsets of the orchestrator's diagnostic on #1980.
    let scattered: Vec<usize> = (0..SCATTERED_TOUCHES)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 16) % ((FULL_BLOBS * DEFAULT_BLOB_CAP / PAGE) as u64)) as usize
        })
        .collect();

    for (upstream, delayed) in [("instant", false), ("delayed", true)] {
        let fx = fixture(delayed);
        let dense: Vec<Touch<'_>> = fx
            .full
            .iter()
            .flat_map(|b| (0..DEFAULT_BLOB_CAP / MIB).map(move |i| (b, i * MIB, MIB)))
            .collect();
        let sparse: Vec<Touch<'_>> = scattered
            .iter()
            .map(|page| {
                let at = page * PAGE;
                (&fx.full[at / DEFAULT_BLOB_CAP], at % DEFAULT_BLOB_CAP, PAGE)
            })
            .collect();
        // The last page of one blob and the first of the next: adjacent extents, two blobs.
        let seams: Vec<Touch<'_>> = fx
            .full
            .windows(2)
            .flat_map(|w| [(&w[0], DEFAULT_BLOB_CAP - PAGE, PAGE), (&w[1], 0, PAGE)])
            .collect();
        let short: Vec<Touch<'_>> = fx.short.iter().map(|b| (b, 0, SHORT_LEN)).collect();
        // A read inside a packed blob at an offset that is no unit's start, then its short end.
        let tail = [
            (&fx.tail, 3 * MIB + 7 * PAGE, 3 * PAGE),
            (&fx.tail, TAIL_LEN - 2 * PAGE, 2 * PAGE),
        ];

        let rows: [(&str, &[Touch<'_>]); 5] = [
            ("dense_48mib", &dense),
            ("scattered_256_pages", &sparse),
            ("seams_between_blobs", &seams),
            ("short_blobs_64x100kib", &short),
            ("inside_and_tail_of_short_last_unit", &tail),
        ];
        for (row, touches) in rows {
            let mut first = Vec::new();
            let mut second = Vec::new();
            for repeat in 0..repeats {
                let store = open(&fx, dir, unit, &format!("{upstream}-{row}-{repeat}"));
                first.push(pass(&store, &fx, touches));
                second.push(pass(&store, &fx, touches));
                if row == "short_blobs_64x100kib" && repeat == 0 {
                    println!(
                        "unit={unit} upstream={upstream} row={row}_charge stored_bytes={} cache_accounted_bytes={} job_charge_bytes={}",
                        SHORT_BLOBS * SHORT_LEN,
                        store.cache().stats().accounted_bytes,
                        SHORT_BLOBS as u64 * file_charge(SHORT_LEN as u64, unit as u64)
                    );
                }
            }
            report(unit, upstream, row, &first, false);
            report(unit, upstream, &format!("{row}_again"), &second, false);
        }

        let one = &fx.full[0];
        let waiters: [(&str, Vec<(&Blob, usize)>); 3] = [
            ("waiters_same_page", vec![(one, 5 * PAGE); WAITERS]),
            (
                "waiters_pages_of_one_256kib",
                (0..WAITERS).map(|i| (one, i * PAGE)).collect(),
            ),
            (
                "waiters_pages_1mib_apart",
                (0..WAITERS).map(|i| (one, i * MIB)).collect(),
            ),
        ];
        for (row, touches) in &waiters {
            let passes: Vec<Pass> = (0..repeats)
                .map(|repeat| {
                    let store = open(&fx, dir, unit, &format!("{upstream}-{row}-{repeat}"));
                    together(&store, &fx, touches)
                })
                .collect();
            report(unit, upstream, row, &passes, true);
        }
    }
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .map_or("unknown", str::trim);
    println!("unit={unit} peak_rss_of_the_process={peak}");
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut unit, mut repeats) = (None, 3usize);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--unit" => unit = args.next().and_then(|s| s.parse().ok()),
            "--repeats" => repeats = args.next().and_then(|s| s.parse().ok()).unwrap_or(3),
            _ => {}
        }
    }
    let dir: PathBuf =
        std::env::temp_dir().join(format!("rvisor-fill-unit-{}", std::process::id()));
    if let Some(unit) = unit {
        fs::create_dir_all(&dir).expect("create bench directory");
        run_unit(unit, repeats.max(1), &dir);
        let _ = fs::remove_dir_all(&dir);
        return;
    }
    println!(
        "delayed upstream: {} ms per request and {DELAY_NS_PER_BYTE} ns per byte; repeats={repeats}; times are median (min-max) ms",
        DELAY_PER_REQUEST.as_millis()
    );
    let exe = std::env::current_exe().expect("current exe");
    for unit in UNITS {
        let status = Command::new(&exe)
            .args([
                "--unit",
                &unit.to_string(),
                "--repeats",
                &repeats.to_string(),
            ])
            .status()
            .expect("run one unit");
        assert!(status.success(), "unit {unit} failed");
    }
}
