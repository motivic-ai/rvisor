#![forbid(unsafe_code)]

//! Benchmark for `DictScan` (`0x0309`) through the real `DataServer` over loopback TCP
//! (standalone, no Raft, in-memory durability) plus same-run in-process data-structure models
//! comparing `HashMap` alone, `HashMap` + `BTreeSet`, `BTreeMap` alone, and full-pass `HashMap`
//! scans.
//!
//! Run optimised:
//! ```sh
//! cargo bench -p rvisor-infra-data --bench dict_scan
//! ```
//!
//! Smaller smoke run:
//! ```sh
//! DICT_SCAN_BENCH_KEYS=10000 DICT_SCAN_BENCH_PAGES=20 DICT_SCAN_BENCH_WRITER_SECS=1 \
//!   cargo bench -p rvisor-infra-data --bench dict_scan
//! ```

use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::hint::black_box;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataService, FastBuildHasher, ListenEndpoint,
    MAX_DICT_SCAN_LIMIT, MAX_DICT_SCAN_PREVIEW_BYTES, ObjectKind,
};

const DEFAULT_KEYS: usize = 1_000_000;
const DEFAULT_PAGES: usize = 200;
const DEFAULT_WRITER_SECS: u64 = 5;
const NUM_WRITERS: usize = 4;
const SEED_BATCH: usize = 1_000;
const KEY_PREFIXES: [&[u8; 4]; 4] = [b"app/", b"cfg/", b"job/", b"usr/"];
const VALUE_LEN: usize = 64;
const WARMUP_PAGES: usize = 5;
const FULLPASS_MODEL_MAX_PAGES: usize = 20;

struct Config {
    num_keys: usize,
    pages: usize,
    writer_secs: u64,
}

fn parse_config() -> Config {
    let mut num_keys = std::env::var("DICT_SCAN_BENCH_KEYS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_KEYS);
    let mut pages = std::env::var("DICT_SCAN_BENCH_PAGES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_PAGES);
    let mut writer_secs = std::env::var("DICT_SCAN_BENCH_WRITER_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_WRITER_SECS);

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--keys" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    num_keys = v;
                }
            }
            "--pages" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    pages = v;
                }
            }
            "--writer-secs" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    writer_secs = v;
                }
            }
            // Cargo passes `--bench` to `harness = false` targets.
            _ => {}
        }
    }

    assert!(num_keys >= 4, "num_keys must be >= 4");
    assert!(pages >= 1, "pages must be >= 1");
    assert!(writer_secs >= 1, "writer_secs must be >= 1");
    Config {
        num_keys,
        pages,
        writer_secs,
    }
}

/// Write the `rank`-th key in ascending byte order (`0..num_keys`) into a 24-byte buffer:
/// 4-byte prefix (`app/`, `cfg/`, `job/`, `usr/`) + 20-byte zero-padded decimal index.
fn write_key_by_rank(rank: usize, num_keys: usize, out: &mut [u8; 24]) {
    let per_prefix = num_keys / KEY_PREFIXES.len();
    let rem = num_keys % KEY_PREFIXES.len();
    let mut offset = 0usize;
    for (p_idx, pref) in KEY_PREFIXES.iter().enumerate() {
        let count = per_prefix + usize::from(p_idx < rem);
        if rank < offset + count {
            let mut local = rank - offset;
            out[0..4].copy_from_slice(*pref);
            for pos in (4..24).rev() {
                out[pos] = b'0' + (local % 10) as u8;
                local /= 10;
            }
            return;
        }
        offset += count;
    }
    unreachable!("rank {rank} out of bounds for {num_keys}")
}

