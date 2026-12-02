#![forbid(unsafe_code)]

//! Benchmark for `OpenObject`, `ObjectScan`, and the ordered `CatalogState.by_name` index.
//!
//! Runs through the real `DataServer` over loopback TCP (standalone, in memory), plus an
//! explicitly labelled in-process model comparing `HashMap<(String, String), u64, FastBuildHasher>`
//! against `HashMap<String, BTreeMap<String, u64>, FastBuildHasher>` (chosen) and
//! `BTreeMap<(String, String), u64>` (alternative).
//!
//! Usage:
//!   cargo bench -p rvisor-infra-data --bench object_scan
//!   cargo bench -p rvisor-infra-data --bench object_scan -- --smoke
//!   cargo bench -p rvisor-infra-data --bench object_scan -- --only-create-or-open

use std::borrow::Borrow;
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataService, FastBuildHasher, ListenEndpoint,
    ObjectKind,
};

const SMALL_CATALOG_OBJECTS: usize = 10_000;

#[derive(Clone, Debug)]
struct Config {
    total_objects: usize,
    namespaces: usize,
    big_ns_objects: usize,
    big_ns_other_objects: usize,
    open_ops_per_thread: usize,
    scan_pages: usize,
    churn_ops_per_thread: usize,
    list_runs: usize,
    model_lookups: usize,
    only_create_or_open: bool,
    seed: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            total_objects: 1_000_000,
            namespaces: 1_000,
            big_ns_objects: 500_000,
            big_ns_other_objects: 500_000,
            open_ops_per_thread: 25_000,
            scan_pages: 300,
            churn_ops_per_thread: 10_000,
            list_runs: 5,
            model_lookups: 1_000_000,
            only_create_or_open: false,
            seed: 0x0B1E_C75C_A400_0001,
        }
    }
}

impl Config {
    fn smoke() -> Self {
        Self {
            total_objects: 10_000,
            namespaces: 100,
            big_ns_objects: 5_000,
            big_ns_other_objects: 5_000,
            open_ops_per_thread: 1_000,
            scan_pages: 20,
            churn_ops_per_thread: 500,
            list_runs: 3,
            model_lookups: 50_000,
            only_create_or_open: false,
            seed: 0x0B1E_C75C_A400_0001,
        }
    }

    fn from_args() -> Self {
        let mut cfg = if std::env::var("OBJECT_SCAN_SMOKE").is_ok_and(|v| v == "1") {
            Self::smoke()
        } else {
            Self::default()
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--bench" => {}
                "--smoke" => {
                    let only = cfg.only_create_or_open;
                    cfg = Self::smoke();
                    cfg.only_create_or_open = only;
                }
                "--only-create-or-open" => cfg.only_create_or_open = true,
                "--total" => {
                    cfg.total_objects = args
                        .next()
                        .expect("--total requires a value")
                        .parse()
                        .expect("invalid --total");
                }
                "--namespaces" => {
                    cfg.namespaces = args
                        .next()
                        .expect("--namespaces requires a value")
                        .parse()
                        .expect("invalid --namespaces");
                }
                "--big-ns" => {
                    cfg.big_ns_objects = args
                        .next()
                        .expect("--big-ns requires a value")
                        .parse()
                        .expect("invalid --big-ns");
                }
                "--big-ns-other" => {
                    cfg.big_ns_other_objects = args
                        .next()
                        .expect("--big-ns-other requires a value")
                        .parse()
                        .expect("invalid --big-ns-other");
                }
                "--open-ops" => {
                    cfg.open_ops_per_thread = args
                        .next()
                        .expect("--open-ops requires a value")
                        .parse()
                        .expect("invalid --open-ops");
                }
                "--pages" => {
                    cfg.scan_pages = args
                        .next()
                        .expect("--pages requires a value")
                        .parse()
                        .expect("invalid --pages");
                }
                "--churn-ops" => {
                    cfg.churn_ops_per_thread = args
                        .next()
                        .expect("--churn-ops requires a value")
                        .parse()
                        .expect("invalid --churn-ops");
                }
                "--list-runs" => {
                    cfg.list_runs = args
                        .next()
                        .expect("--list-runs requires a value")
                        .parse()
                        .expect("invalid --list-runs");
                }
                "--model-lookups" => {
                    cfg.model_lookups = args
                        .next()
                        .expect("--model-lookups requires a value")
                        .parse()
                        .expect("invalid --model-lookups");
                }
                "--seed" => {
                    cfg.seed = args
                        .next()
                        .expect("--seed requires a value")
                        .parse()
                        .expect("invalid --seed");
                }
                other => panic!("unknown argument: {other}"),
            }
        }
        assert!(cfg.namespaces > 0 && cfg.total_objects >= cfg.namespaces);
        cfg
    }
}

