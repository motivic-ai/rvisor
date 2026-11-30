#![forbid(unsafe_code)]

//! Single Raft group vs sharded Multi-Raft (1 vs 16 groups) under concurrent durable writes.
//!
//! Compares 1 three-node Raft group against `N` independent three-node Raft groups (default 16,
//! or 8 when soft `RLIMIT_NOFILE < 2048`; override via `RVISOR_MULTIRAFT_SHARDS`), each with
//! `WalDurability::Fdatasync`, real loopback TCP Raft transport, and real `DataServer` TCP
//! listeners. Sixteen concurrent client threads each own one object (`shard = client_id % shards`)
//! and issue durable `P=1` writes (`DictPut` and `CounterAdd`).
//!
//! ```sh
//! ulimit -n 16384
//! cargo test --release -p rvisor-infra-data --test multiraft_bench bench_multiraft_1_vs_16_shards_durable -- --ignored --nocapture --test-threads=1
//! ```

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataError, DataRaftStateMachine, DataServer, DataServerHandle,
    DataService, DataServiceConfig, ListenEndpoint, ObjectKind, RaftDataLog, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};

const DEFAULT_TRIALS: usize = 4;
const DEFAULT_SHARDS: usize = 16;
const LOW_NOFILE_SHARDS: usize = 8;
const NOFILE_THRESHOLD: u64 = 2048;
const CLIENTS: usize = 16;
const RUN_FOR: Duration = Duration::from_secs(2);
const WARMUP: Duration = Duration::from_millis(200);
const PAYLOAD: [u8; 64] = [0xA5; 64];

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-multiraft-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create multiraft bench dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Copy, Clone, Debug, Default)]
struct ProcSnapshot {
    rss_kib: u64,
    threads: u64,
}

impl ProcSnapshot {
    fn now() -> Self {
        let Ok(text) = fs::read_to_string("/proc/self/status") else {
            return Self::default();
        };
        let mut snap = Self::default();
        for line in text.lines() {
            if let Some(val) = line
                .strip_prefix("VmRSS:")
                .and_then(|rest| rest.split_whitespace().next())
            {
                snap.rss_kib = val.parse().unwrap_or(0);
            } else if let Some(val) = line
                .strip_prefix("Threads:")
                .and_then(|rest| rest.split_whitespace().next())
            {
                snap.threads = val.parse().unwrap_or(0);
            }
        }
        snap
    }
}

fn read_soft_nofile() -> Option<u64> {
    let text = fs::read_to_string("/proc/self/limits").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Max open files") {
            let token = rest.split_whitespace().next()?;
            return if token == "unlimited" {
                Some(u64::MAX)
            } else {
                token.parse::<u64>().ok()
            };
        }
    }
    None
}

fn choose_shard_count() -> (usize, Option<u64>) {
    let soft_nofile = read_soft_nofile();
    if let Ok(raw) = std::env::var("RVISOR_MULTIRAFT_SHARDS") {
        let n: usize = raw
            .parse()
            .expect("RVISOR_MULTIRAFT_SHARDS must be a positive integer >= 2");
        assert!(n >= 2, "RVISOR_MULTIRAFT_SHARDS must be >= 2");
        return (n, soft_nofile);
    }
    let shards = match soft_nofile {
        Some(limit) if limit < NOFILE_THRESHOLD => LOW_NOFILE_SHARDS,
        _ => DEFAULT_SHARDS,
    };
    (shards, soft_nofile)
}

fn choose_trials() -> usize {
    match std::env::var("RVISOR_MULTIRAFT_TRIALS") {
        Ok(raw) => {
            let n: usize = raw
                .parse()
                .expect("RVISOR_MULTIRAFT_TRIALS must be a positive integer");
            assert!(n >= 1, "RVISOR_MULTIRAFT_TRIALS must be >= 1");
            n
        }
        Err(_) => DEFAULT_TRIALS,
    }
}

#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
enum Op {
    DictPut,
    CounterAdd,
}

impl Op {
    fn label(self) -> &'static str {
        match self {
            Op::DictPut => "DictPut 16c P=1 durable",
            Op::CounterAdd => "CounterAdd 16c P=1 durable",
        }
    }
}