fn make_key_by_rank(rank: usize, num_keys: usize) -> Vec<u8> {
    let mut buf = [0u8; 24];
    write_key_by_rank(rank, num_keys, &mut buf);
    buf.to_vec()
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Write a unique 24-byte key disjoint from seeded decimal keys (`out[4] == tag`), uniformly
/// distributed across the 4 prefixes and across each prefix's keyspace so B-tree inserts do not
/// cluster at a single leaf.
fn write_unique_spread_key(tag: u8, tid: usize, seq: u64, h: u64, out: &mut [u8; 24]) {
    let pref = KEY_PREFIXES[(h as usize) % KEY_PREFIXES.len()];
    out[0..4].copy_from_slice(pref);
    out[4] = tag;
    for i in 0..8 {
        out[5 + i] = HEX[((h >> (60 - i * 4)) & 0xF) as usize];
    }
    out[13] = HEX[(tid >> 4) & 0xF];
    out[14] = HEX[tid & 0xF];
    for i in 0..9 {
        out[15 + i] = HEX[((seq >> (32 - i * 4)) & 0xF) as usize];
    }
}

fn make_value(seed: u64) -> Vec<u8> {
    let mut v = vec![0x5Au8; VALUE_LEN];
    v[..8].copy_from_slice(&seed.to_le_bytes());
    v
}

#[inline]
fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

struct LatencyStats {
    p50_ns: u64,
    p99_ns: u64,
    max_ns: u64,
}

fn summarize_ns(samples: &mut [u64]) -> LatencyStats {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    let n = samples.len();
    let p50_ns = samples[n / 2];
    let p99_idx = ((n - 1) * 99) / 100;
    let p99_ns = samples[p99_idx];
    let max_ns = samples[n - 1];
    LatencyStats {
        p50_ns,
        p99_ns,
        max_ns,
    }
}

fn fmt_us(ns: u64) -> f64 {
    (ns as f64) / 1_000.0
}

fn fmt_ms(ns: u64) -> f64 {
    (ns as f64) / 1_000_000.0
}

fn cursor_specs(num_keys: usize, pages: usize) -> [(&'static str, Option<Vec<u8>>); 3] {
    let limit = MAX_DICT_SCAN_LIMIT as usize;
    let window = pages.saturating_mul(limit);
    let mid_rank = num_keys / 2;
    let end_rank = if num_keys > window {
        num_keys - window
    } else {
        (num_keys * 3) / 4
    };
    [
        ("start", None),
        ("middle", Some(make_key_by_rank(mid_rank, num_keys))),
        ("end", Some(make_key_by_rank(end_rank, num_keys))),
    ]
}

fn measure_scan_pages(
    client: &mut DataClient,
    oid: u64,
    start_cursor: Option<&[u8]>,
    pages: usize,
) -> LatencyStats {
    let limit = MAX_DICT_SCAN_LIMIT;
    let preview_bytes = MAX_DICT_SCAN_PREVIEW_BYTES;

    let mut after = start_cursor.map(<[u8]>::to_vec);
    for _ in 0..WARMUP_PAGES {
        let resp = client
            .dict_scan(oid, b"", after.as_deref(), limit, preview_bytes, false)
            .expect("warmup dict_scan");
        if resp.done || resp.entries.is_empty() {
            after = start_cursor.map(<[u8]>::to_vec);
        } else {
            after = Some(resp.entries.last().unwrap().key.clone());
        }
    }

    let mut samples = Vec::with_capacity(pages);
    let mut after = start_cursor.map(<[u8]>::to_vec);
    for _ in 0..pages {
        let t0 = Instant::now();
        let resp = client
            .dict_scan(oid, b"", after.as_deref(), limit, preview_bytes, false)
            .expect("measured dict_scan");
        let elapsed_ns = t0.elapsed().as_nanos() as u64;
        samples.push(elapsed_ns);
        black_box(resp.entries.len());
        if resp.done || resp.entries.is_empty() {
            after = start_cursor.map(<[u8]>::to_vec);
        } else {
            after = Some(resp.entries.last().unwrap().key.clone());
        }
    }
    summarize_ns(&mut samples)
}

#[derive(Clone, Copy)]
enum WriterWorkload {
    OverwriteExisting,
    InsertNew,
    PutThenDeleteChurn,
}

fn spawn_writers(
    addr: &str,
    oid: u64,
    num_keys: usize,
    workload: WriterWorkload,
    barrier: Arc<Barrier>,
    stop: Arc<AtomicBool>,
    record_latencies: bool,
) -> Vec<thread::JoinHandle<(u64, Vec<u64>)>> {
    let mut handles = Vec::with_capacity(NUM_WRITERS);
    for tid in 0..NUM_WRITERS {
        let addr = addr.to_owned();
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let mut client = DataClient::connect_str(&addr).expect("writer connect");
            let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ ((tid as u64 + 1) * 0xBF58_476D_1CE4_E5B9);
            let mut val = make_value(tid as u64);
            let mut ops = 0u64;
            let mut seq = 0u64;
            let mut lats = if record_latencies {
                Vec::with_capacity(65_536)
            } else {
                Vec::new()
            };
            let mut key_buf = [0u8; 24];
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                match workload {
                    WriterWorkload::OverwriteExisting => {
                        let rank = (xorshift64(&mut rng) as usize) % num_keys;
                        write_key_by_rank(rank, num_keys, &mut key_buf);
                        val[..8].copy_from_slice(&ops.to_le_bytes());
                        let t0 = Instant::now();
                        client
                            .dict_put(oid, &[(key_buf.as_slice(), val.as_slice())], false)
                            .expect("writer dict_put");
                        if record_latencies {
                            lats.push(t0.elapsed().as_nanos() as u64);
                        }
                        ops += 1;
                    }
                    WriterWorkload::InsertNew => {
                        let h = xorshift64(&mut rng);
                        write_unique_spread_key(b'n', tid, seq, h, &mut key_buf);
                        seq += 1;
                        val[..8].copy_from_slice(&seq.to_le_bytes());
                        let t0 = Instant::now();
                        client
                            .dict_put(oid, &[(key_buf.as_slice(), val.as_slice())], false)
                            .expect("writer insert dict_put");
                        if record_latencies {
                            lats.push(t0.elapsed().as_nanos() as u64);
                        }
                        ops += 1;
                    }
                    WriterWorkload::PutThenDeleteChurn => {
                        let h = xorshift64(&mut rng);
                        write_unique_spread_key(b'c', tid, seq, h, &mut key_buf);
                        seq += 1;
                        val[..8].copy_from_slice(&seq.to_le_bytes());
                        let t0 = Instant::now();
                        client
                            .dict_put(oid, &[(key_buf.as_slice(), val.as_slice())], false)
                            .expect("writer churn dict_put");
                        if record_latencies {
                            lats.push(t0.elapsed().as_nanos() as u64);
                        }
                        ops += 1;
                        let t1 = Instant::now();
                        client
                            .dict_delete(oid, &[key_buf.as_slice()], false)
                            .expect("writer churn dict_delete");
                        if record_latencies {
                            lats.push(t1.elapsed().as_nanos() as u64);
                        }
                        ops += 1;
                    }
                }
            }
            (ops, lats)
        }));
    }
    handles
}

