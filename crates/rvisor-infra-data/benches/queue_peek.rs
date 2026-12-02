#![forbid(unsafe_code)]

//! Benchmark for `QueuePeek` (`0x0207`) through the real `DataServer` over loopback TCP
//! (standalone, no Raft, in-memory durability) plus a same-run in-process model of a naive
//! full-pass scan over a `VecDeque`.
//!
//! Run optimised:
//! ```sh
//! cargo bench -p rvisor-infra-data --bench queue_peek
//! ```
//!
//! Smaller smoke run:
//! ```sh
//! QUEUE_PEEK_BENCH_MSGS=10000 QUEUE_PEEK_BENCH_IN_FLIGHT=1000 QUEUE_PEEK_BENCH_REDELIVERED=500 \
//!   QUEUE_PEEK_BENCH_PAGES=20 QUEUE_PEEK_BENCH_WINDOW_SECS=1 \
//!   cargo bench -p rvisor-infra-data --bench queue_peek
//! ```

use std::collections::{BTreeMap, BinaryHeap, HashMap, VecDeque};
use std::hint::black_box;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::{
    BoundAddress, CreateOrOpenReq, DataClient, DataServer, DataService, ListenEndpoint,
    MAX_QUEUE_PEEK_LIMIT, MAX_QUEUE_PEEK_PREVIEW_BYTES, OBJ_FLAG_SINGLE_READER, ObjectKind,
};

const DEFAULT_MSGS: usize = 1_000_000;
const DEFAULT_IN_FLIGHT: usize = 100_000;
const DEFAULT_REDELIVERED: usize = 10_000;
const DEFAULT_SHUFFLED_LARGE: usize = 100_000;
const DEFAULT_PAGES: usize = 200;
const DEFAULT_WINDOW_SECS: u64 = 5;
const NUM_PRODUCERS: usize = 4;
const NUM_CONSUMERS: usize = 4;
const SEED_BATCH: usize = 1_000;
const CLAIM_BATCH: u32 = 200;
const PAYLOAD_LEN: usize = 64;
const WARMUP_PAGES: usize = 5;
const LONG_LEASE_MS: u64 = 600_000;
const SHUFFLE_SEED: u64 = 0x5EED_F00D_1234_5678;

struct Config {
    num_msgs: usize,
    in_flight: usize,
    redelivered: usize,
    shuffled_large: usize,
    pages: usize,
    window_secs: u64,
}

fn parse_config() -> Config {
    let mut num_msgs = std::env::var("QUEUE_PEEK_BENCH_MSGS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_MSGS);
    let mut in_flight = std::env::var("QUEUE_PEEK_BENCH_IN_FLIGHT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_IN_FLIGHT);
    let mut redelivered = std::env::var("QUEUE_PEEK_BENCH_REDELIVERED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_REDELIVERED);
    let mut shuffled_large = std::env::var("QUEUE_PEEK_BENCH_SHUFFLED_LARGE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SHUFFLED_LARGE);
    let mut pages = std::env::var("QUEUE_PEEK_BENCH_PAGES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_PAGES);
    let mut window_secs = std::env::var("QUEUE_PEEK_BENCH_WINDOW_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_WINDOW_SECS);

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--msgs" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    num_msgs = v;
                }
            }
            "--in-flight" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    in_flight = v;
                }
            }
            "--redelivered" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    redelivered = v;
                }
            }
            "--shuffled-large" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    shuffled_large = v;
                }
            }
            "--pages" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    pages = v;
                }
            }
            "--window-secs" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    window_secs = v;
                }
            }
            _ => {}
        }
    }

    assert!(num_msgs >= 100, "num_msgs must be >= 100");
    assert!(pages >= 1, "pages must be >= 1");
    assert!(window_secs >= 1, "window_secs must be >= 1");
    in_flight = in_flight.min(num_msgs / 2);
    redelivered = redelivered.min(num_msgs / 2);
    shuffled_large = shuffled_large.min(num_msgs / 2);
    Config {
        num_msgs,
        in_flight,
        redelivered,
        shuffled_large,
        pages,
        window_secs,
    }
}

fn make_payload(seq: u64) -> Vec<u8> {
    let mut v = vec![0x42u8; PAYLOAD_LEN];
    v[..8].copy_from_slice(&seq.to_le_bytes());
    v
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

fn create_and_seed_queue(
    client: &mut DataClient,
    name: &str,
    single_reader: bool,
    num_msgs: usize,
) -> (u64, Duration) {
    let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "bench", name);
    if single_reader {
        req.obj_flags = OBJ_FLAG_SINGLE_READER;
    }
    let oid = client.create_or_open(&req).expect("create queue").object_id;

    let t0 = Instant::now();
    let mut seq = 0u64;
    let mut remaining = num_msgs;
    while remaining > 0 {
        let batch_len = remaining.min(SEED_BATCH);
        let mut batch = Vec::with_capacity(batch_len);
        for _ in 0..batch_len {
            batch.push(make_payload(seq));
            seq += 1;
        }
        client
            .queue_put_batch(oid, &batch, false)
            .expect("seed queue_put_batch");
        remaining -= batch_len;
    }
    (oid, t0.elapsed())
}

