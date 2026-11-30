#![forbid(unsafe_code)]

//! Live full-cluster region evacuation integration tests for `rvisor-infra-data` on
//! `rvisor-infra-log::raft`.
//!
//! Proves zero-downtime migration of a 3-node Raft cluster `{1, 2, 3}` to a completely disjoint
//! 3-node cluster `{4, 5, 6}` under continuous durable writes, active distributed leases, and
//! mid-evacuation log compaction (`InstallSnapshot` + tail catch-up).
//!
//! All tests use ephemeral TCP ports (`127.0.0.1:0`), unique per-test temporary directories
//! cleaned up on drop, and RAII guards for nodes, servers, and background writer threads.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataError, DataRaftStateMachine, DataServer, DataServerHandle,
    DataService, DataServiceConfig, ListenEndpoint, LockMode, ManualClock, ObjectKind, RaftDataLog,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};

/// Generous quorum check timeout so a brief `fdatasync` stall on a loaded host does not cause
/// spurious leader step-down during steady-state replication.
const SLOW_DISK_CHECK_QUORUM_MS: u64 = 5_000;

/// High enough that a loaded host does not trigger spurious elections while the leader is healthy,
/// while still electing a new leader quickly once the old leader is stopped.
const ELECTION_TIMEOUT_MIN_MS: u64 = 400;

const PHASE_BEFORE: u8 = 0;
const PHASE_DURING: u8 = 1;
const PHASE_AFTER: u8 = 2;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-evac-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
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

struct EvacReplica {
    node_id: NodeId,
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    server: Option<DataServerHandle>,
    client_addr: String,
    state_dir: PathBuf,
}

impl EvacReplica {
    fn client(&self) -> DataClient {
        let c = DataClient::connect_str(&self.client_addr).expect("connect DataClient to replica");
        c.set_timeouts(Some(Duration::from_secs(10)), Some(Duration::from_secs(10)))
            .expect("set DataClient timeouts");
        c
    }
}

struct EvacCluster {
    replicas: HashMap<NodeId, EvacReplica>,
    clock: Arc<ManualClock>,
    durability: WalDurability,
    temp_dir: TempDirGuard,
    /// Live client addresses shared with background failover clients so they discover newly
    /// added nodes `{4, 5, 6}` dynamically during evacuation.
    live_addrs: Arc<RwLock<Vec<String>>>,
}

impl EvacCluster {
    fn start_3node(label: &str, durability: WalDurability, start_ms: u64) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let clock = Arc::new(ManualClock::new(start_ms));
        let ids: [NodeId; 3] = [1, 2, 3];