#[inline]
fn next_u64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn percentile_us(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * pct).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000.0
}

fn ns_name(ns_idx: usize) -> String {
    format!("ns-{ns_idx:04}")
}

fn obj_name(idx: usize) -> String {
    format!("obj-{idx:06}")
}

fn big_obj_name(idx: usize) -> String {
    format!("o{idx:06}")
}

fn seed_uniform_catalog(svc: &DataService, namespaces: usize, per_ns: usize) -> f64 {
    let t0 = Instant::now();
    for ns_idx in 0..namespaces {
        let ns = ns_name(ns_idx);
        for i in 0..per_ns {
            let kind = match i & 3 {
                0 | 1 => ObjectKind::Dict,
                2 => ObjectKind::Counter,
                _ => ObjectKind::Ring,
            };
            let mut req = CreateOrOpenReq::named(kind, ns.clone(), obj_name(i));
            if kind == ObjectKind::Ring {
                req.capacity = 1;
            }
            svc.create_or_open_internal(req)
                .expect("seed create_or_open_internal");
        }
    }
    t0.elapsed().as_secs_f64() * 1_000.0
}

fn seed_big_ns_catalog(svc: &DataService, big_ns_objects: usize, other_objects: usize) -> f64 {
    let t0 = Instant::now();
    for i in 0..big_ns_objects {
        let kind = match i & 3 {
            0 | 1 => ObjectKind::Dict,
            2 => ObjectKind::Counter,
            _ => ObjectKind::Ring,
        };
        let mut req = CreateOrOpenReq::named(kind, "ns500k", big_obj_name(i));
        if kind == ObjectKind::Ring {
            req.capacity = 1;
        }
        svc.create_or_open_internal(req)
            .expect("seed big ns create_or_open_internal");
    }
    let other_ns = 500usize.min(other_objects.max(1));
    let per_other = other_objects / other_ns;
    for ns_idx in 0..other_ns {
        let ns = format!("ox-{ns_idx:04}");
        for i in 0..per_other {
            svc.create_or_open_internal(CreateOrOpenReq::named(
                ObjectKind::Dict,
                ns.clone(),
                big_obj_name(i),
            ))
            .expect("seed other ns");
        }
    }
    t0.elapsed().as_secs_f64() * 1_000.0
}