fn cursor_specs(num_msgs: usize, pages: usize) -> [(&'static str, Option<u64>); 3] {
    let limit = MAX_QUEUE_PEEK_LIMIT as usize;
    let window = pages.saturating_mul(limit);
    let mid = (num_msgs / 2) as u64;
    let end = if num_msgs > window {
        (num_msgs - window) as u64
    } else {
        ((num_msgs * 3) / 4) as u64
    };
    [("start", None), ("middle", Some(mid)), ("end", Some(end))]
}

fn measure_peek_pages(
    client: &mut DataClient,
    oid: u64,
    start_cursor: Option<u64>,
    pages: usize,
) -> LatencyStats {
    let limit = MAX_QUEUE_PEEK_LIMIT;
    let preview_bytes = MAX_QUEUE_PEEK_PREVIEW_BYTES;

    let mut after = start_cursor;
    for _ in 0..WARMUP_PAGES {
        let resp = client
            .queue_peek(oid, after, limit, preview_bytes, false)
            .expect("warmup queue_peek");
        if resp.done || resp.entries.is_empty() {
            after = start_cursor;
        } else {
            after = Some(resp.entries.last().unwrap().seq);
        }
    }

    let mut samples = Vec::with_capacity(pages);
    after = start_cursor;
    for _ in 0..pages {
        let t0 = Instant::now();
        let resp = client
            .queue_peek(oid, after, limit, preview_bytes, false)
            .expect("queue_peek");
        samples.push(t0.elapsed().as_nanos() as u64);
        black_box(resp.entries.len());
        if resp.done || resp.entries.is_empty() {
            after = start_cursor;
        } else {
            after = Some(resp.entries.last().unwrap().seq);
        }
    }
    summarize_ns(&mut samples)
}

fn claim_in_flight(client: &mut DataClient, oid: u64, count: usize, consumer_id: &str) -> Vec<u64> {
    let mut dids = Vec::with_capacity(count);
    let mut remaining = count;
    while remaining > 0 {
        let take = remaining.min(CLAIM_BATCH as usize) as u32;
        let got = client
            .queue_get(oid, consumer_id, take, 0, LONG_LEASE_MS, false)
            .expect("claim in_flight");
        assert_eq!(got.len(), take as usize);
        for d in got {
            dids.push(d.delivery_id);
        }
        remaining -= take as usize;
    }
    dids
}

fn seed_redelivered_front(client: &mut DataClient, oid: u64, count: usize) {
    let dids = claim_in_flight(client, oid, count, "nack-seeder");
    // Nack in reverse chunks of CLAIM_BATCH (leaving front ascending, matching round 1).
    for chunk in dids.chunks(CLAIM_BATCH as usize).rev() {
        let requeued = client.queue_nack(oid, chunk).expect("seed nack");
        assert_eq!(requeued as usize, chunk.len());
    }
}

fn seed_shuffled_front(client: &mut DataClient, oid: u64, count: usize, seed: u64) {
    let mut dids = claim_in_flight(client, oid, count, "shuf-seeder");
    let mut rng = seed;
    for i in (1..dids.len()).rev() {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let j = (rng as usize) % (i + 1);
        dids.swap(i, j);
    }
    for chunk in dids.chunks(CLAIM_BATCH as usize) {
        let requeued = client.queue_nack(oid, chunk).expect("seed shuffled nack");
        assert_eq!(requeued as usize, chunk.len());
    }
}

struct WorkloadResult {
    prod_ops_sec: f64,
    prod_stats: LatencyStats,
    cons_ops_sec: f64,
    cons_stats: LatencyStats,
    viewer_pages: u64,
    viewer_stats: Option<LatencyStats>,
    front_drained_ns: Option<u64>,
}

fn run_producers_consumers_window(
    addr: &BoundAddress,
    oid: u64,
    single_reader: bool,
    window_secs: u64,
    with_viewer: bool,
    track_front_count: Option<usize>,
) -> WorkloadResult {
    let total_threads = NUM_PRODUCERS + NUM_CONSUMERS + usize::from(with_viewer) + 1;
    let start_barrier = Arc::new(Barrier::new(total_threads));
    let stop = Arc::new(AtomicBool::new(false));
    let viewer_pages = Arc::new(AtomicU64::new(0));
    let redel_consumed = Arc::new(AtomicUsize::new(0));
    let front_drained_ns = Arc::new(AtomicU64::new(0));

    let mut prod_handles = Vec::with_capacity(NUM_PRODUCERS);
    for tid in 0..NUM_PRODUCERS {
        let addr_c = addr.clone();
        let barrier_c = Arc::clone(&start_barrier);
        let stop_c = Arc::clone(&stop);
        prod_handles.push(thread::spawn(move || {
            let mut cli = DataClient::connect(&addr_c).expect("producer connect");
            let payload = make_payload(tid as u64);
            let mut samples = Vec::with_capacity(65_536);
            barrier_c.wait();
            while !stop_c.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                cli.queue_put_batch(oid, &[payload.as_slice()], false)
                    .expect("producer queue_put");
                samples.push(t0.elapsed().as_nanos() as u64);
            }
            samples
        }));
    }

    let mut cons_handles = Vec::with_capacity(NUM_CONSUMERS);
    for tid in 0..NUM_CONSUMERS {
        let addr_c = addr.clone();
        let barrier_c = Arc::clone(&start_barrier);
        let stop_c = Arc::clone(&stop);
        let redel_c = Arc::clone(&redel_consumed);
        let drained_c = Arc::clone(&front_drained_ns);
        let cid = format!("cons-{tid}");
        cons_handles.push(thread::spawn(move || {
            let mut cli = DataClient::connect(&addr_c).expect("consumer connect");
            let mut samples = Vec::with_capacity(65_536);
            barrier_c.wait();
            let win_start = Instant::now();
            while !stop_c.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                let got = cli
                    .queue_get(oid, &cid, 1, 0, LONG_LEASE_MS, single_reader)
                    .expect("consumer queue_get");
                if !got.is_empty() {
                    if let Some(target) = track_front_count
                        && drained_c.load(Ordering::Relaxed) == 0
                        && (got[0].attempts == 1
                            || redel_c.fetch_add(1, Ordering::Relaxed) + 1 >= target)
                    {
                        let elapsed_ns = (win_start.elapsed().as_nanos() as u64).max(1);
                        let _ = drained_c.compare_exchange(
                            0,
                            elapsed_ns,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        );
                    }
                    if !single_reader {
                        let did = got[0].delivery_id;
                        cli.queue_ack(oid, &[did], false)
                            .expect("consumer queue_ack");
                    }
                }
                samples.push(t0.elapsed().as_nanos() as u64);
            }
            samples
        }));
    }

    let viewer_handle = if with_viewer {
        let addr_c = addr.clone();
        let barrier_c = Arc::clone(&start_barrier);
        let stop_c = Arc::clone(&stop);
        let pages_c = Arc::clone(&viewer_pages);
        Some(thread::spawn(move || {
            let mut cli = DataClient::connect(&addr_c).expect("viewer connect");
            let mut after = None;
            let mut samples = Vec::with_capacity(8_192);
            barrier_c.wait();
            while !stop_c.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                let resp = cli
                    .queue_peek(
                        oid,
                        after,
                        MAX_QUEUE_PEEK_LIMIT,
                        MAX_QUEUE_PEEK_PREVIEW_BYTES,
                        false,
                    )
                    .expect("viewer queue_peek");
                samples.push(t0.elapsed().as_nanos() as u64);
                pages_c.fetch_add(1, Ordering::Relaxed);
                if resp.done || resp.entries.is_empty() {
                    after = None;
                } else {
                    after = Some(resp.entries.last().unwrap().seq);
                }
            }
            samples
        }))
    } else {
        None
    };

    start_barrier.wait();
    let t_start = Instant::now();
    thread::sleep(Duration::from_secs(window_secs));
    stop.store(true, Ordering::Relaxed);

    let mut prod_samples = Vec::new();
    for h in prod_handles {
        prod_samples.extend(h.join().expect("producer join"));
    }
    let mut cons_samples = Vec::new();
    for h in cons_handles {
        cons_samples.extend(h.join().expect("consumer join"));
    }
    let elapsed = t_start.elapsed().as_secs_f64();

    let viewer_stats = viewer_handle.map(|h| {
        let mut s = h.join().expect("viewer join");
        summarize_ns(&mut s)
    });

    let prod_ops_sec = (prod_samples.len() as f64) / elapsed;
    let cons_ops_sec = (cons_samples.len() as f64) / elapsed;
    let prod_stats = summarize_ns(&mut prod_samples);
    let cons_stats = summarize_ns(&mut cons_samples);
    let drained_val = front_drained_ns.load(Ordering::Relaxed);
    WorkloadResult {
        prod_ops_sec,
        prod_stats,
        cons_ops_sec,
        cons_stats,
        viewer_pages: viewer_pages.load(Ordering::Relaxed),
        viewer_stats,
        front_drained_ns: (drained_val > 0).then_some(drained_val),
    }
}

