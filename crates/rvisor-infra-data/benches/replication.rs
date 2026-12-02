#![forbid(unsafe_code)]

//! 3-node Raft regional replication: durable write and leader read throughput and latency.
//! `CounterGet` pays a ReadIndex round per read; `CounterGetStale` is the leader-local read.
//!
//! The hand-rolled `ReplicateLogBatch` path this was compared against was removed after the
//! measurement recorded in `BENCHMARKS.md`.
//!
//! ```sh
//! cargo bench -p rvisor-infra-data --bench replication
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
    BoundRaftNode, ClusterConfig, DEFAULT_LEASE_MARGIN_MS, RaftConfig, RaftNode, ReplicatedLog,
    WalDurability,
};

const TRIALS: usize = 3;
const RUN_FOR: Duration = Duration::from_secs(2);
const WARMUP: Duration = Duration::from_millis(200);
const CLIENTS: [usize; 2] = [1, 16];
const PAYLOAD: [u8; 64] = [0xA5; 64];

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-replbench-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create bench dir");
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

#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
enum Op {
    CounterAdd,
    RingAppend,
    CounterGet,
    CounterGetStale,
    DictGet,
}

const OPS: [Op; 4] = [
    Op::CounterAdd,
    Op::RingAppend,
    Op::CounterGet,
    Op::CounterGetStale,
];

/// A running 3-node group; `leader` is the client address that accepts writes.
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

fn serve(svc: DataService) -> DataServerHandle {
    DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::new(svc))
        .expect("bind DataServer")
        .spawn()
}

fn start_raft() -> Group {
    start_raft_with_lease(false)
}

fn start_raft_with_lease(lease_reads: bool) -> Group {
    let dir = TempDirGuard::new(if lease_reads { "raft-lease" } else { "raft" });
    let bounds: Vec<BoundRaftNode<DataRaftStateMachine>> = (0..3)
        .map(|_| BoundRaftNode::bind_ephemeral().expect("bind raft"))
        .collect();
    let cluster =
        ClusterConfig::voters_only((1..=3u64).zip(bounds.iter().map(|b| b.addr)).collect());
    let mut rafts = Vec::new();
    let mut servers = Vec::new();
    let mut addrs = HashMap::new();
    let mut logs = Vec::new();
    for (id, b) in (1..=3u64).zip(bounds) {
        let mut cfg = RaftConfig::new(
            id,
            cluster.clone(),
            WalDurability::Fdatasync,
            Some(dir.path().join(format!("n{id}"))),
        );
        cfg.lease_reads = lease_reads;
        cfg.lease_margin_ms = DEFAULT_LEASE_MARGIN_MS;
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
    let deadline = Instant::now() + Duration::from_secs(10);
    let leader = loop {
        if let Some(n) = rafts.iter().find(|n| {
            n.is_leader()
                && if lease_reads {
                    n.has_lease()
                } else {
                    n.read_index().is_ok()
                }
        }) {
            break addrs[&n.node_id()].clone();
        }
        assert!(Instant::now() < deadline, "no raft leader");
        thread::sleep(Duration::from_millis(10));
    };
    Group {
        leader,
        addrs: (1..=3u64).map(|id| addrs[&id].clone()).collect(),
        servers,
        rafts,
        _dir: dir,
    }
}

struct Cell {
    ops_per_s: f64,
    p50_us: u64,
    p99_us: u64,
    redirects: u64,
    errors: u64,
}

/// One client on its own object; follows `NotLeader` to the new leader if leadership moves.
struct Writer {
    addrs: Vec<String>,
    target: String,
    conn: DataClient,
    redirects: u64,
    errors: u64,
}

impl Writer {
    fn new(addrs: Vec<String>, leader: String) -> Self {
        let conn = DataClient::connect_str(&leader).expect("connect leader");
        Self {
            addrs,
            target: leader,
            conn,
            redirects: 0,
            errors: 0,
        }
    }

    /// `None` when the op failed with anything but `NotLeader` (counted in `errors`, not retried).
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
                    self.conn = DataClient::connect_str(&self.target).expect("connect node");
                }
                Err(err) => {
                    eprintln!("bench op failed: {err}");
                    self.errors += 1;
                    return None;
                }
            }
        }
    }
}