const OPS: [Op; 2] = [Op::DictPut, Op::CounterAdd];

/// One running 3-node Raft group; `leader` is the `DataServer` address of its elected leader.
struct Group {
    leader: String,
    addrs: Vec<String>,
    servers: Vec<DataServerHandle>,
    rafts: Vec<Arc<RaftNode<DataRaftStateMachine>>>,
    _dir: TempDirGuard,
}

impl Drop for Group {
    fn drop(&mut self) {
        for s in self.servers.drain(..) {
            s.shutdown();
        }
        for r in &self.rafts {
            r.shutdown();
        }
    }
}

/// `N` independent 3-node Raft groups; dropping tears down every server, Raft node, and temp dir.
struct ShardedCluster {
    groups: Vec<Group>,
}

fn serve(svc: DataService) -> DataServerHandle {
    DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::new(svc))
        .expect("bind DataServer")
        .spawn()
}

fn spawn_group_unelected(tag: &str) -> Group {
    let dir = TempDirGuard::new(tag);
    let bounds: Vec<BoundRaftNode<DataRaftStateMachine>> = (0..3)
        .map(|_| BoundRaftNode::bind_ephemeral().expect("bind raft"))
        .collect();
    let cluster =
        ClusterConfig::voters_only((1..=3u64).zip(bounds.iter().map(|b| b.addr)).collect());
    let mut rafts = Vec::with_capacity(3);
    let mut servers = Vec::with_capacity(3);
    let mut addrs = HashMap::with_capacity(3);
    let mut logs = Vec::with_capacity(3);
    for (id, b) in (1..=3u64).zip(bounds) {
        let cfg = RaftConfig::new(
            id,
            cluster.clone(),
            WalDurability::Fdatasync,
            Some(dir.path().join(format!("n{id}"))),
        );
        let node = Arc::new(
            RaftNode::spawn(cfg, DataRaftStateMachine::new("local", 1), Some(b))
                .expect("spawn raft"),
        );
        let log = Arc::new(RaftDataLog::from_node(Arc::clone(&node)));
        logs.push(Arc::clone(&log));
        let svc = DataService::with_raft_log(
            DataServiceConfig::default(),
            log,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open raft service");
        let s = serve(svc);
        addrs.insert(id, s.bound_addr().to_string());
        servers.push(s);
        rafts.push(node);
    }
    for log in &logs {
        for (&id, addr) in &addrs {
            log.set_peer_addr(id, addr.clone());
        }
    }
    Group {
        leader: String::new(),
        addrs: (1..=3u64).map(|id| addrs[&id].clone()).collect(),
        servers,
        rafts,
        _dir: dir,
    }
}

fn start_sharded(num_shards: usize) -> ShardedCluster {
    let mut cluster = ShardedCluster {
        groups: Vec::with_capacity(num_shards),
    };
    for shard in 0..num_shards {
        cluster
            .groups
            .push(spawn_group_unelected(&format!("s{num_shards}-g{shard}")));
    }

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut elected = 0usize;
    while elected < num_shards {
        elected = 0;
        for group in &mut cluster.groups {
            if !group.leader.is_empty() {
                elected += 1;
                continue;
            }
            if let Some(n) = group
                .rafts
                .iter()
                .find(|n| n.is_leader() && n.read_index().is_ok())
            {
                let idx = (n.node_id() as usize).saturating_sub(1);
                group.leader = group.addrs[idx].clone();
                elected += 1;
            }
        }
        if elected < num_shards {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for raft leaders ({elected}/{num_shards} elected)"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    cluster
}

/// One client pinned to its shard; follows `NotLeader` to the new leader if leadership moves.
struct Writer {
    addrs: Vec<String>,
    target: String,
    conn: DataClient,
    redirects: u64,
    errors: u64,
}

impl Writer {
    fn new(addrs: Vec<String>, leader: String) -> Self {
        let conn = DataClient::connect_str(&leader).expect("connect shard leader");
        Self {
            addrs,
            target: leader,
            conn,
            redirects: 0,
            errors: 0,
        }
    }

    fn call<T>(&mut self, mut f: impl FnMut(&mut DataClient) -> Result<T, DataError>) -> Option<T> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match f(&mut self.conn) {
                Ok(v) => return Some(v),
                Err(DataError::NotLeader { leader_addr, .. }) if Instant::now() < deadline => {
                    self.redirects += 1;
                    if leader_addr.is_empty() {
                        let i = self
                            .addrs
                            .iter()
                            .position(|a| *a == self.target)
                            .unwrap_or(0);
                        self.target = self.addrs[(i + 1) % self.addrs.len()].clone();
                        thread::sleep(Duration::from_millis(5));
                    } else {
                        self.target = leader_addr;
                    }
                    self.conn = DataClient::connect_str(&self.target).expect("connect shard node");
                }
                Err(err) => {
                    eprintln!("multiraft bench op failed: {err}");
                    self.errors += 1;
                    return None;
                }
            }
        }
    }
}

struct Cell {
    ops_per_s: f64,
    p50_us: u64,
    p99_us: u64,
    redirects: u64,
    errors: u64,
    rss_kib: u64,
    rss_delta_kib: i64,
    threads: u64,
    threads_delta: i64,
}

fn encode_key(client_id: usize, seq: u64) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[0..8].copy_from_slice(&(client_id as u64).to_be_bytes());
    k[8..16].copy_from_slice(&seq.to_be_bytes());
    k
}