fn run_writer_window(
    addr: &str,
    oid: u64,
    num_keys: usize,
    workload: WriterWorkload,
    duration: Duration,
    with_viewer: bool,
) -> (f64, LatencyStats, u64) {
    let parties = NUM_WRITERS + 1 + usize::from(with_viewer);
    let barrier = Arc::new(Barrier::new(parties));
    let stop = Arc::new(AtomicBool::new(false));
    let viewer_pages = Arc::new(AtomicU64::new(0));

    let writer_handles = spawn_writers(
        addr,
        oid,
        num_keys,
        workload,
        Arc::clone(&barrier),
        Arc::clone(&stop),
        true,
    );

    let viewer_handle = if with_viewer {
        let addr = addr.to_owned();
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        let viewer_pages = Arc::clone(&viewer_pages);
        Some(thread::spawn(move || {
            let mut client = DataClient::connect_str(&addr).expect("viewer connect");
            let mut after: Option<Vec<u8>> = None;
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let resp = client
                    .dict_scan(
                        oid,
                        b"",
                        after.as_deref(),
                        MAX_DICT_SCAN_LIMIT,
                        MAX_DICT_SCAN_PREVIEW_BYTES,
                        false,
                    )
                    .expect("viewer dict_scan");
                viewer_pages.fetch_add(1, Ordering::Relaxed);
                if resp.done || resp.entries.is_empty() {
                    after = None;
                } else {
                    after = Some(resp.entries.last().unwrap().key.clone());
                }
            }
        }))
    } else {
        None
    };

    barrier.wait();
    let t0 = Instant::now();
    thread::sleep(duration);
    stop.store(true, Ordering::Relaxed);
    let elapsed = t0.elapsed();

    let mut total_ops = 0u64;
    let mut all_lats = Vec::new();
    for h in writer_handles {
        let (ops, lats) = h.join().expect("writer join");
        total_ops += ops;
        all_lats.extend_from_slice(&lats);
    }
    if let Some(vh) = viewer_handle {
        vh.join().expect("viewer join");
    }

    let ops_per_sec = (total_ops as f64) / elapsed.as_secs_f64();
    let stats = summarize_ns(&mut all_lats);
    (ops_per_sec, stats, viewer_pages.load(Ordering::Relaxed))
}

/// Measure the cold first `DictScan` page (which builds the ordered index) while 4 writer threads
/// run continuous `DictPut` overwrites, reporting both the first-page latency and writer latencies
/// overlapping the build (including the longest single `DictPut`).
fn measure_first_page_with_writers(
    addr: &str,
    client: &mut DataClient,
    oid: u64,
    num_keys: usize,
) -> (u64, LatencyStats, usize) {
    let barrier = Arc::new(Barrier::new(NUM_WRITERS + 1));
    let recording = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let mut handles = Vec::with_capacity(NUM_WRITERS);
    for tid in 0..NUM_WRITERS {
        let addr = addr.to_owned();
        let barrier = Arc::clone(&barrier);
        let recording = Arc::clone(&recording);
        let stop = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let mut c = DataClient::connect_str(&addr).expect("first-page writer connect");
            let mut rng = 0x517C_C1B7_2722_0A95u64 ^ ((tid as u64 + 1) * 0x94D0_49BB_1331_11EB);
            let mut val = make_value(tid as u64);
            let mut ops = 0u64;
            let mut lats = Vec::with_capacity(16_384);
            let mut key_buf = [0u8; 24];
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let rank = (xorshift64(&mut rng) as usize) % num_keys;
                write_key_by_rank(rank, num_keys, &mut key_buf);
                val[..8].copy_from_slice(&ops.to_le_bytes());
                let rec_before = recording.load(Ordering::Relaxed);
                let t0 = Instant::now();
                c.dict_put(oid, &[(key_buf.as_slice(), val.as_slice())], false)
                    .expect("first-page writer dict_put");
                let elapsed_ns = t0.elapsed().as_nanos() as u64;
                let rec_after = recording.load(Ordering::Relaxed);
                if rec_before || rec_after {
                    lats.push(elapsed_ns);
                }
                ops += 1;
            }
            lats
        }));
    }

    barrier.wait();
    thread::sleep(Duration::from_millis(100));

    recording.store(true, Ordering::Release);
    let t0 = Instant::now();
    let resp = client
        .dict_scan(
            oid,
            b"",
            None,
            MAX_DICT_SCAN_LIMIT,
            MAX_DICT_SCAN_PREVIEW_BYTES,
            false,
        )
        .expect("first page dict_scan");
    let first_page_ns = t0.elapsed().as_nanos() as u64;
    recording.store(false, Ordering::Release);
    stop.store(true, Ordering::Release);
    black_box(resp.entries.len());

    let mut all_lats = Vec::new();
    for h in handles {
        all_lats.extend_from_slice(&h.join().expect("first-page writer join"));
    }
    let sample_count = all_lats.len();
    let stats = summarize_ns(&mut all_lats);
    (first_page_ns, stats, sample_count)
}

