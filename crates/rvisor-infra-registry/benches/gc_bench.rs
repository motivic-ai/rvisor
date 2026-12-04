#![forbid(unsafe_code)]

//! Reproducible head-to-head release benchmarks comparing the existing grace-period +
//! versioned-delete / unversioned-reservation collector (`GarbageCollector`) against the
//! sweep-to-staging-tier collector (`StagingGarbageCollector`, Issue #62).
//!
//! Run in release mode (3 back-to-back runs in one invocation):
//! ```sh
//! cargo bench -p rvisor-infra-registry --bench gc_bench
//! ```
//!
//! Optional positional arguments filter which benchmarks run by substring (e.g.
//! `cargo bench -p rvisor-infra-registry --bench gc_bench -- sweep_cost`). Under
//! `debug_assertions`, blob counts, lookup counts, and injected RTT scale down so debug runs
//! verify every benchmark path cleanly in ~1–2 seconds.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, HttpRequest, HttpResponse, HttpTransport,
    IndexEnvelope, IndexKind, LocalDirStore, MockS3Server, PlainHttpTransport, S3Config, S3Store,
    hash_data,
};
use rvisor_infra_registry::{
    FreshnessExistenceCache, GarbageCollector, GcConfig, InMemoryLiveRootSource,
    InMemoryVolumeRootSource, LocalStagingTier, ManifestRegistry, ManualClock, StagingBlobStore,
    StagingGarbageCollector, StagingGcConfig, StoreStagingTier, SystemClock, upload_with_dedupe,
};

// -----------------------------------------------------------------------------
// Isolation, Stats & Deterministic Payload Helpers
// -----------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-gc-bench-{prefix}-{pid}-{seq}"));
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

fn repeats() -> usize {
    if cfg!(debug_assertions) { 1 } else { 3 }
}

fn mode_label() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

fn make_blob_payload(seed: u64, size: usize) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    let mut s = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1);
    let (chunks, rem) = buf.as_chunks_mut::<8>();
    for chunk in chunks {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        *chunk = z.to_le_bytes();
    }
    let tail = s.to_le_bytes();
    for (dst, &src) in rem.iter_mut().zip(tail.iter()) {
        *dst = src;
    }
    buf
}

fn spread_ms(samples: &[Duration]) -> (f64, f64, f64) {
    let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    ms.sort_by(f64::total_cmp);
    (ms[0], ms[ms.len() / 2], ms[ms.len() - 1])
}

fn spread_us_per_op(samples: &[Duration], ops: usize) -> (f64, f64, f64) {
    let denom = ops.max(1) as f64;
    let mut us: Vec<f64> = samples
        .iter()
        .map(|d| (d.as_secs_f64() * 1_000_000.0) / denom)
        .collect();
    us.sort_by(f64::total_cmp);
    (us[0], us[us.len() / 2], us[us.len() - 1])
}

// -----------------------------------------------------------------------------
// Unversioned Wrapper & Counting/Latency HTTP Transport
// -----------------------------------------------------------------------------

struct UnversionedLocal {
    inner: Arc<LocalDirStore>,
}

impl BlobStore for UnversionedLocal {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let mut m = self.inner.put(id, data)?;
        m.version_id = None;
        Ok(m)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }
    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }
    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        Ok(self.inner.head(id)?.map(|mut m| {
            m.version_id = None;
            m
        }))
    }
    fn delete(&self, id: &BlobId, _expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, None)
    }
    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let mut items = self.inner.list(class)?;
        for (_, m) in &mut items {
            m.version_id = None;
        }
        Ok(items)
    }
}

#[derive(Copy, Clone, Debug, Default)]
struct TransportStats {
    total_reqs: u64,
    list_reqs: u64,
    get_reqs: u64,
    head_reqs: u64,
    put_reqs: u64,
    delete_reqs: u64,
    wire_bytes: u64,
}

impl TransportStats {
    fn add(self, other: Self) -> Self {
        Self {
            total_reqs: self.total_reqs + other.total_reqs,
            list_reqs: self.list_reqs + other.list_reqs,
            get_reqs: self.get_reqs + other.get_reqs,
            head_reqs: self.head_reqs + other.head_reqs,
            put_reqs: self.put_reqs + other.put_reqs,
            delete_reqs: self.delete_reqs + other.delete_reqs,
            wire_bytes: self.wire_bytes + other.wire_bytes,
        }
    }

    fn wire_mib(self) -> f64 {
        (self.wire_bytes as f64) / (1024.0 * 1024.0)
    }
}

/// Wraps [`PlainHttpTransport`] to count exact HTTP methods, payload bytes, and inject
/// deterministic per-request RTT latency without changing S3 protocol logic.
struct LatencyCountingTransport {
    inner: PlainHttpTransport,
    rtt_us: AtomicU64,
    total_reqs: AtomicU64,
    list_reqs: AtomicU64,
    get_reqs: AtomicU64,
    head_reqs: AtomicU64,
    put_reqs: AtomicU64,
    delete_reqs: AtomicU64,
    wire_bytes: AtomicU64,
}

impl LatencyCountingTransport {
    fn new() -> Self {
        Self {
            inner: PlainHttpTransport::default(),
            rtt_us: AtomicU64::new(0),
            total_reqs: AtomicU64::new(0),
            list_reqs: AtomicU64::new(0),
            get_reqs: AtomicU64::new(0),
            head_reqs: AtomicU64::new(0),
            put_reqs: AtomicU64::new(0),
            delete_reqs: AtomicU64::new(0),
            wire_bytes: AtomicU64::new(0),
        }
    }

    fn set_rtt_us(&self, us: u64) {
        self.rtt_us.store(us, Ordering::Relaxed);
    }

    fn reset(&self) {
        self.total_reqs.store(0, Ordering::Relaxed);
        self.list_reqs.store(0, Ordering::Relaxed);
        self.get_reqs.store(0, Ordering::Relaxed);
        self.head_reqs.store(0, Ordering::Relaxed);
        self.put_reqs.store(0, Ordering::Relaxed);
        self.delete_reqs.store(0, Ordering::Relaxed);
        self.wire_bytes.store(0, Ordering::Relaxed);
    }

    fn snapshot(&self) -> TransportStats {
        TransportStats {
            total_reqs: self.total_reqs.load(Ordering::Relaxed),
            list_reqs: self.list_reqs.load(Ordering::Relaxed),
            get_reqs: self.get_reqs.load(Ordering::Relaxed),
            head_reqs: self.head_reqs.load(Ordering::Relaxed),
            put_reqs: self.put_reqs.load(Ordering::Relaxed),
            delete_reqs: self.delete_reqs.load(Ordering::Relaxed),
            wire_bytes: self.wire_bytes.load(Ordering::Relaxed),
        }
    }
}

impl HttpTransport for LatencyCountingTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        let rtt = self.rtt_us.load(Ordering::Relaxed);
        if rtt > 0 {
            thread::sleep(Duration::from_micros(rtt));
        }
        self.total_reqs.fetch_add(1, Ordering::Relaxed);
        match req.method.as_str() {
            "GET" => {
                if req.target.contains("list-type=2") || req.target.contains("versions") {
                    self.list_reqs.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.get_reqs.fetch_add(1, Ordering::Relaxed);
                }
            }
            "HEAD" => {
                self.head_reqs.fetch_add(1, Ordering::Relaxed);
            }
            "PUT" => {
                self.put_reqs.fetch_add(1, Ordering::Relaxed);
            }
            "DELETE" => {
                self.delete_reqs.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        let tx = req.body.len() as u64;
        let resp = self.inner.send(req)?;
        let rx = resp.body.len() as u64;
        self.wire_bytes.fetch_add(tx + rx, Ordering::Relaxed);
        Ok(resp)
    }
}

fn make_s3(
    server: &MockS3Server,
    bucket: &str,
    versioned: bool,
    transport: Arc<LatencyCountingTransport>,
) -> Arc<S3Store> {
    let mut cfg = S3Config::new(
        server.endpoint(),
        "us-east-1",
        bucket,
        "bench-ak",
        "bench-sk",
    );
    cfg.versioned = versioned;
    Arc::new(S3Store::with_transport(cfg, transport).expect("create S3Store"))
}