fn run_cell(
    cluster: &ShardedCluster,
    op: Op,
    clients: usize,
    before: ProcSnapshot,
    after: ProcSnapshot,
) -> Cell {
    let kind = match op {
        Op::DictPut => ObjectKind::Dict,
        Op::CounterAdd => ObjectKind::Counter,
    };
    let num_shards = cluster.groups.len();
    let start = Arc::new(Barrier::new(clients + 1));
    let workers: Vec<_> = (0..clients)
        .map(|client_id| {
            let group = &cluster.groups[client_id % num_shards];
            let mut w = Writer::new(group.addrs.clone(), group.leader.clone());
            let req = CreateOrOpenReq::named(kind, "multiraft", format!("{op:?}-c{client_id}"));
            let obj = w
                .call(|c| c.create_or_open(&req))
                .expect("create object")
                .object_id;
            let start = Arc::clone(&start);
            thread::spawn(move || {
                let mut seq: u64 = 0;
                let mut one = |w: &mut Writer| match op {
                    Op::DictPut => {
                        let key = encode_key(client_id, seq);
                        seq = seq.wrapping_add(1);
                        w.call(|c| c.dict_put(obj, &[(&key[..], &PAYLOAD[..])], true))
                            .is_some()
                    }
                    Op::CounterAdd => w.call(|c| c.counter_add(obj, 1, true)).is_some(),
                };
                start.wait();
                let warm_until = Instant::now() + WARMUP;
                while Instant::now() < warm_until {
                    one(&mut w);
                }
                w.redirects = 0;
                w.errors = 0;
                let mut lat = Vec::with_capacity(16_384);
                let began = Instant::now();
                let end = began + RUN_FOR;
                loop {
                    let t0 = Instant::now();
                    if t0 >= end {
                        break;
                    }
                    if one(&mut w) {
                        lat.push(t0.elapsed().as_micros() as u64);
                    }
                }
                (lat, began.elapsed(), w.redirects, w.errors)
            })
        })
        .collect();
    start.wait();
    let mut lat = Vec::new();
    let mut ops_per_s = 0.0;
    let (mut redirects, mut errors) = (0u64, 0u64);
    for w in workers {
        let (l, elapsed, r, e) = w.join().expect("bench worker");
        ops_per_s += l.len() as f64 / elapsed.as_secs_f64();
        redirects += r;
        errors += e;
        lat.extend(l);
    }
    lat.sort_unstable();
    let pct = |p: f64| {
        lat.get(((lat.len() as f64 * p) as usize).min(lat.len().saturating_sub(1)))
            .copied()
            .unwrap_or(0)
    };
    Cell {
        ops_per_s,
        p50_us: pct(0.50),
        p99_us: pct(0.99),
        redirects,
        errors,
        rss_kib: after.rss_kib,
        rss_delta_kib: after.rss_kib as i64 - before.rss_kib as i64,
        threads: after.threads,
        threads_delta: after.threads as i64 - before.threads as i64,
    }
}