/// Model entry roughly matching `QueueEntry` footprint in `src/queue.rs` (seq + metadata + 64 B).
struct ModelEntry {
    seq: u64,
    _attempts: u32,
    _put_stamp: u32,
    _expire_at_ms: u64,
    payload: [u8; PAYLOAD_LEN],
}

/// Model entry roughly matching `InFlightEntry` footprint in `src/queue.rs`.
struct ModelInFlight {
    _delivery_id: u64,
    _consumer_id: String,
    _expires_at_ms: u64,
    entry: ModelEntry,
}

fn build_model_inflight_map(count: usize) -> HashMap<u64, ModelInFlight> {
    let mut map = HashMap::with_capacity(count);
    for seq in 0..(count as u64) {
        let did = seq + 1;
        let mut payload = [0x42u8; PAYLOAD_LEN];
        payload[..8].copy_from_slice(&seq.to_le_bytes());
        map.insert(
            did,
            ModelInFlight {
                _delivery_id: did,
                _consumer_id: "long-lease-worker".to_owned(),
                _expires_at_ms: LONG_LEASE_MS,
                entry: ModelEntry {
                    seq,
                    _attempts: 1,
                    _put_stamp: 0,
                    _expire_at_ms: 0,
                    payload,
                },
            },
        );
    }
    map
}