fn shuffled_ranks(num_keys: usize, seed: u64) -> Vec<usize> {
    let mut ranks: Vec<usize> = (0..num_keys).collect();
    let mut rng = seed;
    for i in (1..ranks.len()).rev() {
        let j = (xorshift64(&mut rng) as usize) % (i + 1);
        ranks.swap(i, j);
    }
    ranks
}

fn bulk_load_shuffled(
    client: &mut DataClient,
    oid: u64,
    num_keys: usize,
    order: &[usize],
) -> Duration {
    let t0 = Instant::now();
    let mut batch: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(SEED_BATCH);
    for (idx, &rank) in order.iter().enumerate() {
        batch.push((make_key_by_rank(rank, num_keys), make_value(rank as u64)));
        if batch.len() == SEED_BATCH || idx + 1 == order.len() {
            client
                .dict_put(oid, &batch, false)
                .expect("bulk_load dict_put");
            batch.clear();
        }
    }
    t0.elapsed()
}

struct ModelScanCandidate<'a> {
    key: &'a [u8],
    val: &'a [u8],
}

impl Eq for ModelScanCandidate<'_> {}

impl PartialEq for ModelScanCandidate<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Ord for ModelScanCandidate<'_> {
    #[inline]
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.key.cmp(other.key)
    }
}

impl PartialOrd for ModelScanCandidate<'_> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