fn bench_existing_lookup(
    label: &str,
    addr: &rvisor_infra_data::BoundAddress,
    namespaces: usize,
    per_ns: usize,
    ops_per_thread: usize,
    seed: u64,
    use_open_object: bool,
) {
    let threads = 4usize;
    let ns_names: Arc<Vec<String>> = Arc::new((0..namespaces).map(ns_name).collect());
    let obj_names: Arc<Vec<String>> = Arc::new((0..per_ns).map(obj_name).collect());
    let barrier = Arc::new(Barrier::new(threads + 1));

    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let addr = addr.clone();
        let ns_names = Arc::clone(&ns_names);
        let obj_names = Arc::clone(&obj_names);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut client = DataClient::connect(&addr).expect("connect");
            let mut rng = seed ^ ((tid as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));

            // Warmup (200 ops)
            for _ in 0..200.min(ops_per_thread) {
                let ns_idx = (next_u64(&mut rng) as usize) % namespaces;
                let obj_idx = (next_u64(&mut rng) as usize) % per_ns;
                let kind = match obj_idx & 3 {
                    0 | 1 => ObjectKind::Dict,
                    2 => ObjectKind::Counter,
                    _ => ObjectKind::Ring,
                };
                if use_open_object {
                    let resp = client
                        .open_object(&ns_names[ns_idx], &obj_names[obj_idx], Some(kind))
                        .expect("warmup open_object");
                    black_box(resp.object_id);
                } else {
                    let resp = client
                        .create_or_open(&CreateOrOpenReq::named(
                            kind,
                            &ns_names[ns_idx],
                            &obj_names[obj_idx],
                        ))
                        .expect("warmup create_or_open");
                    assert!(!resp.created);
                    black_box(resp.object_id);
                }
            }

            let mut lats = Vec::with_capacity(ops_per_thread);
            barrier.wait();
            for _ in 0..ops_per_thread {
                let ns_idx = (next_u64(&mut rng) as usize) % namespaces;
                let obj_idx = (next_u64(&mut rng) as usize) % per_ns;
                let kind = match obj_idx & 3 {
                    0 | 1 => ObjectKind::Dict,
                    2 => ObjectKind::Counter,
                    _ => ObjectKind::Ring,
                };
                let t0 = Instant::now();
                if use_open_object {
                    let resp = client
                        .open_object(&ns_names[ns_idx], &obj_names[obj_idx], Some(kind))
                        .expect("open_object");
                    black_box(resp.object_id);
                } else {
                    let resp = client
                        .create_or_open(&CreateOrOpenReq::named(
                            kind,
                            &ns_names[ns_idx],
                            &obj_names[obj_idx],
                        ))
                        .expect("create_or_open");
                    assert!(!resp.created);
                    black_box(resp.object_id);
                }
                lats.push(t0.elapsed().as_nanos() as u64);
            }
            lats
        }));
    }

    barrier.wait();
    let t_start = Instant::now();
    let mut all_lats = Vec::with_capacity(threads * ops_per_thread);
    for h in handles {
        all_lats.extend(h.join().expect("worker thread"));
    }
    let elapsed = t_start.elapsed().as_secs_f64();
    all_lats.sort_unstable();
    let total_ops = (threads * ops_per_thread) as f64;
    let ops_per_sec = total_ops / elapsed;
    println!(
        "{label:<44} {:>10.0} ops/s  p50={:>7.1}us  p99={:>7.1}us  max={:>8.1}us  (n={})",
        ops_per_sec,
        percentile_us(&all_lats, 0.50),
        percentile_us(&all_lats, 0.99),
        percentile_us(&all_lats, 1.00),
        all_lats.len()
    );
}

fn bench_scan_cursors(
    label_prefix: &str,
    addr: &rvisor_infra_data::BoundAddress,
    namespace: &str,
    cursors: &[(&str, Option<String>)],
    pages: usize,
) {
    let mut client = DataClient::connect(addr).expect("connect scan client");
    for (pos_label, after) in cursors {
        // Warmup
        for _ in 0..10 {
            let resp = client
                .object_scan(namespace, None, "", after.as_deref(), 200)
                .expect("warmup scan");
            black_box(resp.entries.len());
        }
        let mut lats = Vec::with_capacity(pages);
        let mut last_rows = 0usize;
        for _ in 0..pages {
            let t0 = Instant::now();
            let resp = client
                .object_scan(namespace, None, "", after.as_deref(), 200)
                .expect("object_scan");
            lats.push(t0.elapsed().as_nanos() as u64);
            last_rows = resp.entries.len();
            black_box(last_rows);
        }
        lats.sort_unstable();
        let row = format!("{label_prefix} ({pos_label})");
        println!(
            "{row:<44} rows={last_rows:<3}  p50={:>7.1}us  p99={:>7.1}us  max={:>8.1}us  (pages={pages})",
            percentile_us(&lats, 0.50),
            percentile_us(&lats, 0.99),
            percentile_us(&lats, 1.00),
        );
    }
}

