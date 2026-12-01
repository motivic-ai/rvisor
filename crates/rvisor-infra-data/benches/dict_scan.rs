#![forbid(unsafe_code)]

//! Benchmark for `DictScan` (`0x0309`) through the real `DataServer` over loopback TCP
//! (standalone, no Raft, in-memory durability) plus a same-run in-process model of the
//! ordered-index (`HashMap` + `BTreeSet`) alternative.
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

use std::collections::{BTreeSet, HashMap};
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

fn spawn_writers(
    addr: &str,
    oid: u64,
    num_keys: usize,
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
            let mut lats = if record_latencies {
                Vec::with_capacity(65_536)
            } else {
                Vec::new()
            };
            let mut key_buf = [0u8; 24];
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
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
            (ops, lats)
        }));
    }
    handles
}

fn run_writer_window(
    addr: &str,
    oid: u64,
    num_keys: usize,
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

fn run_ordered_index_model(cfg: &Config, cursors: &[(&'static str, Option<Vec<u8>>); 3]) {
    println!();
    println!("=== Model of ordered-index alternative (in-process model, NOT the service) ===");
    println!(
        "NOTE: Measures HashMap alone vs HashMap + BTreeSet<Vec<u8>> in-process on the same {} keys (no RwLock, wire framing, or TCP).",
        cfg.num_keys
    );

    // Build key-value pairs in a deterministic shuffled order so BTreeSet inserts are realistic.
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = (0..cfg.num_keys)
        .map(|rank| {
            (
                make_key_by_rank(rank, cfg.num_keys),
                make_value(rank as u64),
            )
        })
        .collect();
    let mut rng = 0xD1B5_4A32_D192_ED03u64;
    for i in (1..pairs.len()).rev() {
        let j = (xorshift64(&mut rng) as usize) % (i + 1);
        pairs.swap(i, j);
    }

    // 1. HashMap alone insert cost.
    let pairs_hm = pairs.clone();
    let t_hm0 = Instant::now();
    let mut hm_only: HashMap<Vec<u8>, Vec<u8>, FastBuildHasher> =
        HashMap::with_hasher(FastBuildHasher::new());
    for (k, v) in pairs_hm {
        hm_only.insert(k, v);
    }
    let hm_elapsed = t_hm0.elapsed();
    black_box(hm_only.len());
    drop(hm_only);

    // 2. HashMap + BTreeSet insert cost (cloning key into the ordered index).
    let t_idx0 = Instant::now();
    let mut hm_with_idx: HashMap<Vec<u8>, Vec<u8>, FastBuildHasher> =
        HashMap::with_hasher(FastBuildHasher::new());
    let mut btree: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (k, v) in pairs {
        btree.insert(k.clone());
        hm_with_idx.insert(k, v);
    }
    let idx_elapsed = t_idx0.elapsed();
    black_box((hm_with_idx.len(), btree.len()));

    let hm_ns_per_key = hm_elapsed.as_secs_f64() * 1e9 / (cfg.num_keys as f64);
    let idx_ns_per_key = idx_elapsed.as_secs_f64() * 1e9 / (cfg.num_keys as f64);
    let write_ratio = idx_elapsed.as_secs_f64() / hm_elapsed.as_secs_f64();

    println!(
        "  model_insert HashMap alone          {:8.2} ms  ({:7.1} ns/key, {:10.0} keys/s)",
        hm_elapsed.as_secs_f64() * 1e3,
        hm_ns_per_key,
        (cfg.num_keys as f64) / hm_elapsed.as_secs_f64(),
    );
    println!(
        "  model_insert HashMap + BTreeSet     {:8.2} ms  ({:7.1} ns/key, {:10.0} keys/s)  ratio={:.2}x",
        idx_elapsed.as_secs_f64() * 1e3,
        idx_ns_per_key,
        (cfg.num_keys as f64) / idx_elapsed.as_secs_f64(),
        write_ratio,
    );

    // 3. 200-key range read from BTreeSet + HashMap lookup at the same three cursors.
    let limit = MAX_DICT_SCAN_LIMIT as usize;
    let preview_cap = MAX_DICT_SCAN_PREVIEW_BYTES as usize;
    let mut page_buf: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(limit);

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
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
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
    println!(
        "seeded {} keys in {:.2}s ({:.0} keys/s)",
        cfg.num_keys,
        seed_elapsed.as_secs_f64(),
        (cfg.num_keys as f64) / seed_elapsed.as_secs_f64(),
    );

    // Phase 1: Page latency with no writers.
    println!();
    println!("--- Phase 1: DictScan page latency (no writers, limit=200, preview=4096) ---");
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

    // Phase 2: Page latency with 4 writer threads running DictPut on the same dict.
    println!();
    println!(
        "--- Phase 2: DictScan page latency ({} writer threads running DictPut) ---",
        NUM_WRITERS
    );
    {
        let barrier = Arc::new(Barrier::new(NUM_WRITERS + 1));
        let stop = Arc::new(AtomicBool::new(false));
        let handles = spawn_writers(
            &addr,
            oid,
            cfg.num_keys,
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

    // Phase 3: Writer throughput & p99 latency with no viewer vs 1 continuous viewer.
    println!();
    println!(
        "--- Phase 3: Writer throughput & latency ({} writer threads, {}s window) ---",
        NUM_WRITERS, cfg.writer_secs
    );
    let window = Duration::from_secs(cfg.writer_secs);
    let (tput_alone, lat_alone, _) = run_writer_window(&addr, oid, cfg.num_keys, window, false);
    println!(
        "  writers_no_viewer                   {:10.0} ops/s  p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms",
        tput_alone,
        fmt_ms(lat_alone.p50_ns),
        fmt_ms(lat_alone.p99_ns),
        fmt_ms(lat_alone.max_ns),
    );

    let (tput_viewer, lat_viewer, viewer_pages) =
        run_writer_window(&addr, oid, cfg.num_keys, window, true);
    println!(
        "  writers_with_1_viewer               {:10.0} ops/s  p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (viewer_pages={}, tput_ratio={:.2}x)",
        tput_viewer,
        fmt_ms(lat_viewer.p50_ns),
        fmt_ms(lat_viewer.p99_ns),
        fmt_ms(lat_viewer.max_ns),
        viewer_pages,
        tput_viewer / tput_alone,
    );

    // Drop the server before Phase 4 to keep peak RSS bounded.
    drop(client);
    server.shutdown();

    // Phase 4: Model of the ordered-index alternative.
    run_ordered_index_model(&cfg, &cursors);
}