fn run_in_process_models(cfg: &Config, cursors: &[(&'static str, Option<Vec<u8>>); 3]) {
    println!();
    println!("=== In-process data-structure models (model ONLY, NOT the service) ===");
    println!(
        "NOTE: Measures raw data structures in-process on {} keys (24B key, {}B value; no RwLock, wire framing, or TCP).",
        cfg.num_keys, VALUE_LEN
    );

    let insert_order = shuffled_ranks(cfg.num_keys, 0xD1B5_4A32_D192_ED03);
    let lookup_order = shuffled_ranks(cfg.num_keys, 0xA076_1D64_78BD_642F);
    let overwrite_order = shuffled_ranks(cfg.num_keys, 0xE703_7ED1_A0B4_28DB);

    let pairs: Vec<(Vec<u8>, Vec<u8>)> = insert_order
        .iter()
        .map(|&rank| {
            (
                make_key_by_rank(rank, cfg.num_keys),
                make_value(rank as u64),
            )
        })
        .collect();
    let lookup_keys: Vec<Vec<u8>> = lookup_order
        .iter()
        .map(|&rank| make_key_by_rank(rank, cfg.num_keys))
        .collect();
    let overwrite_keys: Vec<Vec<u8>> = overwrite_order
        .iter()
        .map(|&rank| make_key_by_rank(rank, cfg.num_keys))
        .collect();
    let new_val = make_value(0xDEAD_BEEF);

    // 1. HashMap alone: insert, random point reads, random overwrites, and full-pass scan model.
    let pairs_hm = pairs.clone();
    let t_hm_ins0 = Instant::now();
    let mut hm_only: HashMap<Vec<u8>, Vec<u8>, FastBuildHasher> =
        HashMap::with_hasher(FastBuildHasher::new());
    for (k, v) in pairs_hm {
        hm_only.insert(k, v);
    }
    let hm_ins = t_hm_ins0.elapsed();
    black_box(hm_only.len());

    let t_hm_get0 = Instant::now();
    let mut hm_sum = 0usize;
    for k in &lookup_keys {
        if let Some(v) = hm_only.get(k) {
            hm_sum = hm_sum.wrapping_add(v[0] as usize);
        }
    }
    let hm_get = t_hm_get0.elapsed();
    black_box(hm_sum);

    let t_hm_ov0 = Instant::now();
    for k in &overwrite_keys {
        if let Some(v) = hm_only.get_mut(k) {
            v.copy_from_slice(&new_val);
        }
    }
    let hm_ov = t_hm_ov0.elapsed();
    black_box(hm_only.len());

    // Round 1 design as a model: full pass over HashMap keeping 200 smallest keys above cursor.
    let limit = MAX_DICT_SCAN_LIMIT as usize;
    let preview_cap = MAX_DICT_SCAN_PREVIEW_BYTES as usize;
    let fullpass_pages = cfg.pages.min(FULLPASS_MODEL_MAX_PAGES);
    let mut fullpass_results: Vec<(&'static str, LatencyStats)> = Vec::with_capacity(3);
    let mut page_buf: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(limit);
    for (label, start_cursor) in cursors {
        let mut samples = Vec::with_capacity(fullpass_pages);
        let mut after = start_cursor.clone();
        for _ in 0..fullpass_pages {
            let t0 = Instant::now();
            page_buf.clear();
            let mut heap: BinaryHeap<ModelScanCandidate<'_>> = BinaryHeap::with_capacity(limit);
            for (k, v) in &hm_only {
                let ks = k.as_slice();
                if let Some(ref c) = after
                    && ks <= c.as_slice()
                {
                    continue;
                }
                if heap.len() < limit {
                    heap.push(ModelScanCandidate {
                        key: ks,
                        val: v.as_slice(),
                    });
                } else if let Some(top) = heap.peek()
                    && ks < top.key
                {
                    *heap.peek_mut().expect("heap non-empty") = ModelScanCandidate {
                        key: ks,
                        val: v.as_slice(),
                    };
                }
            }
            let selected = heap.into_sorted_vec();
            for cand in selected {
                let take = preview_cap.min(cand.val.len());
                page_buf.push((cand.key.to_vec(), cand.val[..take].to_vec()));
            }
            let elapsed_ns = t0.elapsed().as_nanos() as u64;
            samples.push(elapsed_ns);
            black_box(page_buf.len());
            if page_buf.len() < limit {
                after = start_cursor.clone();
            } else {
                after = Some(page_buf.last().unwrap().0.clone());
            }
        }
        fullpass_results.push((label, summarize_ns(&mut samples)));
    }
    drop(hm_only);

    // 2. BTreeMap alone (always-on ordered primary map alternative): insert, point reads, overwrites.
    let pairs_btm = pairs.clone();
    let t_btm_ins0 = Instant::now();
    let mut btm_only: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for (k, v) in pairs_btm {
        btm_only.insert(k, v);
    }
    let btm_ins = t_btm_ins0.elapsed();
    black_box(btm_only.len());

    let t_btm_get0 = Instant::now();
    let mut btm_sum = 0usize;
    for k in &lookup_keys {
        if let Some(v) = btm_only.get(k) {
            btm_sum = btm_sum.wrapping_add(v[0] as usize);
        }
    }
    let btm_get = t_btm_get0.elapsed();
    black_box(btm_sum);

    let t_btm_ov0 = Instant::now();
    for k in &overwrite_keys {
        if let Some(v) = btm_only.get_mut(k) {
            v.copy_from_slice(&new_val);
        }
    }
    let btm_ov = t_btm_ov0.elapsed();
    black_box(btm_only.len());
    drop(btm_only);

    // 3. HashMap + BTreeSet<Vec<u8>> (Round 1 model, kept identical for comparison).
    let t_idx0 = Instant::now();
    let mut hm_with_idx: HashMap<Vec<u8>, Vec<u8>, FastBuildHasher> =
        HashMap::with_hasher(FastBuildHasher::new());
    let mut btree: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (k, v) in pairs {
        btree.insert(k.clone());
        hm_with_idx.insert(k, v);
    }
    let idx_ins = t_idx0.elapsed();
    black_box((hm_with_idx.len(), btree.len()));

    let n = cfg.num_keys as f64;
    println!(
        "  model_insert    HashMap alone       {:8.2} ms  ({:7.1} ns/key, {:10.0} keys/s)",
        hm_ins.as_secs_f64() * 1e3,
        hm_ins.as_secs_f64() * 1e9 / n,
        n / hm_ins.as_secs_f64(),
    );
    println!(
        "  model_insert    HashMap + BTreeSet  {:8.2} ms  ({:7.1} ns/key, {:10.0} keys/s)  ratio={:.2}x",
        idx_ins.as_secs_f64() * 1e3,
        idx_ins.as_secs_f64() * 1e9 / n,
        n / idx_ins.as_secs_f64(),
        idx_ins.as_secs_f64() / hm_ins.as_secs_f64(),
    );
    println!(
        "  model_insert    BTreeMap alone      {:8.2} ms  ({:7.1} ns/key, {:10.0} keys/s)  ratio={:.2}x",
        btm_ins.as_secs_f64() * 1e3,
        btm_ins.as_secs_f64() * 1e9 / n,
        n / btm_ins.as_secs_f64(),
        btm_ins.as_secs_f64() / hm_ins.as_secs_f64(),
    );
    println!(
        "  model_get       HashMap alone       {:8.2} ms  ({:7.1} ns/key, {:10.0} keys/s)",
        hm_get.as_secs_f64() * 1e3,
        hm_get.as_secs_f64() * 1e9 / n,
        n / hm_get.as_secs_f64(),
    );
    println!(
        "  model_get       BTreeMap alone      {:8.2} ms  ({:7.1} ns/key, {:10.0} keys/s)  ratio={:.2}x",
        btm_get.as_secs_f64() * 1e3,
        btm_get.as_secs_f64() * 1e9 / n,
        n / btm_get.as_secs_f64(),
        btm_get.as_secs_f64() / hm_get.as_secs_f64(),
    );
    println!(
        "  model_overwrite HashMap alone       {:8.2} ms  ({:7.1} ns/key, {:10.0} keys/s)",
        hm_ov.as_secs_f64() * 1e3,
        hm_ov.as_secs_f64() * 1e9 / n,
        n / hm_ov.as_secs_f64(),
    );
    println!(
        "  model_overwrite BTreeMap alone      {:8.2} ms  ({:7.1} ns/key, {:10.0} keys/s)  ratio={:.2}x",
        btm_ov.as_secs_f64() * 1e3,
        btm_ov.as_secs_f64() * 1e9 / n,
        n / btm_ov.as_secs_f64(),
        btm_ov.as_secs_f64() / hm_ov.as_secs_f64(),
    );

    for (label, st) in fullpass_results {
        println!(
            "  model_fullpass_page cursor={:<6}   p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (pages={})",
            label,
            fmt_ms(st.p50_ns),
            fmt_ms(st.p99_ns),
            fmt_ms(st.max_ns),
            fullpass_pages,
        );
    }

    // 4. 200-key range read from BTreeSet + HashMap lookup at the same three cursors.
    for (label, start_cursor) in cursors {
        let mut samples = Vec::with_capacity(cfg.pages);
        let mut after = start_cursor.clone();
        for _ in 0..cfg.pages {
            let t0 = Instant::now();
            page_buf.clear();
            let iter = match &after {
                None => btree.range::<[u8], _>((Bound::Unbounded, Bound::Unbounded)),
                Some(c) => {
                    btree.range::<[u8], _>((Bound::Excluded(c.as_slice()), Bound::Unbounded))
                }
            };
            for k in iter.take(limit) {
                let val = hm_with_idx.get(k).expect("key in index exists in map");
                let take = preview_cap.min(val.len());
                page_buf.push((k.clone(), val[..take].to_vec()));
            }
            let elapsed_ns = t0.elapsed().as_nanos() as u64;
            samples.push(elapsed_ns);
            black_box(page_buf.len());
            if page_buf.len() < limit {
                after = start_cursor.clone();
            } else {
                after = Some(page_buf.last().unwrap().0.clone());
            }
        }
        let st = summarize_ns(&mut samples);
        println!(
            "  model_btree_page cursor={:<6}      p50={:8.2} us  p99={:8.2} us  max={:8.2} us  (pages={})",
            label,
            fmt_us(st.p50_ns),
            fmt_us(st.p99_ns),
            fmt_us(st.max_ns),
            cfg.pages,
        );
    }
}

fn main() {
    let cfg = parse_config();
    let cursors = cursor_specs(cfg.num_keys, cfg.pages);

    println!(
        "=== rvisor-infra-data: DictScan benchmark (standalone TCP loopback, --durability memory) ==="
    );
    println!(
        "config: keys={} (24B key, 4 prefixes, {}B value), limit={}, preview_bytes={}, pages/cursor={}, writers={}, writer_window={}s",
        cfg.num_keys,
        VALUE_LEN,
        MAX_DICT_SCAN_LIMIT,
        MAX_DICT_SCAN_PREVIEW_BYTES,
        cfg.pages,
        NUM_WRITERS,
        cfg.writer_secs,
    );

    // Real DataServer over loopback TCP, standalone (no Raft), in-memory durability.
    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind bench server")
        .spawn();
    let addr = server.bound_addr().to_string();

    let mut client = DataClient::connect_str(&addr).expect("connect bench client");
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "scan"))
        .expect("create bench dict");
    let oid = dict.object_id;

    let t_seed0 = Instant::now();
    let mut batch: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(SEED_BATCH);
    for rank in 0..cfg.num_keys {
        batch.push((
            make_key_by_rank(rank, cfg.num_keys),
            make_value(rank as u64),
        ));
        if batch.len() == SEED_BATCH || rank + 1 == cfg.num_keys {
            client.dict_put(oid, &batch, false).expect("seed dict_put");
            batch.clear();
        }
    }
    let seed_elapsed = t_seed0.elapsed();
    assert_eq!(
        client.dict_len(oid, false).expect("dict_len"),
        cfg.num_keys as u64
    );
    assert!(
        !svc.dict_scan_index_stats(oid).unwrap().has_index,
        "seeded dict must start with no scan index"
    );
    println!(
        "seeded {} keys in {:.2}s ({:.0} keys/s)",
        cfg.num_keys,
        seed_elapsed.as_secs_f64(),
        (cfg.num_keys as f64) / seed_elapsed.as_secs_f64(),
    );

    // Measure writers with no viewer and NO index before warming the index on the main dict.
    let window = Duration::from_secs(cfg.writer_secs);
    let (tput_no_idx, lat_no_idx, _) = run_writer_window(
        &addr,
        oid,
        cfg.num_keys,
        WriterWorkload::OverwriteExisting,
        window,
        false,
    );
    assert!(!svc.dict_scan_index_stats(oid).unwrap().has_index);

    // First page (cold index build) while 4 writers run continuous DictPut overwrites.
    println!();
    println!(
        "--- Phase 0: Cold first page (index build) with {} writer threads running DictPut ---",
        NUM_WRITERS
    );
    let (first_page_with_writers_ns, build_writer_lat, build_writer_samples) =
        measure_first_page_with_writers(&addr, &mut client, oid, cfg.num_keys);
    assert!(svc.dict_scan_index_stats(oid).unwrap().has_index);
    println!(
        "  first_page_build_with_writers       {:8.3} ms",
        fmt_ms(first_page_with_writers_ns),
    );
    println!(
        "  writers_during_first_page           p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (samples={})",
        fmt_ms(build_writer_lat.p50_ns),
        fmt_ms(build_writer_lat.p99_ns),
        fmt_ms(build_writer_lat.max_ns),
        build_writer_samples,
    );

    // Phase 1: Page latency with no writers (warm index).
    println!();
    println!(
        "--- Phase 1: DictScan page latency (warm index, no writers, limit=200, preview=4096) ---"
    );
    for (label, start_cursor) in &cursors {
        let st = measure_scan_pages(&mut client, oid, start_cursor.as_deref(), cfg.pages);
        println!(
            "  scan_no_writers  cursor={:<6}      p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (pages={})",
            label,
            fmt_ms(st.p50_ns),
            fmt_ms(st.p99_ns),
            fmt_ms(st.max_ns),
            cfg.pages,
        );
    }

    // Phase 2: Page latency with 4 writer threads running DictPut on the same dict (warm index).
    println!();
    println!(
        "--- Phase 2: DictScan page latency (warm index, {} writer threads running DictPut) ---",
        NUM_WRITERS
    );
    {
        let barrier = Arc::new(Barrier::new(NUM_WRITERS + 1));
        let stop = Arc::new(AtomicBool::new(false));
        let handles = spawn_writers(
            &addr,
            oid,
            cfg.num_keys,
            WriterWorkload::OverwriteExisting,
            Arc::clone(&barrier),
            Arc::clone(&stop),
            false,
        );
        barrier.wait();
        for (label, start_cursor) in &cursors {
            let st = measure_scan_pages(&mut client, oid, start_cursor.as_deref(), cfg.pages);
            println!(
                "  scan_with_writers cursor={:<6}     p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (pages={})",
                label,
                fmt_ms(st.p50_ns),
                fmt_ms(st.p99_ns),
                fmt_ms(st.max_ns),
                cfg.pages,
            );
        }
        stop.store(true, Ordering::Relaxed);
        for h in handles {
            let _ = h.join().expect("writer join");
        }
    }

    // Phase 3: Writer throughput & p99 latency across index states and workloads.
    println!();
    println!(
        "--- Phase 3: Writer throughput & latency ({} writer threads, {}s window) ---",
        NUM_WRITERS, cfg.writer_secs
    );
    println!(
        "  writers_no_viewer                   {:10.0} ops/s  p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (no index, overwrite)",
        tput_no_idx,
        fmt_ms(lat_no_idx.p50_ns),
        fmt_ms(lat_no_idx.p99_ns),
        fmt_ms(lat_no_idx.max_ns),
    );

    // Refresh idle timer before each warm-index writer window.
    let _ = client
        .dict_scan(oid, b"", None, 1, 0, false)
        .expect("refresh scan");
    assert!(svc.dict_scan_index_stats(oid).unwrap().has_index);
    let (tput_warm_ov, lat_warm_ov, _) = run_writer_window(
        &addr,
        oid,
        cfg.num_keys,
        WriterWorkload::OverwriteExisting,
        window,
        false,
    );
    println!(
        "  writers_warm_index_overwrite        {:10.0} ops/s  p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (ratio={:.2}x)",
        tput_warm_ov,
        fmt_ms(lat_warm_ov.p50_ns),
        fmt_ms(lat_warm_ov.p99_ns),
        fmt_ms(lat_warm_ov.max_ns),
        tput_warm_ov / tput_no_idx,
    );

    let _ = client
        .dict_scan(oid, b"", None, 1, 0, false)
        .expect("refresh scan");
    assert!(svc.dict_scan_index_stats(oid).unwrap().has_index);
    let (tput_viewer, lat_viewer, viewer_pages) = run_writer_window(
        &addr,
        oid,
        cfg.num_keys,
        WriterWorkload::OverwriteExisting,
        window,
        true,
    );
    println!(
        "  writers_with_1_viewer               {:10.0} ops/s  p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (viewer_pages={}, tput_ratio={:.2}x)",
        tput_viewer,
        fmt_ms(lat_viewer.p50_ns),
        fmt_ms(lat_viewer.p99_ns),
        fmt_ms(lat_viewer.max_ns),
        viewer_pages,
        tput_viewer / tput_no_idx,
    );

    let _ = client
        .dict_scan(oid, b"", None, 1, 0, false)
        .expect("refresh scan");
    assert!(svc.dict_scan_index_stats(oid).unwrap().has_index);
    let (tput_warm_churn, lat_warm_churn, _) = run_writer_window(
        &addr,
        oid,
        cfg.num_keys,
        WriterWorkload::PutThenDeleteChurn,
        window,
        false,
    );
    println!(
        "  writers_warm_index_churn            {:10.0} ops/s  p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (put+del RPCs, ratio={:.2}x)",
        tput_warm_churn,
        fmt_ms(lat_warm_churn.p50_ns),
        fmt_ms(lat_warm_churn.p99_ns),
        fmt_ms(lat_warm_churn.max_ns),
        tput_warm_churn / tput_no_idx,
    );

    let _ = client
        .dict_scan(oid, b"", None, 1, 0, false)
        .expect("refresh scan");
    assert!(svc.dict_scan_index_stats(oid).unwrap().has_index);
    let (tput_warm_ins, lat_warm_ins, _) = run_writer_window(
        &addr,
        oid,
        cfg.num_keys,
        WriterWorkload::InsertNew,
        window,
        false,
    );
    println!(
        "  writers_warm_index_insert           {:10.0} ops/s  p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (new keys, ratio={:.2}x)",
        tput_warm_ins,
        fmt_ms(lat_warm_ins.p50_ns),
        fmt_ms(lat_warm_ins.p99_ns),
        fmt_ms(lat_warm_ins.max_ns),
        tput_warm_ins / tput_no_idx,
    );

    // Free main dict before Phase 4 bulk loads so peak RSS stays bounded.
    client.delete_object(oid).expect("delete main bench dict");

    // Phase 4: Bulk load of N new shuffled keys (no index vs warm index) + cold build without writers.
    println!();
    println!(
        "--- Phase 4: Bulk load of {} shuffled new keys (batch={}) + cold build without writers ---",
        cfg.num_keys, SEED_BATCH
    );
    let bulk_order = shuffled_ranks(cfg.num_keys, 0xD1B5_4A32_D192_ED03);

    let d_cold = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "bench",
            "bulk-cold",
        ))
        .expect("create bulk-cold dict");
    let bulk_cold_elapsed =
        bulk_load_shuffled(&mut client, d_cold.object_id, cfg.num_keys, &bulk_order);
    assert!(
        !svc.dict_scan_index_stats(d_cold.object_id)
            .unwrap()
            .has_index
    );
    let bulk_cold_kps = (cfg.num_keys as f64) / bulk_cold_elapsed.as_secs_f64();
    println!(
        "  bulk_load_no_index                  {:8.3} s   ({:10.0} keys/s)",
        bulk_cold_elapsed.as_secs_f64(),
        bulk_cold_kps,
    );

    // Cold first page on the 1M-key dict with no writers.
    let t_fp0 = Instant::now();
    let fp_resp = client
        .dict_scan(
            d_cold.object_id,
            b"",
            None,
            MAX_DICT_SCAN_LIMIT,
            MAX_DICT_SCAN_PREVIEW_BYTES,
            false,
        )
        .expect("cold first page no writers");
    let first_page_no_writers_ns = t_fp0.elapsed().as_nanos() as u64;
    black_box(fp_resp.entries.len());
    assert!(
        svc.dict_scan_index_stats(d_cold.object_id)
            .unwrap()
            .has_index
    );
    println!(
        "  first_page_build_no_writers         {:8.3} ms",
        fmt_ms(first_page_no_writers_ns),
    );
    client
        .delete_object(d_cold.object_id)
        .expect("delete bulk-cold dict");

    let d_warm = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "bench",
            "bulk-warm",
        ))
        .expect("create bulk-warm dict");
    // Build empty warm index before loading.
    let _ = client
        .dict_scan(d_warm.object_id, b"", None, 1, 0, false)
        .expect("warm empty dict");
    assert!(
        svc.dict_scan_index_stats(d_warm.object_id)
            .unwrap()
            .has_index
    );
    let bulk_warm_elapsed =
        bulk_load_shuffled(&mut client, d_warm.object_id, cfg.num_keys, &bulk_order);
    assert_eq!(
        svc.dict_scan_index_stats(d_warm.object_id)
            .unwrap()
            .index_len,
        cfg.num_keys
    );
    let bulk_warm_kps = (cfg.num_keys as f64) / bulk_warm_elapsed.as_secs_f64();
    println!(
        "  bulk_load_warm_index                {:8.3} s   ({:10.0} keys/s, time_ratio={:.2}x)",
        bulk_warm_elapsed.as_secs_f64(),
        bulk_warm_kps,
        bulk_warm_elapsed.as_secs_f64() / bulk_cold_elapsed.as_secs_f64(),
    );
    client
        .delete_object(d_warm.object_id)
        .expect("delete bulk-warm dict");

    // Drop the server before Phase 5 to keep peak RSS bounded.
    drop(client);
    server.shutdown();

    // Phase 5: In-process data-structure models.
    run_in_process_models(&cfg, &cursors);
}