fn bench_create_delete_churn(
    label: &str,
    addr: &rvisor_infra_data::BoundAddress,
    namespaces: usize,
    ops_per_thread: usize,
    with_viewer: bool,
    seed: u64,
) {
    let threads = 4usize;
    let barrier = Arc::new(Barrier::new(threads + 1 + usize::from(with_viewer)));
    let stop_viewer = Arc::new(AtomicBool::new(false));

    let viewer_handle = if with_viewer {
        let addr_v = addr.clone();
        let stop_v = Arc::clone(&stop_viewer);
        let barrier = Arc::clone(&barrier);
        Some(thread::spawn(move || {
            let mut cli = DataClient::connect(&addr_v).expect("viewer connect");
            let mut ns_idx = 0usize;
            let mut after: Option<String> = None;
            let mut pages = 0u64;
            let mut page_lats = Vec::new();
            barrier.wait();
            while !stop_v.load(Ordering::Relaxed) {
                let ns = ns_name(ns_idx);
                let t0 = Instant::now();
                let resp = cli
                    .object_scan(&ns, None, "", after.as_deref(), 200)
                    .expect("viewer object_scan");
                page_lats.push(t0.elapsed().as_nanos() as u64);
                pages += 1;
                if resp.done {
                    after = None;
                    ns_idx = (ns_idx + 1) % namespaces;
                } else {
                    after = Some(resp.cursor);
                }
            }
            (pages, page_lats)
        }))
    } else {
        None
    };

    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let addr = addr.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut client = DataClient::connect(&addr).expect("churn writer connect");
            let mut rng = seed ^ ((tid as u64 + 17).wrapping_mul(0xBF58_476D_1CE4_E5B9));
            let pairs = ops_per_thread / 2;
            let mut lats = Vec::with_capacity(pairs * 2);
            barrier.wait();
            for seq in 0..pairs {
                let ns = ns_name((next_u64(&mut rng) as usize) % namespaces);
                let name = format!("churn-t{tid}-{seq:06}");
                let t0 = Instant::now();
                let created = client
                    .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, &ns, &name))
                    .expect("churn create");
                lats.push(t0.elapsed().as_nanos() as u64);

                let t1 = Instant::now();
                let deleted = client
                    .delete_object(created.object_id)
                    .expect("churn delete");
                assert!(deleted);
                lats.push(t1.elapsed().as_nanos() as u64);
            }
            lats
        }));
    }

    barrier.wait();
    let t_start = Instant::now();
    let mut all_lats = Vec::with_capacity(threads * ops_per_thread);
    for h in handles {
        all_lats.extend(h.join().expect("churn thread"));
    }
    let elapsed = t_start.elapsed().as_secs_f64();
    stop_viewer.store(true, Ordering::Relaxed);
    let viewer_stats = viewer_handle.map(|h| h.join().expect("viewer thread"));

    all_lats.sort_unstable();
    let ops_per_sec = all_lats.len() as f64 / elapsed;
    println!(
        "{label:<44} {:>10.0} ops/s  p50={:>7.1}us  p99={:>7.1}us  max={:>8.1}us  (n={})",
        ops_per_sec,
        percentile_us(&all_lats, 0.50),
        percentile_us(&all_lats, 0.99),
        percentile_us(&all_lats, 1.00),
        all_lats.len()
    );
    if let Some((pages, mut vlats)) = viewer_stats {
        vlats.sort_unstable();
        println!(
            "  viewer while writers ran                   {:>10.0} pg/s   p50={:>7.1}us  p99={:>7.1}us  max={:>8.1}us  (pages={pages})",
            pages as f64 / elapsed,
            percentile_us(&vlats, 0.50),
            percentile_us(&vlats, 0.99),
            percentile_us(&vlats, 1.00),
        );
    }
}

fn bench_list_objects(
    addr: &rvisor_infra_data::BoundAddress,
    namespace: &str,
    expected_count: usize,
    runs: usize,
) {
    let mut client = DataClient::connect(addr).expect("connect list client");
    // Warmup
    let warm = client.list_objects(namespace, None).expect("warmup list");
    assert_eq!(warm.len(), expected_count);

    let mut lats_ms = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        let items = client.list_objects(namespace, None).expect("list_objects");
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(items.len(), expected_count);
        black_box(items.len());
        lats_ms.push(ms);
    }
    lats_ms.sort_by(|a, b| a.total_cmp(b));
    let med = lats_ms[lats_ms.len() / 2];
    println!(
        "{:<44} rows={expected_count}  min={:>7.2}ms  med={:>7.2}ms  max={:>7.2}ms  (runs={runs})",
        format!("ListObjects ({expected_count}-obj ns, 1 frame)"),
        lats_ms[0],
        med,
        lats_ms[lats_ms.len() - 1]
    );
}

// Helper trait for fair zero-alloc borrowed lookup in `BTreeMap<NameKey, u64>` and
// `HashMap<NameKey, u64, FastBuildHasher>` in the in-process model.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
struct NameKey(String, String);