fn populate_live_and_dead(
    store: &dyn BlobStore,
    live_blobs: &[(BlobId, Vec<u8>)],
    dead_blobs: &[(BlobId, Vec<u8>)],
) -> BlobId {
    let mut live_ids = Vec::with_capacity(live_blobs.len());
    for (id, bytes) in live_blobs {
        store.put(id, bytes).expect("put live");
        live_ids.push(*id);
    }
    for (id, bytes) in dead_blobs {
        store.put(id, bytes).expect("put dead");
    }
    let env = IndexEnvelope::new(IndexKind::Manifest, live_ids, b"bench-manifest".to_vec());
    let (manifest_id, _) = store.put_index(&env).expect("put manifest");
    manifest_id
}

// -----------------------------------------------------------------------------
// Dimension 1: Sweep Cost (LocalDirStore + MockS3Server 0 ms & 2 ms RTT)
// -----------------------------------------------------------------------------

fn bench_1_sweep_cost() {
    let runs = repeats();
    let (live_64k, dead_64k) = if cfg!(debug_assertions) {
        (20usize, 10usize)
    } else {
        (1_000usize, 500usize)
    };
    let (live_1m, dead_1m) = if cfg!(debug_assertions) {
        (6usize, 4usize)
    } else {
        (100usize, 100usize)
    };
    let rtt_2ms_us: u64 = if cfg!(debug_assertions) { 0 } else { 2_000 };

    println!(
        "\n=== 1. SWEEP COST ({}, {} back-to-back runs) ===",
        mode_label(),
        runs
    );

    let live_blobs_64k: Vec<(BlobId, Vec<u8>)> = (0..live_64k)
        .map(|i| {
            let b = make_blob_payload(100_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let dead_blobs_64k: Vec<(BlobId, Vec<u8>)> = (0..dead_64k)
        .map(|i| {
            let b = make_blob_payload(200_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();

    let live_blobs_1m: Vec<(BlobId, Vec<u8>)> = (0..live_1m)
        .map(|i| {
            let b = make_blob_payload(300_000 + i as u64, 1024 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let dead_blobs_1m: Vec<(BlobId, Vec<u8>)> = (0..dead_1m)
        .map(|i| {
            let b = make_blob_payload(400_000 + i as u64, 1024 * 1024);
            (hash_data(&b), b)
        })
        .collect();

    // --- 1a & 1b: LocalDirStore (64 KiB and 1 MiB) ---
    for (label, live_set, dead_set) in [
        (
            format!("LocalDirStore: {live_64k} live + {dead_64k} condemned x 64 KiB"),
            &live_blobs_64k,
            &dead_blobs_64k,
        ),
        (
            format!("LocalDirStore: {live_1m} live + {dead_1m} condemned x 1 MiB"),
            &live_blobs_1m,
            &dead_blobs_1m,
        ),
    ] {
        println!("\n--- 1a. {label} ---");
        println!(
            "{:<38} | {:>28} | {:>10}",
            "collector / phase", "wall ms (min / med / max)", "reclaimed"
        );

        let mut cur_ver_durs = Vec::with_capacity(runs);
        let mut cur_unv_durs = Vec::with_capacity(runs);
        let mut stg_ren_p1 = Vec::with_capacity(runs);
        let mut stg_ren_p2 = Vec::with_capacity(runs);
        let mut stg_ren_tot = Vec::with_capacity(runs);
        let mut stg_cpy_p1 = Vec::with_capacity(runs);
        let mut stg_cpy_p2 = Vec::with_capacity(runs);
        let mut stg_cpy_tot = Vec::with_capacity(runs);

        for _ in 0..runs {
            // Current (versioned LocalDirStore)
            {
                let dir = TempDir::new("swp-l-ver");
                let store = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
                let manifest = populate_live_and_dead(&*store, live_set, dead_set);
                let now = SystemClock::current_unix_ms() + 100_000;
                let clock = Arc::new(ManualClock::new(now));
                let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
                reg.register_template("t", manifest, 1).unwrap();
                let gc = GarbageCollector::new(
                    GcConfig::new(10_000, 5_000, 1_000, 20_000).unwrap(),
                    reg,
                    store,
                    Arc::new(InMemoryLiveRootSource::new()),
                    Arc::new(InMemoryVolumeRootSource::new()),
                    clock,
                )
                .unwrap();
                let t0 = Instant::now();
                let rep = gc.collect().unwrap();
                cur_ver_durs.push(t0.elapsed());
                assert_eq!(rep.deleted_count, dead_set.len());
            }

            // Current (unversioned LocalDirStore)
            {
                let dir = TempDir::new("swp-l-unv");
                let raw = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
                let store = Arc::new(UnversionedLocal { inner: raw });
                let manifest = populate_live_and_dead(&*store, live_set, dead_set);
                let now = SystemClock::current_unix_ms() + 100_000;
                let clock = Arc::new(ManualClock::new(now));
                let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
                reg.register_template("t", manifest, 1).unwrap();
                let gc = GarbageCollector::new(
                    GcConfig::new(10_000, 5_000, 1_000, 20_000).unwrap(),
                    reg,
                    store,
                    Arc::new(InMemoryLiveRootSource::new()),
                    Arc::new(InMemoryVolumeRootSource::new()),
                    clock,
                )
                .unwrap();
                let t0 = Instant::now();
                let rep = gc.collect().unwrap();
                cur_unv_durs.push(t0.elapsed());
                assert_eq!(rep.deleted_count, dead_set.len());
            }

            // Staging (LocalStagingTier atomic rename)
            {
                let dir = TempDir::new("swp-l-ren");
                let main_s = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
                let stg_s = Arc::new(LocalDirStore::open(dir.path().join("s")).unwrap());
                let manifest = populate_live_and_dead(&*main_s, live_set, dead_set);
                let now = SystemClock::current_unix_ms() + 100_000;
                let clock = Arc::new(ManualClock::new(now));
                let tier = Arc::new(LocalStagingTier::with_clock(main_s, stg_s, clock.clone()));
                let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
                reg.register_template("t", manifest, 1).unwrap();
                let cfg = StagingGcConfig::new(0, 5_000, 1_000, 0, 10_000).unwrap();
                let gc = StagingGarbageCollector::new(
                    cfg.clone(),
                    reg,
                    tier,
                    Arc::new(InMemoryLiveRootSource::new()),
                    Arc::new(InMemoryVolumeRootSource::new()),
                    clock.clone(),
                )
                .unwrap();

                let t1 = Instant::now();
                let r1 = gc.collect().unwrap();
                let d1 = t1.elapsed();
                assert_eq!(r1.condemned_count, dead_set.len());
                assert_eq!(r1.purged_count, 0);

                clock.advance(cfg.staging_grace_ms + 5_000);
                let t2 = Instant::now();
                let r2 = gc.collect().unwrap();
                let d2 = t2.elapsed();
                assert_eq!(r2.purged_count, dead_set.len());

                stg_ren_p1.push(d1);
                stg_ren_p2.push(d2);
                stg_ren_tot.push(d1 + d2);
            }

            // Staging (StoreStagingTier copy+delete on LocalDirStore)
            {
                let dir = TempDir::new("swp-l-cpy");
                let main_s = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
                let stg_s = Arc::new(LocalDirStore::open(dir.path().join("s")).unwrap());
                let manifest = populate_live_and_dead(&*main_s, live_set, dead_set);
                let now = SystemClock::current_unix_ms() + 100_000;
                let clock = Arc::new(ManualClock::new(now));
                let tier = Arc::new(StoreStagingTier::new(main_s, stg_s));
                let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
                reg.register_template("t", manifest, 1).unwrap();
                let cfg = StagingGcConfig::new(0, 5_000, 1_000, 0, 10_000).unwrap();
                let gc = StagingGarbageCollector::new(
                    cfg.clone(),
                    reg,
                    tier,
                    Arc::new(InMemoryLiveRootSource::new()),
                    Arc::new(InMemoryVolumeRootSource::new()),
                    clock.clone(),
                )
                .unwrap();

                let t1 = Instant::now();
                let r1 = gc.collect().unwrap();
                let d1 = t1.elapsed();
                assert_eq!(r1.condemned_count, dead_set.len());
                assert_eq!(r1.purged_count, 0);

                clock.advance(cfg.staging_grace_ms + 5_000);
                let t2 = Instant::now();
                let r2 = gc.collect().unwrap();
                let d2 = t2.elapsed();
                assert_eq!(r2.purged_count, dead_set.len());

                stg_cpy_p1.push(d1);
                stg_cpy_p2.push(d2);
                stg_cpy_tot.push(d1 + d2);
            }
        }

        for (name, samples, count) in [
            ("current (grace + versioned)", &cur_ver_durs, dead_set.len()),
            (
                "current (grace + unversioned)",
                &cur_unv_durs,
                dead_set.len(),
            ),
            ("staging (Local rename) P1 condemn", &stg_ren_p1, 0),
            (
                "staging (Local rename) P2 purge",
                &stg_ren_p2,
                dead_set.len(),
            ),
            (
                "staging (Local rename) TOTAL P1+P2",
                &stg_ren_tot,
                dead_set.len(),
            ),
            ("staging (Store copy+del) P1 condemn", &stg_cpy_p1, 0),
            (
                "staging (Store copy+del) P2 purge",
                &stg_cpy_p2,
                dead_set.len(),
            ),
            (
                "staging (Store copy+del) TOTAL P1+P2",
                &stg_cpy_tot,
                dead_set.len(),
            ),
        ] {
            let (mn, md, mx) = spread_ms(samples);
            println!("{name:<38} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {count:>10}");
        }
    }

    // --- 1c & 1d: MockS3Server (Versioned & Unversioned, 0 ms & 2 ms RTT, 64 KiB & 1 MiB) ---
    let server = MockS3Server::start().expect("start MockS3Server");
    let transport = Arc::new(LatencyCountingTransport::new());

    for (size_label, live_set, dead_set) in [
        (
            format!("{live_64k} live + {dead_64k} condemned x 64 KiB"),
            &live_blobs_64k,
            &dead_blobs_64k,
        ),
        (
            format!("{live_1m} live + {dead_1m} condemned x 1 MiB"),
            &live_blobs_1m,
            &dead_blobs_1m,
        ),
    ] {
        for rtt_us in [0u64, rtt_2ms_us] {
            if cfg!(debug_assertions) && rtt_us > 0 {
                continue;
            }
            println!(
                "\n--- 1b. MockS3Server ({size_label}, RTT={} ms) ---",
                rtt_us / 1_000
            );
            println!(
                "{:<36} | {:>28} | {:>7} | {:>21} | {:>9}",
                "collector / mode",
                "wall ms (min / med / max)",
                "reqs",
                "L / G / H / P / D",
                "wire MiB"
            );

            for versioned in [true, false] {
                let vtag = if versioned { "ver" } else { "unv" };

                // Current GC on MockS3Server
                let mut cur_durs = Vec::with_capacity(runs);
                let mut cur_stats = TransportStats::default();
                for r in 0..runs {
                    let b = format!("cur-{vtag}-{rtt_us}-{}-{r}", dead_set[0].1.len());
                    server.create_bucket(&b, versioned);
                    let s3 = make_s3(&server, &b, versioned, transport.clone());
                    transport.set_rtt_us(0);
                    let manifest = populate_live_and_dead(&*s3, live_set, dead_set);
                    let now = SystemClock::current_unix_ms() + 100_000;
                    let clock = Arc::new(ManualClock::new(now));
                    let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
                    reg.register_template("t", manifest, 1).unwrap();
                    let gc = GarbageCollector::new(
                        GcConfig::new(10_000, 5_000, 1_000, 20_000).unwrap(),
                        reg,
                        s3,
                        Arc::new(InMemoryLiveRootSource::new()),
                        Arc::new(InMemoryVolumeRootSource::new()),
                        clock,
                    )
                    .unwrap();

                    transport.reset();
                    transport.set_rtt_us(rtt_us);
                    let t0 = Instant::now();
                    let rep = gc.collect().unwrap();
                    cur_durs.push(t0.elapsed());
                    cur_stats = transport.snapshot();
                    transport.set_rtt_us(0);
                    assert_eq!(rep.deleted_count, dead_set.len());
                }
                let (mn, md, mx) = spread_ms(&cur_durs);
                println!(
                    "{:<36} | {:>7.2} / {:>7.2} / {:>7.2} | {:>7} | {:>2}/{:>3}/{:>4}/{:>3}/{:>4} | {:>9.2}",
                    format!("current S3 ({vtag})"),
                    mn,
                    md,
                    mx,
                    cur_stats.total_reqs,
                    cur_stats.list_reqs,
                    cur_stats.get_reqs,
                    cur_stats.head_reqs,
                    cur_stats.put_reqs,
                    cur_stats.delete_reqs,
                    cur_stats.wire_mib()
                );

                // Staging GC on MockS3Server (P1 condemn + P2 purge + Total)
                let mut p1_durs = Vec::with_capacity(runs);
                let mut p2_durs = Vec::with_capacity(runs);
                let mut tot_durs = Vec::with_capacity(runs);
                let mut p1_stats = TransportStats::default();
                let mut p2_stats = TransportStats::default();
                for r in 0..runs {
                    let bm = format!("stgm-{vtag}-{rtt_us}-{}-{r}", dead_set[0].1.len());
                    let bs = format!("stgs-{vtag}-{rtt_us}-{}-{r}", dead_set[0].1.len());
                    server.create_bucket(&bm, versioned);
                    server.create_bucket(&bs, versioned);
                    let s3_m = make_s3(&server, &bm, versioned, transport.clone());
                    let s3_s = make_s3(&server, &bs, versioned, transport.clone());
                    transport.set_rtt_us(0);
                    let manifest = populate_live_and_dead(&*s3_m, live_set, dead_set);
                    let now = SystemClock::current_unix_ms() + 100_000;
                    let clock = Arc::new(ManualClock::new(now));
                    let tier = Arc::new(StoreStagingTier::new(s3_m, s3_s));
                    let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
                    reg.register_template("t", manifest, 1).unwrap();
                    let cfg = StagingGcConfig::new(0, 5_000, 1_000, 0, 10_000).unwrap();
                    let gc = StagingGarbageCollector::new(
                        cfg.clone(),
                        reg,
                        tier,
                        Arc::new(InMemoryLiveRootSource::new()),
                        Arc::new(InMemoryVolumeRootSource::new()),
                        clock.clone(),
                    )
                    .unwrap();

                    transport.reset();
                    transport.set_rtt_us(rtt_us);
                    let t1 = Instant::now();
                    let r1 = gc.collect().unwrap();
                    let d1 = t1.elapsed();
                    p1_stats = transport.snapshot();
                    assert_eq!(r1.condemned_count, dead_set.len());

                    clock.advance(cfg.staging_grace_ms + 5_000);
                    transport.reset();
                    let t2 = Instant::now();
                    let r2 = gc.collect().unwrap();
                    let d2 = t2.elapsed();
                    p2_stats = transport.snapshot();
                    transport.set_rtt_us(0);
                    assert_eq!(r2.purged_count, dead_set.len());

                    p1_durs.push(d1);
                    p2_durs.push(d2);
                    tot_durs.push(d1 + d2);
                }

                let tot_stats = p1_stats.add(p2_stats);
                for (name, durs, st) in [
                    (
                        format!("staging S3 ({vtag}) P1 condemn"),
                        &p1_durs,
                        p1_stats,
                    ),
                    (format!("staging S3 ({vtag}) P2 purge"), &p2_durs, p2_stats),
                    (
                        format!("staging S3 ({vtag}) TOTAL P1+P2"),
                        &tot_durs,
                        tot_stats,
                    ),
                ] {
                    let (mn, md, mx) = spread_ms(durs);
                    println!(
                        "{name:<36} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {:>7} | {:>2}/{:>3}/{:>4}/{:>3}/{:>4} | {:>9.2}",
                        st.total_reqs,
                        st.list_reqs,
                        st.get_reqs,
                        st.head_reqs,
                        st.put_reqs,
                        st.delete_reqs,
                        st.wire_mib()
                    );
                }
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Dimension 2: Fetch Latency (main hit, staging hit + resurrect, true 404 miss)
// -----------------------------------------------------------------------------

fn bench_2_fetch_latency() {
    let runs = repeats();
    let lookups = if cfg!(debug_assertions) {
        20usize
    } else {
        1_000usize
    };
    let res_64k_local = if cfg!(debug_assertions) {
        10usize
    } else {
        500usize
    };
    let res_1m_local = if cfg!(debug_assertions) {
        4usize
    } else {
        100usize
    };
    let res_64k_s3 = if cfg!(debug_assertions) {
        10usize
    } else {
        200usize
    };
    let res_1m_s3 = if cfg!(debug_assertions) {
        4usize
    } else {
        50usize
    };
    let rtt_2ms_us: u64 = if cfg!(debug_assertions) { 0 } else { 2_000 };

    println!(
        "\n=== 2. FETCH LATENCY ({}, {} back-to-back runs) ===",
        mode_label(),
        runs
    );

    let blobs_64k: Vec<(BlobId, Vec<u8>)> = (0..lookups)
        .map(|i| {
            let b = make_blob_payload(500_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let blobs_1m: Vec<(BlobId, Vec<u8>)> = (0..res_1m_local)
        .map(|i| {
            let b = make_blob_payload(600_000 + i as u64, 1024 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let missing_ids: Vec<BlobId> = (0..lookups)
        .map(|i| hash_data(format!("definitely-absent-blob-{i}").as_bytes()))
        .collect();

    // --- 2a. LocalDirStore: main hit (1,000), true 404 miss (1,000) ---
    println!("\n--- 2a. LocalDirStore: main hit & true 404 miss ({lookups} ops) ---");
    println!(
        "{:<42} | {:>28} | {:>22}",
        "operation", "total ms (min / med / max)", "us/op (min/med/max)"
    );

    {
        let dir = TempDir::new("fetch-local");
        let main_s = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
        let stg_s = Arc::new(LocalDirStore::open(dir.path().join("s")).unwrap());
        for (id, bytes) in &blobs_64k {
            main_s.put(id, bytes).unwrap();
        }
        let tier_ren = Arc::new(LocalStagingTier::new(main_s.clone(), stg_s.clone()));
        let store_ren = StagingBlobStore::new(tier_ren);
        let tier_cpy = Arc::new(StoreStagingTier::new(main_s.clone(), stg_s.clone()));
        let store_cpy = StagingBlobStore::new(tier_cpy);

        let mut d_dir_hit = Vec::new();
        let mut d_ren_hit = Vec::new();
        let mut d_cpy_hit = Vec::new();
        let mut d_dir_404_h = Vec::new();
        let mut d_ren_404_h = Vec::new();
        let mut d_dir_404_g = Vec::new();
        let mut d_ren_404_g = Vec::new();

        for _ in 0..runs {
            let t0 = Instant::now();
            for (id, _) in &blobs_64k {
                assert_eq!(main_s.get(id).unwrap().len(), 64 * 1024);
            }
            d_dir_hit.push(t0.elapsed());

            let t0 = Instant::now();
            for (id, _) in &blobs_64k {
                assert_eq!(store_ren.get(id).unwrap().len(), 64 * 1024);
            }
            d_ren_hit.push(t0.elapsed());

            let t0 = Instant::now();
            for (id, _) in &blobs_64k {
                assert_eq!(store_cpy.get(id).unwrap().len(), 64 * 1024);
            }
            d_cpy_hit.push(t0.elapsed());

            let t0 = Instant::now();
            for id in &missing_ids {
                assert!(main_s.head(id).unwrap().is_none());
            }
            d_dir_404_h.push(t0.elapsed());

            let t0 = Instant::now();
            for id in &missing_ids {
                assert!(store_ren.head(id).unwrap().is_none());
            }
            d_ren_404_h.push(t0.elapsed());

            let t0 = Instant::now();
            for id in &missing_ids {
                assert!(matches!(main_s.get(id), Err(BlobError::NotFound(_))));
            }
            d_dir_404_g.push(t0.elapsed());

            let t0 = Instant::now();
            for id in &missing_ids {
                assert!(matches!(store_ren.get(id), Err(BlobError::NotFound(_))));
            }
            d_ren_404_g.push(t0.elapsed());
        }

        for (label, durs) in [
            ("main hit GET 64KiB (direct)", &d_dir_hit),
            ("main hit GET 64KiB (LocalStagingTier)", &d_ren_hit),
            ("main hit GET 64KiB (StoreStagingTier)", &d_cpy_hit),
            ("true 404 HEAD (direct, 1 lookup)", &d_dir_404_h),
            ("true 404 HEAD (staging, 2 lookups)", &d_ren_404_h),
            ("true 404 GET (direct, 1 lookup)", &d_dir_404_g),
            ("true 404 GET (staging, 2 lookups)", &d_ren_404_g),
        ] {
            let (mn, md, mx) = spread_ms(durs);
            let (umn, umd, umx) = spread_us_per_op(durs, lookups);
            println!(
                "{label:<42} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {umn:>6.1}/{umd:>6.1}/{umx:>6.1}"
            );
        }
    }

    // --- 2b. LocalDirStore: staging hit + resurrection (64 KiB, 1 MiB, and 4 KiB range on 1 MiB) ---
    println!("\n--- 2b. LocalDirStore: staging hit + resurrection ---");
    println!(
        "{:<46} | {:>28} | {:>22}",
        "operation", "total ms (min / med / max)", "us/op (min/med/max)"
    );

    for (label, set, count, range_only) in [
        (
            format!("staging GET 64KiB ({res_64k_local} ops)"),
            &blobs_64k[..res_64k_local],
            res_64k_local,
            false,
        ),
        (
            format!("staging GET 1MiB ({res_1m_local} ops)"),
            &blobs_1m[..res_1m_local],
            res_1m_local,
            false,
        ),
        (
            format!("staging GET_RANGE 4KiB on 1MiB ({res_1m_local} ops)"),
            &blobs_1m[..res_1m_local],
            res_1m_local,
            true,
        ),
    ] {
        let mut d_ren = Vec::new();
        let mut d_cpy = Vec::new();
        for _ in 0..runs {
            // LocalStagingTier rename
            {
                let dir = TempDir::new("res-ren");
                let main_s = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
                let stg_s = Arc::new(LocalDirStore::open(dir.path().join("s")).unwrap());
                for (id, bytes) in set {
                    stg_s.put(id, bytes).unwrap();
                }
                let store = StagingBlobStore::new(Arc::new(LocalStagingTier::new(main_s, stg_s)));
                let t0 = Instant::now();
                for (id, bytes) in set {
                    if range_only {
                        assert_eq!(store.get_range(id, 0, 4096).unwrap().len(), 4096);
                    } else {
                        assert_eq!(store.get(id).unwrap().len(), bytes.len());
                    }
                }
                d_ren.push(t0.elapsed());
            }
            // StoreStagingTier copy+delete
            {
                let dir = TempDir::new("res-cpy");
                let main_s = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
                let stg_s = Arc::new(LocalDirStore::open(dir.path().join("s")).unwrap());
                for (id, bytes) in set {
                    stg_s.put(id, bytes).unwrap();
                }
                let store = StagingBlobStore::new(Arc::new(StoreStagingTier::new(main_s, stg_s)));
                let t0 = Instant::now();
                for (id, bytes) in set {
                    if range_only {
                        assert_eq!(store.get_range(id, 0, 4096).unwrap().len(), 4096);
                    } else {
                        assert_eq!(store.get(id).unwrap().len(), bytes.len());
                    }
                }
                d_cpy.push(t0.elapsed());
            }
        }
        for (tier_lbl, durs) in [
            ("LocalStagingTier rename", &d_ren),
            ("StoreStagingTier copy+del", &d_cpy),
        ] {
            let (mn, md, mx) = spread_ms(durs);
            let (umn, umd, umx) = spread_us_per_op(durs, count);
            println!(
                "{:<46} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {umn:>6.1}/{umd:>6.1}/{umx:>6.1}",
                format!("{label} [{tier_lbl}]")
            );
        }
    }

    // --- 2c. MockS3Server (0 ms & 2 ms RTT): main hit, true 404 miss, staging hit + resurrect ---
    let server = MockS3Server::start().expect("start MockS3Server");
    let transport = Arc::new(LatencyCountingTransport::new());

    for rtt_us in [0u64, rtt_2ms_us] {
        if cfg!(debug_assertions) && rtt_us > 0 {
            continue;
        }
        println!(
            "\n--- 2c. MockS3Server Fetch Latency (RTT={} ms) ---",
            rtt_us / 1_000
        );
        println!(
            "{:<44} | {:>28} | {:>9} | {:>7} | {:>8}",
            "operation", "total ms (min / med / max)", "med us/op", "reqs", "wire MiB"
        );

        let bm = format!("fetch-m-{rtt_us}");
        let bs = format!("fetch-s-{rtt_us}");
        server.create_bucket(&bm, true);
        server.create_bucket(&bs, true);
        let s3_m = make_s3(&server, &bm, true, transport.clone());
        let s3_s = make_s3(&server, &bs, true, transport.clone());
        transport.set_rtt_us(0);
        for (id, bytes) in &blobs_64k {
            s3_m.put(id, bytes).unwrap();
        }
        let stg_store =
            StagingBlobStore::new(Arc::new(StoreStagingTier::new(s3_m.clone(), s3_s.clone())));

        // main hit (1,000 GETs)
        let mut d_dir_hit = Vec::new();
        let mut d_stg_hit = Vec::new();
        let mut st_dir_hit = TransportStats::default();
        let mut st_stg_hit = TransportStats::default();
        for _ in 0..runs {
            transport.reset();
            transport.set_rtt_us(rtt_us);
            let t0 = Instant::now();
            for (id, _) in &blobs_64k {
                assert_eq!(s3_m.get(id).unwrap().len(), 64 * 1024);
            }
            d_dir_hit.push(t0.elapsed());
            st_dir_hit = transport.snapshot();

            transport.reset();
            let t0 = Instant::now();
            for (id, _) in &blobs_64k {
                assert_eq!(stg_store.get(id).unwrap().len(), 64 * 1024);
            }
            d_stg_hit.push(t0.elapsed());
            st_stg_hit = transport.snapshot();
            transport.set_rtt_us(0);
        }

        // true 404 miss (1,000 GETs)
        let mut d_dir_404 = Vec::new();
        let mut d_stg_404 = Vec::new();
        let mut st_dir_404 = TransportStats::default();
        let mut st_stg_404 = TransportStats::default();
        for _ in 0..runs {
            transport.reset();
            transport.set_rtt_us(rtt_us);
            let t0 = Instant::now();
            for id in &missing_ids {
                assert!(matches!(s3_m.get(id), Err(BlobError::NotFound(_))));
            }
            d_dir_404.push(t0.elapsed());
            st_dir_404 = transport.snapshot();

            transport.reset();
            let t0 = Instant::now();
            for id in &missing_ids {
                assert!(matches!(stg_store.get(id), Err(BlobError::NotFound(_))));
            }
            d_stg_404.push(t0.elapsed());
            st_stg_404 = transport.snapshot();
            transport.set_rtt_us(0);
        }

        for (label, durs, ops, st) in [
            (
                format!("S3 main hit GET 64KiB direct ({lookups})"),
                &d_dir_hit,
                lookups,
                st_dir_hit,
            ),
            (
                format!("S3 main hit GET 64KiB staging ({lookups})"),
                &d_stg_hit,
                lookups,
                st_stg_hit,
            ),
            (
                format!("S3 true 404 GET direct ({lookups})"),
                &d_dir_404,
                lookups,
                st_dir_404,
            ),
            (
                format!("S3 true 404 GET staging ({lookups})"),
                &d_stg_404,
                lookups,
                st_stg_404,
            ),
        ] {
            let (mn, md, mx) = spread_ms(durs);
            let (_, umd, _) = spread_us_per_op(durs, ops);
            println!(
                "{label:<44} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {umd:>9.1} | {:>7} | {:>8.2}",
                st.total_reqs,
                st.wire_mib()
            );
        }

        // staging hit + resurrection on S3 (lazy-del default vs versioned eager-del; 64 KiB and 1 MiB)
        for (sz_lbl, set) in [
            (format!("64KiB ({res_64k_s3})"), &blobs_64k[..res_64k_s3]),
            (format!("1MiB ({res_1m_s3})"), &blobs_1m[..res_1m_s3]),
        ] {
            for eager in [false, true] {
                let elbl = if eager { "eager-del" } else { "lazy-del" };
                let mut durs = Vec::new();
                let mut st = TransportStats::default();
                for r in 0..runs {
                    let b_m = format!("res-m-{rtt_us}-{elbl}-{}-{r}", set[0].1.len());
                    let b_s = format!("res-s-{rtt_us}-{elbl}-{}-{r}", set[0].1.len());
                    server.create_bucket(&b_m, true);
                    server.create_bucket(&b_s, true);
                    let m = make_s3(&server, &b_m, true, transport.clone());
                    let s = make_s3(&server, &b_s, true, transport.clone());
                    transport.set_rtt_us(0);
                    for (id, bytes) in set {
                        s.put(id, bytes).unwrap();
                    }
                    let tier = Arc::new(StoreStagingTier::with_eager_staging_delete(m, s, eager));
                    let store = StagingBlobStore::new(tier);

                    transport.reset();
                    transport.set_rtt_us(rtt_us);
                    let t0 = Instant::now();
                    for (id, bytes) in set {
                        assert_eq!(store.get(id).unwrap().len(), bytes.len());
                    }
                    durs.push(t0.elapsed());
                    st = transport.snapshot();
                    transport.set_rtt_us(0);
                }
                let (mn, md, mx) = spread_ms(&durs);
                let (_, umd, _) = spread_us_per_op(&durs, set.len());
                println!(
                    "{:<44} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {umd:>9.1} | {:>7} | {:>8.2}",
                    format!("S3 staging hit+resurrect {sz_lbl} [{elbl}]"),
                    st.total_reqs,
                    st.wire_mib()
                );
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Dimension 3: Uploader Existence-Check + Upload Cost
// -----------------------------------------------------------------------------

fn bench_3_uploader_cost() {
    let runs = repeats();
    let (n_hits, n_cold, n_stg_hits) = if cfg!(debug_assertions) {
        (10usize, 10usize, 5usize)
    } else {
        (500usize, 500usize, 100usize)
    };
    let rtt_2ms_us: u64 = if cfg!(debug_assertions) { 0 } else { 2_000 };

    println!(
        "\n=== 3. UPLOADER COST: {n_hits} dedupe hits + {n_cold} cold uploads x 64 KiB ({}, {} runs) ===",
        mode_label(),
        runs
    );

    let hit_blobs: Vec<(BlobId, Vec<u8>)> = (0..n_hits)
        .map(|i| {
            let b = make_blob_payload(700_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let cold_blobs: Vec<(BlobId, Vec<u8>)> = (0..n_cold)
        .map(|i| {
            let b = make_blob_payload(800_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let stg_hit_blobs: Vec<(BlobId, Vec<u8>)> = (0..n_stg_hits)
        .map(|i| {
            let b = make_blob_payload(900_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();

    // --- 3a. LocalDirStore ---
    println!("\n--- 3a. LocalDirStore ({n_hits} main hits + {n_cold} cold uploads) ---");
    println!(
        "{:<50} | {:>28}",
        "uploader strategy", "wall ms (min / med / max)"
    );

    let mut d_cur_ver = Vec::new();
    let mut d_cur_unv_mem = Vec::new();
    let mut d_cur_unv_disk_batch = Vec::new();
    let mut d_cur_unv_disk_per = Vec::new();
    let mut d_stg_a_ren = Vec::new();
    let mut d_stg_b_ren = Vec::new();
    let mut d_stg_a_hits = Vec::new();
    let mut d_stg_b_hits = Vec::new();

    for _ in 0..runs {
        // 1. Current versioned (freshness head + put)
        {
            let dir = TempDir::new("up-l-ver");
            let store = LocalDirStore::open(dir.path().join("m")).unwrap();
            for (id, b) in &hit_blobs {
                store.put(id, b).unwrap();
            }
            let clock = SystemClock;
            let cache = FreshnessExistenceCache::new(15 * 60 * 1000);
            let t0 = Instant::now();
            for (id, b) in hit_blobs.iter().chain(cold_blobs.iter()) {
                upload_with_dedupe(&store, &cache, &clock, id, b).unwrap();
            }
            d_cur_ver.push(t0.elapsed());
        }

        // 2. Current unversioned (in-memory registry, per-blob reserve/release)
        {
            let dir = TempDir::new("up-l-unv-mem");
            let store = LocalDirStore::open(dir.path().join("m")).unwrap();
            for (id, b) in &hit_blobs {
                store.put(id, b).unwrap();
            }
            let reg = ManifestRegistry::in_memory(Arc::new(SystemClock));
            let t0 = Instant::now();
            for (id, b) in hit_blobs.iter().chain(cold_blobs.iter()) {
                let res = reg.reserve_blobs(&[*id], 60_000).unwrap();
                if store.head(id).unwrap().is_none() {
                    store.put(id, b).unwrap();
                }
                reg.release_reservation(res).unwrap();
            }
            d_cur_unv_mem.push(t0.elapsed());
        }

        // 3. Current unversioned (durable disk registry, batched 50 blobs per reservation)
        {
            let dir = TempDir::new("up-l-unv-db");
            let store = LocalDirStore::open(dir.path().join("m")).unwrap();
            for (id, b) in &hit_blobs {
                store.put(id, b).unwrap();
            }
            let reg = ManifestRegistry::open(dir.path().join("reg")).unwrap();
            let all: Vec<&(BlobId, Vec<u8>)> = hit_blobs.iter().chain(cold_blobs.iter()).collect();
            let t0 = Instant::now();
            for chunk in all.chunks(50) {
                let ids: Vec<BlobId> = chunk.iter().map(|(id, _)| *id).collect();
                let res = reg.reserve_blobs(&ids, 60_000).unwrap();
                for (id, b) in chunk {
                    if store.head(id).unwrap().is_none() {
                        store.put(id, b).unwrap();
                    }
                }
                reg.release_reservation(res).unwrap();
            }
            d_cur_unv_disk_batch.push(t0.elapsed());
        }

        // 4. Current unversioned (durable disk registry, per-blob reserve/release — worst-case fsyncs!)
        // Use 50 blobs scaled or full? Wait: 1,000 * 2 fsyncs can take ~2-4s on WSL2, measure 50 ops
        // or 100 ops? Better: measure exact 100 ops (50 hit + 50 cold) and note exact count so no guesswork!
        {
            let sub = n_hits.min(50);
            let dir = TempDir::new("up-l-unv-dp");
            let store = LocalDirStore::open(dir.path().join("m")).unwrap();
            for (id, b) in &hit_blobs[..sub] {
                store.put(id, b).unwrap();
            }
            let reg = ManifestRegistry::open(dir.path().join("reg")).unwrap();
            let t0 = Instant::now();
            for (id, b) in hit_blobs[..sub].iter().chain(cold_blobs[..sub].iter()) {
                let res = reg.reserve_blobs(&[*id], 60_000).unwrap();
                if store.head(id).unwrap().is_none() {
                    store.put(id, b).unwrap();
                }
                reg.release_reservation(res).unwrap();
            }
            d_cur_unv_disk_per.push(t0.elapsed());
        }

        // 5. Staging Strategy A (check main -> staging resurrect -> put)
        {
            let dir = TempDir::new("up-l-stga");
            let main_s = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
            let stg_s = Arc::new(LocalDirStore::open(dir.path().join("s")).unwrap());
            for (id, b) in &hit_blobs {
                main_s.put(id, b).unwrap();
            }
            let store = StagingBlobStore::new(Arc::new(LocalStagingTier::new(main_s, stg_s)));
            let t0 = Instant::now();
            for (id, b) in hit_blobs.iter().chain(cold_blobs.iter()) {
                store.upload_with_staging_check(id, b).unwrap();
            }
            d_stg_a_ren.push(t0.elapsed());
        }

        // 6. Staging Strategy B (check main only -> direct put on miss)
        {
            let dir = TempDir::new("up-l-stgb");
            let main_s = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
            let stg_s = Arc::new(LocalDirStore::open(dir.path().join("s")).unwrap());
            for (id, b) in &hit_blobs {
                main_s.put(id, b).unwrap();
            }
            let store = StagingBlobStore::new(Arc::new(LocalStagingTier::new(main_s, stg_s)));
            let t0 = Instant::now();
            for (id, b) in hit_blobs.iter().chain(cold_blobs.iter()) {
                store.upload_direct_on_main_miss(id, b).unwrap();
            }
            d_stg_b_ren.push(t0.elapsed());
        }

        // 7. Staging-hit comparison: Strategy A (rename resurrect) vs Strategy B (direct re-put)
        {
            let dir_a = TempDir::new("up-l-sh-a");
            let m_a = Arc::new(LocalDirStore::open(dir_a.path().join("m")).unwrap());
            let s_a = Arc::new(LocalDirStore::open(dir_a.path().join("s")).unwrap());
            for (id, b) in &stg_hit_blobs {
                s_a.put(id, b).unwrap();
            }
            let store_a = StagingBlobStore::new(Arc::new(LocalStagingTier::new(m_a, s_a)));
            let t0 = Instant::now();
            for (id, b) in &stg_hit_blobs {
                store_a.upload_with_staging_check(id, b).unwrap();
            }
            d_stg_a_hits.push(t0.elapsed());

            let dir_b = TempDir::new("up-l-sh-b");
            let m_b = Arc::new(LocalDirStore::open(dir_b.path().join("m")).unwrap());
            let s_b = Arc::new(LocalDirStore::open(dir_b.path().join("s")).unwrap());
            for (id, b) in &stg_hit_blobs {
                s_b.put(id, b).unwrap();
            }
            let store_b = StagingBlobStore::new(Arc::new(LocalStagingTier::new(m_b, s_b)));
            let t0 = Instant::now();
            for (id, b) in &stg_hit_blobs {
                store_b.upload_direct_on_main_miss(id, b).unwrap();
            }
            d_stg_b_hits.push(t0.elapsed());
        }
    }

    let sub_per = n_hits.min(50) * 2;
    for (name, durs) in [
        ("current versioned (head + put)", &d_cur_ver),
        (
            "current unversioned (in-mem reg, per-blob res)",
            &d_cur_unv_mem,
        ),
        (
            "current unversioned (disk reg, batch-50 res)",
            &d_cur_unv_disk_batch,
        ),
        (
            &format!("current unversioned (disk reg, per-blob {sub_per} ops)"),
            &d_cur_unv_disk_per,
        ),
        (
            "staging Strategy A (main+staging check, rename)",
            &d_stg_a_ren,
        ),
        (
            "staging Strategy B (main-only check, direct put)",
            &d_stg_b_ren,
        ),
        (
            &format!("staging-hit only ({n_stg_hits} ops): Strategy A rename"),
            &d_stg_a_hits,
        ),
        (
            &format!("staging-hit only ({n_stg_hits} ops): Strategy B re-put"),
            &d_stg_b_hits,
        ),
    ] {
        let (mn, md, mx) = spread_ms(durs);
        println!("{name:<50} | {mn:>7.2} / {md:>7.2} / {mx:>7.2}");
    }

    // --- 3b. MockS3Server (0 ms & 2 ms RTT) ---
    let server = MockS3Server::start().expect("start MockS3Server");
    let transport = Arc::new(LatencyCountingTransport::new());

    for rtt_us in [0u64, rtt_2ms_us] {
        if cfg!(debug_assertions) && rtt_us > 0 {
            continue;
        }
        println!(
            "\n--- 3b. MockS3Server Uploader ({n_hits} main hits + {n_cold} cold uploads, RTT={} ms) ---",
            rtt_us / 1_000
        );
        println!(
            "{:<48} | {:>28} | {:>6} | {:>9}",
            "uploader strategy", "wall ms (min / med / max)", "reqs", "wire MiB"
        );

        let mut d_ver = Vec::new();
        let mut d_unv = Vec::new();
        let mut d_stga = Vec::new();
        let mut d_stgb = Vec::new();
        let mut d_stga_sh_lazy = Vec::new();
        let mut d_stga_sh_eager = Vec::new();
        let mut d_stgb_sh = Vec::new();
        let mut s_ver = TransportStats::default();
        let mut s_unv = TransportStats::default();
        let mut s_stga = TransportStats::default();
        let mut s_stgb = TransportStats::default();
        let mut s_stga_sh_lazy = TransportStats::default();
        let mut s_stga_sh_eager = TransportStats::default();
        let mut s_stgb_sh = TransportStats::default();

        for r in 0..runs {
            // Current versioned S3
            {
                let b = format!("up-s3-ver-{rtt_us}-{r}");
                server.create_bucket(&b, true);
                let s3 = make_s3(&server, &b, true, transport.clone());
                transport.set_rtt_us(0);
                for (id, bytes) in &hit_blobs {
                    s3.put(id, bytes).unwrap();
                }
                let clock = SystemClock;
                let cache = FreshnessExistenceCache::new(15 * 60 * 1000);
                transport.reset();
                transport.set_rtt_us(rtt_us);
                let t0 = Instant::now();
                for (id, bytes) in hit_blobs.iter().chain(cold_blobs.iter()) {
                    upload_with_dedupe(&*s3, &cache, &clock, id, bytes).unwrap();
                }
                d_ver.push(t0.elapsed());
                s_ver = transport.snapshot();
                transport.set_rtt_us(0);
            }

            // Current unversioned S3 (batch-50 reservations on in-memory registry)
            {
                let b = format!("up-s3-unv-{rtt_us}-{r}");
                server.create_bucket(&b, false);
                let s3 = make_s3(&server, &b, false, transport.clone());
                transport.set_rtt_us(0);
                for (id, bytes) in &hit_blobs {
                    s3.put(id, bytes).unwrap();
                }
                let reg = ManifestRegistry::in_memory(Arc::new(SystemClock));
                let all: Vec<&(BlobId, Vec<u8>)> =
                    hit_blobs.iter().chain(cold_blobs.iter()).collect();
                transport.reset();
                transport.set_rtt_us(rtt_us);
                let t0 = Instant::now();
                for chunk in all.chunks(50) {
                    let ids: Vec<BlobId> = chunk.iter().map(|(id, _)| *id).collect();
                    let res = reg.reserve_blobs(&ids, 60_000).unwrap();
                    for (id, bytes) in chunk {
                        if s3.head(id).unwrap().is_none() {
                            s3.put(id, bytes).unwrap();
                        }
                    }
                    reg.release_reservation(res).unwrap();
                }
                d_unv.push(t0.elapsed());
                s_unv = transport.snapshot();
                transport.set_rtt_us(0);
            }

            // Staging Strategy A on S3
            {
                let bm = format!("up-s3-stga-m-{rtt_us}-{r}");
                let bs = format!("up-s3-stga-s-{rtt_us}-{r}");
                server.create_bucket(&bm, false);
                server.create_bucket(&bs, false);
                let s3_m = make_s3(&server, &bm, false, transport.clone());
                let s3_s = make_s3(&server, &bs, false, transport.clone());
                transport.set_rtt_us(0);
                for (id, bytes) in &hit_blobs {
                    s3_m.put(id, bytes).unwrap();
                }
                let store = StagingBlobStore::new(Arc::new(StoreStagingTier::new(s3_m, s3_s)));
                transport.reset();
                transport.set_rtt_us(rtt_us);
                let t0 = Instant::now();
                for (id, bytes) in hit_blobs.iter().chain(cold_blobs.iter()) {
                    store.upload_with_staging_check(id, bytes).unwrap();
                }
                d_stga.push(t0.elapsed());
                s_stga = transport.snapshot();
                transport.set_rtt_us(0);
            }

            // Staging Strategy B on S3
            {
                let bm = format!("up-s3-stgb-m-{rtt_us}-{r}");
                let bs = format!("up-s3-stgb-s-{rtt_us}-{r}");
                server.create_bucket(&bm, false);
                server.create_bucket(&bs, false);
                let s3_m = make_s3(&server, &bm, false, transport.clone());
                let s3_s = make_s3(&server, &bs, false, transport.clone());
                transport.set_rtt_us(0);
                for (id, bytes) in &hit_blobs {
                    s3_m.put(id, bytes).unwrap();
                }
                let store = StagingBlobStore::new(Arc::new(StoreStagingTier::new(s3_m, s3_s)));
                transport.reset();
                transport.set_rtt_us(rtt_us);
                let t0 = Instant::now();
                for (id, bytes) in hit_blobs.iter().chain(cold_blobs.iter()) {
                    store.upload_direct_on_main_miss(id, bytes).unwrap();
                }
                d_stgb.push(t0.elapsed());
                s_stgb = transport.snapshot();
                transport.set_rtt_us(0);
            }

            // Staging-hit-only on S3 (100 blobs sitting in staging): Strategy A [lazy-del default],
            // Strategy A [eager-del ver], and Strategy B [direct put]
            {
                let bm = format!("up-s3-shal-m-{rtt_us}-{r}");
                let bs = format!("up-s3-shal-s-{rtt_us}-{r}");
                server.create_bucket(&bm, true);
                server.create_bucket(&bs, true);
                let s3_m = make_s3(&server, &bm, true, transport.clone());
                let s3_s = make_s3(&server, &bs, true, transport.clone());
                transport.set_rtt_us(0);
                for (id, bytes) in &stg_hit_blobs {
                    s3_s.put(id, bytes).unwrap();
                }
                let store = StagingBlobStore::new(Arc::new(StoreStagingTier::new(s3_m, s3_s)));
                transport.reset();
                transport.set_rtt_us(rtt_us);
                let t0 = Instant::now();
                for (id, bytes) in &stg_hit_blobs {
                    store.upload_with_staging_check(id, bytes).unwrap();
                }
                d_stga_sh_lazy.push(t0.elapsed());
                s_stga_sh_lazy = transport.snapshot();
                transport.set_rtt_us(0);
            }
            {
                let bm = format!("up-s3-shae-m-{rtt_us}-{r}");
                let bs = format!("up-s3-shae-s-{rtt_us}-{r}");
                server.create_bucket(&bm, true);
                server.create_bucket(&bs, true);
                let s3_m = make_s3(&server, &bm, true, transport.clone());
                let s3_s = make_s3(&server, &bs, true, transport.clone());
                transport.set_rtt_us(0);
                for (id, bytes) in &stg_hit_blobs {
                    s3_s.put(id, bytes).unwrap();
                }
                let store = StagingBlobStore::new(Arc::new(
                    StoreStagingTier::with_eager_staging_delete(s3_m, s3_s, true),
                ));
                transport.reset();
                transport.set_rtt_us(rtt_us);
                let t0 = Instant::now();
                for (id, bytes) in &stg_hit_blobs {
                    store.upload_with_staging_check(id, bytes).unwrap();
                }
                d_stga_sh_eager.push(t0.elapsed());
                s_stga_sh_eager = transport.snapshot();
                transport.set_rtt_us(0);
            }
            {
                let bm = format!("up-s3-shb-m-{rtt_us}-{r}");
                let bs = format!("up-s3-shb-s-{rtt_us}-{r}");
                server.create_bucket(&bm, true);
                server.create_bucket(&bs, true);
                let s3_m = make_s3(&server, &bm, true, transport.clone());
                let s3_s = make_s3(&server, &bs, true, transport.clone());
                transport.set_rtt_us(0);
                for (id, bytes) in &stg_hit_blobs {
                    s3_s.put(id, bytes).unwrap();
                }
                let store = StagingBlobStore::new(Arc::new(StoreStagingTier::new(s3_m, s3_s)));
                transport.reset();
                transport.set_rtt_us(rtt_us);
                let t0 = Instant::now();
                for (id, bytes) in &stg_hit_blobs {
                    store.upload_direct_on_main_miss(id, bytes).unwrap();
                }
                d_stgb_sh.push(t0.elapsed());
                s_stgb_sh = transport.snapshot();
                transport.set_rtt_us(0);
            }
        }

        for (name, durs, st) in [
            ("current S3 versioned (head + put)", &d_ver, s_ver),
            ("current S3 unversioned (res + head + put)", &d_unv, s_unv),
            (
                "staging S3 Strategy A (main+staging check)",
                &d_stga,
                s_stga,
            ),
            (
                "staging S3 Strategy B (main-only, direct put)",
                &d_stgb,
                s_stgb,
            ),
            (
                &format!("S3 stg-hit ({n_stg_hits}): Strategy A [lazy-del]"),
                &d_stga_sh_lazy,
                s_stga_sh_lazy,
            ),
            (
                &format!("S3 stg-hit ({n_stg_hits}): Strategy A [eager-del]"),
                &d_stga_sh_eager,
                s_stga_sh_eager,
            ),
            (
                &format!("S3 stg-hit ({n_stg_hits}): Strategy B direct put"),
                &d_stgb_sh,
                s_stgb_sh,
            ),
        ] {
            let (mn, md, mx) = spread_ms(durs);
            println!(
                "{name:<48} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {:>6} | {:>9.2}",
                st.total_reqs,
                st.wire_mib()
            );
        }
    }
}

// -----------------------------------------------------------------------------
// Dimension 4: Condemned Storage Footprint & Dwell Time (Measured Lifecycle)
// -----------------------------------------------------------------------------

fn bench_4_footprint_and_dwell() {
    let n_dead = if cfg!(debug_assertions) {
        10usize
    } else {
        500usize
    };
    let blob_size = 64 * 1024usize;
    let dead_mib = (n_dead * blob_size) as f64 / (1024.0 * 1024.0);
    let min_ms = 60_000u64;
    let tick_min = 5u64;
    let total_ticks = 12usize; // 60-minute observation window (t = 0, 5, ..., 55 min)

    println!(
        "\n=== 4. CONDEMNED STORAGE FOOTPRINT & DWELL TIME ({n_dead} dead x 64 KiB = {dead_mib:.1} MiB, 5-min GC ticks over 60 min) ==="
    );
    println!(
        "{:<54} | {:>12} | {:>12} | {:>12} | {:>10}",
        "scenario / collector config", "main MiB*m", "stg MiB*m", "tot MiB*m", "reclaim @m"
    );

    let dead_blobs: Vec<(BlobId, Vec<u8>)> = (0..n_dead)
        .map(|i| {
            let b = make_blob_payload(950_000 + i as u64, blob_size);
            (hash_data(&b), b)
        })
        .collect();

    // Helper: run current GC lifecycle across 12 ticks (5 min apart)
    let run_current = |label: &str, blob_age_min: u64, f_min: u64, g_min: u64| {
        let dir = TempDir::new("fp-cur");
        let store = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
        for (id, b) in &dead_blobs {
            store.put(id, b).unwrap();
        }
        // Set clock ahead by `blob_age_min` relative to file mtime (written at SystemClock::now)
        let t0 = SystemClock::current_unix_ms() + blob_age_min * min_ms;
        let clock = Arc::new(ManualClock::new(t0));
        let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
        let gc = GarbageCollector::new(
            GcConfig::new(f_min * min_ms, 5 * min_ms, min_ms, g_min * min_ms).unwrap(),
            reg,
            store.clone(),
            Arc::new(InMemoryLiveRootSource::new()),
            Arc::new(InMemoryVolumeRootSource::new()),
            clock.clone(),
        )
        .unwrap();

        let mut main_byte_min = 0u128;
        let mut reclaimed_at_min: Option<u64> = None;
        for tick in 0..total_ticks {
            let rep = gc.collect().unwrap();
            if rep.deleted_count > 0 && reclaimed_at_min.is_none() {
                reclaimed_at_min = Some((tick as u64) * tick_min);
            }
            let rem_bytes: u64 = store.list(None).unwrap().iter().map(|(_, m)| m.size).sum();
            main_byte_min += u128::from(rem_bytes) * u128::from(tick_min);
            clock.advance(tick_min * min_ms);
        }
        let main_mib_min = (main_byte_min as f64) / (1024.0 * 1024.0);
        println!(
            "{label:<54} | {main_mib_min:>12.1} | {:>12.1} | {main_mib_min:>12.1} | {:>9}m",
            0.0,
            reclaimed_at_min.unwrap_or(999)
        );
    };

    // Helper: run staging GC lifecycle across 12 ticks (5 min apart)
    let run_staging =
        |label: &str, blob_age_min: u64, f_min: u64, condemn_min: u64, stg_grace_min: u64| {
            let dir = TempDir::new("fp-stg");
            let main_s = Arc::new(LocalDirStore::open(dir.path().join("m")).unwrap());
            let stg_s = Arc::new(LocalDirStore::open(dir.path().join("s")).unwrap());
            for (id, b) in &dead_blobs {
                main_s.put(id, b).unwrap();
            }
            let t0 = SystemClock::current_unix_ms() + blob_age_min * min_ms;
            let clock = Arc::new(ManualClock::new(t0));
            let tier = Arc::new(LocalStagingTier::with_clock(
                main_s.clone(),
                stg_s.clone(),
                clock.clone(),
            ));
            let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
            let gc = StagingGarbageCollector::new(
                StagingGcConfig::new(
                    f_min * min_ms,
                    5 * min_ms,
                    min_ms,
                    condemn_min * min_ms,
                    stg_grace_min * min_ms,
                )
                .unwrap(),
                reg,
                tier,
                Arc::new(InMemoryLiveRootSource::new()),
                Arc::new(InMemoryVolumeRootSource::new()),
                clock.clone(),
            )
            .unwrap();

            let mut main_byte_min = 0u128;
            let mut stg_byte_min = 0u128;
            let mut reclaimed_at_min: Option<u64> = None;
            for tick in 0..total_ticks {
                let rep = gc.collect().unwrap();
                if rep.purged_count > 0 && reclaimed_at_min.is_none() {
                    reclaimed_at_min = Some((tick as u64) * tick_min);
                }
                let m_bytes: u64 = main_s.list(None).unwrap().iter().map(|(_, m)| m.size).sum();
                let s_bytes: u64 = stg_s.list(None).unwrap().iter().map(|(_, m)| m.size).sum();
                main_byte_min += u128::from(m_bytes) * u128::from(tick_min);
                stg_byte_min += u128::from(s_bytes) * u128::from(tick_min);
                clock.advance(tick_min * min_ms);
            }
            let m_mib = (main_byte_min as f64) / (1024.0 * 1024.0);
            let s_mib = (stg_byte_min as f64) / (1024.0 * 1024.0);
            println!(
                "{label:<54} | {m_mib:>12.1} | {s_mib:>12.1} | {:>12.1} | {:>9}m",
                m_mib + s_mib,
                reclaimed_at_min.unwrap_or(999)
            );
        };

    // Workload A: Aged dead blobs (60 min old when unreferenced — retired snapshots/templates)
    run_current("Aged (60m): current GC (F=15m, G=30m)", 60, 15, 30);
    run_staging("Aged (60m): staging GC (F=0, C=0, stg_G=10m)", 60, 0, 0, 10);
    run_staging(
        "Aged (60m): staging GC (F=15m, C=5m, stg_G=25m)",
        60,
        15,
        5,
        25,
    );

    // Workload B: Fresh ephemeral dead blobs (1 min old when unreferenced)
    run_current("Fresh (1m): current GC (F=15m, G=30m)", 1, 15, 30);
    run_current("Fresh (1m): current GC (F=0, G=10m)", 1, 0, 10);
    run_staging("Fresh (1m): staging GC (F=0, C=0, stg_G=10m)", 1, 0, 0, 10);
    run_staging("Fresh (1m): staging GC (F=0, C=5m, stg_G=10m)", 1, 0, 5, 10);
}

// -----------------------------------------------------------------------------
// Dimension 5: Code & Operational Complexity Summary
// -----------------------------------------------------------------------------

fn bench_5_complexity_summary() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let count_lines = |rel: &str| -> (usize, usize) {
        let text = fs::read_to_string(manifest_dir.join(rel)).expect("read src file");
        let total = text.lines().count();
        let code = text
            .lines()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && !t.starts_with("//")
            })
            .count();
        (total, code)
    };

    let (gc_tot, gc_code) = count_lines("src/gc.rs");
    let (up_tot, up_code) = count_lines("src/uploader.rs");
    let (reg_tot, reg_code) = count_lines("src/registry.rs");
    let (stg_tot, stg_code) = count_lines("src/staging.rs");

    println!("\n=== 5. CODE & OPERATIONAL COMPLEXITY ===");
    println!(
        "{:<34} | {:>10} | {:>10}",
        "source file", "total LOC", "code LOC"
    );
    println!(
        "{:<34} | {:>10} | {:>10}",
        "src/gc.rs (current GC)", gc_tot, gc_code
    );
    println!(
        "{:<34} | {:>10} | {:>10}",
        "src/uploader.rs (freshness dedupe)", up_tot, up_code
    );
    println!(
        "{:<34} | {:>10} | {:>10}",
        "src/registry.rs (incl. reservations)", reg_tot, reg_code
    );
    println!(
        "{:<34} | {:>10} | {:>10}",
        "src/staging.rs (staging tier + GC)", stg_tot, stg_code
    );
}

fn main() {
    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();

    let benches: &[(&str, fn())] = &[
        ("bench_1_sweep_cost", bench_1_sweep_cost),
        ("bench_2_fetch_latency", bench_2_fetch_latency),
        ("bench_3_uploader_cost", bench_3_uploader_cost),
        ("bench_4_footprint_and_dwell", bench_4_footprint_and_dwell),
        ("bench_5_complexity_summary", bench_5_complexity_summary),
    ];

    let mut ran = 0usize;
    for &(name, func) in benches {
        if filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str())) {
            println!("=== running {name} ===");
            func();
            ran += 1;
        }
    }
    if ran == 0 {
        eprintln!(
            "no benchmarks matched filter(s) {filters:?}; available: {:?}",
            benches.iter().map(|(name, _)| *name).collect::<Vec<_>>()
        );
        std::process::exit(1);
    }
}
