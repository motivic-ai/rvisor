#![forbid(unsafe_code)]

//! Durable 3-node regional replication: write throughput and latency per replication path.
//!
//! ```sh
//! cargo test --release -p rvisor-infra-data --test replication_bench -- --ignored --nocapture --test-threads=1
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
    DataService, DataServiceConfig, DurabilityMode, ListenEndpoint, LocalWalDataLog, ObjectKind,
    RaftDataLog, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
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
enum ReplPath {
    HandRolled,
    Raft,
}

#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
enum Op {
    CounterAdd,
    RingAppend,
}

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

fn wal(dir: &Path) -> Arc<LocalWalDataLog> {
    Arc::new(LocalWalDataLog::open(dir, DurabilityMode::WalFdatasyncGroupCommit).expect("wal"))
}

fn start_hand_rolled() -> Group {
    let dir = TempDirGuard::new("hand");
    let mut servers = Vec::new();
    let mut peers = Vec::new();
    for i in 1..=2 {
        let svc = DataService::open(
            DataServiceConfig::default(),
            wal(&dir.path().join(format!("f{i}"))),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open follower");
        let s = serve(svc);
        peers.push(s.bound_addr().to_string());
        servers.push(s);
    }
    let cfg = DataServiceConfig {
        peers,
        ..DataServiceConfig::default()
    };
    let leader = serve(
        DataService::open(
            cfg,
            wal(&dir.path().join("leader")),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open leader"),
    );
    let leader_addr = leader.bound_addr().to_string();
    servers.push(leader);
    Group {
        addrs: vec![leader_addr.clone()],
        leader: leader_addr,
        servers,
        rafts: Vec::new(),
        _dir: dir,
    }
}

fn start_raft() -> Group {
    let dir = TempDirGuard::new("raft");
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
    let deadline = Instant::now() + Duration::from_secs(10);
    let leader = loop {
        if let Some(n) = rafts
            .iter()
            .find(|n| n.is_leader() && n.read_index().is_ok())
        {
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

/// `clients` threads, each on its own object, issue one durable op at a time.
fn run_cell(group: &Group, op: Op, clients: usize) -> Cell {
    let start = Arc::new(Barrier::new(clients + 1));
    let workers: Vec<_> = (0..clients)
        .map(|t| {
            let mut w = Writer::new(group.addrs.clone(), group.leader.clone());
            let start = Arc::clone(&start);
            thread::spawn(move || {
                let kind = match op {
                    Op::CounterAdd => ObjectKind::Counter,
                    Op::RingAppend => ObjectKind::Ring,
                };
                let req = CreateOrOpenReq::named(kind, "bench", format!("{op:?}-{t}"));
                let obj = w
                    .call(|c| c.create_or_open(&req))
                    .expect("create object")
                    .object_id;
                let one = |w: &mut Writer| match op {
                    Op::CounterAdd => w.call(|c| c.counter_add(obj, 1, true)).is_some(),
                    Op::RingAppend => w
                        .call(|c| c.ring_append_batch(obj, &[PAYLOAD], true))
                        .is_some(),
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

#[test]
#[ignore = "benchmark: run with --release --ignored --nocapture"]
fn bench_durable_3node_replication_paths() {
    let mut results: HashMap<(ReplPath, Op, usize), Vec<Cell>> = HashMap::new();
    for trial in 1..=TRIALS {
        let mut order = [ReplPath::HandRolled, ReplPath::Raft];
        if trial % 2 == 0 {
            order.reverse();
        }
        for path in order {
            for op in [Op::CounterAdd, Op::RingAppend] {
                for clients in CLIENTS {
                    let group = match path {
                        ReplPath::HandRolled => start_hand_rolled(),
                        ReplPath::Raft => start_raft(),
                    };
                    let cell = run_cell(&group, op, clients);
                    println!(
                        "trial={trial} path={path:?} op={op:?} clients={clients} ops/s={:.0} p50_us={} p99_us={} redirects={} errors={}",
                        cell.ops_per_s, cell.p50_us, cell.p99_us, cell.redirects, cell.errors
                    );
                    results.entry((path, op, clients)).or_default().push(cell);
                }
            }
        }
    }

    println!(
        "\n| op | clients | path | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |"
    );
    println!("|---|---:|---|---:|---:|---:|---:|");
    for op in [Op::CounterAdd, Op::RingAppend] {
        for clients in CLIENTS {
            for path in [ReplPath::HandRolled, ReplPath::Raft] {
                let cells = &results[&(path, op, clients)];
                let span = |f: &dyn Fn(&Cell) -> f64| {
                    let v: Vec<f64> = cells.iter().map(f).collect();
                    let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
                    let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    format!("{lo:.0}-{hi:.0}")
                };
                println!(
                    "| {op:?} | {clients} | {path:?} | {} | {} | {} | {} |",
                    span(&|c| c.ops_per_s),
                    span(&|c| c.p50_us as f64),
                    span(&|c| c.p99_us as f64),
                    cells.iter().map(|c| c.errors).sum::<u64>()
                );
            }
        }
    }
}