trait NameKeyRef {
    fn as_pair(&self) -> (&str, &str);
}

impl NameKeyRef for NameKey {
    #[inline]
    fn as_pair(&self) -> (&str, &str) {
        (self.0.as_str(), self.1.as_str())
    }
}

impl NameKeyRef for (&str, &str) {
    #[inline]
    fn as_pair(&self) -> (&str, &str) {
        *self
    }
}

impl<'a> Borrow<dyn NameKeyRef + 'a> for NameKey {
    #[inline]
    fn borrow(&self) -> &(dyn NameKeyRef + 'a) {
        self
    }
}

impl PartialEq for dyn NameKeyRef + '_ {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_pair() == other.as_pair()
    }
}
impl Eq for dyn NameKeyRef + '_ {}

impl PartialOrd for dyn NameKeyRef + '_ {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}
impl Ord for dyn NameKeyRef + '_ {
    #[inline]
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.as_pair().cmp(&other.as_pair())
    }
}

impl Hash for dyn NameKeyRef + '_ {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (ns, name) = self.as_pair();
        ns.hash(state);
        name.hash(state);
    }
}

fn bench_lookup_model(namespaces: usize, per_ns: usize, lookups: usize, seed: u64) {
    let total = namespaces * per_ns;
    println!(
        "\n--- MODEL (in-process, NOT the service): {lookups} random lookups over {total} entries ({namespaces} namespaces x {per_ns}) ---"
    );

    let ns_names: Vec<String> = (0..namespaces).map(ns_name).collect();
    let obj_names: Vec<String> = (0..per_ns).map(obj_name).collect();

    let mut rng = seed ^ 0xA076_1D64_78BD_642F;
    let queries: Vec<(usize, usize)> = (0..lookups)
        .map(|_| {
            (
                (next_u64(&mut rng) as usize) % namespaces,
                (next_u64(&mut rng) as usize) % per_ns,
            )
        })
        .collect();

    // 1. Base structure: HashMap<(String, String), u64, FastBuildHasher> (cloning lookup, as in main)
    let mut hm_pair: HashMap<(String, String), u64, FastBuildHasher> =
        HashMap::with_capacity_and_hasher(total, FastBuildHasher::new());
    let mut id = 1u64;
    for ns in &ns_names {
        for obj in &obj_names {
            hm_pair.insert((ns.clone(), obj.clone()), id);
            id += 1;
        }
    }
    let t0 = Instant::now();
    let mut acc = 0u64;
    for &(ni, oi) in &queries {
        if let Some(&v) = hm_pair.get(&(ns_names[ni].clone(), obj_names[oi].clone())) {
            acc = acc.wrapping_add(v);
        }
    }
    let d_hm_clone = t0.elapsed();
    black_box(acc);
    drop(hm_pair);

    // 1b. Base structure with zero-alloc borrowed lookup (HashMap<NameKey, u64, FastBuildHasher>)
    let mut hm_borrowed: HashMap<NameKey, u64, FastBuildHasher> =
        HashMap::with_capacity_and_hasher(total, FastBuildHasher::new());
    let mut id = 1u64;
    for ns in &ns_names {
        for obj in &obj_names {
            hm_borrowed.insert(NameKey(ns.clone(), obj.clone()), id);
            id += 1;
        }
    }
    let t0 = Instant::now();
    let mut acc = 0u64;
    for &(ni, oi) in &queries {
        let q: (&str, &str) = (ns_names[ni].as_str(), obj_names[oi].as_str());
        if let Some(&v) = hm_borrowed.get(&q as &dyn NameKeyRef) {
            acc = acc.wrapping_add(v);
        }
    }
    let d_hm_zero = t0.elapsed();
    black_box(acc);
    drop(hm_borrowed);

    // 2. Chosen structure: HashMap<String, BTreeMap<String, u64>, FastBuildHasher> (zero-alloc)
    let mut hm_bt: HashMap<String, BTreeMap<String, u64>, FastBuildHasher> =
        HashMap::with_capacity_and_hasher(namespaces, FastBuildHasher::new());
    let mut id = 1u64;
    for ns in &ns_names {
        let mut inner = BTreeMap::new();
        for obj in &obj_names {
            inner.insert(obj.clone(), id);
            id += 1;
        }
        hm_bt.insert(ns.clone(), inner);
    }
    let t0 = Instant::now();
    let mut acc = 0u64;
    for &(ni, oi) in &queries {
        if let Some(&v) = hm_bt
            .get(ns_names[ni].as_str())
            .and_then(|m| m.get(obj_names[oi].as_str()))
        {
            acc = acc.wrapping_add(v);
        }
    }
    let d_chosen = t0.elapsed();
    black_box(acc);
    drop(hm_bt);

    // 3. Alternative structure not chosen: BTreeMap<(String, String), u64> (both borrowed & cloning)
    let mut bt_pair: BTreeMap<NameKey, u64> = BTreeMap::new();
    let mut id = 1u64;
    for ns in &ns_names {
        for obj in &obj_names {
            bt_pair.insert(NameKey(ns.clone(), obj.clone()), id);
            id += 1;
        }
    }
    let t0 = Instant::now();
    let mut acc = 0u64;
    for &(ni, oi) in &queries {
        let q: (&str, &str) = (ns_names[ni].as_str(), obj_names[oi].as_str());
        if let Some(&v) = bt_pair.get(&q as &dyn NameKeyRef) {
            acc = acc.wrapping_add(v);
        }
    }
    let d_alt_zero = t0.elapsed();
    black_box(acc);

    let t0 = Instant::now();
    let mut acc = 0u64;
    for &(ni, oi) in &queries {
        if let Some(&v) = bt_pair.get(&NameKey(ns_names[ni].clone(), obj_names[oi].clone())) {
            acc = acc.wrapping_add(v);
        }
    }
    let d_alt_clone = t0.elapsed();
    black_box(acc);
    drop(bt_pair);

    let print_row = |name: &str, d: std::time::Duration| {
        let secs = d.as_secs_f64();
        let ns_per = (d.as_nanos() as f64) / (lookups as f64);
        let mops = (lookups as f64) / secs / 1e6;
        println!(
            "{name:<52} {:>7.2} ms  {:>6.1} ns/op  {:>6.2} M/s",
            secs * 1e3,
            ns_per,
            mops
        );
    };
    print_row(
        "MODEL HashMap<(String,String),u64> (clone lookup)",
        d_hm_clone,
    );
    print_row("MODEL HashMap<(String,String),u64> (zero-alloc)", d_hm_zero);
    print_row(
        "MODEL HashMap<String,BTreeMap<String,u64>> [chosen]",
        d_chosen,
    );
    print_row(
        "MODEL BTreeMap<(String,String),u64> [alt, zero-alloc]",
        d_alt_zero,
    );
    print_row(
        "MODEL BTreeMap<(String,String),u64> [alt, clone]",
        d_alt_clone,
    );
}