        let mut bounds: Vec<BoundRaftNode<DataRaftStateMachine>> = Vec::with_capacity(3);
        let mut raft_addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = BoundRaftNode::bind_ephemeral().expect("bind ephemeral raft port");
            raft_addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);

        let mut nodes = Vec::with_capacity(3);
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = temp_dir.path().join(format!("node-{id}"));
            let dir_opt = if durability == WalDurability::InMemory {
                None
            } else {
                Some(state_dir.clone())
            };
            let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), durability, dir_opt);
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = ELECTION_TIMEOUT_MIN_MS;
            rcfg.election_timeout_max_ms = 2 * ELECTION_TIMEOUT_MIN_MS;
            rcfg.check_quorum_timeout_ms = SLOW_DISK_CHECK_QUORUM_MS;
            let node = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-east", 1), Some(b))
                    .expect("spawn RaftNode"),
            );
            nodes.push((id, node, state_dir));
        }

        let mut replicas = HashMap::new();
        let mut peer_addrs: HashMap<NodeId, String> = HashMap::new();
        let mut initial_addrs = Vec::with_capacity(3);
        for (id, raft, state_dir) in nodes {
            let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
            let svc_cfg = DataServiceConfig {
                region_name: "us-east".into(),
                region_id: 1,
                ..DataServiceConfig::default()
            };
            let svc = Arc::new(
                DataService::with_raft_log(
                    svc_cfg,
                    Arc::clone(&raft_log),
                    Arc::new(MemoryStore::new()),
                    Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
                )
                .expect("open DataService with RaftDataLog"),
            );
            let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
                .expect("bind DataServer")
                .spawn();
            let client_addr = server.bound_addr().to_string();
            peer_addrs.insert(id, client_addr.clone());
            initial_addrs.push(client_addr.clone());
            replicas.insert(
                id,
                EvacReplica {
                    node_id: id,
                    raft,
                    raft_log,
                    server: Some(server),
                    client_addr,
                    state_dir,
                },
            );
        }

        for r in replicas.values() {
            for (&pid, addr) in &peer_addrs {
                r.raft_log.set_peer_addr(pid, addr.clone());
            }
        }

        let cluster = Self {
            replicas,
            clock,
            durability,
            temp_dir,
            live_addrs: Arc::new(RwLock::new(initial_addrs)),
        };
        cluster
            .wait_for_leader(Duration::from_secs(30), None)
            .expect("initial 3-node Raft leader elected");
        cluster
    }

    fn wait_for_leader(&self, timeout: Duration, exclude: Option<NodeId>) -> Option<NodeId> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let best = self
                .replicas
                .iter()
                .filter(|&(&id, r)| {
                    Some(id) != exclude && !r.raft.is_stopped() && r.raft.is_leader()
                })
                .max_by_key(|(_, r)| r.raft.leader_term())
                .map(|(&id, _)| id);
            if let Some(lid) = best
                && self.replicas[&lid].raft.read_index().is_ok()
            {
                return Some(lid);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }

    fn stop_node(&mut self, id: NodeId) {
        if let Some(rep) = self.replicas.get_mut(&id) {
            let removed_addr = rep.client_addr.clone();
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.kill();
            let mut addrs = self.live_addrs.write().unwrap_or_else(|e| e.into_inner());
            addrs.retain(|a| a != &removed_addr);
        }
    }

    fn spawn_blank_learner(&mut self, leader_id: NodeId, new_id: NodeId) -> SocketAddr {
        let bound = BoundRaftNode::bind_ephemeral().expect("bind learner raft port");
        let learner_raft_addr = bound.addr;

        // Seed initial_config from the current leader's membership so the blank learner knows
        // every active voter and learner address immediately.
        let mut init_cfg = self.replicas[&leader_id]
            .raft
            .membership()
            .expect("query leader membership");
        if !init_cfg.learners.contains(&new_id) {
            init_cfg.learners.push(new_id);
        }
        if !init_cfg.addrs.iter().any(|&(id, _)| id == new_id) {
            init_cfg.addrs.push((new_id, learner_raft_addr));
        }

        let state_dir = self.temp_dir.path().join(format!("node-{new_id}"));
        let dir_opt = if self.durability == WalDurability::InMemory {
            None
        } else {
            Some(state_dir.clone())
        };
        let mut rcfg = RaftConfig::new(new_id, init_cfg, self.durability, dir_opt);
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = ELECTION_TIMEOUT_MIN_MS;
        rcfg.election_timeout_max_ms = 2 * ELECTION_TIMEOUT_MIN_MS;
        rcfg.check_quorum_timeout_ms = SLOW_DISK_CHECK_QUORUM_MS;
        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-east", 1), Some(bound))
                .expect("spawn learner RaftNode"),
        );
        let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
        let svc_cfg = DataServiceConfig {
            region_name: "us-east".into(),
            region_id: 1,
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::with_raft_log(
                svc_cfg,
                Arc::clone(&raft_log),
                Arc::new(MemoryStore::new()),
                Arc::clone(&self.clock) as Arc<dyn rvisor_infra_data::Clock>,
            )
            .expect("open learner DataService"),
        );
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind learner DataServer")
            .spawn();
        let client_addr = server.bound_addr().to_string();

        // Cross-register peer client addresses on all nodes so NotLeader hints resolve cleanly.
        for r in self.replicas.values() {
            r.raft_log.set_peer_addr(new_id, client_addr.clone());
            raft_log.set_peer_addr(r.node_id, r.client_addr.clone());
        }
        raft_log.set_peer_addr(new_id, client_addr.clone());

        self.live_addrs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(client_addr.clone());

        self.replicas.insert(
            new_id,
            EvacReplica {
                node_id: new_id,
                raft,
                raft_log,
                server: Some(server),
                client_addr,
                state_dir,
            },
        );
        learner_raft_addr
    }

    fn sorted_voters(&self, leader_id: NodeId) -> Vec<NodeId> {
        let mut voters = self.replicas[&leader_id]
            .raft
            .membership()
            .expect("read membership")
            .voters;
        voters.sort_unstable();
        voters
    }
}

impl Drop for EvacCluster {
    fn drop(&mut self) {
        for rep in self.replicas.values_mut() {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.shutdown();
        }
    }
}

/// RAII guard for background writer threads so panics never leak threads.
struct WorkerGuard {
    stop: Arc<AtomicBool>,
    abort: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl WorkerGuard {
    fn new(stop: Arc<AtomicBool>, abort: Arc<AtomicBool>) -> Self {
        Self {
            stop,
            abort,
            handles: Vec::new(),
        }
    }

    fn push(&mut self, handle: JoinHandle<()>) {
        self.handles.push(handle);
    }

    fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::Release);
        for h in self.handles.drain(..) {
            h.join().expect("background writer thread panicked");
        }
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.abort.store(true, Ordering::Release);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

/// Failover client that dynamically tracks the live cluster address set and follows `NotLeader`
/// redirects across region evacuation.
struct DynamicFailoverClient {
    live_addrs: Arc<RwLock<Vec<String>>>,
    target: String,
    conn: Option<DataClient>,
    abort: Arc<AtomicBool>,
}

impl DynamicFailoverClient {
    fn new(live_addrs: Arc<RwLock<Vec<String>>>, abort: Arc<AtomicBool>) -> Self {
        let target = live_addrs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .first()
            .cloned()
            .expect("at least one cluster addr");
        Self {
            live_addrs,
            target,
            conn: None,
            abort,
        }
    }

    fn rotate(&mut self) {
        let addrs = self
            .live_addrs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if addrs.is_empty() {
            self.conn = None;
            return;
        }
        let pos = addrs.iter().position(|a| *a == self.target);
        let next = pos.map_or(0, |p| (p + 1) % addrs.len());
        self.target = addrs[next].clone();
        self.conn = None;
    }

