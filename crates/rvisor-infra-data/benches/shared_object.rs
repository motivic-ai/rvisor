#![forbid(unsafe_code)]

//! Many clients on ONE object in a 3-node Raft group with `fdatasync`: throughput and client
//! latency per client count, and where a durable write's time goes on the leader (waiting for the
//! object's gate, in the replicated commit, and the rest: transport, dispatch, apply).
//!
//! `replication` gives every client its own object; this is the other case.
//!
//! ```sh
//! cargo bench -p rvisor-infra-data --bench shared_object
//! cargo bench -p rvisor-infra-data --bench shared_object -- --clients 1,8,16 --ops queue_put
//! ```

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataRaftStateMachine, DataServer, DataServerHandle, DataService,
    DataServiceConfig, DurableTiming, ListenEndpoint, ObjectKind, RaftDataLog, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};

const RUN_FOR: Duration = Duration::from_secs(2);
const WARMUP: Duration = Duration::from_millis(300);
const DEFAULT_CLIENTS: [usize; 5] = [1, 4, 8, 16, 64];
const PAYLOAD: [u8; 64] = [0xA5; 64];
const PRELOAD_BATCH: usize = 256;
const VISIBILITY_MS: u64 = 60_000;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Op {
    CounterAdd,
    /// The control: every client on its own counter, as in `replication`.
    CounterAddOwnObject,
    DictPut,
    QueuePut,
    /// Claim one message, then acknowledge it: two requests, the second commits.
    QueueGetAck,
    /// Remove one message in one request (`auto_ack`).
    QueueGetOneCall,
}

impl Op {
    const ALL: [Op; 6] = [
        Op::CounterAdd,
        Op::CounterAddOwnObject,
        Op::DictPut,
        Op::QueuePut,
        Op::QueueGetAck,
        Op::QueueGetOneCall,
    ];