fn run_inflight_hashmap_model(count: usize, pages: usize) {
    let keep = (MAX_QUEUE_PEEK_LIMIT as usize) + 1;
    println!();
    println!(
        "=== Model of unindexed in_flight HashMap scan at {count} entries (in-process model, NOT the service) ==="
    );
    println!(
        "NOTE: Full pass over a HashMap of {count} InFlightEntry values keeping the {keep} smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP)."
    );

    let map = build_model_inflight_map(count);
    let cursors = cursor_specs(count, pages);
    for (label, start_cursor) in cursors {
        let mut after = start_cursor;
        for _ in 0..2 {
            let mut heap: BinaryHeap<(u64, u64)> = BinaryHeap::with_capacity(keep);
            for (&did, inf) in &map {
                let s = inf.entry.seq;
                if after.is_some_and(|a| s <= a) {
                    continue;
                }
                if heap.len() < keep {
                    heap.push((s, did));
                } else if let Some(mut top) = heap.peek_mut()
                    && s < top.0
                {
                    *top = (s, did);
                }
            }
            let sorted = heap.into_sorted_vec();
            black_box(sorted.len());
            after = sorted
                .get(MAX_QUEUE_PEEK_LIMIT as usize - 1)
                .map(|&(s, _)| s);
        }

        let mut samples = Vec::with_capacity(pages);
        after = start_cursor;
        for _ in 0..pages {
            let t0 = Instant::now();
            let mut heap: BinaryHeap<(u64, u64)> = BinaryHeap::with_capacity(keep);
            for (&did, inf) in &map {
                let s = inf.entry.seq;
                if after.is_some_and(|a| s <= a) {
                    continue;
                }
                if heap.len() < keep {
                    heap.push((s, did));
                } else if let Some(mut top) = heap.peek_mut()
                    && s < top.0
                {
                    *top = (s, did);
                }
            }
            let sorted = heap.into_sorted_vec();
            let mut checksum = 0u64;
            for &(_, did) in sorted.iter().take(MAX_QUEUE_PEEK_LIMIT as usize) {
                checksum = checksum.wrapping_add(u64::from(map[&did].entry.payload[0]));
            }
            black_box(checksum);
            samples.push(t0.elapsed().as_nanos() as u64);
            if sorted.len() <= MAX_QUEUE_PEEK_LIMIT as usize {
                after = start_cursor;
            } else {
                after = Some(sorted[MAX_QUEUE_PEEK_LIMIT as usize - 1].0);
            }
        }
        let st = summarize_ns(&mut samples);
        println!(
            "  model_inflight_{count:<7} cursor={label:<10} p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (pages={pages})",
            fmt_ms(st.p50_ns),
            fmt_ms(st.p99_ns),
            fmt_ms(st.max_ns),
        );
    }
}