    /// Execute one RPC, following `NotLeader` redirects and reconnecting on transport failure.
    /// Returns `None` if `abort` was signalled.
    fn call<T>(
        &mut self,
        mut op: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> Option<Result<T, DataError>> {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            if self.abort.load(Ordering::Acquire) {
                return None;
            }
            assert!(Instant::now() < deadline, "no Raft leader reachable");
            if self.conn.is_none() {
                match DataClient::connect_str(&self.target) {
                    Ok(c) => {
                        if c.set_timeouts(
                            Some(Duration::from_secs(5)),
                            Some(Duration::from_secs(5)),
                        )
                        .is_err()
                        {
                            self.rotate();
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        self.conn = Some(c);
                    }
                    Err(_) => {
                        self.rotate();
                        thread::sleep(Duration::from_millis(15));
                        continue;
                    }
                }
            }
            match op(self.conn.as_mut().expect("connected")) {
                Err(DataError::NotLeader { leader_addr, .. }) => {
                    if leader_addr.is_empty() || leader_addr == self.target {
                        self.rotate();
                        thread::sleep(Duration::from_millis(15));
                    } else {
                        self.target = leader_addr;
                        self.conn = None;
                    }
                }
                Err(err) => {
                    self.rotate();
                    return Some(Err(err));
                }
                Ok(v) => return Some(Ok(v)),
            }
        }
    }

    /// Retry an idempotent RPC through transient failover/timeout/transport errors.
    /// Returns `None` if `abort` was signalled.
    fn call_idempotent<T>(
        &mut self,
        mut op: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> Option<T> {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            match self.call(&mut op)? {
                Ok(v) => return Some(v),
                Err(err) => {
                    assert!(
                        Instant::now() < deadline,
                        "idempotent op kept failing across evacuation: {err}"
                    );
                    thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }
}

#[derive(Default)]
struct DictLedger {
    acked: Vec<(Vec<u8>, Vec<u8>)>,
    by_phase: [usize; 3],
}

#[derive(Default)]
struct LockLedger {
    /// `(fencing_token, phase)` in exact issue order.
    tokens: Vec<(u64, u8)>,
    by_phase: [usize; 3],
}

fn wait_until(timeout: Duration, what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn is_stale_lock_rejection(err: &DataError) -> bool {
    matches!(
        err,
        DataError::LockTaken { .. } | DataError::LockNotHeld(_) | DataError::LockExpired { .. }
    )
}

#[test]
fn live_full_cluster_evacuation_under_continuous_durable_writes_and_monotonic_fencing() {
    let mut cluster = EvacCluster::start_3node("full-evac-live", WalDurability::Fdatasync, 100_000);
    let initial_leader = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");

    // Seed Dict, Counter, Queue, Lock (continuous cycler), and a second Lock (pinned across
    // final leader handover).
    let (dict_id, ctr_id, queue_id, lock_id, held_lock_id) = {
        let mut cli = cluster.replicas[&initial_leader].client();
        let dict = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "evac", "kv"))
            .expect("create Dict");
        let ctr = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "evac", "hits"))
            .expect("create Counter");
        let queue = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "evac", "jobs"))
            .expect("create Queue");
        let lock = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "evac", "mutex"))
            .expect("create Lock");
        let held_lock = cli
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Lock,
                "evac",
                "pinned-mutex",
            ))
            .expect("create pinned Lock");

        cli.counter_add(ctr.object_id, 42, true)
            .expect("seed counter");
        cli.queue_put_batch(
            queue.object_id,
            &[b"seed-job-0".as_slice(), b"seed-job-1".as_slice()],
            true,
        )
        .expect("seed queue");
        (
            dict.object_id,
            ctr.object_id,
            queue.object_id,
            lock.object_id,
            held_lock.object_id,
        )
    };

    let phase = Arc::new(AtomicU8::new(PHASE_BEFORE));
    let stop = Arc::new(AtomicBool::new(false));
    let abort = Arc::new(AtomicBool::new(false));
    let dict_ledger = Arc::new(Mutex::new(DictLedger::default()));
    let lock_ledger = Arc::new(Mutex::new(LockLedger::default()));

    let mut workers = WorkerGuard::new(Arc::clone(&stop), Arc::clone(&abort));

    // Background Thread 1: continuous durable DictPut writer.
    {
        let phase = Arc::clone(&phase);
        let stop = Arc::clone(&stop);
        let abort = Arc::clone(&abort);
        let dict_ledger = Arc::clone(&dict_ledger);
        let live_addrs = Arc::clone(&cluster.live_addrs);
        workers.push(thread::spawn(move || {
            let mut cli = DynamicFailoverClient::new(live_addrs, abort);
            let mut seq = 0u64;
            while !stop.load(Ordering::Acquire) {
                let key = format!("evac-k-{seq}").into_bytes();
                let val = format!("evac-v-{seq}").into_bytes();
                seq += 1;
                if cli
                    .call_idempotent(|c| c.dict_put(dict_id, &[(&key, &val)], true))
                    .is_none()
                {
                    break;
                }
                let p = phase.load(Ordering::Acquire) as usize;
                let mut g = dict_ledger.lock().unwrap();
                g.acked.push((key, val));
                g.by_phase[p] += 1;
            }
        }));
    }

    // Background Thread 2: continuous durable LockAcquire -> monotonic check -> LockRenew -> LockRelease.
    {
        let phase = Arc::clone(&phase);
        let stop = Arc::clone(&stop);
        let abort = Arc::clone(&abort);
        let lock_ledger = Arc::clone(&lock_ledger);
        let live_addrs = Arc::clone(&cluster.live_addrs);
        workers.push(thread::spawn(move || {
            let mut cli = DynamicFailoverClient::new(live_addrs, abort);
            let mut cycle = 0u64;
            let mut prev_token = 0u64;
            while !stop.load(Ordering::Acquire) {
                let holder = format!("evac-cycler-{cycle}");
                cycle += 1;

                // 1. Durable LockAcquire (recognizing a grant committed before an ambiguous error).
                let acquire_deadline = Instant::now() + Duration::from_secs(25);
                let token = loop {
                    match cli
                        .call(|c| c.lock_acquire(lock_id, &holder, LockMode::Exclusive, 60_000, 0))
                    {
                        None => return,
                        Some(Ok(grant)) => break grant.fencing_token,
                        Some(Err(DataError::LockContended { current_token, .. })) => {
                            let Some(chk) = cli
                                .call_idempotent(|c| c.lock_check(lock_id, &holder, current_token))
                            else {
                                return;
                            };
                            assert_eq!(chk.fencing_token, current_token);
                            break current_token;
                        }
                        Some(Err(err)) => {
                            assert!(
                                Instant::now() < acquire_deadline,
                                "{holder} LockAcquire kept failing: {err}"
                            );
                            thread::sleep(Duration::from_millis(15));
                        }
                    }
                };

                assert!(
                    token > prev_token,
                    "fencing token must be strictly monotonic: got {token}, prev {prev_token}"
                );
                prev_token = token;
                {
                    let p = phase.load(Ordering::Acquire);
                    let mut g = lock_ledger.lock().unwrap();
                    g.tokens.push((token, p));
                    g.by_phase[p as usize] += 1;
                }

                // 2. Durable LockRenew (idempotent for same holder + token).
                let Some(renewed) =
                    cli.call_idempotent(|c| c.lock_renew(lock_id, &holder, token, 60_000))
                else {
                    return;
                };
                assert_eq!(renewed.fencing_token, token);

                // 3. Durable LockRelease (handling ambiguous prior release cleanly).
                let release_deadline = Instant::now() + Duration::from_secs(25);
                let mut ambiguous = false;
                loop {
                    match cli.call(|c| c.lock_release(lock_id, &holder, token)) {
                        None => return,
                        Some(Ok(_)) => break,
                        Some(Err(DataError::LockNotHeld(_) | DataError::LockTaken { .. }))
                            if ambiguous =>
                        {
                            break;
                        }
                        Some(Err(
                            err @ (DataError::LockNotHeld(_) | DataError::LockTaken { .. }),
                        )) => panic!("{holder} release unexpectedly rejected: {err}"),
                        Some(Err(err)) => {
                            assert!(
                                Instant::now() < release_deadline,
                                "{holder} LockRelease kept failing: {err}"
                            );
                            ambiguous = true;
                            thread::sleep(Duration::from_millis(15));
                        }
                    }
                }
            }
        }));
    }

    // Phase 0 (BEFORE): confirm active durable writes and lock cycles on {1, 2, 3}.
    wait_until(Duration::from_secs(25), "PHASE_BEFORE writes", || {
        dict_ledger.lock().unwrap().by_phase[PHASE_BEFORE as usize] >= 10
            && lock_ledger.lock().unwrap().by_phase[PHASE_BEFORE as usize] >= 5
    });

    // Phase 1 (DURING): rolling live evacuation {1, 2, 3} -> {4, 5, 6} without losing quorum.
    phase.store(PHASE_DURING, Ordering::Release);

    let old_followers: Vec<NodeId> = [1, 2, 3]
        .into_iter()
        .filter(|&id| id != initial_leader)
        .collect();
    let old_f1 = old_followers[0];
    let old_f2 = old_followers[1];

    // Step 1: Add learner 4 -> catch up -> promote 4 -> remove old follower F1.
    let addr4 = cluster.spawn_blank_learner(initial_leader, 4);
    cluster.replicas[&initial_leader]
        .raft_log
        .add_learner(4, addr4)
        .expect("add learner 4");
    let target4 = cluster.replicas[&initial_leader].raft.commit_index();
    cluster.replicas[&initial_leader]
        .raft
        .wait_learner_caught_up(4, target4, Duration::from_secs(30))
        .expect("learner 4 caught up");
    cluster.replicas[&initial_leader]
        .raft_log
        .promote_learner(4)
        .expect("promote 4");
    cluster.replicas[&initial_leader]
        .raft_log
        .remove_voter(old_f1)
        .expect("remove old follower 1");
    cluster.stop_node(old_f1);

    // Step 2: Add learner 5 -> catch up -> promote 5 -> remove old follower F2.
    let addr5 = cluster.spawn_blank_learner(initial_leader, 5);
    cluster.replicas[&initial_leader]
        .raft_log
        .add_learner(5, addr5)
        .expect("add learner 5");
    let target5 = cluster.replicas[&initial_leader].raft.commit_index();
    cluster.replicas[&initial_leader]
        .raft
        .wait_learner_caught_up(5, target5, Duration::from_secs(30))
        .expect("learner 5 caught up");
    cluster.replicas[&initial_leader]
        .raft_log
        .promote_learner(5)
        .expect("promote 5");
    cluster.replicas[&initial_leader]
        .raft_log
        .remove_voter(old_f2)
        .expect("remove old follower 2");
    cluster.stop_node(old_f2);

    // Ensure background writers commit work DURING evacuation before mid-evacuation compaction.
    wait_until(Duration::from_secs(25), "PHASE_DURING writes", || {
        dict_ledger.lock().unwrap().by_phase[PHASE_DURING as usize] >= 10
            && lock_ledger.lock().unwrap().by_phase[PHASE_DURING as usize] >= 5
    });

    // Step 3: Force log compaction on the old leader mid-evacuation so brand-new learner 6 MUST
    // catch up via InstallSnapshot + live tail AppendEntries!
    let compact_target = cluster.replicas[&initial_leader].raft.applied_index();
    assert!(
        compact_target > 0,
        "expected applied entries before compact"
    );
    cluster.replicas[&initial_leader]
        .raft_log
        .inner()
        .compact_up_to(compact_target)
        .expect("mid-evacuation compact_up_to");
    let leader_snap_idx = cluster.replicas[&initial_leader].raft.snapshot_index();
    assert!(
        leader_snap_idx >= compact_target,
        "leader snapshot_index {leader_snap_idx} < compact_target {compact_target}"
    );

    // Step 4: Add blank learner 6 AFTER compaction -> verify InstallSnapshot catch-up -> promote 6.
    let addr6 = cluster.spawn_blank_learner(initial_leader, 6);
    cluster.replicas[&initial_leader]
        .raft_log
        .add_learner(6, addr6)
        .expect("add learner 6");
    let target6 = cluster.replicas[&initial_leader].raft.commit_index();
    cluster.replicas[&initial_leader]
        .raft
        .wait_learner_caught_up(6, target6, Duration::from_secs(30))
        .expect("learner 6 caught up via InstallSnapshot + tail");
    assert!(
        cluster.replicas[&6].raft.snapshot_index() >= leader_snap_idx,
        "node 6 must have installed snapshot >= {leader_snap_idx}, got {}",
        cluster.replicas[&6].raft.snapshot_index()
    );
    cluster.replicas[&initial_leader]
        .raft_log
        .promote_learner(6)
        .expect("promote 6");

    // Step 5: Acquire a dedicated active lock RIGHT BEFORE final leader handover so we can prove
    // it remains held with its exact FencingToken on the new {4, 5, 6} leader.
    let pinned_grant = {
        let mut cli = cluster.replicas[&initial_leader].client();
        cli.lock_acquire(
            held_lock_id,
            "pinned-holder",
            LockMode::Exclusive,
            20_000,
            0,
        )
        .expect("acquire pinned lock right before handover")
    };

    // Step 6: Stop the old leader; {4, 5, 6} (3 of 4 voters = quorum) elects a new leader.
    cluster.stop_node(initial_leader);
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(30), Some(initial_leader))
        .expect("new leader elected in {4, 5, 6}");
    assert!(
        matches!(new_leader, 4..=6),
        "new leader must be in {{4, 5, 6}}, got {new_leader}"
    );

    // Step 7: Remove the old leader from the voter set so final membership is strictly {4, 5, 6}.
    cluster.replicas[&new_leader]
        .raft_log
        .remove_voter(initial_leader)
        .expect("remove old leader from voter set");
    assert_eq!(cluster.sorted_voters(new_leader), vec![4, 5, 6]);
    assert!(
        cluster.replicas[&new_leader]
            .raft
            .membership()
            .expect("final membership")
            .learners
            .is_empty()
    );
    for old_id in [1, 2, 3] {
        assert!(
            cluster.replicas[&old_id].raft.is_stopped(),
            "old node {old_id} should be stopped"
        );
    }

    // Phase 2 (AFTER): confirm continuous writers keep committing cleanly on {4, 5, 6}.
    phase.store(PHASE_AFTER, Ordering::Release);
    wait_until(Duration::from_secs(25), "PHASE_AFTER writes", || {
        dict_ledger.lock().unwrap().by_phase[PHASE_AFTER as usize] >= 10
            && lock_ledger.lock().unwrap().by_phase[PHASE_AFTER as usize] >= 5
    });

    // Cleanly stop and join background writers.
    workers.stop_and_join();

    let dict_log = dict_ledger.lock().unwrap();
    let lock_log = lock_ledger.lock().unwrap();

    // Verify nonzero acked writes and lock cycles in BEFORE, DURING, and AFTER phases.
    for (idx, name) in [(0, "BEFORE"), (1, "DURING"), (2, "AFTER")] {
        assert!(
            dict_log.by_phase[idx] > 0,
            "expected nonzero acked DictPut writes in phase {name}"
        );
        assert!(
            lock_log.by_phase[idx] > 0,
            "expected nonzero acked LockAcquire cycles in phase {name}"
        );
    }

    // Re-confirm leader on {4, 5, 6} for final linearizable verification.
    let final_leader = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("final leader in {4, 5, 6}");
    assert!(matches!(final_leader, 4..=6));
    let mut final_cli = cluster.replicas[&final_leader].client();

    // Assertion 1: ZERO lost acknowledged DictPut writes (linearizable read, stale_ok = false).
    for chunk in dict_log.acked.chunks(64) {
        let keys: Vec<&[u8]> = chunk.iter().map(|(k, _)| k.as_slice()).collect();
        let got = final_cli
            .dict_get(dict_id, &keys, false)
            .expect("linearizable DictGet on final {4, 5, 6} leader");
        assert_eq!(got.len(), chunk.len());
        for ((k, expected_val), item) in chunk.iter().zip(got.iter()) {
            let item = item.as_ref().unwrap_or_else(|| {
                panic!(
                    "acknowledged DictPut key {:?} lost across evacuation!",
                    String::from_utf8_lossy(k)
                )
            });
            assert_eq!(
                &item.value,
                expected_val,
                "value mismatch for key {:?}",
                String::from_utf8_lossy(k)
            );
        }
    }

    // Also confirm seeded Counter & Queue survived intact on {4, 5, 6}.
    assert_eq!(
        final_cli
            .counter_get(ctr_id, false)
            .expect("CounterGet on final leader"),
        42
    );
    let q_items = final_cli
        .queue_get(queue_id, "final-consumer", 10, 0, 10_000, false)
        .expect("QueueGet on final leader");
    assert_eq!(q_items.len(), 2);
    assert_eq!(q_items[0].payload, b"seed-job-0");
    assert_eq!(q_items[1].payload, b"seed-job-1");

    // Assertion 2: Strictly monotonic FencingTokens across the entire evacuation.
    assert!(lock_log.tokens.len() >= 15);
    for w in lock_log.tokens.windows(2) {
        assert!(
            w[1].0 > w[0].0,
            "fencing tokens not strictly monotonic across evacuation: {:?} -> {:?}",
            w[0],
            w[1]
        );
    }

    // Assertion 3: Stale pre-evacuation FencingToken is rejected on the new {4, 5, 6} leader.
    let stale_pre_evac_token = lock_log.tokens[0].0;
    let renew_err = final_cli
        .lock_renew(lock_id, "evac-cycler-0", stale_pre_evac_token, 10_000)
        .unwrap_err();
    assert!(
        is_stale_lock_rejection(&renew_err),
        "stale pre-evacuation LockRenew must be rejected, got {renew_err:?}"
    );
    let release_err = final_cli
        .lock_release(lock_id, "evac-cycler-0", stale_pre_evac_token)
        .unwrap_err();
    assert!(
        is_stale_lock_rejection(&release_err),
        "stale pre-evacuation LockRelease must be rejected, got {release_err:?}"
    );

    // Assertion 4: Active lock held across final leader handover stays held with exact
    // FencingToken on {4, 5, 6}, rejects competitors, renews cleanly, and grants a strictly higher
    // token after expiry.
    let chk = final_cli
        .lock_check(held_lock_id, "pinned-holder", pinned_grant.fencing_token)
        .expect("pinned lock must remain held across handover");
    assert_eq!(chk.fencing_token, pinned_grant.fencing_token);

    let contended = final_cli
        .lock_acquire(held_lock_id, "intruder", LockMode::Exclusive, 10_000, 0)
        .unwrap_err();
    assert!(
        matches!(
            contended,
            DataError::LockContended { current_token, .. }
                if current_token == pinned_grant.fencing_token
        ),
        "competing holder must see LockContended with pinned token, got {contended:?}"
    );

    let renewed_pinned = final_cli
        .lock_renew(
            held_lock_id,
            "pinned-holder",
            pinned_grant.fencing_token,
            25_000,
        )
        .expect("pinned lock must renew cleanly on new {4, 5, 6} leader");
    assert_eq!(renewed_pinned.fencing_token, pinned_grant.fencing_token);

    // Advance clock past renewed expiry (100_000 + 25_000 = 125_000): intruder acquires with a
    // strictly greater token, and pinned-holder's stale token is rejected.
    cluster.clock.set_ms(130_000);
    let post_expiry_grant = final_cli
        .lock_acquire(held_lock_id, "intruder", LockMode::Exclusive, 10_000, 0)
        .expect("intruder acquires after pinned lock expires");
    assert!(
        post_expiry_grant.fencing_token > pinned_grant.fencing_token,
        "post-expiry token {} must exceed pre-handover token {}",
        post_expiry_grant.fencing_token,
        pinned_grant.fencing_token
    );
    let stale_pinned_renew = final_cli
        .lock_renew(
            held_lock_id,
            "pinned-holder",
            pinned_grant.fencing_token,
            10_000,
        )
        .unwrap_err();
    assert!(
        is_stale_lock_rejection(&stale_pinned_renew),
        "expired pinned-holder renew must be rejected, got {stale_pinned_renew:?}"
    );
}