    fn name(self) -> &'static str {
        match self {
            Op::CounterAdd => "counter_add",
            Op::CounterAddOwnObject => "counter_add_own_object",
            Op::DictPut => "dict_put",
            Op::QueuePut => "queue_put",
            Op::QueueGetAck => "queue_get_ack",
            Op::QueueGetOneCall => "queue_get_one_call",
        }
    }

    fn kind(self) -> ObjectKind {
        match self {
            Op::CounterAdd | Op::CounterAddOwnObject => ObjectKind::Counter,
            Op::DictPut => ObjectKind::Dict,
            Op::QueuePut | Op::QueueGetAck | Op::QueueGetOneCall => ObjectKind::Queue,
        }
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-data-sharedobj-{}-{n}", std::process::id()));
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

struct Group {
    leader_addr: String,
    leader: Arc<DataService>,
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

fn start_raft() -> Group {
    let dir = TempDirGuard::new();
    let bounds: Vec<BoundRaftNode<DataRaftStateMachine>> = (0..3)
        .map(|_| BoundRaftNode::bind_ephemeral().expect("bind raft"))
        .collect();
    let cluster =
        ClusterConfig::voters_only((1..=3u64).zip(bounds.iter().map(|b| b.addr)).collect());
    let mut rafts = Vec::new();
    let mut servers = Vec::new();
    let mut services = HashMap::new();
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
        let svc = Arc::new(
            DataService::with_raft_log(
                DataServiceConfig {
                    time_durable_writes: true,
                    ..DataServiceConfig::default()
                },
                log,
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .expect("open raft service"),
        );
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("bind DataServer")
            .spawn();
        addrs.insert(id, server.bound_addr().to_string());
        services.insert(id, svc);
        servers.push(server);
        rafts.push(node);
    }
    for log in &logs {
        for (&id, addr) in &addrs {
            log.set_peer_addr(id, addr.clone());
        }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let leader_id = loop {
        if let Some(n) = rafts
            .iter()
            .find(|n| n.is_leader() && n.read_index().is_ok())
        {
            break n.node_id();
        }
        assert!(Instant::now() < deadline, "no raft leader");
        thread::sleep(Duration::from_millis(10));
    };
    Group {
        leader_addr: addrs[&leader_id].clone(),
        leader: Arc::clone(&services[&leader_id]),
        servers,
        rafts,
        _dir: dir,
    }
}

struct Cell {
    ops_per_s: f64,
    p50_us: u64,
    p99_us: u64,
    mean_us: f64,
    errors: u64,
    timing: DurableTiming,
}

fn run_cell(op: Op, clients: usize) -> Cell {
    let group = start_raft();
    let mut setup = DataClient::connect_str(&group.leader_addr).expect("connect leader");
    let mut create = |name: String| {
        let mut req = CreateOrOpenReq::named(op.kind(), "bench", name);
        req.durable_default = true;
        setup.create_or_open(&req).expect("create object").object_id
    };
    let shared = create("shared".into());
    let objects: Vec<u64> = (0..clients)
        .map(|t| match op {
            Op::CounterAddOwnObject => create(format!("own-{t}")),
            _ => shared,
        })
        .collect();

    let start = Arc::new(Barrier::new(clients + 1));
    let measuring = Arc::new(Barrier::new(clients + 1));
    let (warmed_tx, warmed_rx) = mpsc::channel();
    let workers: Vec<_> = (0..clients)
        .map(|t| {
            let mut conn = DataClient::connect_str(&group.leader_addr).expect("connect leader");
            let obj = objects[t];
            let (start, measuring) = (Arc::clone(&start), Arc::clone(&measuring));
            let warmed = warmed_tx.clone();
            let consumer = format!("c{t}");
            let key = format!("k{t}");
            thread::spawn(move || {
                let one = |conn: &mut DataClient| match op {
                    Op::CounterAdd | Op::CounterAddOwnObject => {
                        conn.counter_add(obj, 1, true).is_ok()
                    }
                    Op::DictPut => conn
                        .dict_put(obj, &[(key.as_bytes(), PAYLOAD.as_slice())], true)
                        .is_ok(),
                    Op::QueuePut => conn.queue_put_batch(obj, &[PAYLOAD], true).is_ok(),
                    Op::QueueGetAck => conn
                        .queue_get(obj, &consumer, 1, 0, VISIBILITY_MS, false)
                        .ok()
                        .filter(|got| got.len() == 1)
                        .is_some_and(|got| {
                            conn.queue_ack(obj, &[got[0].delivery_id], true).is_ok()
                        }),
                    Op::QueueGetOneCall => conn
                        .queue_get(obj, &consumer, 1, 0, 0, true)
                        .is_ok_and(|got| got.len() == 1),
                };
                start.wait();
                let warm_until = Instant::now() + WARMUP;
                while Instant::now() < warm_until {
                    one(&mut conn);
                }
                let _ = warmed.send(());
                drop(warmed);
                measuring.wait();
                let mut lat = Vec::with_capacity(16_384);
                let mut errors = 0u64;
                let began = Instant::now();
                let end = began + RUN_FOR;
                loop {
                    let t0 = Instant::now();
                    if t0 >= end {
                        break;
                    }
                    if one(&mut conn) {
                        lat.push(t0.elapsed().as_micros() as u64);
                    } else {
                        errors += 1;
                    }
                }
                (lat, began.elapsed(), errors)
            })
        })
        .collect();
    drop(warmed_tx);

    if matches!(op, Op::QueueGetAck | Op::QueueGetOneCall) {
        // More than the consumers can remove in the run, so no get comes back empty.
        let batch = vec![PAYLOAD; PRELOAD_BATCH];
        for _ in 0..(400_000 / PRELOAD_BATCH) {
            setup
                .queue_put_batch(shared, &batch, true)
                .expect("preload queue");
        }
    }
    start.wait();
    // Every client is between its warm-up and the measured window: no write is in flight.
    for _ in 0..clients {
        warmed_rx.recv().expect("bench worker warmed up");
    }
    let before = group.leader.durable_timing();
    measuring.wait();
    let mut lat = Vec::new();
    let mut ops_per_s = 0.0;
    let mut errors = 0;
    for w in workers {
        let (l, elapsed, e) = w.join().expect("bench worker");
        ops_per_s += l.len() as f64 / elapsed.as_secs_f64();
        errors += e;
        lat.extend(l);
    }
    let after = group.leader.durable_timing();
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
        mean_us: lat.iter().sum::<u64>() as f64 / lat.len().max(1) as f64,
        errors,
        timing: DurableTiming {
            gate_waits: after.gate_waits - before.gate_waits,
            gate_wait_ns: after.gate_wait_ns - before.gate_wait_ns,
            commits: after.commits - before.commits,
            commit_ns: after.commit_ns - before.commit_ns,
        },
    }
}

fn parse_args() -> (Vec<Op>, Vec<usize>) {
    let mut ops = Op::ALL.to_vec();
    let mut clients = DEFAULT_CLIENTS.to_vec();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bench" => {}
            "--ops" => {
                let value = args.next().unwrap_or_default();
                ops = value
                    .split(',')
                    .map(|name| {
                        Op::ALL
                            .into_iter()
                            .find(|op| op.name() == name)
                            .unwrap_or_else(|| usage(&format!("unknown op `{name}`")))
                    })
                    .collect();
            }
            "--clients" => {
                let value = args.next().unwrap_or_default();
                clients = value
                    .split(',')
                    .map(|n| {
                        n.parse()
                            .ok()
                            .filter(|&n| n > 0)
                            .unwrap_or_else(|| usage(&format!("bad client count `{n}`")))
                    })
                    .collect();
            }
            other => usage(&format!("unknown shared_object bench argument: {other}")),
        }
    }
    (ops, clients)
}

fn usage(problem: &str) -> ! {
    let names: Vec<_> = Op::ALL.iter().map(|op| op.name()).collect();
    eprintln!(
        "{problem}\nusage: shared_object [--ops {}] [--clients 1,4,8,16,64]",
        names.join(",")
    );
    std::process::exit(1);
}

fn main() {
    let (ops, clients) = parse_args();
    println!(
        "=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, {:.0} s per row ===",
        RUN_FOR.as_secs_f64()
    );
    println!(
        "per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit"
    );
    for op in ops {
        for &n in &clients {
            let c = run_cell(op, n);
            let per = |ns: u64, count: u64| ns as f64 / 1_000.0 / count.max(1) as f64;
            let gate_us = per(c.timing.gate_wait_ns, c.timing.gate_waits);
            let commit_us = per(c.timing.commit_ns, c.timing.commits);
            println!(
                "{:<18} clients={:<3} ops/s={:>8.0} client mean_us={:>8.0} p50_us={:>7} p99_us={:>7} | gate_us={:>8.0} commit_us={:>7.0} rest_us={:>7.0} | commits={} gate_waits={} errors={}",
                op.name(),
                n,
                c.ops_per_s,
                c.mean_us,
                c.p50_us,
                c.p99_us,
                gate_us,
                commit_us,
                c.mean_us - gate_us - commit_us,
                c.timing.commits,
                c.timing.gate_waits,
                c.errors,
            );
        }
    }
}