fn run_inflight_threshold_model(max_n: usize, pages: usize) {
    let keep = (MAX_QUEUE_PEEK_LIMIT as usize) + 1;
    println!();
    println!(
        "=== Model of PEEK_INDEX_BUILD_THRESHOLD crossover (in-process model, NOT the service) ==="
    );
    println!(
        "NOTE: Direct HashMap scan (keeping {keep} smallest seq > cursor) vs BTreeMap index build + range page (limit={MAX_QUEUE_PEEK_LIMIT}) at cursor=start."
    );
    for &n in &[64usize, 256, 1_024, 4_096, 16_384, 100_000] {
        if n > max_n {
            continue;
        }
        let map = build_model_inflight_map(n);
        let iters = pages.min(200);
        let build_iters = if n >= 16_384 { 15 } else { 50 };

        // Direct pass latency
        let mut direct_samples = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let mut heap: BinaryHeap<(u64, u64)> = BinaryHeap::with_capacity(keep.min(n));
            for (&did, inf) in &map {
                let s = inf.entry.seq;
                if s == 0 {
                    continue;
                }
                if heap.len() < keep {
                    heap.push((s, did));
                } else if let Some(mut top) = heap.peek_mut()
                    && s < top.0
                {
                    *top = (s, did);
                }
            }
            let sorted = heap.into_sorted_vec();
            let mut sum = 0u64;
            for &(_, did) in sorted.iter().take(MAX_QUEUE_PEEK_LIMIT as usize) {
                sum = sum.wrapping_add(u64::from(map[&did].entry.payload[0]));
            }
            black_box(sum);
            direct_samples.push(t0.elapsed().as_nanos() as u64);
        }
        let direct_st = summarize_ns(&mut direct_samples);

        // Index build latency (matches src/queue.rs: collect + sort_unstable + BTreeMap::from_iter)
        let mut build_samples = Vec::with_capacity(build_iters);
        let mut index = BTreeMap::new();
        for _ in 0..build_iters {
            let t0 = Instant::now();
            let mut pairs: Vec<(u64, u64)> =
                map.iter().map(|(&did, inf)| (inf.entry.seq, did)).collect();
            pairs.sort_unstable_by_key(|&(seq, _)| seq);
            index = pairs.into_iter().collect();
            black_box(index.len());
            build_samples.push(t0.elapsed().as_nanos() as u64);
        }
        let build_st = summarize_ns(&mut build_samples);

        // Indexed page latency
        let mut indexed_samples = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let mut sum = 0u64;
            for (&_seq, &did) in index
                .range((Bound::Excluded(0u64), Bound::Unbounded))
                .take(MAX_QUEUE_PEEK_LIMIT as usize)
            {
                sum = sum.wrapping_add(u64::from(map[&did].entry.payload[0]));
            }
            black_box(sum);
            indexed_samples.push(t0.elapsed().as_nanos() as u64);
        }
        let indexed_st = summarize_ns(&mut indexed_samples);

        let breakeven = if direct_st.p50_ns > indexed_st.p50_ns {
            let saved = (direct_st.p50_ns - indexed_st.p50_ns) as f64;
            format!("{:.1} pages", (build_st.p50_ns as f64) / saved)
        } else {
            "never (direct <= indexed)".to_owned()
        };
        println!(
            "  model_threshold   n={n:<7} direct_p50={:7.2} us  indexed_p50={:6.2} us  build_p50={:8.2} us  breakeven={breakeven}",
            fmt_us(direct_st.p50_ns),
            fmt_us(indexed_st.p50_ns),
            fmt_us(build_st.p50_ns),
        );
    }
}

fn run_naive_full_pass_model(num_msgs: usize, pages: usize) {
    println!();
    println!("=== Model of naive full-pass scan (in-process model, NOT the service) ===");
    println!(
        "NOTE: Full pass over a VecDeque of {num_msgs} entries keeping the {MAX_QUEUE_PEEK_LIMIT} smallest seq > cursor in a BinaryHeap (no Mutex, wire framing, or TCP)."
    );

    let mut deque = VecDeque::with_capacity(num_msgs);
    for seq in 0..(num_msgs as u64) {
        let mut payload = [0x42u8; PAYLOAD_LEN];
        payload[..8].copy_from_slice(&seq.to_le_bytes());
        deque.push_back(ModelEntry {
            seq,
            _attempts: 0,
            _put_stamp: 0,
            _expire_at_ms: 0,
            payload,
        });
    }

    let lim = MAX_QUEUE_PEEK_LIMIT as usize;
    let cursors = cursor_specs(num_msgs, pages);
    for (label, start_cursor) in cursors {
        // Warmup
        let mut after = start_cursor;
        for _ in 0..2 {
            let mut heap: BinaryHeap<(u64, usize)> = BinaryHeap::with_capacity(lim);
            for (idx, e) in deque.iter().enumerate() {
                if after.is_some_and(|a| e.seq <= a) {
                    continue;
                }
                if heap.len() < lim {
                    heap.push((e.seq, idx));
                } else if let Some(&(top_seq, _)) = heap.peek()
                    && e.seq < top_seq
                {
                    *heap.peek_mut().unwrap() = (e.seq, idx);
                }
            }
            let sorted = heap.into_sorted_vec();
            black_box(sorted.len());
            after = sorted.last().map(|&(s, _)| s);
        }

        let mut samples = Vec::with_capacity(pages);
        after = start_cursor;
        for _ in 0..pages {
            let t0 = Instant::now();
            let mut heap: BinaryHeap<(u64, usize)> = BinaryHeap::with_capacity(lim);
            for (idx, e) in deque.iter().enumerate() {
                if after.is_some_and(|a| e.seq <= a) {
                    continue;
                }
                if heap.len() < lim {
                    heap.push((e.seq, idx));
                } else if let Some(&(top_seq, _)) = heap.peek()
                    && e.seq < top_seq
                {
                    *heap.peek_mut().unwrap() = (e.seq, idx);
                }
            }
            let sorted = heap.into_sorted_vec();
            let mut checksum = 0u64;
            for &(_, idx) in &sorted {
                checksum = checksum.wrapping_add(u64::from(deque[idx].payload[0]));
            }
            black_box(checksum);
            samples.push(t0.elapsed().as_nanos() as u64);
            if sorted.len() < lim {
                after = start_cursor;
            } else {
                after = Some(sorted.last().unwrap().0);
            }
        }
        let st = summarize_ns(&mut samples);
        println!(
            "  model_naive_pass  cursor={label:<10} p50={:8.3} ms  p99={:8.3} ms  max={:8.3} ms  (pages={pages})",
            fmt_ms(st.p50_ns),
            fmt_ms(st.p99_ns),
            fmt_ms(st.max_ns),
        );
    }
}