/// `clients` threads, each on its own object, issue one op at a time; writes are durable.
fn run_cell(group: &Group, op: Op, clients: usize) -> Cell {
    let kind = match op {
        Op::CounterAdd | Op::CounterGet | Op::CounterGetStale => ObjectKind::Counter,
        Op::RingAppend => ObjectKind::Ring,
        Op::DictGet => ObjectKind::Dict,
    };
    let start = Arc::new(Barrier::new(clients + 1));
    let workers: Vec<_> = (0..clients)
        .map(|t| {
            let mut w = Writer::new(group.addrs.clone(), group.leader.clone());
            let req = CreateOrOpenReq::named(kind, "bench", format!("{op:?}-{t}"));
            let obj = w
                .call(|c| c.create_or_open(&req))
                .expect("create object")
                .object_id;
            if op == Op::DictGet {
                w.call(|c| c.dict_put(obj, &[(b"k".as_slice(), PAYLOAD.as_slice())], true))
                    .expect("seed dict key");
            }
            let start = Arc::clone(&start);
            thread::spawn(move || {
                let one = |w: &mut Writer| match op {
                    Op::CounterAdd => w.call(|c| c.counter_add(obj, 1, true)).is_some(),
                    Op::RingAppend => w
                        .call(|c| c.ring_append_batch(obj, &[PAYLOAD], true))
                        .is_some(),
                    Op::CounterGet => w.call(|c| c.counter_get(obj, false)).is_some(),
                    Op::CounterGetStale => w.call(|c| c.counter_get(obj, true)).is_some(),
                    Op::DictGet => w.call(|c| c.dict_get(obj, &[b"k"], false)).is_some(),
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
    let (mut redirects, mut errors) = (0, 0);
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
    }
}

fn bench_3node_raft() {
    let mut results: HashMap<(Op, usize), Vec<Cell>> = HashMap::new();
    for trial in 1..=TRIALS {
        for op in OPS {
            for clients in CLIENTS {
                let group = start_raft();
                let cell = run_cell(&group, op, clients);
                println!(
                    "trial={trial} op={op:?} clients={clients} ops/s={:.0} p50_us={} p99_us={} redirects={} errors={}",
                    cell.ops_per_s, cell.p50_us, cell.p99_us, cell.redirects, cell.errors
                );
                results.entry((op, clients)).or_default().push(cell);
            }
        }
    }

    println!("\n| op | clients | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |");
    println!("|---|---:|---:|---:|---:|---:|");
    for op in OPS {
        for clients in CLIENTS {
            let cells = &results[&(op, clients)];
            let span = |f: &dyn Fn(&Cell) -> f64| {
                let v: Vec<f64> = cells.iter().map(f).collect();
                let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
                let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                format!("{lo:.0}-{hi:.0}")
            };
            println!(
                "| {op:?} | {clients} | {} | {} | {} | {} |",
                span(&|c| c.ops_per_s),
                span(&|c| c.p50_us as f64),
                span(&|c| c.p99_us as f64),
                cells.iter().map(|c| c.errors).sum::<u64>()
            );
        }
    }
}

/// Compare sound leader-lease linearizable reads (`lease_reads: true`) against per-read
/// `ReadIndex` (`lease_reads: false`) in the same invocation, alternating order across trials.
fn bench_3node_raft_leader_reads_lease_vs_read_index() {
    const LEASE_TRIALS: usize = 5;
    const READ_OPS: [Op; 2] = [Op::DictGet, Op::CounterGet];

    let mut results: HashMap<(Op, usize, bool), Vec<Cell>> = HashMap::new();
    for trial in 1..=LEASE_TRIALS {
        let modes = if trial % 2 == 1 {
            [false, true]
        } else {
            [true, false]
        };
        for op in READ_OPS {
            for clients in CLIENTS {
                for lease_reads in modes {
                    let group = start_raft_with_lease(lease_reads);
                    let cell = run_cell(&group, op, clients);
                    let mode = if lease_reads {
                        "LeaderLease"
                    } else {
                        "ReadIndex"
                    };
                    println!(
                        "trial={trial}/{LEASE_TRIALS} op={op:?} clients={clients} mode={mode} ops/s={:.0} p50_us={} p99_us={} redirects={} errors={}",
                        cell.ops_per_s, cell.p50_us, cell.p99_us, cell.redirects, cell.errors
                    );
                    results
                        .entry((op, clients, lease_reads))
                        .or_default()
                        .push(cell);
                }
            }
        }
    }

    println!(
        "\n| op | clients | mode | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | speedup vs ReadIndex (min-max, med) | errors |"
    );
    println!("|---|---:|---|---:|---:|---:|---:|---:|");
    for op in READ_OPS {
        for clients in CLIENTS {
            let ri_cells = &results[&(op, clients, false)];
            let ll_cells = &results[&(op, clients, true)];
            for (lease_reads, cells) in [(false, ri_cells), (true, ll_cells)] {
                let mode = if lease_reads {
                    "LeaderLease"
                } else {
                    "ReadIndex"
                };
                let span = |f: &dyn Fn(&Cell) -> f64| {
                    let v: Vec<f64> = cells.iter().map(f).collect();
                    let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
                    let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    format!("{lo:.0}-{hi:.0}")
                };
                let speedup = if lease_reads {
                    let mut ratios: Vec<f64> = ll_cells
                        .iter()
                        .zip(ri_cells.iter())
                        .map(|(l, r)| l.ops_per_s / r.ops_per_s)
                        .collect();
                    ratios.sort_by(|a, b| a.total_cmp(b));
                    let lo = ratios[0];
                    let hi = ratios[ratios.len() - 1];
                    let med = if ratios.len() % 2 == 1 {
                        ratios[ratios.len() / 2]
                    } else {
                        0.5 * (ratios[ratios.len() / 2 - 1] + ratios[ratios.len() / 2])
                    };
                    format!("{lo:.2}x-{hi:.2}x ({med:.2}x)")
                } else {
                    "1.00x".to_string()
                };
                println!(
                    "| {op:?} | {clients} | {mode} | {} | {} | {} | {speedup} | {} |",
                    span(&|c| c.ops_per_s),
                    span(&|c| c.p50_us as f64),
                    span(&|c| c.p99_us as f64),
                    cells.iter().map(|c| c.errors).sum::<u64>()
                );
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();
    match args.as_slice() {
        [] => {
            bench_3node_raft();
            bench_3node_raft_leader_reads_lease_vs_read_index();
        }
        [case] if case == "bench_3node_raft" => bench_3node_raft(),
        [case] if case == "bench_3node_raft_leader_reads_lease_vs_read_index" => {
            bench_3node_raft_leader_reads_lease_vs_read_index();
        }
        _ => {
            eprintln!(
                "unknown replication bench argument: {}\nvalid cases: bench_3node_raft, bench_3node_raft_leader_reads_lease_vs_read_index",
                args.join(" ")
            );
            std::process::exit(1);
        }
    }
}
