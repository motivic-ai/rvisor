//! Benchmark comparing full closure tracing vs incremental verified-live-closure short-circuiting
//! during [`FamilyRegistry`] snapshot registration (`docs/roadmap/storage.md` Step 13a).
//!
//! Run in release mode with:
//! `cargo bench -p rvisor-infra-registry --bench registration_closure`

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, FamilyArenaStore, IndexEnvelope, IndexKind,
    LocalDirStore, hash_index,
};
use rvisor_infra_registry::{FamilyRegistry, ManualClock, RegistryError};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-reg-closure-bench-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create bench temp dir");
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

/// Transparent `BlobStore` wrapper counting `head` and `get` operations.
struct CountingStore {
    inner: Arc<dyn BlobStore>,
    heads: AtomicU64,
    gets: AtomicU64,
}

impl CountingStore {
    fn new(inner: Arc<dyn BlobStore>) -> Self {
        Self {
            inner,
            heads: AtomicU64::new(0),
            gets: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.heads.store(0, Ordering::Relaxed);
        self.gets.store(0, Ordering::Relaxed);
    }

    fn counts(&self) -> (u64, u64) {
        (
            self.heads.load(Ordering::Relaxed),
            self.gets.load(Ordering::Relaxed),
        )
    }
}

impl BlobStore for CountingStore {
    fn put(&self, id: &BlobId, bytes: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, bytes)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.heads.fetch_add(1, Ordering::Relaxed);
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, version_id: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, version_id)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

const FANOUT: usize = 64;

fn put_index(store: &dyn BlobStore, refs: Vec<BlobId>, payload: &[u8]) -> BlobId {
    let env = IndexEnvelope::new(IndexKind::ExtentTreeNode, refs, payload.to_vec());
    let bytes = env.encode().expect("encode index envelope");
    let id = hash_index(&bytes);
    store.put(&id, &bytes).expect("put index blob");
    id
}

/// Build a 64-way `ExtentTree`-shaped DAG with `leaf_count` leaf index blobs, returning
/// `(root_id, total_index_blobs, levels)` where `levels[0]` are the leaves and `levels.last()`
/// is `[root_id]`.
fn build_tree(store: &dyn BlobStore, leaf_count: usize) -> (BlobId, usize, Vec<Vec<BlobId>>) {
    let mut levels: Vec<Vec<BlobId>> = Vec::new();
    let mut leaves = Vec::with_capacity(leaf_count);
    for i in 0..leaf_count {
        let payload = format!("leaf-{i:06}");
        leaves.push(put_index(store, Vec::new(), payload.as_bytes()));
    }
    let mut total = leaves.len();
    levels.push(leaves);

    while levels.last().unwrap().len() > 1 {
        let prev = levels.last().unwrap();
        let mut next = Vec::with_capacity(prev.len().div_ceil(FANOUT));
        for (chunk_idx, chunk) in prev.chunks(FANOUT).enumerate() {
            let payload = format!("node-L{}-{chunk_idx:04}", levels.len());
            next.push(put_index(store, chunk.to_vec(), payload.as_bytes()));
        }
        total += next.len();
        levels.push(next);
    }

    let root = levels.last().unwrap()[0];
    (root, total, levels)
}

/// Create a CoW delta tree on top of `base_levels`, replacing `dirty_leaves` contiguous leaves at
/// the start (simulating a small dirty-page delta on an `ExtentTree`), returning
/// `(delta_root, new_index_blobs_written)`.
fn build_delta(
    store: &dyn BlobStore,
    base_levels: &[Vec<BlobId>],
    dirty_leaves: usize,
    tag: &str,
) -> (BlobId, usize) {
    let mut levels: Vec<Vec<BlobId>> = base_levels.to_vec();
    let dirty = dirty_leaves.min(levels[0].len());
    let mut written = 0usize;

    for (i, slot) in levels[0].iter_mut().enumerate().take(dirty) {
        let payload = format!("delta-{tag}-leaf-{i:06}");
        *slot = put_index(store, Vec::new(), payload.as_bytes());
        written += 1;
    }

    let mut dirty_count = dirty;
    for lvl in 1..levels.len() {
        let parents_dirty = dirty_count.div_ceil(FANOUT);
        for p in 0..parents_dirty {
            let start = p * FANOUT;
            let end = (start + FANOUT).min(levels[lvl - 1].len());
            let refs = levels[lvl - 1][start..end].to_vec();
            let payload = format!("delta-{tag}-L{lvl}-{p:04}");
            levels[lvl][p] = put_index(store, refs, payload.as_bytes());
            written += 1;
        }
        dirty_count = parents_dirty;
    }

    (levels.last().unwrap()[0], written)
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    ms: f64,
    gets: u64,
    heads: u64,
}

fn summarize(samples: &[Sample]) -> (f64, f64, f64, u64, u64) {
    let mut ms: Vec<f64> = samples.iter().map(|s| s.ms).collect();
    ms.sort_by(|a, b| a.total_cmp(b));
    let med = ms[ms.len() / 2];
    let min = ms[0];
    let max = *ms.last().unwrap();
    (med, min, max, samples[0].gets, samples[0].heads)
}

fn measure_mode(
    store: &Arc<CountingStore>,
    arena: &Arc<FamilyArenaStore>,
    base_root: BlobId,
    delta_root: BlobId,
    cache_enabled: bool,
) -> (Sample, Sample, Sample, Sample) {
    let clock = Arc::new(ManualClock::new(1_000_000));
    let reg = FamilyRegistry::new(clock.clone())
        .with_root_stores(Arc::clone(store) as Arc<dyn BlobStore>, Arc::clone(arena))
        .with_closure_cache(cache_enabled);
    let fid = reg.try_create_family(None).expect("create family");

    // 1. Fresh full registration of base_root
    store.reset();
    let t0 = Instant::now();
    reg.register_leased_snapshot(base_root, Some(fid), 60_000, 0)
        .expect("register base");
    let fresh_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    let (h, g) = store.counts();
    let fresh = Sample {
        ms: fresh_ms,
        gets: g,
        heads: h,
    };

    // 2. Delta snapshot registration while base_root is live
    store.reset();
    let t0 = Instant::now();
    reg.register_leased_snapshot(delta_root, Some(fid), 60_000, 0)
        .expect("register delta");
    let delta_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    let (h, g) = store.counts();
    let delta = Sample {
        ms: delta_ms,
        gets: g,
        heads: h,
    };

    // 3. Pinning a currently live leased snapshot (root-only check)
    store.reset();
    let t0 = Instant::now();
    reg.register_pinned_snapshot(delta_root, Some(fid), 0)
        .expect("pin live delta");
    let pin_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    let (h, g) = store.counts();
    let pin_live = Sample {
        ms: pin_ms,
        gets: g,
        heads: h,
    };

    // 4. Lapsed revival: drop delta so base has no live peer, expire base, refuse once, then revive.
    assert!(reg.drop_snapshot(&delta_root));
    clock.advance(60_000);
    assert!(matches!(
        reg.register_leased_snapshot(base_root, Some(fid), 60_000, 0),
        Err(RegistryError::LeaseLapsed(_))
    ));
    store.reset();
    let t0 = Instant::now();
    reg.register_leased_snapshot(base_root, Some(fid), 60_000, 0)
        .expect("revive lapsed base");
    let revive_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    let (h, g) = store.counts();
    let revive = Sample {
        ms: revive_ms,
        gets: g,
        heads: h,
    };

    (fresh, delta, pin_live, revive)
}

fn main() {
    let trials = 3usize;
    let dirty_leaves = 10usize;
    let scales = [100usize, 1_000, 10_000];

    println!("=== rvisor-infra-registry registration_closure benchmark (LocalDirStore) ===");
    println!("trials={trials}, fanout={FANOUT}, delta_dirty_leaves={dirty_leaves}");
    println!();

    for &leaf_count in &scales {
        let tmp = TempDir::new(&format!("scale-{leaf_count}"));
        let shared_dir = LocalDirStore::open(tmp.path().join("shared")).expect("open shared");
        let store = Arc::new(CountingStore::new(Arc::new(shared_dir)));
        let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).expect("open arena"));