/// Time of one `DataService::tick_reaper` call (what the server's reaper thread runs every 25 ms).
/// Called before the server is spawned, so no reaper thread runs beside it.
fn bench_reaper_tick(label: &str, svc: &DataService) {
    let mut ms: Vec<f64> = (0..5)
        .map(|_| {
            let t = Instant::now();
            svc.tick_reaper();
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    ms.sort_by(f64::total_cmp);
    println!(
        "{label:<48} med {:8.3} ms  ({:.3}-{:.3}, 5 calls)",
        ms[2], ms[0], ms[4]
    );
}

fn main() {
    let cfg = Config::from_args();
    let per_ns = cfg.total_objects / cfg.namespaces;
    let actual_total = cfg.namespaces * per_ns;
    println!(
        "=== rvisor-infra-data object_scan bench (total={actual_total}, namespaces={}, per_ns={per_ns}, big_ns={}, big_ns_other={}, only_create_or_open={}) ===",
        cfg.namespaces, cfg.big_ns_objects, cfg.big_ns_other_objects, cfg.only_create_or_open
    );

    // Phase 1: Uniform catalog (default 1,000,000 objects across 1,000 namespaces)
    let svc1 = Arc::new(DataService::in_memory());
    let seed1_ms = seed_uniform_catalog(&svc1, cfg.namespaces, per_ns);
    println!(
        "seed_uniform ({actual_total} objects in {} ns): {seed1_ms:.1} ms",
        cfg.namespaces
    );

    if !cfg.only_create_or_open {
        bench_reaper_tick(
            &format!("Reaper tick, {actual_total}-object catalog"),
            &svc1,
        );
    }
    let srv1 = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc1))
        .expect("bind srv1")
        .spawn();
    let addr1 = srv1.bound_addr().clone();

    bench_existing_lookup(
        "CreateOrOpenObject existing (4t, rand)",
        &addr1,
        cfg.namespaces,
        per_ns,
        cfg.open_ops_per_thread,
        cfg.seed,
        false,
    );

    if cfg.only_create_or_open {
        srv1.shutdown();
        drop(svc1);
        return;
    }

    bench_existing_lookup(
        "OpenObject existing (4t, rand)",
        &addr1,
        cfg.namespaces,
        per_ns,
        cfg.open_ops_per_thread,
        cfg.seed,
        true,
    );

    let small_mid = obj_name(per_ns / 2);
    let small_end = obj_name(if per_ns > 200 {
        per_ns - 200
    } else {
        (per_ns * 4) / 5
    });
    bench_scan_cursors(
        &format!("ObjectScan {per_ns}-obj ns"),
        &addr1,
        &ns_name(0),
        &[
            ("start", None),
            ("middle", Some(small_mid)),
            ("end", Some(small_end)),
        ],
        cfg.scan_pages,
    );

    bench_create_delete_churn(
        "Create+Delete churn (4t, no viewer)",
        &addr1,
        cfg.namespaces,
        cfg.churn_ops_per_thread,
        false,
        cfg.seed,
    );
    bench_create_delete_churn(
        "Create+Delete churn (4t + 1 viewer)",
        &addr1,
        cfg.namespaces,
        cfg.churn_ops_per_thread,
        true,
        cfg.seed ^ 1,
    );

    srv1.shutdown();
    drop(svc1);

    // The same churn on a small catalog, where one reaper tick is short. Namespaces hold 1,000
    // objects, as above, so the viewer reads full pages.
    if actual_total > SMALL_CATALOG_OBJECTS {
        let small_ns = 10;
        let svc = Arc::new(DataService::in_memory());
        seed_uniform_catalog(&svc, small_ns, SMALL_CATALOG_OBJECTS / small_ns);
        bench_reaper_tick("Reaper tick, 10k catalog", &svc);
        let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("bind small-catalog srv")
            .spawn();
        let addr = srv.bound_addr().clone();
        bench_create_delete_churn(
            "Create+Delete churn, 10k catalog (4t, no viewer)",
            &addr,
            small_ns,
            cfg.churn_ops_per_thread,
            false,
            cfg.seed,
        );
        bench_create_delete_churn(
            "Create+Delete churn, 10k catalog (4t + 1 viewer)",
            &addr,
            small_ns,
            cfg.churn_ops_per_thread,
            true,
            cfg.seed ^ 1,
        );
        srv.shutdown();
    }

    // Phase 2: One large namespace (default 500,000 objects + 500,000 in other namespaces)
    let svc2 = Arc::new(DataService::in_memory());
    let seed2_ms = seed_big_ns_catalog(&svc2, cfg.big_ns_objects, cfg.big_ns_other_objects);
    println!(
        "\nseed_big_ns ({} in ns500k + {} in other ns): {seed2_ms:.1} ms",
        cfg.big_ns_objects, cfg.big_ns_other_objects
    );
    let srv2 = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc2))
        .expect("bind srv2")
        .spawn();
    let addr2 = srv2.bound_addr().clone();

    let big_mid = big_obj_name(cfg.big_ns_objects / 2);
    let big_end = big_obj_name(cfg.big_ns_objects.saturating_sub(200));
    bench_scan_cursors(
        &format!("ObjectScan {}-obj ns", cfg.big_ns_objects),
        &addr2,
        "ns500k",
        &[
            ("start", None),
            ("middle", Some(big_mid)),
            ("end", Some(big_end)),
        ],
        cfg.scan_pages,
    );
    bench_list_objects(&addr2, "ns500k", cfg.big_ns_objects, cfg.list_runs);

    srv2.shutdown();
    drop(svc2);

    // Phase 3: In-process lookup model
    bench_lookup_model(cfg.namespaces, per_ns, cfg.model_lookups, cfg.seed);
}