fn print_workload(label: &str, r: &WorkloadResult, baseline_total: Option<f64>) {
    let total = r.prod_ops_sec + r.cons_ops_sec;
    let ratio_str = match baseline_total {
        Some(base) if base > 0.0 => format!("  tput_ratio={:.2}x", total / base),
        _ => String::new(),
    };
    println!(
        "  {label:<24} prod={:8.0} ops/s (p50={:6.3} ms p99={:6.3} ms max={:6.3} ms) | cons={:8.0} ops/s (p50={:6.3} ms p99={:6.3} ms max={:6.3} ms){ratio_str}",
        r.prod_ops_sec,
        fmt_ms(r.prod_stats.p50_ns),
        fmt_ms(r.prod_stats.p99_ns),
        fmt_ms(r.prod_stats.max_ns),
        r.cons_ops_sec,
        fmt_ms(r.cons_stats.p50_ns),
        fmt_ms(r.cons_stats.p99_ns),
        fmt_ms(r.cons_stats.max_ns),
    );
    if let Some(ref vs) = r.viewer_stats {
        println!(
            "    viewer                 pages={:<8} p50={:7.2} us  p99={:7.2} us  max={:7.2} us",
            r.viewer_pages,
            fmt_us(vs.p50_ns),
            fmt_us(vs.p99_ns),
            fmt_us(vs.max_ns),
        );
    }
}