#[test]
fn evacuation_with_snapshot_compaction_preserves_queue_and_lease_state() {
    let mut cluster =
        EvacCluster::start_3node("snap-evac-state", WalDurability::Fdatasync, 200_000);
    let old_leader = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");

    let mut cli = cluster.replicas[&old_leader].client();

    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "snap-evac", "kv"))
        .expect("create Dict");
    let ctr = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "snap-evac",
            "cnt",
        ))
        .expect("create Counter");
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "snap-evac",
            "jobs",
        ))
        .expect("create Queue");
    let lock = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "snap-evac",
            "lease",
        ))
        .expect("create Lock");

    // Populate pre-compaction Dict and Counter state.
    for i in 0..20u32 {
        cli.dict_put(
            dict.object_id,
            &[(
                format!("pre-k-{i}").into_bytes(),
                format!("pre-v-{i}").into_bytes(),
            )],
            true,
        )
        .expect("pre-compaction DictPut");
        cli.counter_add(ctr.object_id, 3, true)
            .expect("pre-compaction CounterAdd");
    }
    cli.dict_delete(dict.object_id, &[b"pre-k-0".as_slice()], true)
        .expect("delete pre-k-0");

    // Populate Queue with 4 items: durably ack q0, leave q1 in-flight (UNACKED!), keep q2 & q3 ready.
    let put_pre = cli
        .queue_put_batch(
            queue.object_id,
            &[
                b"q0-acked".as_slice(),
                b"q1-inflight-unacked".as_slice(),
                b"q2-ready".as_slice(),
                b"q3-ready".as_slice(),
            ],
            true,
        )
        .expect("enqueue q0..q3");
    assert_eq!((put_pre.first_seq, put_pre.last_seq), (0, 3));

    let del0 = cli
        .queue_get(queue.object_id, "consumer-0", 1, 0, 30_000, false)
        .expect("get q0");
    assert_eq!(del0.len(), 1);
    assert_eq!(
        (del0[0].seq, del0[0].payload.as_slice()),
        (0, b"q0-acked".as_slice())
    );
    assert_eq!(
        cli.queue_ack(queue.object_id, &[del0[0].delivery_id], true)
            .expect("durable ack q0"),
        1
    );

    // Deliver q1 and intentionally DO NOT ack it before compaction!
    let del1 = cli
        .queue_get(queue.object_id, "consumer-1", 1, 0, 30_000, false)
        .expect("get q1 (unacked)");
    assert_eq!(del1.len(), 1);
    assert_eq!(
        (del1[0].seq, del1[0].payload.as_slice()),
        (1, b"q1-inflight-unacked".as_slice())
    );

    // Acquire and release token 1, then acquire an ACTIVE lease (token 2) held across compaction!
    let t1 = cli
        .lock_acquire(lock.object_id, "old-holder", LockMode::Exclusive, 20_000, 0)
        .expect("acquire token 1");
    cli.lock_release(lock.object_id, "old-holder", t1.fencing_token)
        .expect("release token 1");
    let active_grant = cli
        .lock_acquire(
            lock.object_id,
            "active-holder",
            LockMode::Exclusive,
            25_000,
            0,
        )
        .expect("acquire active lease before compaction");
    assert!(active_grant.fencing_token > t1.fencing_token);

    // Compact Raft log on the leader while the active lease and unacked queue delivery exist!
    let compact_target = cluster.replicas[&old_leader].raft.applied_index();
    assert!(
        compact_target >= 40,
        "expected >= 40 applied entries before compaction, got {compact_target}"
    );
    cluster.replicas[&old_leader]
        .raft_log
        .inner()
        .compact_up_to(compact_target)
        .expect("compact Raft log on leader");
    let leader_snap_idx = cluster.replicas[&old_leader].raft.snapshot_index();
    assert!(leader_snap_idx >= compact_target);

    // Append post-compaction tail entries so learners exercise InstallSnapshot + tail replay.
    cli.dict_put(
        dict.object_id,
        &[(b"tail-k".as_slice(), b"tail-v".as_slice())],
        true,
    )
    .expect("tail DictPut");
    cli.counter_add(ctr.object_id, 40, true)
        .expect("tail CounterAdd");
    let put_tail = cli
        .queue_put_batch(queue.object_id, &[b"q4-tail".as_slice()], true)
        .expect("tail QueuePut");
    assert_eq!(put_tail.first_seq, 4);

    let tail_commit = cluster.replicas[&old_leader].raft.commit_index();
    assert!(tail_commit > leader_snap_idx);
    drop(cli);

    // Evacuate to brand-new blank learners {4, 5, 6} via InstallSnapshot!
    for new_id in [4u64, 5, 6] {
        let addr = cluster.spawn_blank_learner(old_leader, new_id);
        cluster.replicas[&old_leader]
            .raft_log
            .add_learner(new_id, addr)
            .expect("add blank learner");
        cluster.replicas[&old_leader]
            .raft
            .wait_learner_caught_up(new_id, tail_commit, Duration::from_secs(30))
            .expect("blank learner caught up via InstallSnapshot + tail");
        assert!(
            cluster.replicas[&new_id].raft.snapshot_index() >= leader_snap_idx,
            "node {new_id} must have installed snapshot >= {leader_snap_idx}, got {}",
            cluster.replicas[&new_id].raft.snapshot_index()
        );
        cluster.replicas[&old_leader]
            .raft_log
            .promote_learner(new_id)
            .expect("promote learner");
    }

    // Remove and stop old followers, then stop old leader and remove it on the new {4, 5, 6} leader.
    for old_f in [1u64, 2, 3].into_iter().filter(|&id| id != old_leader) {
        cluster.replicas[&old_leader]
            .raft_log
            .remove_voter(old_f)
            .expect("remove old follower");
        cluster.stop_node(old_f);
    }
    cluster.stop_node(old_leader);

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(30), Some(old_leader))
        .expect("new leader elected in {4, 5, 6}");
    assert!(matches!(new_leader, 4..=6));

    cluster.replicas[&new_leader]
        .raft_log
        .remove_voter(old_leader)
        .expect("remove old leader");
    assert_eq!(cluster.sorted_voters(new_leader), vec![4, 5, 6]);

    // Completely delete the state directories of all old nodes {1, 2, 3}!
    for old_id in [1u64, 2, 3] {
        let dir = cluster.replicas[&old_id].state_dir.clone();
        if dir.exists() {
            fs::remove_dir_all(&dir).expect("delete old node state directory");
        }
        assert!(!dir.exists());
    }

    let mut new_cli = cluster.replicas[&new_leader].client();

    // 1. Verify committed Dict (including deleted tombstone and tail write) and Counter state.
    let dict_check = new_cli
        .dict_get(
            dict.object_id,
            &[
                b"pre-k-0".as_slice(),
                b"pre-k-1".as_slice(),
                b"pre-k-19".as_slice(),
                b"tail-k".as_slice(),
            ],
            false,
        )
        .expect("DictGet on evacuated {4, 5, 6} leader");
    assert!(dict_check[0].is_none(), "pre-k-0 must remain deleted");
    assert_eq!(dict_check[1].as_ref().unwrap().value, b"pre-v-1");
    assert_eq!(dict_check[2].as_ref().unwrap().value, b"pre-v-19");
    assert_eq!(dict_check[3].as_ref().unwrap().value, b"tail-v");

    // 20 * 3 (pre) + 40 (tail) = 100
    assert_eq!(
        new_cli
            .counter_get(ctr.object_id, false)
            .expect("CounterGet on evacuated leader"),
        100
    );

    // 2. Verify Queue preserved sequence numbers, kept q0 acked, folded unacked q1 back in order,
    //    and advances sequence numbers monotonically for new enqueues on {4, 5, 6}.
    let q_after = new_cli
        .queue_get(queue.object_id, "post-evac-consumer", 10, 0, 10_000, false)
        .expect("QueueGet on evacuated leader");
    assert_eq!(q_after.len(), 4, "expected q1, q2, q3, q4");
    assert_eq!(
        (q_after[0].seq, q_after[0].payload.as_slice()),
        (1, b"q1-inflight-unacked".as_slice())
    );
    assert_eq!(
        (q_after[1].seq, q_after[1].payload.as_slice()),
        (2, b"q2-ready".as_slice())
    );
    assert_eq!(
        (q_after[2].seq, q_after[2].payload.as_slice()),
        (3, b"q3-ready".as_slice())
    );
    assert_eq!(
        (q_after[3].seq, q_after[3].payload.as_slice()),
        (4, b"q4-tail".as_slice())
    );

    let put_post = new_cli
        .queue_put_batch(queue.object_id, &[b"q5-post-evac".as_slice()], true)
        .expect("post-evacuation QueuePut");
    assert_eq!(
        (put_post.first_seq, put_post.last_seq),
        (5, 5),
        "queue sequence number must continue monotonically at 5 after snapshot evacuation"
    );

    // 3. Verify active lease state and monotonic FencingTokens survived snapshot evacuation.
    let chk = new_cli
        .lock_check(lock.object_id, "active-holder", active_grant.fencing_token)
        .expect("active lease must survive InstallSnapshot evacuation");
    assert_eq!(chk.fencing_token, active_grant.fencing_token);

    let contended = new_cli
        .lock_acquire(
            lock.object_id,
            "competing-holder",
            LockMode::Exclusive,
            10_000,
            0,
        )
        .unwrap_err();
    assert!(
        matches!(
            contended,
            DataError::LockContended { current_token, .. }
                if current_token == active_grant.fencing_token
        ),
        "competing holder must be blocked by active lease, got {contended:?}"
    );

    let stale_err = new_cli
        .lock_renew(lock.object_id, "old-holder", t1.fencing_token, 10_000)
        .unwrap_err();
    assert!(
        is_stale_lock_rejection(&stale_err),
        "pre-compaction stale token must be rejected, got {stale_err:?}"
    );

    // Renew active lease cleanly on {4, 5, 6}, then advance clock past expiry and verify strict
    // monotonicity of the next FencingToken.
    let renewed = new_cli
        .lock_renew(
            lock.object_id,
            "active-holder",
            active_grant.fencing_token,
            30_000,
        )
        .expect("active lease renews cleanly on {4, 5, 6}");
    assert_eq!(renewed.fencing_token, active_grant.fencing_token);

    cluster.clock.set_ms(240_000);
    let next_grant = new_cli
        .lock_acquire(
            lock.object_id,
            "competing-holder",
            LockMode::Exclusive,
            10_000,
            0,
        )
        .expect("competing holder acquires after active lease expires");
    assert!(
        next_grant.fencing_token > active_grant.fencing_token,
        "post-evacuation fencing token {} must exceed active token {}",
        next_grant.fencing_token,
        active_grant.fencing_token
    );
    let taken_err = new_cli
        .lock_check(lock.object_id, "active-holder", active_grant.fencing_token)
        .unwrap_err();
    assert!(
        matches!(
            taken_err,
            DataError::LockTaken {
                current_token,
                ref current_holder,
                ..
            } if current_token == next_grant.fencing_token && current_holder == "competing-holder"
        ),
        "old active-holder must see LockTaken with new token, got {taken_err:?}"
    );
}