        let (base_root, total_nodes, base_levels) = build_tree(store.as_ref(), leaf_count);
        let (delta_root, delta_nodes) =
            build_delta(store.as_ref(), &base_levels, dirty_leaves, "v1");

        let mut full_fresh = Vec::with_capacity(trials);
        let mut full_delta = Vec::with_capacity(trials);
        let mut full_pin = Vec::with_capacity(trials);
        let mut full_revive = Vec::with_capacity(trials);

        let mut inc_fresh = Vec::with_capacity(trials);
        let mut inc_delta = Vec::with_capacity(trials);
        let mut inc_pin = Vec::with_capacity(trials);
        let mut inc_revive = Vec::with_capacity(trials);

        // Interleave full_trace and incremental_cache across trials in the same run.
        for _ in 0..trials {
            let (ff, fd, fp, fr) = measure_mode(&store, &arena, base_root, delta_root, false);
            full_fresh.push(ff);
            full_delta.push(fd);
            full_pin.push(fp);
            full_revive.push(fr);

            let (inf, ind, inp, inr) = measure_mode(&store, &arena, base_root, delta_root, true);
            inc_fresh.push(inf);
            inc_delta.push(ind);
            inc_pin.push(inp);
            inc_revive.push(inr);
        }

        println!(
            "--- Scale: {leaf_count} leaves ({total_nodes} total index blobs, delta={delta_nodes} new index blobs) ---"
        );
        println!(
            "{:<24} | {:<32} | {:<32} | {:<10}",
            "Operation", "full_trace (before)", "incremental_cache (after)", "Speedup"
        );
        println!("{}", "-".repeat(106));

        for (name, before, after) in [
            ("fresh base register", &full_fresh, &inc_fresh),
            ("delta register (10 dirty)", &full_delta, &inc_delta),
            ("pin live leased snap", &full_pin, &inc_pin),
            ("revive lapsed base", &full_revive, &inc_revive),
        ] {
            let (b_med, b_min, b_max, b_gets, b_heads) = summarize(before);
            let (a_med, a_min, a_max, a_gets, a_heads) = summarize(after);
            let speedup = if a_med > 0.0 { b_med / a_med } else { 0.0 };
            println!(
                "{:<24} | {:>6.2}ms [{:>5.2}-{:>5.2}] {:>5}g/{}h | {:>6.2}ms [{:>5.2}-{:>5.2}] {:>5}g/{}h | {:>6.1}x",
                name,
                b_med,
                b_min,
                b_max,
                b_gets,
                b_heads,
                a_med,
                a_min,
                a_max,
                a_gets,
                a_heads,
                speedup
            );
        }
        println!();
    }
}