fn median(vals: &[f64]) -> f64 {
    let mut v = vals.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    if n == 0 {
        0.0
    } else if n % 2 == 1 {
        v[n / 2]
    } else {
        0.5 * (v[n / 2 - 1] + v[n / 2])
    }
}

fn span_f64(vals: &[f64], decimals: usize) -> String {
    let lo = vals.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    format!("{lo:.decimals$}-{hi:.decimals$}")
}

fn span_i64(vals: &[i64]) -> String {
    let lo = vals.iter().copied().min().unwrap_or(0);
    let hi = vals.iter().copied().max().unwrap_or(0);
    format!("{lo:+}..{hi:+}")
}

/// Fast non-ignored smoke test: verifies 1-shard and 4-shard routing, durable writes, and clean
/// RAII teardown in < 2s.
#[test]
fn multiraft_1_vs_4_shards_smoke() {
    const SMOKE_CLIENTS: usize = 4;
    const OPS_PER_CLIENT: u64 = 5;

    for num_shards in [1usize, 4] {
        let cluster = start_sharded(num_shards);
        let start = Arc::new(Barrier::new(SMOKE_CLIENTS + 1));
        let workers: Vec<_> = (0..SMOKE_CLIENTS)
            .map(|client_id| {
                let group = &cluster.groups[client_id % num_shards];
                let mut w = Writer::new(group.addrs.clone(), group.leader.clone());
                let dict_id = w
                    .call(|c| {
                        c.create_or_open(&CreateOrOpenReq::named(
                            ObjectKind::Dict,
                            "smoke",
                            format!("dict-s{num_shards}-c{client_id}"),
                        ))
                    })
                    .expect("create dict")
                    .object_id;
                let counter_id = w
                    .call(|c| {
                        c.create_or_open(&CreateOrOpenReq::named(
                            ObjectKind::Counter,
                            "smoke",
                            format!("ctr-s{num_shards}-c{client_id}"),
                        ))
                    })
                    .expect("create counter")
                    .object_id;
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    for seq in 0..OPS_PER_CLIENT {
                        let key = encode_key(client_id, seq);
                        w.call(|c| c.dict_put(dict_id, &[(&key[..], &PAYLOAD[..])], true))
                            .expect("durable dict_put");
                        w.call(|c| c.counter_add(counter_id, 1, true))
                            .expect("durable counter_add");
                    }
                    let val = w
                        .call(|c| c.counter_get(counter_id, false))
                        .expect("counter_get");
                    assert_eq!(
                        val,
                        OPS_PER_CLIENT as i64,
                        "counter mismatch on shard {} client {client_id}",
                        client_id % num_shards
                    );
                    let last_key = encode_key(client_id, OPS_PER_CLIENT - 1);
                    let got = w
                        .call(|c| c.dict_get(dict_id, &[&last_key[..]], false))
                        .expect("dict_get");
                    assert_eq!(got.len(), 1);
                    assert_eq!(
                        got[0].as_ref().map(|item| item.value.as_slice()),
                        Some(&PAYLOAD[..])
                    );
                    assert_eq!(w.errors, 0, "unexpected errors in smoke test");
                })
            })
            .collect();
        start.wait();
        for w in workers {
            w.join().expect("smoke worker");
        }
    }
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-infra-data --test multiraft_bench -- --ignored --nocapture --test-threads=1"]
fn bench_multiraft_1_vs_16_shards_durable() {
    let (sharded_n, soft_nofile) = choose_shard_count();
    let trials = choose_trials();

    println!(
        "=== rvisor-infra-data: Single Raft group (1) vs Sharded Multi-Raft ({sharded_n}) ==="
    );
    match soft_nofile {
        Some(limit) if limit < NOFILE_THRESHOLD && sharded_n != DEFAULT_SHARDS => {
            println!(
                "soft RLIMIT_NOFILE={limit} (< {NOFILE_THRESHOLD}); defaulting sharded topology to {sharded_n} shards (raise with `ulimit -n 16384` or set RVISOR_MULTIRAFT_SHARDS=16)"
            );
        }
        Some(limit) => {
            println!(
                "soft RLIMIT_NOFILE={limit}; comparing 1 vs {sharded_n} shards ({} Raft nodes + {} DataServers)",
                sharded_n * 3,
                sharded_n * 3
            );
        }
        None => {
            println!("soft RLIMIT_NOFILE=unknown; comparing 1 vs {sharded_n} shards");
        }
    }
    println!(
        "clients={CLIENTS} trials={trials} warmup_ms={} run_ms={}",
        WARMUP.as_millis(),
        RUN_FOR.as_millis()
    );

    let mut results: HashMap<(Op, usize), Vec<Cell>> = HashMap::new();
    let mut ratios: HashMap<Op, Vec<f64>> = HashMap::new();

    for trial in 1..=trials {
        let order = if trial % 2 == 1 {
            [1usize, sharded_n]
        } else {
            [sharded_n, 1usize]
        };
        for op in OPS {
            let mut pair: HashMap<usize, f64> = HashMap::new();
            for shards in order {
                let before = ProcSnapshot::now();
                let cluster = start_sharded(shards);
                let after = ProcSnapshot::now();
                let cell = run_cell(&cluster, op, CLIENTS, before, after);
                println!(
                    "trial={trial}/{trials} op={op:?} shards={shards:>2} ops/s={:.0} p50_us={} p99_us={} redirects={} errors={} rss_kib={} (delta={:+}) threads={} (delta={:+})",
                    cell.ops_per_s,
                    cell.p50_us,
                    cell.p99_us,
                    cell.redirects,
                    cell.errors,
                    cell.rss_kib,
                    cell.rss_delta_kib,
                    cell.threads,
                    cell.threads_delta
                );
                pair.insert(shards, cell.ops_per_s);
                results.entry((op, shards)).or_default().push(cell);
                drop(cluster);
            }
            let r = pair[&sharded_n] / pair[&1].max(1e-9);
            println!("trial={trial}/{trials} op={op:?} ratio({sharded_n}s/1s)={r:.2}x");
            ratios.entry(op).or_default().push(r);
        }
    }

    println!(
        "\n| workload | shards | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | ratio ({sharded_n}s/1s) min-max (med) | errors |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|");
    for op in OPS {
        let r = &ratios[&op];
        let ratio_str = format!("{} ({:.2}x)", span_f64(r, 2), median(r));
        for shards in [1usize, sharded_n] {
            let cells = &results[&(op, shards)];
            let ops: Vec<f64> = cells.iter().map(|c| c.ops_per_s).collect();
            let p50: Vec<f64> = cells.iter().map(|c| c.p50_us as f64).collect();
            let p99: Vec<f64> = cells.iter().map(|c| c.p99_us as f64).collect();
            let errs: u64 = cells.iter().map(|c| c.errors).sum();
            let ratio_col = if shards == sharded_n {
                ratio_str.as_str()
            } else {
                "1.00x"
            };
            println!(
                "| {} | {shards} | {} | {} | {} | {ratio_col} | {errs} |",
                op.label(),
                span_f64(&ops, 0),
                span_f64(&p50, 0),
                span_f64(&p99, 0),
            );
        }
    }

    println!(
        "\n| workload | shards | VmRSS KiB (min-max) | VmRSS delta KiB | Threads (min-max) | Threads delta |"
    );
    println!("|---|---:|---:|---:|---:|---:|");
    for op in OPS {
        for shards in [1usize, sharded_n] {
            let cells = &results[&(op, shards)];
            let rss: Vec<f64> = cells.iter().map(|c| c.rss_kib as f64).collect();
            let rss_d: Vec<i64> = cells.iter().map(|c| c.rss_delta_kib).collect();
            let thr: Vec<f64> = cells.iter().map(|c| c.threads as f64).collect();
            let thr_d: Vec<i64> = cells.iter().map(|c| c.threads_delta).collect();
            println!(
                "| {} | {shards} | {} | {} | {} | {} |",
                op.label(),
                span_f64(&rss, 0),
                span_i64(&rss_d),
                span_f64(&thr, 0),
                span_i64(&thr_d),
            );
        }
    }
}