fn main() {
    let cfg = parse_config();
    println!(
        "=== rvisor-infra-data: QueuePeek benchmark (standalone TCP loopback, --durability memory) ==="
    );
    println!(
        "config: msgs={} ({}B payload), in_flight={}, redelivered={}, shuffled_large={}, limit={}, preview_bytes={}, pages/cursor={}, producers={}, consumers={}, window={}s",
        cfg.num_msgs,
        PAYLOAD_LEN,
        cfg.in_flight,
        cfg.redelivered,
        cfg.shuffled_large,
        MAX_QUEUE_PEEK_LIMIT,
        MAX_QUEUE_PEEK_PREVIEW_BYTES,
        cfg.pages,
        NUM_PRODUCERS,
        NUM_CONSUMERS,
        cfg.window_secs,
    );

    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind benchmark server");
    let handle = server.spawn();
    let addr = handle.bound_addr().clone();
    let mut cli = DataClient::connect(&addr).expect("connect benchmark client");

    let cursors = cursor_specs(cfg.num_msgs, cfg.pages);

    // Phase 1: Waiting messages only (multi-reader & single-reader).
    println!();
    println!(
        "--- Phase 1: QueuePeek page latency ({} waiting msgs, idle, limit={}, preview={}) ---",
        cfg.num_msgs, MAX_QUEUE_PEEK_LIMIT, MAX_QUEUE_PEEK_PREVIEW_BYTES
    );
    let (mr_oid, mr_seed_dur) = create_and_seed_queue(&mut cli, "mr-wait", false, cfg.num_msgs);
    println!(
        "  seeded multi-reader  {} msgs in {:.2}s ({:.0} msgs/s)",
        cfg.num_msgs,
        mr_seed_dur.as_secs_f64(),
        (cfg.num_msgs as f64) / mr_seed_dur.as_secs_f64()
    );
    for (label, cur) in cursors {
        let st = measure_peek_pages(&mut cli, mr_oid, cur, cfg.pages);
        println!(
            "  mr_waiting        cursor={label:<10} p50={:7.2} us  p99={:7.2} us  max={:7.2} us  (pages={})",
            fmt_us(st.p50_ns),
            fmt_us(st.p99_ns),
            fmt_us(st.max_ns),
            cfg.pages
        );
    }

    let (sr_oid, sr_seed_dur) = create_and_seed_queue(&mut cli, "sr-wait", true, cfg.num_msgs);
    println!(
        "  seeded single-reader {} msgs in {:.2}s ({:.0} msgs/s)",
        cfg.num_msgs,
        sr_seed_dur.as_secs_f64(),
        (cfg.num_msgs as f64) / sr_seed_dur.as_secs_f64()
    );
    for (label, cur) in cursors {
        let st = measure_peek_pages(&mut cli, sr_oid, cur, cfg.pages);
        println!(
            "  sr_waiting        cursor={label:<10} p50={:7.2} us  p99={:7.2} us  max={:7.2} us  (pages={})",
            fmt_us(st.p50_ns),
            fmt_us(st.p99_ns),
            fmt_us(st.max_ns),
            cfg.pages
        );
    }

    // Phase 2: 100,000 messages in flight under long leases (idle + concurrent 4P+4C traffic).
    println!();
    println!(
        "--- Phase 2: QueuePeek page latency ({} msgs, {} in flight under long leases, idle) ---",
        cfg.num_msgs, cfg.in_flight
    );
    let (inf_oid, _) = create_and_seed_queue(&mut cli, "mr-inflight", false, cfg.num_msgs);
    let t_claim = Instant::now();
    let _dids = claim_in_flight(&mut cli, inf_oid, cfg.in_flight, "long-lease-worker");
    println!(
        "  claimed {} in-flight msgs in {:.2}s",
        cfg.in_flight,
        t_claim.elapsed().as_secs_f64()
    );
    let t_first = Instant::now();
    let first_resp = cli
        .queue_peek(
            inf_oid,
            None,
            MAX_QUEUE_PEEK_LIMIT,
            MAX_QUEUE_PEEK_PREVIEW_BYTES,
            false,
        )
        .expect("first in-flight peek");
    let first_ns = t_first.elapsed().as_nanos() as u64;
    assert_eq!(first_resp.in_flight as usize, cfg.in_flight);
    println!(
        "  mr_inflight       first_page (builds on-demand index): {:7.3} ms",
        fmt_ms(first_ns)
    );
    for (label, cur) in cursors {
        let st = measure_peek_pages(&mut cli, inf_oid, cur, cfg.pages);
        println!(
            "  mr_inflight       cursor={label:<10} p50={:7.2} us  p99={:7.2} us  max={:7.2} us  (pages={})",
            fmt_us(st.p50_ns),
            fmt_us(st.p99_ns),
            fmt_us(st.max_ns),
            cfg.pages
        );
    }
    cli.delete_object(inf_oid).expect("delete mr-inflight");

    println!();
    println!(
        "--- Phase 2b: In flight with traffic ({} in flight held under long leases, {NUM_PRODUCERS}P + {NUM_CONSUMERS}C on rest, {}s window) ---",
        cfg.in_flight, cfg.window_secs
    );
    let (inf_tr_oid, _) =
        create_and_seed_queue(&mut cli, "mr-inflight-traffic", false, cfg.num_msgs);
    let _tr_dids = claim_in_flight(&mut cli, inf_tr_oid, cfg.in_flight, "long-lease-worker");
    // Run baseline BEFORE any peek so `in_flight_by_seq` is genuinely None during `inflight_no_viewer`.
    let inf_base =
        run_producers_consumers_window(&addr, inf_tr_oid, false, cfg.window_secs, false, None);
    print_workload("inflight_no_viewer", &inf_base, None);
    let inf_view =
        run_producers_consumers_window(&addr, inf_tr_oid, false, cfg.window_secs, true, None);
    print_workload(
        "inflight_with_1_viewer",
        &inf_view,
        Some(inf_base.prod_ops_sec + inf_base.cons_ops_sec),
    );
    cli.delete_object(inf_tr_oid)
        .expect("delete mr-inflight-traffic");

    // Phase 3: Concurrent producers & consumers (4 + 4 threads) with no viewer vs 1 continuous viewer.
    println!();
    println!(
        "--- Phase 3: Producers & consumers ({NUM_PRODUCERS}P + {NUM_CONSUMERS}C, {}s window, {} msgs seeded) ---",
        cfg.window_secs, cfg.num_msgs
    );
    let mr_base =
        run_producers_consumers_window(&addr, mr_oid, false, cfg.window_secs, false, None);
    print_workload("mr_no_viewer", &mr_base, None);
    let mr_view = run_producers_consumers_window(&addr, mr_oid, false, cfg.window_secs, true, None);
    print_workload(
        "mr_with_1_viewer",
        &mr_view,
        Some(mr_base.prod_ops_sec + mr_base.cons_ops_sec),
    );
    cli.delete_object(mr_oid).expect("delete mr-wait");

    let sr_base = run_producers_consumers_window(&addr, sr_oid, true, cfg.window_secs, false, None);
    print_workload("sr_no_viewer", &sr_base, None);
    let sr_view = run_producers_consumers_window(&addr, sr_oid, true, cfg.window_secs, true, None);
    print_workload(
        "sr_with_1_viewer",
        &sr_view,
        Some(sr_base.prod_ops_sec + sr_base.cons_ops_sec),
    );
    cli.delete_object(sr_oid).expect("delete sr-wait");

    // Phase 4: Front of 10,000 redelivered (nacked) messages (multi-reader).
    println!();
    println!(
        "--- Phase 4: Front of {} redelivered (nacked) msgs on {} msgs (multi-reader) ---",
        cfg.redelivered, cfg.num_msgs
    );
    let (redel_oid, _) = create_and_seed_queue(&mut cli, "mr-redel", false, cfg.num_msgs);
    let t_redel = Instant::now();
    seed_redelivered_front(&mut cli, redel_oid, cfg.redelivered);
    println!(
        "  nacked {} msgs to front in {:.2}s",
        cfg.redelivered,
        t_redel.elapsed().as_secs_f64()
    );
    let t_first_r = Instant::now();
    let first_r = cli
        .queue_peek(
            redel_oid,
            None,
            MAX_QUEUE_PEEK_LIMIT,
            MAX_QUEUE_PEEK_PREVIEW_BYTES,
            false,
        )
        .expect("first redelivered peek");
    let first_r_ns = t_first_r.elapsed().as_nanos() as u64;
    assert_eq!(first_r.queued as usize, cfg.num_msgs);
    println!(
        "  mr_redelivered    first_page (redelivered in seq order): {:7.3} ms",
        fmt_ms(first_r_ns)
    );
    for (label, cur) in cursors {
        let st = measure_peek_pages(&mut cli, redel_oid, cur, cfg.pages);
        println!(
            "  mr_redelivered    cursor={label:<10} p50={:7.2} us  p99={:7.2} us  max={:7.2} us  (pages={})",
            fmt_us(st.p50_ns),
            fmt_us(st.p99_ns),
            fmt_us(st.max_ns),
            cfg.pages
        );
    }

    // Fresh 10,000-redelivered front for each concurrent window so both start identically.
    let redel_base = run_producers_consumers_window(
        &addr,
        redel_oid,
        false,
        cfg.window_secs,
        false,
        Some(cfg.redelivered),
    );
    print_workload("redel_no_viewer", &redel_base, None);
    seed_redelivered_front(&mut cli, redel_oid, cfg.redelivered);
    let redel_view = run_producers_consumers_window(
        &addr,
        redel_oid,
        false,
        cfg.window_secs,
        true,
        Some(cfg.redelivered),
    );
    print_workload(
        "redel_with_1_viewer",
        &redel_view,
        Some(redel_base.prod_ops_sec + redel_base.cons_ops_sec),
    );
    if let Some(drained_ns) = redel_view.front_drained_ns {
        let drained_ms = fmt_ms(drained_ns);
        let pct = (drained_ms / ((cfg.window_secs as f64) * 1000.0)) * 100.0;
        println!(
            "    note: in redel_with_1_viewer, consumers drained the {}-msg front in {drained_ms:.1} ms ({pct:.1}% of {}s window), so this row is mostly the plain multi-reader case",
            cfg.redelivered, cfg.window_secs
        );
    } else {
        println!(
            "    note: in redel_with_1_viewer, the {}-msg front did not finish draining within the {}s window",
            cfg.redelivered, cfg.window_secs
        );
    }
    cli.delete_object(redel_oid).expect("delete mr-redel");

    // Phase 4b: Shuffled redelivered front (arbitrary order, fixed seed, idle) — worst case of direct front pass.
    println!();
    println!(
        "--- Phase 4b: Front in arbitrary shuffled order (seed={SHUFFLE_SEED:#x}, idle) on {} msgs ---",
        cfg.num_msgs
    );
    for front_sz in [cfg.redelivered, cfg.shuffled_large] {
        let tag = format!("mr_shuf_{front_sz}");
        let (shuf_oid, _) = create_and_seed_queue(&mut cli, &tag, false, cfg.num_msgs);
        let t_shuf = Instant::now();
        seed_shuffled_front(&mut cli, shuf_oid, front_sz, SHUFFLE_SEED);
        println!(
            "  nacked {front_sz} msgs in shuffled order in {:.2}s",
            t_shuf.elapsed().as_secs_f64()
        );
        for (label, cur) in cursors {
            let st = measure_peek_pages(&mut cli, shuf_oid, cur, cfg.pages);
            println!(
                "  {tag:<17} cursor={label:<10} p50={:7.2} us  p99={:7.2} us  max={:7.2} us  (front={front_sz}, pages={})",
                fmt_us(st.p50_ns),
                fmt_us(st.p99_ns),
                fmt_us(st.max_ns),
                cfg.pages
            );
        }
        cli.delete_object(shuf_oid).expect("delete shuffled queue");
    }

    drop(cli);
    handle.shutdown();

    // Phase 5: In-process models (NOT the service).
    run_naive_full_pass_model(cfg.num_msgs, cfg.pages);
    run_inflight_hashmap_model(cfg.in_flight, cfg.pages);
    run_inflight_hashmap_model(cfg.num_msgs, cfg.pages);
    run_inflight_threshold_model(cfg.in_flight.max(cfg.num_msgs), cfg.pages);
}
