#![forbid(unsafe_code)]

//! Real 3-node Multi-Raft TCP loopback integration tests for `rvisor-infra-data` bound onto
//! `rvisor-infra-log::raft` (`RaftDataLog` + `DataRaftStateMachine`).
//!
//! Uses ephemeral TCP ports (`127.0.0.1:0`), unique per-test temporary directories cleaned up on
//! drop, and RAII cluster teardown so tests are 100% isolated on shared hosts.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinReader, BinWriter, CreateOrOpenReq, DATA_FRAME_MAGIC, DATA_PROTO_VERSION, DataClient,
    DataError, DataLog, DataRaftStateMachine, DataServer, DataServerHandle, DataService,
    DataServiceConfig, FLAG_STALE_OK, ListenEndpoint, LockMode, ManualClock, ObjectKind, Opcode,
    QueueStatsResp, RaftDataLog, RawFrameHeader,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, CommitReceipt, CommittedEntry, NodeId, RaftConfig, RaftError,
    RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_protocol::LeaderTerm;

/// Followers hold their acks until their WAL write is durable, so an `fdatasync` stall longer than
/// the 480 ms default makes a healthy leader step down. Killed-leader failover does not depend on it.
const SLOW_DISK_CHECK_QUORUM_MS: u64 = 5_000;

/// The in-process tests talk to one leader throughout, so a follower must not start an election
/// when a loaded host delays a 25 ms heartbeat by a few hundred milliseconds.
const ELECTION_TIMEOUT_MIN_MS: u64 = 1_000;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-raft-{label}-{}-{n}",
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

struct RaftDataReplica {
    node_id: NodeId,
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    service: Arc<DataService>,
    server: Option<DataServerHandle>,
    client_addr: String,
    raft_addr: SocketAddr,
}

impl RaftDataReplica {
    fn client(&self) -> DataClient {
        DataClient::connect_str(&self.client_addr).expect("connect DataClient to replica")
    }
}

struct RaftDataCluster {
    replicas: HashMap<NodeId, RaftDataReplica>,
    clock: Arc<ManualClock>,
    durability: WalDurability,
    temp_dir: TempDirGuard,
    compact_bytes: u64,
    compact_entries: u64,
    compact_trailing_entries: u64,
    max_snapshot_bytes: u64,
    configure: Box<dyn Fn(&mut RaftConfig)>,
}

impl RaftDataCluster {
    fn start_3node(label: &str, durability: WalDurability, start_ms: u64) -> Self {
        Self::start_3node_configured(label, durability, start_ms, |_| {})
    }

    fn start_3node_configured(
        label: &str,
        durability: WalDurability,
        start_ms: u64,
        configure: impl Fn(&mut RaftConfig) + 'static,
    ) -> Self {
        let def = DataServiceConfig::default();
        Self::start_3node_full(
            label,
            durability,
            start_ms,
            def.raft_compact_bytes,
            def.raft_compact_entries,
            def.raft_compact_trailing_entries,
            def.raft_max_snapshot_bytes,
            configure,
        )
    }

    fn start_3node_with_compact(
        label: &str,
        durability: WalDurability,
        start_ms: u64,
        compact_bytes: u64,
        compact_entries: u64,
        compact_trailing_entries: u64,
    ) -> Self {
        Self::start_3node_with_compact_and_max_snapshot(
            label,
            durability,
            start_ms,
            compact_bytes,
            compact_entries,
            compact_trailing_entries,
            DataServiceConfig::default().raft_max_snapshot_bytes,
        )
    }

    fn start_3node_with_compact_and_max_snapshot(
        label: &str,
        durability: WalDurability,
        start_ms: u64,
        compact_bytes: u64,
        compact_entries: u64,
        compact_trailing_entries: u64,
        max_snapshot_bytes: u64,
    ) -> Self {
        Self::start_3node_full(
            label,
            durability,
            start_ms,
            compact_bytes,
            compact_entries,
            compact_trailing_entries,
            max_snapshot_bytes,
            |_| {},
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_3node_full(
        label: &str,
        durability: WalDurability,
        start_ms: u64,
        compact_bytes: u64,
        compact_entries: u64,
        compact_trailing_entries: u64,
        max_snapshot_bytes: u64,
        configure: impl Fn(&mut RaftConfig) + 'static,
    ) -> Self {
        Self::start_3node_with_mode(
            label,
            durability,
            start_ms,
            compact_bytes,
            compact_entries,
            compact_trailing_entries,
            max_snapshot_bytes,
            true,
            true,
            configure,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_3node_with_mode(
        label: &str,
        durability: WalDurability,
        start_ms: u64,
        compact_bytes: u64,
        compact_entries: u64,
        compact_trailing_entries: u64,
        max_snapshot_bytes: u64,
        reaper_enabled: bool,
        with_snapshot_provider: bool,
        configure: impl Fn(&mut RaftConfig) + 'static,
    ) -> Self {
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
        let cluster_cfg = ClusterConfig::voters_only(raft_addrs.clone());

        let mut nodes = Vec::with_capacity(3);
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = if durability == WalDurability::InMemory {
                None
            } else {
                Some(temp_dir.path().join(format!("node-{id}")))
            };
            let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), durability, state_dir);
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = ELECTION_TIMEOUT_MIN_MS;
            rcfg.election_timeout_max_ms = 2 * ELECTION_TIMEOUT_MIN_MS;
            rcfg.check_quorum_timeout_ms = SLOW_DISK_CHECK_QUORUM_MS;
            configure(&mut rcfg);
            let proposal_timeout = rcfg.default_timeout;
            let node = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-east", 1), Some(b))
                    .expect("spawn RaftNode"),
            );
            nodes.push((id, node, proposal_timeout));
        }

        // Build RaftDataLog + DataServer on ephemeral ports, then populate peer_addrs map.
        let mut replicas = HashMap::new();
        let mut peer_addrs: HashMap<NodeId, String> = HashMap::new();
        for (id, raft, proposal_timeout) in nodes {
            let raft_addr = raft.local_addr();
            let raft_log = Arc::new(
                if with_snapshot_provider {
                    RaftDataLog::from_node(Arc::clone(&raft))
                } else {
                    RaftDataLog::new(Arc::clone(&raft))
                }
                .with_proposal_timeout(proposal_timeout),
            );
            let svc_cfg = DataServiceConfig {
                region_name: "us-east".into(),
                region_id: 1,
                raft_compact_bytes: compact_bytes,
                raft_compact_entries: compact_entries,
                raft_compact_trailing_entries: compact_trailing_entries,
                raft_max_snapshot_bytes: max_snapshot_bytes,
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
            let server =
                DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
                    .expect("bind DataServer")
                    .with_reaper(reaper_enabled)
                    .spawn();
            let client_addr = server.bound_addr().to_string();
            peer_addrs.insert(id, client_addr.clone());
            replicas.insert(
                id,
                RaftDataReplica {
                    node_id: id,
                    raft,
                    raft_log,
                    service: svc,
                    server: Some(server),
                    client_addr,
                    raft_addr,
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
            compact_bytes,
            compact_entries,
            compact_trailing_entries,
            max_snapshot_bytes,
            configure: Box::new(configure),
        };
        cluster
            .wait_for_leader(Duration::from_secs(45), None)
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
            if let Some(lid) = best {
                // Ensure read_index barrier settles so the leader is ready for traffic.
                if self.replicas[&lid].raft.read_index().is_ok() {
                    return Some(lid);
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }

    fn wait_all_applied(&self, target_index: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let all_ok = self
                .replicas
                .values()
                .filter(|r| !r.raft.is_stopped())
                .all(|r| r.raft.applied_index() >= target_index);
            if all_ok {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let states: Vec<(NodeId, u64, bool)> = self
            .replicas
            .values()
            .map(|r| (r.node_id, r.raft.applied_index(), r.raft.is_stopped()))
            .collect();
        panic!(
            "timed out waiting for all active nodes to reach applied_index >= {target_index}; states={states:?}"
        );
    }

    fn kill_node(&mut self, id: NodeId) {
        if let Some(rep) = self.replicas.get_mut(&id) {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.kill();
        }
    }

    fn restart_node(&mut self, id: NodeId) {
        self.kill_node(id);
        let raft_addr = self.replicas[&id].raft_addr;
        let mut voter_addrs: Vec<(NodeId, SocketAddr)> = self
            .replicas
            .values()
            .map(|r| (r.node_id, r.raft_addr))
            .collect();
        voter_addrs.sort_unstable_by_key(|&(nid, _)| nid);
        let cluster_cfg = ClusterConfig::voters_only(voter_addrs);
        let state_dir = if self.durability == WalDurability::InMemory {
            None
        } else {
            Some(self.temp_dir.path().join(format!("node-{id}")))
        };

        // Re-bind the node's original Raft address (brief retry while kernel releases socket).
        let bound = {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match BoundRaftNode::<DataRaftStateMachine>::bind(raft_addr) {
                    Ok(b) => break b,
                    Err(_) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(e) => panic!("rebind node {id} at {raft_addr}: {e}"),
                }
            }
        };

        let mut rcfg = RaftConfig::new(id, cluster_cfg, self.durability, state_dir);
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = ELECTION_TIMEOUT_MIN_MS;
        rcfg.election_timeout_max_ms = 2 * ELECTION_TIMEOUT_MIN_MS;
        rcfg.check_quorum_timeout_ms = SLOW_DISK_CHECK_QUORUM_MS;
        (self.configure)(&mut rcfg);
        let proposal_timeout = rcfg.default_timeout;
        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-east", 1), Some(bound))
                .expect("respawn RaftNode"),
        );
        let raft_log = Arc::new(
            RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(proposal_timeout),
        );
        let svc_cfg = DataServiceConfig {
            region_name: "us-east".into(),
            region_id: 1,
            raft_compact_bytes: self.compact_bytes,
            raft_compact_entries: self.compact_entries,
            raft_compact_trailing_entries: self.compact_trailing_entries,
            raft_max_snapshot_bytes: self.max_snapshot_bytes,
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::with_raft_log(
                svc_cfg,
                Arc::clone(&raft_log),
                Arc::new(MemoryStore::new()),
                Arc::clone(&self.clock) as Arc<dyn rvisor_infra_data::Clock>,
            )
            .expect("reopen DataService with RaftDataLog"),
        );
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("bind restarted DataServer")
            .spawn();
        let client_addr = server.bound_addr().to_string();

        for r in self.replicas.values() {
            r.raft_log.set_peer_addr(id, client_addr.clone());
            raft_log.set_peer_addr(r.node_id, r.client_addr.clone());
        }
        raft_log.set_peer_addr(id, client_addr.clone());

        self.replicas.insert(
            id,
            RaftDataReplica {
                node_id: id,
                raft,
                raft_log,
                service: svc,
                server: Some(server),
                client_addr,
                raft_addr,
            },
        );
    }

    fn spawn_blank_learner(&mut self, new_id: NodeId) -> SocketAddr {
        let bound = BoundRaftNode::bind_ephemeral().expect("bind learner raft port");
        let learner_raft_addr = bound.addr;

        // Seed initial_config with all current active voters + this learner so the blank node
        // knows peer addresses immediately when receiving AppendEntries / InstallSnapshot.
        let mut voter_addrs: Vec<(NodeId, SocketAddr)> = self
            .replicas
            .values()
            .filter(|r| !r.raft.is_stopped())
            .map(|r| (r.node_id, r.raft_addr))
            .collect();
        voter_addrs.sort_unstable_by_key(|&(id, _)| id);
        let mut init_cfg = ClusterConfig::voters_only(voter_addrs);
        init_cfg.learners.push(new_id);
        init_cfg.addrs.push((new_id, learner_raft_addr));

        let state_dir = if self.durability == WalDurability::InMemory {
            None
        } else {
            Some(self.temp_dir.path().join(format!("node-{new_id}")))
        };
        let mut rcfg = RaftConfig::new(new_id, init_cfg, self.durability, state_dir);
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = ELECTION_TIMEOUT_MIN_MS;
        rcfg.election_timeout_max_ms = 2 * ELECTION_TIMEOUT_MIN_MS;
        rcfg.check_quorum_timeout_ms = SLOW_DISK_CHECK_QUORUM_MS;
        let proposal_timeout = rcfg.default_timeout;
        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-east", 1), Some(bound))
                .expect("spawn learner RaftNode"),
        );
        let raft_log = Arc::new(
            RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(proposal_timeout),
        );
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
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("bind learner DataServer")
            .spawn();
        let client_addr = server.bound_addr().to_string();

        // Cross-register peer addresses on all nodes.
        for r in self.replicas.values() {
            r.raft_log.set_peer_addr(new_id, client_addr.clone());
            raft_log.set_peer_addr(r.node_id, r.client_addr.clone());
        }
        raft_log.set_peer_addr(new_id, client_addr.clone());

        self.replicas.insert(
            new_id,
            RaftDataReplica {
                node_id: new_id,
                raft,
                raft_log,
                service: svc,
                server: Some(server),
                client_addr,
                raft_addr: learner_raft_addr,
            },
        );
        learner_raft_addr
    }
}

impl Drop for RaftDataCluster {
    fn drop(&mut self) {
        for rep in self.replicas.values_mut() {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.shutdown();
        }
    }
}

#[test]
fn raft_3node_election_all_primitives_and_not_leader_redirect() {
    let cluster = RaftDataCluster::start_3node("all-prims", WalDurability::Fdatasync, 10_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("leader elected");
    let follower_id = [1, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .expect("follower id");

    let leader_addr = cluster.replicas[&leader_id].client_addr.clone();
    let mut leader_cli = cluster.replicas[&leader_id].client();
    let mut follower_cli = cluster.replicas[&follower_id].client();

    // Non-leader MUST reject writes with DataError::NotLeader carrying the leader address hint!
    // The leader's quorum may not include this follower yet, so it can take a heartbeat to learn
    // who leads.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let err = follower_cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "rejected"))
            .unwrap_err();
        match err {
            DataError::NotLeader {
                leader_addr: hint, ..
            } => {
                if hint == leader_addr {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "follower NotLeader hint {hint:?} should resolve to leader DataServer addr {leader_addr:?}"
                );
                thread::sleep(Duration::from_millis(10));
            }
            other => panic!("expected DataError::NotLeader from follower, got {other:?}"),
        }
    }

    // 1. Lock (Exclusive + monotonic FencingToken)
    let lock_obj = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "ns", "raft-lock"))
        .expect("create Lock");
    let g1 = leader_cli
        .lock_acquire(
            lock_obj.object_id,
            "worker-1",
            LockMode::Exclusive,
            10_000,
            0,
        )
        .expect("acquire Lock 1");
    assert_eq!(g1.fencing_token, 1);
    let chk = leader_cli
        .lock_check(lock_obj.object_id, "worker-1", g1.fencing_token)
        .expect("check Lock 1");
    assert_eq!(chk.fencing_token, 1);
    assert_eq!(
        leader_cli
            .lock_release(lock_obj.object_id, "worker-1", g1.fencing_token)
            .expect("release Lock 1"),
        0
    );
    let g2 = leader_cli
        .lock_acquire(
            lock_obj.object_id,
            "worker-2",
            LockMode::Exclusive,
            10_000,
            0,
        )
        .expect("acquire Lock 2");
    assert!(g2.fencing_token > g1.fencing_token);

    // 2. RLock (reentrant depth + monotonic token)
    let rlock_obj = leader_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RLock,
            "ns",
            "raft-rlock",
        ))
        .expect("create RLock");
    let rg1 = leader_cli
        .lock_acquire(
            rlock_obj.object_id,
            "owner-a",
            LockMode::Reentrant,
            10_000,
            0,
        )
        .expect("acquire RLock depth 1");
    assert_eq!(rg1.reentrant_depth, 1);
    let rg2 = leader_cli
        .lock_acquire(
            rlock_obj.object_id,
            "owner-a",
            LockMode::Reentrant,
            10_000,
            0,
        )
        .expect("acquire RLock depth 2");
    assert_eq!(rg2.fencing_token, rg1.fencing_token);
    assert_eq!(rg2.reentrant_depth, 2);
    assert_eq!(
        leader_cli
            .lock_release(rlock_obj.object_id, "owner-a", rg2.fencing_token)
            .expect("release RLock depth 2->1"),
        1
    );

    // 3. Future (write-once + fanout subscribers + durable ack)
    let fut_obj = leader_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Future,
            "ns",
            "raft-future",
        ))
        .expect("create Future");
    let sub1_pending = leader_cli
        .future_subscribe(fut_obj.object_id, fut_obj.read_token, "sub-1", 0)
        .expect("register sub-1");
    assert!(!sub1_pending.delivered);
    leader_cli
        .future_resolve(
            fut_obj.object_id,
            fut_obj.write_token,
            false,
            0,
            b"result-42",
        )
        .expect("resolve Future");
    let dup_err = leader_cli
        .future_resolve(fut_obj.object_id, fut_obj.write_token, false, 0, b"second")
        .unwrap_err();
    assert!(matches!(dup_err, DataError::FutureAlreadyResolved(_)));
    let s1 = leader_cli
        .future_subscribe(fut_obj.object_id, fut_obj.read_token, "sub-1", 0)
        .expect("deliver sub-1");
    assert!(s1.delivered && s1.payload == b"result-42");
    assert!(
        leader_cli
            .future_ack_notification(fut_obj.object_id, s1.delivery_id)
            .expect("ack sub-1")
    );
    let s2 = leader_cli
        .future_subscribe(fut_obj.object_id, fut_obj.read_token, "sub-2", 0)
        .expect("deliver sub-2");
    assert!(s2.delivered && s2.payload == b"result-42");

    // 4. Dict (durable put including >64 KiB spilled blob payload, delete, CAS)
    let dict_obj = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "raft-dict"))
        .expect("create Dict");
    let large_val = vec![0xABu8; 80 * 1024];
    leader_cli
        .dict_put(
            dict_obj.object_id,
            &[
                (b"k1".as_slice(), b"v1".as_slice()),
                (b"big".as_slice(), large_val.as_slice()),
            ],
            true,
        )
        .expect("durable DictPut");
    let cas_resp = leader_cli
        .dict_cas(
            dict_obj.object_id,
            b"k1",
            Some(b"v1"),
            Some(b"v1-cas"),
            true,
        )
        .expect("durable DictCas");
    assert!(cas_resp.swapped);

    // 5. Counter (durable add + set + cas)
    let ctr_obj = leader_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "ns",
            "raft-counter",
        ))
        .expect("create Counter");
    assert_eq!(
        leader_cli.counter_add(ctr_obj.object_id, 15, true).unwrap(),
        15
    );
    assert_eq!(
        leader_cli.counter_add(ctr_obj.object_id, -3, true).unwrap(),
        12
    );

    // 6. Ring (durable append + fetch)
    let ring_obj = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "ns", "raft-ring"))
        .expect("create Ring");
    let ra = leader_cli
        .ring_append_batch(
            ring_obj.object_id,
            &[b"r0".as_slice(), b"r1".as_slice()],
            true,
        )
        .expect("durable RingAppend");
    assert_eq!((ra.first_seq, ra.last_seq, ra.tail_seq), (0, 1, 2));

    // 7. Queue (durable put + get + durable ack)
    let q_obj = leader_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "ns",
            "raft-queue",
        ))
        .expect("create Queue");
    leader_cli
        .queue_put_batch(
            q_obj.object_id,
            &[b"job-a".as_slice(), b"job-b".as_slice()],
            true,
        )
        .expect("durable QueuePut");
    let del = leader_cli
        .queue_get(q_obj.object_id, "c1", 1, 0, 10_000, false)
        .expect("QueueGet");
    assert_eq!(del.len(), 1);
    assert_eq!(del[0].payload, b"job-a");
    assert_eq!(
        leader_cli
            .queue_ack(q_obj.object_id, &[del[0].delivery_id], true)
            .expect("durable QueueAck"),
        1
    );

    // Wait for all 3 Raft voters to apply up to the leader's commit index.
    let commit_idx = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(commit_idx, Duration::from_secs(30));

    // Verify stale_ok reads on follower reflect all replicated durable state!
    let f_dict = follower_cli
        .dict_get(
            dict_obj.object_id,
            &[b"k1".as_slice(), b"big".as_slice()],
            true,
        )
        .expect("follower stale_ok DictGet");
    assert_eq!(f_dict[0].as_ref().unwrap().value, b"v1-cas");
    assert_eq!(f_dict[1].as_ref().unwrap().value, large_val);

    let f_ctr = follower_cli
        .counter_get(ctr_obj.object_id, true)
        .expect("follower stale_ok CounterGet");
    assert_eq!(f_ctr, 12);

    // Non-stale reads on follower MUST return NotLeader!
    let non_stale_err = follower_cli
        .counter_get(ctr_obj.object_id, false)
        .unwrap_err();
    assert!(matches!(non_stale_err, DataError::NotLeader { .. }));
}

#[test]
fn raft_3node_leader_kill_failover_and_fencing_monotonicity() {
    let mut cluster =
        RaftDataCluster::start_3node("failover-fence", WalDurability::Fdatasync, 50_000);
    let old_leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let old_term = cluster.replicas[&old_leader_id].raft.leader_term();

    let mut cli = cluster.replicas[&old_leader_id].client();

    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "app", "kv"))
        .unwrap();
    let ctr = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "hits"))
        .unwrap();
    let fut = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "app", "job"))
        .unwrap();
    let lock = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "app", "mutex"))
        .unwrap();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "app", "tasks"))
        .unwrap();

    for i in 0..20u32 {
        cli.dict_put(
            dict.object_id,
            &[(format!("k{i}").into_bytes(), format!("v{i}").into_bytes())],
            true,
        )
        .unwrap();
        cli.counter_add(ctr.object_id, 5, true).unwrap();
    }

    cli.future_resolve(
        fut.object_id,
        fut.write_token,
        false,
        0,
        b"done-before-crash",
    )
    .unwrap();
    let sub_acked = cli
        .future_subscribe(fut.object_id, fut.read_token, "sub-acked", 0)
        .unwrap();
    assert!(
        cli.future_ack_notification(fut.object_id, sub_acked.delivery_id)
            .unwrap()
    );

    cli.queue_put_batch(queue.object_id, &[b"t1".as_slice(), b"t2".as_slice()], true)
        .unwrap();

    // Acquire lock as holder-1 with 5s TTL at t=50_000 -> expires at 55_000.
    let grant1 = cli
        .lock_acquire(lock.object_id, "holder-1", LockMode::Exclusive, 5_000, 0)
        .unwrap();
    let pre_failover_token = grant1.fencing_token;
    assert_eq!(pre_failover_token, 1);

    // Hard-kill the leader!
    drop(cli);
    cluster.kill_node(old_leader_id);

    // Wait for automatic Raft election of a new leader among remaining 2 voters.
    let new_leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), Some(old_leader_id))
        .expect("new leader elected after kill");
    assert_ne!(new_leader_id, old_leader_id);
    let new_term = cluster.replicas[&new_leader_id].raft.leader_term();
    assert!(
        new_term > old_term,
        "new leader term {} must exceed old term {}",
        new_term.0,
        old_term.0
    );

    // Explicit linearizable read_index() barrier on new leader succeeds.
    let barrier_idx = cluster.replicas[&new_leader_id]
        .raft_log
        .read_index()
        .expect("read_index barrier on new leader");
    assert!(barrier_idx > 0);

    // Connect directly to the new leader's existing DataServer (automatic failover catch-up!).
    let mut new_cli = cluster.replicas[&new_leader_id].client();

    // Verify ZERO lost durable writes across Dict, Counter, Future, Queue.
    for i in 0..20u32 {
        let got = new_cli
            .dict_get(dict.object_id, &[format!("k{i}")], false)
            .expect("DictGet on new leader");
        assert_eq!(got[0].as_ref().unwrap().value, format!("v{i}").into_bytes());
    }
    assert_eq!(
        new_cli
            .counter_get(ctr.object_id, false)
            .expect("CounterGet on new leader"),
        100
    );

    let fut_res = new_cli
        .future_await(fut.object_id, fut.read_token, 0)
        .expect("FutureAwait on new leader");
    assert!(fut_res.resolved && !fut_res.is_error && fut_res.payload == b"done-before-crash");
    // Already-acked subscriber stays acked; fresh subscriber receives payload!
    let recheck_acked = new_cli
        .future_subscribe(fut.object_id, fut.read_token, "sub-acked", 0)
        .unwrap();
    assert!(!recheck_acked.delivered);
    let sub_new = new_cli
        .future_subscribe(fut.object_id, fut.read_token, "sub-new", 0)
        .unwrap();
    assert!(sub_new.delivered && sub_new.payload == b"done-before-crash");

    let q_items = new_cli
        .queue_get(queue.object_id, "c-after", 2, 0, 5_000, false)
        .unwrap();
    assert_eq!(q_items.len(), 2);
    assert_eq!(q_items[0].payload, b"t1");
    assert_eq!(q_items[1].payload, b"t2");

    // Verify Lock state & NO SPLIT-BRAIN on new leader:
    // 1. Pre-failover holder-1 is STILL valid while TTL is active.
    let chk1 = new_cli
        .lock_check(lock.object_id, "holder-1", pre_failover_token)
        .expect("holder-1 token still valid right after failover");
    assert_eq!(chk1.fencing_token, pre_failover_token);

    // 2. holder-2 attempting to acquire MUST see LockContended (no split-brain!).
    let contended = new_cli
        .lock_acquire(lock.object_id, "holder-2", LockMode::Exclusive, 5_000, 0)
        .unwrap_err();
    assert!(matches!(
        contended,
        DataError::LockContended { current_token, .. } if current_token == pre_failover_token
    ));

    // 3. Advance clock past holder-1's 5s lease expiry (50_000 -> 56_000): holder-2 acquires
    //    with a STRICTLY GREATER fencing token, and holder-1 sees LockTaken!
    cluster.clock.set_ms(56_000);
    let grant2 = new_cli
        .lock_acquire(lock.object_id, "holder-2", LockMode::Exclusive, 5_000, 0)
        .expect("holder-2 acquires after holder-1 expiry");
    assert!(
        grant2.fencing_token > pre_failover_token,
        "post-failover fencing token {} must be strictly > pre-failover {}",
        grant2.fencing_token,
        pre_failover_token
    );
    let taken = new_cli
        .lock_check(lock.object_id, "holder-1", pre_failover_token)
        .unwrap_err();
    assert!(matches!(
        taken,
        DataError::LockTaken {
            current_token,
            ref current_holder,
            ..
        } if current_token == grant2.fencing_token && current_holder == "holder-2"
    ));

    // Also verify a freshly constructed DataService::from_raft_node on the new leader recovers
    // the exact same state (including post-failover lock grant).
    let fresh_svc = DataService::from_raft_node(
        DataServiceConfig {
            region_name: "us-east".into(),
            region_id: 1,
            ..DataServiceConfig::default()
        },
        Arc::clone(&cluster.replicas[&new_leader_id].raft),
        HashMap::new(),
        Arc::new(MemoryStore::new()),
        Arc::clone(&cluster.clock) as Arc<dyn rvisor_infra_data::Clock>,
    )
    .expect("fresh DataService::from_raft_node on new leader");
    let fresh_srv = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::new(fresh_svc),
    )
    .unwrap()
    .spawn();
    let mut fresh_cli = DataClient::connect(fresh_srv.bound_addr()).unwrap();
    assert_eq!(fresh_cli.counter_get(ctr.object_id, false).unwrap(), 100);
    let chk2 = fresh_cli
        .lock_check(lock.object_id, "holder-2", grant2.fencing_token)
        .unwrap();
    assert_eq!(chk2.fencing_token, grant2.fencing_token);
    fresh_srv.shutdown();
}

fn stale_oldest_queued_age_ms(c: &mut DataClient, object_id: u64) -> Option<u64> {
    let hdr = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: FLAG_STALE_OK,
        opcode: Opcode::QueueStats as u16,
        status: 0,
        stream_id: 9,
        payload_len: 8,
    };
    let mut raw = hdr.encode().to_vec();
    raw.extend_from_slice(&object_id.to_le_bytes());
    c.write_raw_bytes(&raw).expect("write stale QueueStats");
    let (resp_hdr, body) = c
        .read_raw_unvalidated()
        .expect("read stale QueueStats")
        .expect("non-eof");
    assert_eq!(resp_hdr.status, 0, "stale QueueStats on a follower");
    BinReader::new(&body[41..]).read_opt_u64().unwrap()
}

#[test]
fn raft_3node_queue_oldest_age_restarts_when_a_follower_takes_over() {
    let mut cluster = RaftDataCluster::start_3node("queue-age", WalDurability::Fdatasync, 50_000);
    let old_leader_id = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("initial leader");
    let mut cli = cluster.replicas[&old_leader_id].client();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "app", "inputs"))
        .unwrap()
        .object_id;
    cli.queue_put_batch(queue, &[b"i1".as_slice()], true)
        .unwrap();
    cluster.clock.advance_ms(7_000);
    assert_eq!(
        cli.queue_stats(queue).unwrap().oldest_queued_age,
        Some(Duration::from_millis(7_000))
    );

    // A follower answering under FLAG_STALE_OK rebuilds its queues whenever it finds newly
    // committed entries, and the age starts again at each rebuild.
    let follower_id = *cluster
        .replicas
        .keys()
        .find(|&&id| id != old_leader_id)
        .unwrap();
    let mut follower = cluster.replicas[&follower_id].client();
    let committed = cluster.replicas[&old_leader_id].raft.commit_index();
    cluster.wait_all_applied(committed, Duration::from_secs(5));
    assert_eq!(stale_oldest_queued_age_ms(&mut follower, queue), Some(0));
    cluster.clock.advance_ms(300);
    cli.queue_put_batch(queue, &[b"i2".as_slice()], true)
        .unwrap();
    let committed = cluster.replicas[&old_leader_id].raft.commit_index();
    cluster.wait_all_applied(committed, Duration::from_secs(5));
    assert_eq!(stale_oldest_queued_age_ms(&mut follower, queue), Some(0));
    assert_eq!(
        cli.queue_stats(queue).unwrap().oldest_queued_age,
        Some(Duration::from_millis(7_300))
    );

    drop(follower);
    drop(cli);
    cluster.kill_node(old_leader_id);
    let new_leader_id = cluster
        .wait_for_leader(Duration::from_secs(5), Some(old_leader_id))
        .expect("new leader elected after kill");

    // The new leader builds its queue from the committed log when it takes over, so the age
    // starts again there: it under-reports the 7.3 s the message has really waited.
    let mut cli = cluster.replicas[&new_leader_id].client();
    let st = cli.queue_stats(queue).expect("QueueStats on new leader");
    assert_eq!((st.queued, st.oldest_queued_age), (2, Some(Duration::ZERO)));
    cluster.clock.advance_ms(400);
    assert_eq!(
        cli.queue_stats(queue).unwrap().oldest_queued_age,
        Some(Duration::from_millis(400))
    );
}

#[test]
fn raft_3node_compaction_and_install_snapshot_catchup() {
    let mut cluster =
        RaftDataCluster::start_3node("snap-install", WalDurability::Fdatasync, 100_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");

    let mut leader_cli = cluster.replicas[&leader_id].client();

    let dict = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "snap", "kv"))
        .unwrap();
    let ctr = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "snap", "cnt"))
        .unwrap();
    let fut = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "snap", "fut"))
        .unwrap();
    let lock = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "snap", "lck"))
        .unwrap();
    let ring = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "snap", "rng"))
        .unwrap();
    let queue = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "snap", "q"))
        .unwrap();

    // Commit 35+ durable entries before compaction.
    for i in 0..25u32 {
        leader_cli
            .dict_put(
                dict.object_id,
                &[(
                    format!("pre-{i}").into_bytes(),
                    format!("val-{i}").into_bytes(),
                )],
                true,
            )
            .unwrap();
        leader_cli.counter_add(ctr.object_id, 2, true).unwrap();
    }
    leader_cli
        .dict_delete(dict.object_id, &[b"pre-0".as_slice()], true)
        .unwrap();
    leader_cli
        .future_resolve(fut.object_id, fut.write_token, false, 0, b"snap-future-ok")
        .unwrap();
    let pre_grant = leader_cli
        .lock_acquire(lock.object_id, "pre-holder", LockMode::Exclusive, 10_000, 0)
        .unwrap();
    leader_cli
        .lock_release(lock.object_id, "pre-holder", pre_grant.fencing_token)
        .unwrap();
    leader_cli
        .ring_append_batch(ring.object_id, &[b"m0".as_slice(), b"m1".as_slice()], true)
        .unwrap();
    leader_cli
        .queue_put_batch(queue.object_id, &[b"q0".as_slice(), b"q1".as_slice()], true)
        .unwrap();
    let q_del = leader_cli
        .queue_get(queue.object_id, "c-pre", 1, 0, 10_000, false)
        .unwrap();
    assert_eq!(q_del.len(), 1);
    assert_eq!(q_del[0].payload, b"q0");
    assert_eq!(
        leader_cli
            .queue_ack(queue.object_id, &[q_del[0].delivery_id], true)
            .unwrap(),
        1
    );

    let compact_target = cluster.replicas[&leader_id].raft.applied_index();
    assert!(
        compact_target >= 50,
        "expected >= 50 applied entries, got {compact_target}"
    );

    // Compact Raft log on leader into an RVDS snapshot!
    cluster.replicas[&leader_id]
        .raft_log
        .inner()
        .compact_up_to(compact_target)
        .expect("compact Raft log on leader");
    let leader_snap_idx = cluster.replicas[&leader_id].raft.snapshot_index();
    assert!(
        leader_snap_idx >= compact_target,
        "leader snapshot_index {leader_snap_idx} should be >= {compact_target}"
    );

    // Append 10 MORE tail entries AFTER compaction so catch-up tests BOTH InstallSnapshot AND tail!
    for i in 0..5u32 {
        leader_cli
            .dict_put(
                dict.object_id,
                &[(
                    format!("post-{i}").into_bytes(),
                    format!("tail-{i}").into_bytes(),
                )],
                true,
            )
            .unwrap();
        leader_cli.counter_add(ctr.object_id, 10, true).unwrap();
    }
    leader_cli
        .ring_append_batch(ring.object_id, &[b"m2".as_slice()], true)
        .unwrap();
    leader_cli
        .queue_put_batch(queue.object_id, &[b"q2".as_slice()], true)
        .unwrap();
    let tail_commit = cluster.replicas[&leader_id].raft.commit_index();
    assert!(tail_commit > leader_snap_idx);

    // Add TWO blank learners (Node 4 and Node 5) AFTER compaction: both MUST receive
    // InstallSnapshot + tail AppendEntries from the leader!
    let addr4 = cluster.spawn_blank_learner(4);
    let addr5 = cluster.spawn_blank_learner(5);
    cluster.replicas[&leader_id]
        .raft_log
        .add_learner(4, addr4)
        .expect("add learner 4");
    cluster.replicas[&leader_id]
        .raft_log
        .add_learner(5, addr5)
        .expect("add learner 5");

    cluster.replicas[&leader_id]
        .raft
        .wait_learner_caught_up(4, tail_commit, Duration::from_secs(30))
        .expect("learner 4 caught up via InstallSnapshot + tail");
    cluster.replicas[&leader_id]
        .raft
        .wait_learner_caught_up(5, tail_commit, Duration::from_secs(30))
        .expect("learner 5 caught up via InstallSnapshot + tail");

    // Verify both blank learners genuinely installed the compacted snapshot!
    assert!(
        cluster.replicas[&4].raft.snapshot_index() >= leader_snap_idx,
        "node 4 must have received InstallSnapshot (got {}, expected >= {})",
        cluster.replicas[&4].raft.snapshot_index(),
        leader_snap_idx
    );
    assert!(
        cluster.replicas[&5].raft.snapshot_index() >= leader_snap_idx,
        "node 5 must have received InstallSnapshot (got {}, expected >= {})",
        cluster.replicas[&5].raft.snapshot_index(),
        leader_snap_idx
    );

    // Promote Node 4 and Node 5 to voters and remove the two original followers so the 3-voter
    // cluster is {leader_id, 4, 5}.
    cluster.replicas[&leader_id]
        .raft_log
        .promote_learner(4)
        .expect("promote 4");
    cluster.replicas[&leader_id]
        .raft_log
        .promote_learner(5)
        .expect("promote 5");

    let old_followers: Vec<NodeId> = [1, 2, 3]
        .into_iter()
        .filter(|&id| id != leader_id)
        .collect();
    for old_f in old_followers {
        cluster.replicas[&leader_id]
            .raft_log
            .remove_voter(old_f)
            .expect("remove old follower");
        cluster.kill_node(old_f);
    }

    // Now kill the original leader! One of {4, 5} (which caught up ONLY via InstallSnapshot +
    // tail) MUST win Raft election and serve identical state!
    drop(leader_cli);
    cluster.kill_node(leader_id);

    let post_snap_leader = cluster
        .wait_for_leader(Duration::from_secs(30), Some(leader_id))
        .expect("Node 4 or Node 5 elected leader after failover");
    assert!(
        post_snap_leader == 4 || post_snap_leader == 5,
        "expected snapshot-installed node 4 or 5 to become leader, got {post_snap_leader}"
    );

    let mut new_cli = cluster.replicas[&post_snap_leader].client();

    // Verify compacted Dict state (pre-0 deleted, pre-1..24 present, post-0..4 tail present).
    let deleted_check = new_cli
        .dict_get(
            dict.object_id,
            &[
                b"pre-0".as_slice(),
                b"pre-24".as_slice(),
                b"post-4".as_slice(),
            ],
            false,
        )
        .expect("DictGet after InstallSnapshot failover");
    assert!(deleted_check[0].is_none(), "pre-0 should remain deleted");
    assert_eq!(deleted_check[1].as_ref().unwrap().value, b"val-24");
    assert_eq!(deleted_check[2].as_ref().unwrap().value, b"tail-4");

    // Verify Counter (25 * 2 pre + 5 * 10 post = 100).
    assert_eq!(new_cli.counter_get(ctr.object_id, false).unwrap(), 100);

    // Verify Future resolution survived snapshot + failover.
    let fut_after = new_cli
        .future_await(fut.object_id, fut.read_token, 0)
        .expect("FutureAwait after InstallSnapshot failover");
    assert!(fut_after.resolved && !fut_after.is_error && fut_after.payload == b"snap-future-ok");

    // Verify Ring retained pre-compaction + post-compaction items in exact sequence order.
    let ring_after = new_cli
        .ring_fetch(ring.object_id, "r-snap", 0, 10, 0, 0)
        .expect("RingFetch after InstallSnapshot failover");
    assert_eq!(ring_after.items.len(), 3);
    assert_eq!(ring_after.items[0].payload, b"m0");
    assert_eq!(ring_after.items[1].payload, b"m1");
    assert_eq!(ring_after.items[2].payload, b"m2");

    // Verify Queue preserved unacked pre-compaction item `q1` + post-compaction tail `q2`
    // while keeping `q0` durably acked.
    let q_after = new_cli
        .queue_get(queue.object_id, "c-post", 10, 0, 10_000, false)
        .expect("QueueGet after InstallSnapshot failover");
    assert_eq!(q_after.len(), 2);
    assert_eq!(q_after[0].payload, b"q1");
    assert_eq!(q_after[1].payload, b"q2");

    // Verify Lock fencing token strictly advances beyond pre-compaction grant!
    let post_grant = new_cli
        .lock_acquire(
            lock.object_id,
            "post-holder",
            LockMode::Exclusive,
            10_000,
            0,
        )
        .expect("LockAcquire after InstallSnapshot failover");
    assert!(
        post_grant.fencing_token > pre_grant.fencing_token,
        "post-snapshot token {} must exceed pre-snapshot token {}",
        post_grant.fencing_token,
        pre_grant.fencing_token
    );
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn kill(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn is_running(&mut self) -> bool {
        self.0
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

struct CliNode {
    child: ChildGuard,
    client_addr: String,
    stderr_path: PathBuf,
}

/// Three `rvisor-infra-data --node-id` processes on ephemeral ports that find each other through
/// `@<addr-file>` peer specs.
struct CliCluster {
    nodes: Vec<CliNode>,
    _temp_dir: TempDirGuard,
}

impl CliCluster {
    fn start(label: &str) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let dir = temp_dir.path();
        let file = |id: u64, kind: &str| dir.join(format!("node-{id}.{kind}"));
        let ids = [1u64, 2, 3];
        let mut children = Vec::new();
        for &id in &ids {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-data"));
            cmd.arg("--node-id")
                .arg(id.to_string())
                .arg("--state-dir")
                .arg(dir.join(format!("state-{id}")))
                .arg("--durability")
                .arg("fdatasync")
                .arg("--region")
                .arg("us-east")
                .arg("--addr-file")
                .arg(file(id, "addr"))
                .arg("--raft-addr-file")
                .arg(file(id, "raft"));
            for &peer in ids.iter().filter(|&&p| p != id) {
                cmd.arg("--raft-peer").arg(format!(
                    "{peer}=@{},@{}",
                    file(peer, "raft").display(),
                    file(peer, "addr").display()
                ));
            }
            let stderr_path = file(id, "stderr");
            let stderr = fs::File::create(&stderr_path).expect("create stderr log");
            let child = cmd
                .stdout(Stdio::null())
                .stderr(stderr)
                .spawn()
                .expect("spawn rvisor-infra-data --node-id");
            children.push((ChildGuard(Some(child)), stderr_path));
        }

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut nodes = Vec::new();
        for (id, (mut child, stderr_path)) in ids.into_iter().zip(children) {
            let client_addr = loop {
                if let Ok(s) = fs::read_to_string(file(id, "addr"))
                    && !s.trim().is_empty()
                {
                    break s.trim().to_owned();
                }
                assert!(
                    child.is_running() && Instant::now() < deadline,
                    "node {id} did not publish its addr file: {}",
                    fs::read_to_string(&stderr_path).unwrap_or_default()
                );
                thread::sleep(Duration::from_millis(10));
            };
            nodes.push(CliNode {
                child,
                client_addr,
                stderr_path,
            });
        }
        Self {
            nodes,
            _temp_dir: temp_dir,
        }
    }

    fn addrs(&self) -> Vec<String> {
        self.nodes.iter().map(|n| n.client_addr.clone()).collect()
    }

    fn stderr_dump(&self) -> String {
        self.nodes
            .iter()
            .map(|n| fs::read_to_string(&n.stderr_path).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n---\n")
    }
}

/// Client that follows `NotLeader` redirects and walks the member list when a node is gone.
///
/// Only `NotLeader` (rejected before anything was applied) and connect failures are retried;
/// any other error after a request was sent is returned, so non-idempotent ops are never resent.
struct FailoverClient {
    addrs: Vec<String>,
    target: String,
    conn: Option<DataClient>,
}

impl FailoverClient {
    fn new(addrs: Vec<String>) -> Self {
        let target = addrs[0].clone();
        Self {
            addrs,
            target,
            conn: None,
        }
    }

    fn rotate(&mut self) {
        let pos = self.addrs.iter().position(|a| *a == self.target);
        let next = pos.map_or(0, |p| (p + 1) % self.addrs.len());
        self.target = self.addrs[next].clone();
        self.conn = None;
    }

    fn call<T>(
        &mut self,
        mut op: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < deadline, "no Raft leader reachable");
            if self.conn.is_none() {
                match DataClient::connect_str(&self.target) {
                    Ok(c) => {
                        c.set_timeouts(
                            Some(Duration::from_secs(10)),
                            Some(Duration::from_secs(10)),
                        )
                        .expect("set client timeouts");
                        self.conn = Some(c);
                    }
                    Err(_) => {
                        self.rotate();
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                }
            }
            match op(self.conn.as_mut().expect("connected")) {
                Err(DataError::NotLeader { leader_addr, .. }) => {
                    if leader_addr.is_empty() || leader_addr == self.target {
                        self.rotate();
                        thread::sleep(Duration::from_millis(20));
                    } else {
                        self.target = leader_addr;
                        self.conn = None;
                    }
                }
                Err(err) => {
                    self.rotate();
                    return Err(err);
                }
                Ok(v) => return Ok(v),
            }
        }
    }

    /// Retry an idempotent op through any error until it succeeds.
    fn call_idempotent<T>(
        &mut self,
        mut op: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match self.call(&mut op) {
                Ok(v) => return v,
                Err(err) => {
                    assert!(
                        Instant::now() < deadline,
                        "idempotent op kept failing: {err}"
                    );
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}

#[derive(Default)]
struct WriterLog {
    counter_sent: i64,
    counter_acked: i64,
    ring_sent: u64,
    ring_acked: Vec<(u64, Vec<u8>)>,
}

#[test]
fn raft_cli_three_process_leader_kill_failover() {
    let mut cluster = CliCluster::start("cli-failover");
    let mut cli = FailoverClient::new(cluster.addrs());

    let ctr = cli.call_idempotent(|c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "hits"))
    });
    let ring = cli.call_idempotent(|c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "app", "events"))
    });
    let lock = cli.call_idempotent(|c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "app", "mutex"))
    });
    let old_leader = cli.target.clone();
    let old_idx = cluster
        .nodes
        .iter()
        .position(|n| n.client_addr == old_leader)
        .expect("leader is a cluster member");

    // A follower rejects writes with NotLeader naming the leader's client address.
    let follower = cluster
        .addrs()
        .into_iter()
        .find(|a| *a != old_leader)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut fc = DataClient::connect_str(&follower).expect("connect follower");
        match fc.counter_add(ctr.object_id, 1, true) {
            Err(DataError::NotLeader { leader_addr, .. }) if leader_addr == old_leader => break,
            Err(DataError::NotLeader { .. }) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            other => panic!("expected NotLeader -> {old_leader} from follower, got {other:?}"),
        }
    }

    // Session "keep" is heartbeated and closed on the new leader; "lapse" must expire there.
    let new_ephemeral = |cli: &mut FailoverClient, sid: u64, delta: i64| {
        let obj = cli
            .call(|c| {
                c.create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Counter, "app", sid))
            })
            .expect("create session-ephemeral counter")
            .object_id;
        cli.call(|c| c.counter_add(obj, delta, false))
            .expect("write session-ephemeral counter");
        obj
    };
    let (keep_sid, _) = cli
        .call(|c| c.open_session(120_000, "keep"))
        .expect("open session keep");
    let keep_obj = new_ephemeral(&mut cli, keep_sid, 7);
    let lapse_opened = Instant::now();
    let (lapse_sid, _) = cli
        .call(|c| c.open_session(LAPSE_TTL_MS, "lapse"))
        .expect("open session lapse");
    let lapse_obj = new_ephemeral(&mut cli, lapse_sid, 1);

    let t1 = acquire_lock(&mut cli, lock.object_id, "holder-1");
    release_lock(&mut cli, lock.object_id, "holder-1", t1);
    let holder2_sent = Instant::now();
    let t2 = acquire_lock(&mut cli, lock.object_id, "holder-2");
    let mut tokens = vec![t1, t2];

    let stop = Arc::new(AtomicBool::new(false));
    let log = Arc::new(std::sync::Mutex::new(WriterLog::default()));
    let writer = {
        let stop = Arc::clone(&stop);
        let log = Arc::clone(&log);
        let addrs = cluster.addrs();
        let (ctr_id, ring_id) = (ctr.object_id, ring.object_id);
        thread::spawn(move || {
            let mut wc = FailoverClient::new(addrs);
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                // Without FLAG_DURABLE a Raft write must still be proposed, not applied locally.
                let durable = n.is_multiple_of(2);
                log.lock().unwrap().counter_sent += 1;
                if wc.call(|c| c.counter_add(ctr_id, 1, durable)).is_ok() {
                    log.lock().unwrap().counter_acked += 1;
                }
                let payload = format!("event-{n}").into_bytes();
                n += 1;
                log.lock().unwrap().ring_sent += 1;
                if let Ok(r) = wc.call(|c| c.ring_append_batch(ring_id, &[&payload], durable)) {
                    log.lock().unwrap().ring_acked.push((r.first_seq, payload));
                }
            }
        })
    };

    let wait_acked = |cluster: &CliCluster, at_least: i64, what: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while log.lock().unwrap().counter_acked < at_least {
            assert!(
                Instant::now() < deadline,
                "{what}: writer stalled\n{}",
                cluster.stderr_dump()
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    wait_acked(&cluster, 50, "before kill");
    cluster.nodes[old_idx].child.kill();
    let acked_at_kill = log.lock().unwrap().counter_acked;
    wait_acked(&cluster, acked_at_kill + 50, "after kill");
    stop.store(true, Ordering::Relaxed);
    writer.join().expect("writer thread");
    let log = std::mem::take(&mut *log.lock().unwrap());

    let total = cli.call_idempotent(|c| c.counter_get(ctr.object_id, false));
    eprintln!(
        "counter: sent={} acked={} acked_at_kill={acked_at_kill} value={total}; ring: sent={} acked={}",
        log.counter_sent,
        log.counter_acked,
        log.ring_sent,
        log.ring_acked.len()
    );
    assert_ne!(cli.target, old_leader, "a new leader serves the cluster");
    assert!(
        log.counter_acked <= total && total <= log.counter_sent,
        "counter {total} outside [acked {}, sent {}]",
        log.counter_acked,
        log.counter_sent
    );

    let mut items = HashMap::new();
    let mut from = 0u64;
    loop {
        let resp = cli.call_idempotent(|c| c.ring_fetch(ring.object_id, "audit", from, 0, 0, 0));
        for it in resp.items {
            items.insert(it.seq, it.payload);
        }
        if resp.next_seq >= resp.tail_seq {
            break;
        }
        from = resp.next_seq;
    }
    assert!(items.len() as u64 <= log.ring_sent);
    let distinct: HashSet<&Vec<u8>> = items.values().collect();
    assert_eq!(distinct.len(), items.len(), "duplicate ring payloads");
    for (seq, payload) in &log.ring_acked {
        assert_eq!(
            items.get(seq),
            Some(payload),
            "acknowledged ring append at seq {seq} lost"
        );
    }

    assert_eq!(cli.call_idempotent(|c| c.counter_get(keep_obj, false)), 7);
    cli.call_idempotent(|c| c.heartbeat_session(keep_sid, 0));
    let lapse_val = cli.call(|c| c.counter_get(lapse_obj, false));
    assert!(
        Instant::now() >= lapse_opened + Duration::from_millis(LAPSE_TTL_MS) || lapse_val == Ok(1),
        "live session's ephemeral counter lost at failover: {lapse_val:?}"
    );
    cli.call_idempotent(|c| c.close_session(keep_sid));
    wait_not_found(&mut cli, keep_obj, "closed session's ephemeral counter");
    wait_not_found(&mut cli, lapse_obj, "lapsed session's ephemeral counter");
    assert!(
        cli.call(|c| c.heartbeat_session(lapse_sid, 0)).is_err(),
        "lapsed session still accepts heartbeats"
    );

    // holder-2's lease survives the failover: the new leader refuses holder-3 while it is live.
    let holder2_live_until = holder2_sent + Duration::from_millis(LOCK_TTL_MS);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match cli.call(|c| {
            c.lock_acquire(
                lock.object_id,
                "holder-3",
                LockMode::Exclusive,
                LOCK_TTL_MS,
                0,
            )
        }) {
            Err(DataError::LockContended { current_token, .. }) => {
                assert_eq!(current_token, t2);
                break;
            }
            Ok(g) => panic!("holder-3 granted token {} over holder-2", g.fencing_token),
            Err(err) => {
                assert!(
                    Instant::now() < deadline,
                    "holder-3 acquire kept failing: {err}"
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(
            Instant::now() < holder2_live_until,
            "holder-2's lease expired before the new leader answered"
        );
    }
    release_lock(&mut cli, lock.object_id, "holder-2", t2);
    let t3 = acquire_lock(&mut cli, lock.object_id, "holder-3");
    tokens.push(t3);
    assert!(
        tokens.windows(2).all(|w| w[0] < w[1]),
        "fencing tokens not strictly monotonic: {tokens:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match cli.call(|c| c.lock_check(lock.object_id, "holder-2", t2)) {
            Err(DataError::LockTaken { current_token, .. }) => {
                assert_eq!(current_token, t3);
                break;
            }
            Err(_) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            other => panic!("stale holder-2 check: {other:?}"),
        }
    }
}

/// A follower's local session table goes stale once it stops replaying; on taking over it must
/// sync before reaping, or it closes a session that later heartbeats kept alive.
#[test]
fn raft_cli_new_leader_reaps_only_after_sync() {
    let mut cluster = CliCluster::start("cli-reap-sync");
    let mut cli = FailoverClient::new(cluster.addrs());
    // The followers must replay the session while it still has its short TTL, and the first
    // heartbeat must land before that TTL runs out; on a slow host, start over with a new session.
    let mut attempts = 0;
    let (sid, obj, leader) = loop {
        attempts += 1;
        assert!(
            attempts <= 5,
            "session lapsed before its first heartbeat {attempts} times"
        );
        let opened = Instant::now();
        let (sid, _) = cli
            .call(|c| c.open_session(2_000, "test"))
            .expect("open session");
        let obj = cli
            .call(|c| {
                c.create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Counter, "app", sid))
            })
            .expect("create session-ephemeral counter")
            .object_id;
        cli.call(|c| c.counter_add(obj, 4, true))
            .expect("write session-ephemeral counter");
        let leader = cli.target.clone();
        for addr in cluster.addrs().into_iter().filter(|a| *a != leader) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut fc = DataClient::connect_str(&addr).expect("connect follower");
            while fc.counter_get(obj, true) != Ok(4) {
                assert!(Instant::now() < deadline, "follower {addr} never caught up");
                thread::sleep(Duration::from_millis(20));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        let alive = loop {
            match cli.call(|c| c.heartbeat_session(sid, 30_000)) {
                Ok(_) => break true,
                Err(DataError::NotFound(_)) => {
                    assert!(
                        opened.elapsed() >= Duration::from_millis(2_000),
                        "session reaped {:?} after open, before its TTL",
                        opened.elapsed()
                    );
                    break false;
                }
                Err(err) => {
                    assert!(
                        Instant::now() < deadline,
                        "first heartbeat kept failing: {err}"
                    );
                    thread::sleep(Duration::from_millis(20));
                }
            }
        };
        if alive {
            break (sid, obj, leader);
        }
    };
    let until = Instant::now() + Duration::from_millis(3_500);
    while Instant::now() < until {
        cli.call_idempotent(|c| c.heartbeat_session(sid, 30_000));
        thread::sleep(Duration::from_millis(200));
    }
    let idx = cluster
        .nodes
        .iter()
        .position(|n| n.client_addr == leader)
        .expect("leader is a cluster member");
    cluster.nodes[idx].child.kill();
    thread::sleep(Duration::from_millis(2_500));

    cli.call_idempotent(|c| c.heartbeat_session(sid, 30_000));
    assert_eq!(cli.call_idempotent(|c| c.counter_get(obj, false)), 4);
    assert_ne!(cli.target, leader);
}

const LOCK_TTL_MS: u64 = 120_000;
const LAPSE_TTL_MS: u64 = 5_000;

fn wait_not_found(cli: &mut FailoverClient, obj: u64, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match cli.call(|c| c.counter_get(obj, false)) {
            Err(DataError::NotFound(_)) => return,
            other => assert!(Instant::now() < deadline, "{what} never reaped: {other:?}"),
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Acquire a free lock for `holder`, resending only after an ambiguous failure and recognising
/// a grant that an earlier ambiguous attempt committed.
fn acquire_lock(cli: &mut FailoverClient, obj: u64, holder: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(
            Instant::now() < deadline,
            "{holder} never acquired the lock"
        );
        match cli.call(|c| c.lock_acquire(obj, holder, LockMode::Exclusive, LOCK_TTL_MS, 0)) {
            Ok(g) => return g.fencing_token,
            Err(DataError::LockContended { current_token, .. }) => {
                cli.call(|c| c.lock_check(obj, holder, current_token))
                    .unwrap_or_else(|err| panic!("{holder} contended on a free lock: {err}"));
                return current_token;
            }
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn release_lock(cli: &mut FailoverClient, obj: u64, holder: &str, token: u64) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut ambiguous = false;
    loop {
        match cli.call(|c| c.lock_release(obj, holder, token)) {
            Ok(_) => return,
            Err(DataError::LockNotHeld(_) | DataError::LockTaken { .. }) if ambiguous => return,
            Err(err @ (DataError::LockNotHeld(_) | DataError::LockTaken { .. })) => {
                panic!("{holder} release rejected: {err}")
            }
            Err(err) => {
                assert!(
                    Instant::now() < deadline,
                    "{holder} release kept failing: {err}"
                );
                ambiguous = true;
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Stub `ReplicatedLog` that claims leadership during `check_leader()` and returns a scripted
/// `RaftError` from `propose` / `propose_batch` so we can verify `RaftDataLog::append` error
/// mapping on pre-append `NotLeader` vs post-append `OutcomeUnknown`.
struct ScriptedProposeLog {
    err: RaftError,
}

impl ReplicatedLog for ScriptedProposeLog {
    fn propose(&self, _payload: Vec<u8>) -> Result<CommitReceipt, RaftError> {
        Err(self.err.clone())
    }

    fn propose_batch(&self, _payloads: Vec<Vec<u8>>) -> Result<Vec<CommitReceipt>, RaftError> {
        Err(self.err.clone())
    }

    fn read_index(&self) -> Result<u64, RaftError> {
        Ok(0)
    }

    fn replay_from(&self, _from_index: u64) -> Result<Vec<CommittedEntry>, RaftError> {
        Ok(Vec::new())
    }

    fn leader_term(&self) -> LeaderTerm {
        LeaderTerm(7)
    }

    fn last_index(&self) -> u64 {
        0
    }

    fn compact_up_to(&self, _up_to_index: u64) -> Result<(), RaftError> {
        Ok(())
    }

    fn add_learner(&self, _node_id: NodeId, _addr: SocketAddr) -> Result<u64, RaftError> {
        Err(self.err.clone())
    }

    fn promote_learner(&self, _node_id: NodeId) -> Result<u64, RaftError> {
        Err(self.err.clone())
    }

    fn remove_voter(&self, _node_id: NodeId) -> Result<u64, RaftError> {
        Err(self.err.clone())
    }

    fn is_leader(&self) -> bool {
        true
    }

    fn leader_id(&self) -> Option<NodeId> {
        Some(2)
    }

    fn node_id(&self) -> NodeId {
        1
    }

    fn local_addr(&self) -> SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    fn shutdown(&self) {}
    fn kill(&self) {}
}

#[test]
fn raft_propose_not_leader_redirects_and_outcome_unknown_is_timeout() {
    let mut peers = HashMap::new();
    peers.insert(2, "127.0.0.1:42002".to_string());

    // Pre-append NotLeader from propose() returns DataError::NotLeader with leader hint.
    let not_leader_log = RaftDataLog::new(Arc::new(ScriptedProposeLog {
        err: RaftError::NotLeader {
            leader_hint: Some(2),
            current_term: LeaderTerm(7),
        },
    }))
    .with_peer_addrs(peers.clone());
    let err = not_leader_log.append(b"cmd").unwrap_err();
    assert!(
        matches!(err, DataError::NotLeader { ref leader_addr, .. } if leader_addr == "127.0.0.1:42002"),
        "expected NotLeader redirect from pre-append NotLeader, got {err:?}"
    );
    let err = not_leader_log.append_batch(&[b"cmd".to_vec()]).unwrap_err();
    assert!(
        matches!(err, DataError::NotLeader { ref leader_addr, .. } if leader_addr == "127.0.0.1:42002"),
        "expected NotLeader redirect from pre-append batch NotLeader, got {err:?}"
    );

    // Post-append OutcomeUnknown from propose() MUST stay an ambiguous DataError::Timeout.
    let unknown_log = RaftDataLog::new(Arc::new(ScriptedProposeLog {
        err: RaftError::OutcomeUnknown {
            leader_hint: Some(2),
            current_term: LeaderTerm(8),
        },
    }))
    .with_peer_addrs(peers);
    let err = unknown_log.append(b"cmd").unwrap_err();
    assert!(
        matches!(err, DataError::Timeout(_)),
        "expected Timeout for OutcomeUnknown, got {err:?}"
    );
    let err = unknown_log.append_batch(&[b"cmd".to_vec()]).unwrap_err();
    assert!(
        matches!(err, DataError::Timeout(_)),
        "expected Timeout for batch OutcomeUnknown, got {err:?}"
    );

    // End-to-end 3-node cluster: a write sent to a follower returns NotLeader with the leader's
    // client address (not Timeout) and DataClient redirects cleanly to commit on the leader.
    let cluster = RaftDataCluster::start_3node("propose-redirect", WalDurability::InMemory, 1_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("leader elected");
    let follower_id = [1, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .expect("follower id");

    let leader_addr = cluster.replicas[&leader_id].client_addr.clone();
    let mut leader_cli = cluster.replicas[&leader_id].client();
    let dict = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "redir"))
        .expect("create dict on leader");
    cluster.wait_all_applied(
        cluster.replicas[&leader_id].raft.applied_index(),
        Duration::from_secs(10),
    );

    let mut follower_cli = cluster.replicas[&follower_id].client();
    let redirect_addr = match follower_cli
        .dict_put(dict.object_id, &[(b"k".as_slice(), b"v".as_slice())], true)
        .unwrap_err()
    {
        DataError::NotLeader { leader_addr, .. } => leader_addr,
        other => panic!("expected DataError::NotLeader from follower write, got {other:?}"),
    };
    assert_eq!(redirect_addr, leader_addr);

    let mut redirected = DataClient::connect_str(&redirect_addr).expect("connect redirected");
    redirected
        .dict_put(dict.object_id, &[(b"k".as_slice(), b"v".as_slice())], true)
        .expect("write succeeds after following NotLeader hint");
    let vals = redirected
        .dict_get(dict.object_id, &[b"k"], false)
        .expect("linearizable read after redirected write");
    assert_eq!(
        vals[0].as_ref().map(|i| i.value.as_slice()),
        Some(b"v".as_slice())
    );
}

#[test]
fn raft_3node_sound_leader_lease_reads_and_failover() {
    let cluster = RaftDataCluster::start_3node_configured(
        "sound-lease",
        WalDurability::InMemory,
        2_000,
        |rcfg| {
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = 200;
            rcfg.election_timeout_max_ms = 400;
            rcfg.check_quorum = true;
            // Keep check_quorum longer than the lease window so we verify lease expiry blocks
            // stale linearizable reads on a partitioned leader even before check_quorum fires.
            rcfg.check_quorum_timeout_ms = 5_000;
            rcfg.lease_reads = true;
            rcfg.lease_margin_ms = 30;
            rcfg.default_timeout = Duration::from_millis(500);
        },
    );

    let leader1 = cluster
        .wait_for_leader(Duration::from_secs(15), None)
        .expect("initial leader elected");

    // Wait for leader1 to hold an active sound leader lease.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cluster.replicas[&leader1].raft_log.has_lease() {
        assert!(Instant::now() < deadline, "leader1 never acquired lease");
        thread::sleep(Duration::from_millis(5));
    }

    let mut cli1 = cluster.replicas[&leader1].client();
    let dict = cli1
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "lease"))
        .expect("create dict");
    cli1.dict_put(
        dict.object_id,
        &[(b"k1".as_slice(), b"v1".as_slice())],
        true,
    )
    .expect("put k1=v1 on leader1");

    // Linearizable read served via leader1's sound lease.
    assert!(cluster.replicas[&leader1].raft_log.has_lease());
    let vals = cli1
        .dict_get(dict.object_id, &[b"k1"], false)
        .expect("linearizable lease read on leader1");
    assert_eq!(
        vals[0].as_ref().map(|i| i.value.as_slice()),
        Some(b"v1".as_slice())
    );

    // Partition leader1 so the remaining two nodes elect a new leader.
    cluster.replicas[&leader1].raft.set_partitioned(true);
    let leader2 = cluster
        .wait_for_leader(Duration::from_secs(15), Some(leader1))
        .expect("new leader elected after leader1 partition");
    assert_ne!(leader2, leader1);

    // Wait for leader2 to acquire its own sound lease and serve linearizable writes + reads.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cluster.replicas[&leader2].raft_log.has_lease() {
        assert!(Instant::now() < deadline, "leader2 never acquired lease");
        thread::sleep(Duration::from_millis(5));
    }

    let mut cli2 = cluster.replicas[&leader2].client();
    cli2.dict_put(
        dict.object_id,
        &[
            (b"k1".as_slice(), b"v2".as_slice()),
            (b"k2".as_slice(), b"after-failover".as_slice()),
        ],
        true,
    )
    .expect("write on leader2");
    assert!(cluster.replicas[&leader2].raft_log.has_lease());
    let vals2 = cli2
        .dict_get(dict.object_id, &[b"k1", b"k2"], false)
        .expect("linearizable lease read on leader2");
    assert_eq!(
        vals2
            .iter()
            .map(|o| o.as_ref().map(|i| i.value.as_slice()))
            .collect::<Vec<_>>(),
        vec![Some(b"v2".as_slice()), Some(b"after-failover".as_slice())]
    );

    // Deposed leader1's lease MUST have expired before leader2 could be elected; a linearizable
    // read against deposed leader1 MUST NOT return stale "v1".
    assert!(
        !cluster.replicas[&leader1].raft_log.has_lease(),
        "deposed leader1 must not hold a lease after leader2 was elected"
    );
    let stale_check = cli1
        .dict_get(dict.object_id, &[b"k1"], true)
        .expect("stale read on partitioned leader1");
    assert_eq!(
        stale_check[0].as_ref().map(|i| i.value.as_slice()),
        Some(b"v1".as_slice()),
        "partitioned leader1 still holds stale v1 locally"
    );
    let lin_err = cli1
        .dict_get(dict.object_id, &[b"k1"], false)
        .expect_err("deposed leader1 must reject linearizable read after lease expiry");
    assert!(
        matches!(lin_err, DataError::Timeout(_) | DataError::NotLeader { .. }),
        "expected Timeout or NotLeader from deposed leader1, got {lin_err:?}"
    );

    // Heal leader1; it steps down to follower and redirects linearizable reads to leader2.
    cluster.replicas[&leader1].raft.set_partitioned(false);
    let leader2_addr = cluster.replicas[&leader2].client_addr.clone();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match cli1.dict_get(dict.object_id, &[b"k1"], false) {
            Err(DataError::NotLeader { leader_addr, .. }) if leader_addr == leader2_addr => break,
            other => {
                assert!(
                    Instant::now() < deadline,
                    "healed leader1 never redirected to leader2 ({leader2_addr}): last={other:?}"
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[test]
fn raft_auto_compaction_bounds_retained_log_on_leader_and_followers() {
    let mut cluster = RaftDataCluster::start_3node_with_compact(
        "auto-compact-bound",
        WalDurability::Fdatasync,
        100_000,
        8 * 1024, // 8 KiB applied-bytes threshold
        40,       // 40 applied-entries threshold
        8,        // 8 trailing entries
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let followers: Vec<NodeId> = cluster
        .replicas
        .keys()
        .copied()
        .filter(|&id| id != leader_id)
        .collect();
    assert_eq!(followers.len(), 2);

    let mut cli = cluster.replicas[&leader_id].client();

    // Open a session and create all primitives (Dict, Counter, Ring, Queue, Lock, ephemeral Dict).
    let (session_id, _) = cli.open_session(600_000, "auto-compact-sess").unwrap();
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ac", "kv"))
        .unwrap();
    let eph_dict = cli
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "ac",
            session_id,
        ))
        .unwrap();
    let ctr = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ac", "cnt"))
        .unwrap();
    let ring = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "ac", "rng"))
        .unwrap();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "ac", "q"))
        .unwrap();
    let lock = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "ac", "lck"))
        .unwrap();

    cli.dict_put(
        eph_dict.object_id,
        &[(b"ep".to_vec(), b"alive".to_vec())],
        true,
    )
    .unwrap();

    let mut last_fencing = 0u64;
    let mut peak_retained_by_node: HashMap<NodeId, usize> = HashMap::new();
    let mut acked_count = 0usize;

    // Continuous write workload across Dict, Counter, Ring, Queue, Lock, and Sessions.
    let total_rounds = 60u32;
    for i in 0..total_rounds {
        let val = vec![b'a' + (i % 26) as u8; 512];
        cli.dict_put(
            dict.object_id,
            &[(format!("k-{i:03}").into_bytes(), val)],
            true,
        )
        .unwrap();
        cli.counter_add(ctr.object_id, 3, true).unwrap();
        cli.ring_append_batch(
            ring.object_id,
            &[format!("ring-msg-{i:03}").as_bytes()],
            true,
        )
        .unwrap();
        cli.queue_put_batch(
            queue.object_id,
            &[format!("q-item-{i:03}").as_bytes()],
            true,
        )
        .unwrap();

        if i % 10 == 0 {
            let grant = cli
                .lock_acquire(
                    lock.object_id,
                    "auto-holder",
                    LockMode::Exclusive,
                    30_000,
                    0,
                )
                .unwrap();
            assert!(grant.fencing_token > last_fencing);
            last_fencing = grant.fencing_token;
            cli.lock_release(lock.object_id, "auto-holder", grant.fencing_token)
                .unwrap();
            cli.heartbeat_session(session_id, 600_000).unwrap();

            let dels = cli
                .queue_get(queue.object_id, "consumer", 1, 0, 30_000, false)
                .unwrap();
            assert_eq!(dels.len(), 1);
            assert_eq!(
                cli.queue_ack(queue.object_id, &[dels[0].delivery_id], true)
                    .unwrap(),
                1
            );
            acked_count += 1;

            // Give the 25 ms background reaper on leader + followers a chance to run mid-workload.
            thread::sleep(Duration::from_millis(40));
        }

        for (&nid, rep) in &cluster.replicas {
            let retained = rep.raft.replay_from(1).unwrap().len();
            let entry = peak_retained_by_node.entry(nid).or_insert(0);
            *entry = (*entry).max(retained);
        }
    }

    let final_commit = cluster.replicas[&leader_id].raft.commit_index();
    assert!(
        final_commit >= 240,
        "expected >= 240 committed entries, got {final_commit}"
    );
    cluster.wait_all_applied(final_commit, Duration::from_secs(15));

    // Wait for automatic compaction on BOTH leader AND both followers (no manual compact_up_to!).
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let all_compacted = cluster
            .replicas
            .values()
            .all(|r| r.raft.snapshot_index() > 0 && r.raft.replay_from(1).unwrap().len() <= 50);
        if all_compacted {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for automatic compaction on all 3 nodes: {:?}",
            cluster
                .replicas
                .iter()
                .map(|(&id, r)| (
                    id,
                    r.raft.applied_index(),
                    r.raft.snapshot_index(),
                    r.raft.replay_from(1).unwrap().len()
                ))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Assert peak retained Raft log entries stayed bounded well below total committed entries
    // on every replica (leader AND followers).
    for (&nid, &peak) in &peak_retained_by_node {
        assert!(
            (peak as u64) < final_commit / 2,
            "node {nid} peak retained entries ({peak}) was not bounded below half of total committed ({final_commit})"
        );
    }

    // Restart one follower from disk (snapshot + tail), write a post-restart tail, then fail over
    // by killing the old leader and verify every single primitive + session recovered accurately!
    let restarted_id = followers[0];
    cluster.restart_node(restarted_id);

    // Wait for restarted node to recover from snapshot + tail.
    cluster.wait_all_applied(final_commit, Duration::from_secs(15));
    assert!(
        cluster.replicas[&restarted_id].raft.snapshot_index() > 0,
        "restarted node {restarted_id} should have recovered snapshot_index > 0 from disk"
    );

    // Write post-restart tail entries so recovery tests snapshot + tail together.
    cli.dict_put(
        dict.object_id,
        &[(b"post-restart".to_vec(), b"tail-val".to_vec())],
        true,
    )
    .unwrap();
    cli.counter_add(ctr.object_id, 100, true).unwrap();
    cli.ring_append_batch(ring.object_id, &[b"ring-post-restart".as_slice()], true)
        .unwrap();
    let post_commit = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(post_commit, Duration::from_secs(15));

    // Kill the old leader and verify the new leader serves exact state.
    drop(cli);
    cluster.kill_node(leader_id);
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(30), Some(leader_id))
        .expect("new leader elected after old leader kill");
    let mut new_cli = cluster.replicas[&new_leader].client();

    let d_items = new_cli
        .dict_get(
            dict.object_id,
            &[
                b"k-000".as_slice(),
                b"k-059".as_slice(),
                b"post-restart".as_slice(),
            ],
            false,
        )
        .unwrap();
    assert_eq!(d_items[0].as_ref().map(|it| it.value.len()), Some(512));
    assert_eq!(d_items[1].as_ref().map(|it| it.value.len()), Some(512));
    assert_eq!(
        d_items[2].as_ref().map(|it| it.value.as_slice()),
        Some(b"tail-val".as_slice())
    );

    let eph_items = new_cli
        .dict_get(eph_dict.object_id, &[b"ep".as_slice()], false)
        .unwrap();
    assert_eq!(
        eph_items[0].as_ref().map(|it| it.value.as_slice()),
        Some(b"alive".as_slice())
    );

    assert_eq!(
        new_cli.counter_get(ctr.object_id, false).unwrap(),
        i64::from(total_rounds) * 3 + 100
    );

    let ring_resp = new_cli
        .ring_fetch(ring.object_id, "r1", 0, 100, 1024 * 1024, 0)
        .unwrap();
    assert_eq!(ring_resp.items.len(), total_rounds as usize + 1);
    assert_eq!(ring_resp.items[0].payload, b"ring-msg-000");
    assert_eq!(
        ring_resp.items.last().unwrap().payload,
        b"ring-post-restart"
    );

    let q_stats = new_cli.queue_stats(queue.object_id).unwrap();
    assert_eq!(q_stats.queued, (total_rounds as usize - acked_count) as u64);

    let post_grant = new_cli
        .lock_acquire(
            lock.object_id,
            "post-holder",
            LockMode::Exclusive,
            30_000,
            0,
        )
        .unwrap();
    assert!(
        post_grant.fencing_token > last_fencing,
        "fencing token must stay strictly monotonic across auto-compaction + failover ({} <= {})",
        post_grant.fencing_token,
        last_fencing
    );
}

#[test]
fn raft_auto_compaction_lagging_follower_install_snapshot_catchup() {
    let mut cluster = RaftDataCluster::start_3node_with_compact(
        "auto-compact-catchup",
        WalDurability::Fdatasync,
        200_000,
        4 * 1024, // 4 KiB applied-bytes threshold
        25,       // 25 applied-entries threshold
        4,        // 4 trailing entries
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let lagging_id = cluster
        .replicas
        .keys()
        .copied()
        .find(|&id| id != leader_id)
        .expect("at least one follower");

    let mut cli = cluster.replicas[&leader_id].client();

    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "lag", "kv"))
        .unwrap();
    let ctr = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "lag", "cnt"))
        .unwrap();
    let ring = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "lag", "rng"))
        .unwrap();

    cli.dict_put(dict.object_id, &[(b"init".to_vec(), b"v0".to_vec())], true)
        .unwrap();
    let init_commit = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(init_commit, Duration::from_secs(15));

    // Partition the lagging follower so it misses all subsequent writes and automatic compaction.
    cluster.replicas[&lagging_id].raft.set_partitioned(true);
    let lagging_pre_idx = cluster.replicas[&lagging_id].raft.applied_index();

    for i in 0..40u32 {
        let val = vec![b'x'; 256];
        cli.dict_put(
            dict.object_id,
            &[(format!("miss-{i:02}").into_bytes(), val)],
            true,
        )
        .unwrap();
        cli.counter_add(ctr.object_id, 5, true).unwrap();
        cli.ring_append_batch(ring.object_id, &[format!("m-{i:02}").as_bytes()], true)
            .unwrap();
    }

    // Wait for ALL non-partitioned voters (both leader and healthy follower) to auto-compact past
    // `lagging_pre_idx`. Waiting only for the leader races if the partitioned follower returns
    // with a higher term, causes the leader to step down, and the uncompacted healthy follower
    // wins the election and catches up the lagging follower via plain AppendEntries.
    let deadline = Instant::now() + Duration::from_secs(10);
    let min_healthy_snap_idx = loop {
        let min_snap = cluster
            .replicas
            .iter()
            .filter(|&(&id, _)| id != lagging_id)
            .map(|(_, rep)| rep.raft.snapshot_index())
            .min()
            .unwrap_or(0);
        if min_snap > lagging_pre_idx + 20 {
            break min_snap;
        }
        assert!(
            Instant::now() < deadline,
            "healthy voters did not all auto-compact past lagging follower (min_snap={min_snap}, lagging={lagging_pre_idx})"
        );
        thread::sleep(Duration::from_millis(25));
    };

    // Append post-compaction tail writes so catch-up exercises BOTH InstallSnapshot and tail.
    cli.dict_put(
        dict.object_id,
        &[(b"tail-key".to_vec(), b"tail-val".to_vec())],
        true,
    )
    .unwrap();
    cli.counter_add(ctr.object_id, 7, true).unwrap();
    let tail_commit = cluster.replicas[&leader_id].raft.commit_index();
    assert!(tail_commit > min_healthy_snap_idx);

    // Heal partition; lagging follower must catch up via InstallSnapshot + tail without loss/duplication.
    cluster.replicas[&lagging_id].raft.set_partitioned(false);
    cluster.wait_all_applied(tail_commit, Duration::from_secs(15));
    // Poll briefly for `snapshot_index()` publication in case `applied_index` was observed before
    // `publish_status()` stored `persisted_snapshot_index` on weakly ordered architectures.
    let snap_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let got_snap = cluster.replicas[&lagging_id].raft.snapshot_index();
        if got_snap >= min_healthy_snap_idx {
            break;
        }
        assert!(
            Instant::now() < snap_deadline,
            "lagging follower should have installed snapshot >= {min_healthy_snap_idx}, got {got_snap}"
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Fail over from whichever voter currently leads to verify the caught-up follower has exact
    // state (no lost or duplicated writes).
    drop(cli);
    let current_leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader before failover");
    cluster.kill_node(current_leader);
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(30), Some(current_leader))
        .expect("new leader after failover");
    let mut new_cli = cluster.replicas[&new_leader].client();

    assert_eq!(
        new_cli.counter_get(ctr.object_id, false).unwrap(),
        40 * 5 + 7
    );
    let got = new_cli
        .dict_get(
            dict.object_id,
            &[
                b"init".as_slice(),
                b"miss-00".as_slice(),
                b"miss-39".as_slice(),
                b"tail-key".as_slice(),
            ],
            false,
        )
        .unwrap();
    assert_eq!(
        got[0].as_ref().map(|it| it.value.as_slice()),
        Some(b"v0".as_slice())
    );
    assert_eq!(got[1].as_ref().map(|it| it.value.len()), Some(256));
    assert_eq!(got[2].as_ref().map(|it| it.value.len()), Some(256));
    assert_eq!(
        got[3].as_ref().map(|it| it.value.as_slice()),
        Some(b"tail-val".as_slice())
    );

    let ring_resp = new_cli
        .ring_fetch(ring.object_id, "r1", 0, 100, 1024 * 1024, 0)
        .unwrap();
    assert_eq!(ring_resp.items.len(), 40);
    assert_eq!(ring_resp.items[0].payload, b"m-00");
    assert_eq!(ring_resp.items[39].payload, b"m-39");
}

#[test]
fn raft_auto_compaction_disabled_when_zero_and_single_node_noop() {
    // Single-node local WAL must be a no-op for Raft compaction.
    let single = DataService::in_memory();
    assert!(!single.maybe_compact_raft_log());

    let cluster = RaftDataCluster::start_3node_with_compact(
        "auto-compact-disabled",
        WalDurability::InMemory,
        300_000,
        0,  // 0 disables automatic compaction completely
        10, // ignored when raft_compact_bytes == 0
        2,
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let mut cli = cluster.replicas[&leader_id].client();
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "dis", "kv"))
        .unwrap();

    for i in 0..40u32 {
        cli.dict_put(
            dict.object_id,
            &[(format!("k-{i}").into_bytes(), vec![b'z'; 512])],
            true,
        )
        .unwrap();
    }
    let commit = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(commit, Duration::from_secs(10));

    // Allow multiple 25 ms reaper ticks to elapse.
    thread::sleep(Duration::from_millis(150));

    for (&nid, rep) in &cluster.replicas {
        assert_eq!(
            rep.raft.snapshot_index(),
            0,
            "node {nid} should not auto-compact when raft_compact_bytes == 0"
        );
    }
}

#[test]
fn estimated_snapshot_bytes_matches_encoded_snapshot_across_all_primitives() {
    use rvisor_infra_data::LockMode;

    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("start server")
        .spawn();
    let mut cli = DataClient::connect(server.bound_addr()).expect("connect");

    let (session_id, _) = cli.open_session(60_000, "est-sess").unwrap();
    let ring = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "est", "ring"))
        .unwrap();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "est", "queue"))
        .unwrap();
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "est", "dict"))
        .unwrap();
    let ctr = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "est", "ctr"))
        .unwrap();
    let lock = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "est", "lock"))
        .unwrap();
    let fut = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "est", "fut"))
        .unwrap();

    // Populate all primitives with durable mutations so they are logged in the snapshot.
    let item_a = vec![b'r'; 512];
    let item_b = vec![b'q'; 768];
    cli.ring_append_batch(
        ring.object_id,
        &[item_a.as_slice(), item_b.as_slice()],
        true,
    )
    .unwrap();
    let _ = cli
        .ring_fetch(ring.object_id, "reader-alpha", 0, 1, 64 * 1024, 0)
        .unwrap();

    cli.queue_put_batch(
        queue.object_id,
        &[item_a.as_slice(), item_b.as_slice()],
        true,
    )
    .unwrap();
    // Leave one item in-flight and one ready.
    let _ = cli
        .queue_get(queue.object_id, "worker-1", 1, 0, 30_000, false)
        .unwrap();

    cli.dict_put(
        dict.object_id,
        &[
            (b"k1".to_vec(), vec![b'd'; 1024]),
            (b"k2".to_vec(), vec![b'e'; 256]),
        ],
        true,
    )
    .unwrap();
    cli.dict_delete(dict.object_id, &[b"k2".as_slice()], true)
        .unwrap();

    cli.counter_add(ctr.object_id, 42, true).unwrap();
    cli.lock_acquire(lock.object_id, "holder-1", LockMode::Exclusive, 30_000, 0)
        .unwrap();
    cli.future_resolve(fut.object_id, fut.write_token, false, 0, b"resolved-body")
        .unwrap();
    let _ = cli
        .future_subscribe(fut.object_id, fut.read_token, "sub-1", 0)
        .unwrap();

    let est = svc.estimated_snapshot_bytes();
    let encoded = svc
        .encode_snapshot(42, LeaderTerm(3))
        .expect("encode snapshot");
    let actual = encoded.len();
    let diff = est.abs_diff(actual);
    assert!(
        diff <= 256,
        "estimated_snapshot_bytes ({est}) drifted too far from actual ({actual}), diff={diff}"
    );

    // Verify wire compatibility by restoring into a fresh DataService.
    let restored = DataService::in_memory();
    let (idx, term) = restored.restore_snapshot(&encoded).expect("restore");
    assert_eq!(idx, 42);
    assert_eq!(term, LeaderTerm(3));
    assert_eq!(restored.estimated_snapshot_bytes(), est);

    let _ = cli.close_session(session_id);
    drop(cli);
    drop(server);
}

#[test]
fn raft_auto_compaction_skips_oversized_state_without_churn_and_resumes_when_shrunk() {
    let max_snap_bytes: u64 = 8 * 1024 * 1024; // explicit 8 MiB ceiling for fast deterministic test
    let cluster = RaftDataCluster::start_3node_with_compact_and_max_snapshot(
        "auto-compact-oversized",
        WalDurability::InMemory,
        300_000,
        8 * 1024 * 1024, // 8 MiB byte trigger (triggers once live ring > max_snap_bytes)
        200,             // 200 entries trigger (fires after delete + small dict writes)
        8,               // 8 trailing entries
        max_snap_bytes,
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let initial_term = cluster.replicas[&leader_id].raft.leader_term();

    let mut cli = cluster.replicas[&leader_id].client();

    let mut ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "ovr", "big-ring");
    ring_req.max_bytes = 32 * 1024 * 1024;
    ring_req.capacity = 200_000;
    let ring = cli.create_or_open(&ring_req).unwrap();
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ovr", "small-kv"))
        .unwrap();

    // Push ~9.6 MiB into the ring (> max_snap_bytes = 8 MiB) in 64 KiB batches.
    let payload = vec![b'x'; 1024];
    let batch: Vec<&[u8]> = vec![payload.as_slice(); 64];
    for _ in 0..150u32 {
        cli.ring_append_batch(ring.object_id, &batch, true)
            .expect("ring append should succeed without leader churn");
    }

    let commit_big = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(commit_big, Duration::from_secs(30));

    // Confirm all 3 nodes report estimated_snapshot_bytes > max_snap_bytes.
    for (&nid, rep) in &cluster.replicas {
        let est = rep
            .raft
            .query_state(|sm| sm.service().estimated_snapshot_bytes())
            .expect("query_state");
        assert!(
            est as u64 > max_snap_bytes,
            "node {nid} expected est ({est}) > max_snap_bytes ({max_snap_bytes})"
        );
    }

    // Let multiple reaper ticks fire while live state exceeds max_snap_bytes and continue
    // issuing writes; leadership must stay completely stable (no spin-retry stalls/elections).
    for i in 0..10u32 {
        thread::sleep(Duration::from_millis(40));
        cli.dict_put(
            dict.object_id,
            &[(format!("probe-{i}").into_bytes(), b"ok".to_vec())],
            true,
        )
        .expect("probe write while oversized should not hit NotLeader");
    }

    assert_eq!(
        cluster.replicas[&leader_id].raft.leader_term(),
        initial_term,
        "leadership term must not churn while live state exceeds max_snap_bytes"
    );
    assert!(
        cluster.replicas[&leader_id].raft.is_leader(),
        "initial leader must remain leader"
    );

    // Now delete the oversized ring so live state shrinks well below max_snap_bytes.
    assert!(cli.delete_object(ring.object_id).unwrap());

    // Write enough small dict entries to exceed the 200-entry compaction trigger after the
    // oversized pre-check backoff (2s) elapses.
    for i in 0..80u32 {
        cli.dict_put(
            dict.object_id,
            &[(format!("after-{i:03}").into_bytes(), b"small".to_vec())],
            true,
        )
        .unwrap();
    }
    let commit_after = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(commit_after, Duration::from_secs(15));

    // Wait past the 2s pre-check backoff so automatic compaction resumes on all 3 nodes.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let all_compacted = cluster
            .replicas
            .values()
            .all(|rep| rep.raft.snapshot_index() >= commit_big);
        if all_compacted {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for auto-compaction to resume after state shrank below max_snap_bytes; snap_indices={:?}",
            cluster
                .replicas
                .iter()
                .map(|(&id, r)| (id, r.raft.snapshot_index(), r.raft.applied_index()))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(50));
    }

    // Verify data integrity of the remaining small dict after compaction.
    let got = cli
        .dict_get(dict.object_id, &[b"after-079".as_slice()], false)
        .unwrap();
    assert_eq!(
        got[0].as_ref().map(|it| it.value.as_slice()),
        Some(b"small".as_slice())
    );
}

/// Planned explicit leadership transfer (`RaftDataLog::transfer_leadership(Some(target_id), ...)`)
/// for node evacuation: target becomes leader, old leader steps down and redirects to target,
/// committed writes survive intact, and lock fencing tokens remain strictly monotonic (`t2 > t1`).
#[test]
fn raft_explicit_transfer_leadership_for_evacuation() {
    let cluster = RaftDataCluster::start_3node("explicit-transfer", WalDurability::InMemory, 1_000);
    let old_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");
    let target_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != old_leader_id)
        .expect("follower target");

    let mut old_cli = cluster.replicas[&old_leader_id].client();
    let ctr = old_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "evac", "hits"))
        .expect("create counter")
        .object_id;
    let lock_obj = old_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "evac", "lease"))
        .expect("create lock")
        .object_id;

    assert_eq!(old_cli.counter_add(ctr, 10, true).expect("counter_add"), 10);
    let g1 = old_cli
        .lock_acquire(lock_obj, "holder-1", LockMode::Exclusive, 5_000, 0)
        .expect("acquire lock on old leader");
    let t1 = g1.fencing_token;

    let transferred = cluster.replicas[&old_leader_id]
        .raft_log
        .transfer_leadership(Some(target_id), Duration::from_secs(2))
        .expect("transfer_leadership to explicit target");
    assert_eq!(transferred, target_id);

    // Wait briefly for target's leader status and ReadIndex barrier to settle.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if cluster.replicas[&target_id].raft_log.is_leader()
            && !cluster.replicas[&old_leader_id].raft_log.is_leader()
            && cluster.replicas[&target_id].raft_log.read_index().is_ok()
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        cluster.replicas[&target_id].raft_log.is_leader(),
        "target node {target_id} should be leader after transfer"
    );
    assert!(
        !cluster.replicas[&old_leader_id].raft_log.is_leader(),
        "old leader node {old_leader_id} should have stepped down"
    );

    // Old leader must reject writes with NotLeader pointing to target.
    let target_addr = cluster.replicas[&target_id].client_addr.clone();
    match old_cli.counter_add(ctr, 1, true) {
        Err(DataError::NotLeader { leader_addr, .. }) => {
            assert_eq!(leader_addr, target_addr);
        }
        other => panic!("expected NotLeader redirect to {target_addr}, got {other:?}"),
    }

    // New leader has all prior writes and accepts new writes & strictly monotonic lock leases.
    let mut target_cli = cluster.replicas[&target_id].client();
    assert_eq!(target_cli.counter_get(ctr, false).expect("counter_get"), 10);
    assert_eq!(
        target_cli
            .counter_add(ctr, 5, true)
            .expect("counter_add on target"),
        15
    );

    // Release or expire lock, then re-acquire on the new leader and assert t2 > t1.
    target_cli
        .lock_release(lock_obj, "holder-1", t1)
        .expect("release lock on new leader");
    let g2 = target_cli
        .lock_acquire(lock_obj, "holder-2", LockMode::Exclusive, 5_000, 0)
        .expect("acquire lock on new leader");
    let t2 = g2.fencing_token;
    assert!(
        t2 > t1,
        "fencing token must be strictly monotonic across transfer: t1={t1}, t2={t2}"
    );
}

/// End-to-end Raft §7 chunked `InstallSnapshot` above the legacy 31.75 MiB single-frame
/// `MAX_SNAPSHOT_BYTES` ceiling: write ~33 MiB of durable Ring + Dict state while node 3 is
/// stopped, compact the leader's Raft log (proving automatic compaction succeeds above 32 MiB
/// under `DEFAULT_RAFT_MAX_SNAPSHOT_BYTES`), restart node 3, verify chunked snapshot transfer
/// and exact payload recovery after transferring leadership to node 3.
#[test]
fn raft_chunked_install_snapshot_above_32mib_recovers_lagging_follower() {
    let mut cluster = RaftDataCluster::start_3node_full(
        "chunked-snap-33mib",
        WalDurability::Fdatasync,
        500_000,
        33 * 1024 * 1024, // 33 MiB auto-compact trigger (strictly > 31.75 MiB MAX_SNAPSHOT_BYTES)
        0,                // byte-only trigger
        0, // compact all the way to applied_index so lagging node must install snapshot
        DataServiceConfig::default().raft_max_snapshot_bytes,
        |rcfg| {
            // In unoptimized debug builds (especially 4-vCPU arm64 CI), encoding/restoring +
            // fdatasync'ing a 33 MiB snapshot (including `query_state` during `sync_from_log`)
            // can take ~10s; widen Raft election/quorum/op timeouts to avoid spurious elections
            // and timeouts while synchronous encoding runs.
            rcfg.election_timeout_min_ms = 12_000;
            rcfg.election_timeout_max_ms = 15_000;
            rcfg.check_quorum_timeout_ms = 20_000;
            rcfg.default_timeout = Duration::from_secs(30);
        },
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(45), None)
        .expect("initial leader");
    let lagging_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .expect("lagging follower");

    // Stop the lagging follower before writing >32 MiB of durable state.
    cluster.kill_node(lagging_id);

    let mut cli = cluster.replicas[&leader_id].client();
    let mut ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "chunked", "big-ring");
    ring_req.max_bytes = 64 * 1024 * 1024;
    ring_req.capacity = 10_000;
    let ring = cli.create_or_open(&ring_req).expect("create ring");
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "chunked", "kv"))
        .expect("create dict");

    // Commit the Dict entries BEFORE the Ring write loop so no in-flight proposals race
    // synchronous debug-build snapshot serialization once the final Ring batch crosses 33 MiB.
    let dict_entries: Vec<(Vec<u8>, Vec<u8>)> = (0..32u32)
        .map(|i| {
            (
                format!("chunked-key-{i:02}").into_bytes(),
                format!("chunked-val-{i:02}-payload").into_bytes(),
            )
        })
        .collect();
    cli.dict_put(dict.object_id, &dict_entries, true)
        .expect("dict_put");

    // Write 66 batches x 16 items x 32 KiB = 33 MiB inline (< 64 KiB blob spill threshold),
    // strictly exceeding legacy MAX_SNAPSHOT_BYTES (31.75 MiB). Batches 0..64 (~32.5 MiB) stay
    // strictly below the 33 MiB auto-compaction trigger; ONLY the final batch (65) crosses it,
    // so `ring_append_batch` returns cleanly before synchronous snapshot encoding begins.
    const BATCHES: usize = 66;
    const ITEMS_PER_BATCH: usize = 16;
    const ITEM_LEN: usize = 32 * 1024;
    const TOTAL_ITEMS: usize = BATCHES * ITEMS_PER_BATCH;

    let mut item_bufs: Vec<Vec<u8>> = Vec::with_capacity(ITEMS_PER_BATCH);
    for b in 0..BATCHES {
        item_bufs.clear();
        for j in 0..ITEMS_PER_BATCH {
            let seq = (b * ITEMS_PER_BATCH + j) as u64;
            let fill = ((seq % 251) as u8).wrapping_add(1);
            let mut buf = vec![fill; ITEM_LEN];
            buf[..8].copy_from_slice(&seq.to_le_bytes());
            buf[ITEM_LEN - 8..].copy_from_slice(&(!seq).to_le_bytes());
            item_bufs.push(buf);
        }
        let slices: Vec<&[u8]> = item_bufs.iter().map(Vec::as_slice).collect();
        cli.ring_append_batch(ring.object_id, &slices, true)
            .expect("ring_append_batch");
    }

    let commit_idx = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(commit_idx, Duration::from_secs(45));

    // Confirm leader snapshot estimate strictly exceeds legacy MAX_SNAPSHOT_BYTES (31.75 MiB).
    let leader_est = cluster.replicas[&leader_id]
        .raft
        .query_state(|sm| sm.service().estimated_snapshot_bytes())
        .expect("query_state");
    assert!(
        leader_est > rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES,
        "expected leader estimated_snapshot_bytes ({leader_est}) > MAX_SNAPSHOT_BYTES ({})",
        rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES
    );

    // Wait for automatic compaction on both live voters to succeed above 31.75 MiB so whichever
    // voter leads when the lagging follower restarts must stream the >32 MiB chunked snapshot.
    // Auto-compaction fires only once the 66th batch (>= 33 MiB) has been applied, so
    // `snapshot_index` is guaranteed to cover all 33 MiB (> MAX_SNAPSHOT_BYTES = 31.75 MiB).
    let min_oversized_snap_idx = commit_idx;
    let compact_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let all_live_compacted = cluster
            .replicas
            .iter()
            .filter(|&(&id, _)| id != lagging_id)
            .all(|(_, rep)| rep.raft.snapshot_index() >= min_oversized_snap_idx);
        if all_live_compacted {
            break;
        }
        assert!(
            Instant::now() < compact_deadline,
            "timed out waiting for >32 MiB auto-compaction on live replicas; snaps={:?} min_snap={min_oversized_snap_idx} commit={commit_idx}",
            cluster
                .replicas
                .iter()
                .filter(|&(&id, _)| id != lagging_id)
                .map(|(&id, r)| (id, r.raft.snapshot_index()))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(50));
    }
    let leader_snap_idx = cluster
        .replicas
        .iter()
        .filter(|&(&id, _)| id != lagging_id)
        .map(|(_, rep)| rep.raft.snapshot_index())
        .min()
        .expect("live replicas");
    assert!(leader_snap_idx >= min_oversized_snap_idx);

    // Restart the lagging follower: because the leader's log is compacted past the follower's
    // log, the leader must stream the >32 MiB snapshot via Raft §7 chunked InstallSnapshot.
    cluster.restart_node(lagging_id);

    let catchup_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let rep = &cluster.replicas[&lagging_id];
        if rep.raft.applied_index() >= commit_idx && rep.raft.snapshot_index() >= leader_snap_idx {
            break;
        }
        assert!(
            Instant::now() < catchup_deadline,
            "timed out waiting for lagging node {lagging_id} to install >32 MiB chunked snapshot; applied={} snap={} target_commit={commit_idx} leader_snap={leader_snap_idx}",
            rep.raft.applied_index(),
            rep.raft.snapshot_index()
        );
        thread::sleep(Duration::from_millis(50));
    }

    // Verify stale reads on the recovered follower before leadership transfer.
    let mut lagging_cli = cluster.replicas[&lagging_id].client();
    let stale_keys: Vec<&[u8]> = dict_entries.iter().map(|(k, _)| k.as_slice()).collect();
    let stale_got = lagging_cli
        .dict_get(dict.object_id, &stale_keys, true)
        .expect("stale dict_get on recovered follower");
    assert_eq!(stale_got.len(), dict_entries.len());
    for (i, ((_, expected_val), got)) in dict_entries.iter().zip(stale_got.iter()).enumerate() {
        assert_eq!(
            got.as_ref().map(|it| it.value.as_slice()),
            Some(expected_val.as_slice()),
            "stale dict value mismatch at index {i}"
        );
    }

    // Transfer leadership to the recovered follower and verify linearizable reads across all
    // 33 MiB of Ring payloads and all Dict entries. Query the current leader dynamically in case
    // leadership rotated between the live voters during 33 MiB debug-build compaction.
    let current_leader = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("current leader before transfer");
    if current_leader != lagging_id {
        let transferred = cluster.replicas[&current_leader]
            .raft_log
            .transfer_leadership(Some(lagging_id), Duration::from_secs(30))
            .expect("transfer leadership to recovered follower");
        assert_eq!(transferred, lagging_id);
    }

    let leader_deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < leader_deadline {
        if cluster.replicas[&lagging_id].raft_log.is_leader()
            && cluster.replicas[&lagging_id].raft_log.read_index().is_ok()
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        cluster.replicas[&lagging_id].raft_log.is_leader(),
        "recovered node {lagging_id} should be leader after transfer"
    );

    // Linearizable Dict verification.
    let lin_got = lagging_cli
        .dict_get(dict.object_id, &stale_keys, false)
        .expect("linearizable dict_get on new leader");
    for (i, ((_, expected_val), got)) in dict_entries.iter().zip(lin_got.iter()).enumerate() {
        assert_eq!(
            got.as_ref().map(|it| it.value.as_slice()),
            Some(expected_val.as_slice()),
            "linearizable dict value mismatch at index {i}"
        );
    }

    // Linearizable Ring stats + full payload verification.
    let stats = lagging_cli
        .ring_stats(ring.object_id)
        .expect("ring_stats on new leader");
    assert_eq!(stats.len, TOTAL_ITEMS as u64);
    assert_eq!(stats.total_bytes, (TOTAL_ITEMS * ITEM_LEN) as u64);

    let mut verified = 0usize;
    let mut next_seq = 0u64;
    while verified < TOTAL_ITEMS {
        let fetched = lagging_cli
            .ring_fetch(
                ring.object_id,
                "verify-chunked-reader",
                next_seq,
                64,
                4 * 1024 * 1024,
                0,
            )
            .expect("ring_fetch on new leader");
        assert!(
            !fetched.items.is_empty(),
            "ring_fetch returned empty at verified={verified}/{TOTAL_ITEMS}"
        );
        for item in fetched.items {
            let seq = verified as u64;
            assert_eq!(item.seq, seq, "unexpected ring seq");
            assert_eq!(item.payload.len(), ITEM_LEN, "item {seq} length mismatch");
            let fill = ((seq % 251) as u8).wrapping_add(1);
            assert_eq!(&item.payload[..8], &seq.to_le_bytes());
            assert_eq!(&item.payload[ITEM_LEN - 8..], &(!seq).to_le_bytes());
            assert!(
                item.payload[8..ITEM_LEN - 8].iter().all(|&b| b == fill),
                "item {seq} interior payload corrupted"
            );
            verified += 1;
            next_seq = item.seq + 1;
        }
    }
    assert_eq!(verified, TOTAL_ITEMS);
}

/// Off-loop async Raft snapshot concurrency test (`StateMachine::begin_async_snapshot`):
/// write >32 MiB of durable Ring state while node 3 is stopped, then trigger `compact_up_to`
/// while a concurrent client thread continuously executes durable `dict_put` + linearizable
/// `dict_get(..., false)` under normal election timeouts (1.5s–2.5s).
///
/// Proves that >32 MiB snapshot encoding, CRC32C, and `raft.snap` fsync run off the Raft actor
/// loop without stalling heartbeats/proposals (zero `NotLeader`/`Timeout` errors, zero leader
/// term changes), and that restarting node 3 recovers both the >32 MiB chunked snapshot and
/// every concurrent `dict_put` committed during/after compaction.
#[test]
fn raft_off_loop_async_snapshot_above_32mib_keeps_leader_responsive_under_concurrent_writes() {
    let mut cluster = RaftDataCluster::start_3node_full(
        "async-snap-33mib-concurrent",
        WalDurability::Fdatasync,
        600_000,
        0, // disable auto-compact so we trigger compaction deterministically during concurrent load
        0,
        0,
        DataServiceConfig::default().raft_max_snapshot_bytes,
        |rcfg| {
            // Moderate election timeouts (strictly shorter than a ~10s synchronous 33 MiB debug
            // encode on 4-vCPU arm64 CI, while allowing normal disk fdatasync jitter): if >32 MiB
            // snapshot encoding ran synchronously on the Raft actor thread, heartbeats would stall
            // and trigger elections. `default_timeout` covers `compact_up_to` waiting for the
            // off-loop encode + fdatasync + rename on contended debug arm64 runners.
            rcfg.election_timeout_min_ms = 2_500;
            rcfg.election_timeout_max_ms = 4_000;
            rcfg.check_quorum_timeout_ms = 8_000;
            rcfg.default_timeout = Duration::from_secs(30);
        },
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(15), None)
        .expect("initial leader");
    let live_follower_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .expect("live follower");
    let lagging_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id && id != live_follower_id)
        .expect("lagging follower");

    cluster.kill_node(lagging_id);

    let mut cli = cluster.replicas[&leader_id].client();
    let mut ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "async33", "big-ring");
    ring_req.max_bytes = 64 * 1024 * 1024;
    ring_req.capacity = 10_000;
    let ring = cli.create_or_open(&ring_req).expect("create ring");
    let dict = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "async33", "kv"))
        .expect("create dict");

    // Populate 33 MiB of Ring state (> 31.75 MiB legacy MAX_SNAPSHOT_BYTES).
    const BATCHES: usize = 66;
    const ITEMS_PER_BATCH: usize = 16;
    const ITEM_LEN: usize = 32 * 1024;
    const TOTAL_ITEMS: usize = BATCHES * ITEMS_PER_BATCH;

    let mut item_bufs: Vec<Vec<u8>> = Vec::with_capacity(ITEMS_PER_BATCH);
    for b in 0..BATCHES {
        item_bufs.clear();
        for j in 0..ITEMS_PER_BATCH {
            let seq = (b * ITEMS_PER_BATCH + j) as u64;
            let fill = ((seq % 251) as u8).wrapping_add(1);
            let mut buf = vec![fill; ITEM_LEN];
            buf[..8].copy_from_slice(&seq.to_le_bytes());
            buf[ITEM_LEN - 8..].copy_from_slice(&(!seq).to_le_bytes());
            item_bufs.push(buf);
        }
        let slices: Vec<&[u8]> = item_bufs.iter().map(Vec::as_slice).collect();
        cli.ring_append_batch(ring.object_id, &slices, true)
            .expect("ring_append_batch");
    }

    let compact_target = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(compact_target, Duration::from_secs(30));

    let leader_est = cluster.replicas[&leader_id]
        .raft
        .query_state(|sm| sm.service().estimated_snapshot_bytes())
        .expect("query_state");
    assert!(
        leader_est > rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES,
        "expected leader estimated_snapshot_bytes ({leader_est}) > MAX_SNAPSHOT_BYTES ({})",
        rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES
    );

    let initial_term = cluster.replicas[&leader_id].raft.leader_term();

    // Spawn concurrent client thread issuing durable `dict_put` + linearizable `dict_get(..., false)`
    // continuously across the entire >32 MiB off-loop compaction window.
    let stop_flag = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_flag);
    let leader_addr = cluster.replicas[&leader_id].client_addr.clone();
    let dict_oid = dict.object_id;
    let worker = thread::spawn(move || -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut wcli = DataClient::connect_str(&leader_addr).expect("worker connect leader");
        let mut written = Vec::new();
        let mut i = 0u64;
        while !worker_stop.load(Ordering::Relaxed) || i < 10 {
            let key = format!("conc-k-{i:06}").into_bytes();
            let val = format!("conc-v-{i:06}-during-async-snap").into_bytes();
            wcli.dict_put(dict_oid, &[(key.clone(), val.clone())], true)
                .unwrap_or_else(|e| {
                    panic!("concurrent dict_put #{i} failed during >32 MiB compaction: {e:?}")
                });
            let got = wcli
                .dict_get(dict_oid, &[key.as_slice()], false)
                .unwrap_or_else(|e| {
                    panic!(
                        "concurrent linearizable dict_get #{i} failed during >32 MiB compaction: {e:?}"
                    )
                });
            assert_eq!(
                got[0].as_ref().map(|it| it.value.as_slice()),
                Some(val.as_slice()),
                "linearizable dict_get mismatch at #{i}"
            );
            written.push((key, val));
            i += 1;
        }
        written
    });

    // Trigger >32 MiB off-loop compaction on both live voters while concurrent writes/reads run.
    let leader_raft = Arc::clone(&cluster.replicas[&leader_id].raft);
    let follower_raft = Arc::clone(&cluster.replicas[&live_follower_id].raft);
    let compact_follower = thread::spawn(move || {
        follower_raft
            .compact_up_to(compact_target)
            .expect("follower >32 MiB compact_up_to");
    });
    leader_raft
        .compact_up_to(compact_target)
        .expect("leader >32 MiB compact_up_to");
    compact_follower.join().expect("follower compact thread");

    stop_flag.store(true, Ordering::Relaxed);
    let concurrent_writes = worker.join().expect("concurrent worker thread");
    assert!(
        concurrent_writes.len() >= 10,
        "expected >= 10 concurrent dict writes during compaction, got {}",
        concurrent_writes.len()
    );

    // Verify zero leadership loss and zero leader term change throughout >32 MiB compaction.
    assert!(
        cluster.replicas[&leader_id].raft.is_leader(),
        "leader {leader_id} lost leadership during >32 MiB off-loop compaction"
    );
    assert_eq!(
        cluster.replicas[&leader_id].raft.leader_term(),
        initial_term,
        "leader term changed during >32 MiB off-loop compaction"
    );
    assert!(
        cluster.replicas[&leader_id].raft.snapshot_index() >= compact_target,
        "leader snapshot_index did not advance to {compact_target}"
    );

    // Also verify `RaftDataLog::state_snapshot()` off-loop encode path directly.
    let (snap_idx, snap_bytes) = cluster.replicas[&leader_id]
        .raft_log
        .state_snapshot()
        .expect("state_snapshot")
        .expect("snapshot present");
    assert!(snap_idx >= compact_target);
    assert!(
        snap_bytes.len() > rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES,
        "expected off-loop state_snapshot ({} bytes) > MAX_SNAPSHOT_BYTES",
        snap_bytes.len()
    );

    // Write one final post-compaction tail key, then restart lagging node 3 and verify it recovers
    // BOTH the >32 MiB chunked snapshot AND every concurrent/post-compaction Dict write.
    let tail_key = b"post-compact-tail".to_vec();
    let tail_val = b"tail-ok".to_vec();
    cli.dict_put(
        dict.object_id,
        &[(tail_key.clone(), tail_val.clone())],
        true,
    )
    .expect("post-compaction dict_put");
    let final_commit = cluster.replicas[&leader_id].raft.commit_index();

    cluster.restart_node(lagging_id);
    let catchup_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let rep = &cluster.replicas[&lagging_id];
        if rep.raft.applied_index() >= final_commit && rep.raft.snapshot_index() >= compact_target {
            break;
        }
        assert!(
            Instant::now() < catchup_deadline,
            "timed out waiting for lagging node {lagging_id} to catch up; applied={} snap={} target_commit={final_commit} compact_target={compact_target}",
            rep.raft.applied_index(),
            rep.raft.snapshot_index()
        );
        thread::sleep(Duration::from_millis(50));
    }

    // Transfer leadership to the recovered follower and verify linearizable reads across all
    // 33 MiB of Ring data + all concurrent Dict writes + tail key.
    let transferred = cluster.replicas[&leader_id]
        .raft_log
        .transfer_leadership(Some(lagging_id), Duration::from_secs(15))
        .expect("transfer leadership to recovered follower");
    assert_eq!(transferred, lagging_id);

    let leader_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < leader_deadline {
        if cluster.replicas[&lagging_id].raft_log.is_leader()
            && cluster.replicas[&lagging_id].raft_log.read_index().is_ok()
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(cluster.replicas[&lagging_id].raft_log.is_leader());

    let mut recovered_cli = cluster.replicas[&lagging_id].client();
    let stats = recovered_cli
        .ring_stats(ring.object_id)
        .expect("ring_stats on recovered leader");
    assert_eq!(stats.len, TOTAL_ITEMS as u64);
    assert_eq!(stats.total_bytes, (TOTAL_ITEMS * ITEM_LEN) as u64);

    // Spot-check first, middle, and last Ring items.
    for &seq in &[0u64, (TOTAL_ITEMS / 2) as u64, (TOTAL_ITEMS - 1) as u64] {
        let fetched = recovered_cli
            .ring_fetch(ring.object_id, "verify-async", seq, 1, 64 * 1024, 0)
            .expect("ring_fetch spot check");
        assert_eq!(fetched.items.len(), 1);
        let item = &fetched.items[0];
        assert_eq!(item.seq, seq);
        assert_eq!(item.payload.len(), ITEM_LEN);
        assert_eq!(&item.payload[..8], &seq.to_le_bytes());
        assert_eq!(&item.payload[ITEM_LEN - 8..], &(!seq).to_le_bytes());
    }

    // Verify EVERY concurrent dict_put + post-compaction tail key on the recovered leader.
    for chunk in concurrent_writes.chunks(64) {
        let keys: Vec<&[u8]> = chunk.iter().map(|(k, _)| k.as_slice()).collect();
        let got = recovered_cli
            .dict_get(dict.object_id, &keys, false)
            .expect("linearizable dict_get on recovered leader");
        for ((k, expected_v), got_item) in chunk.iter().zip(got.iter()) {
            assert_eq!(
                got_item.as_ref().map(|it| it.value.as_slice()),
                Some(expected_v.as_slice()),
                "missing or mismatched concurrent key {:?}",
                String::from_utf8_lossy(k)
            );
        }
    }
    let tail_got = recovered_cli
        .dict_get(dict.object_id, &[tail_key.as_slice()], false)
        .expect("tail dict_get");
    assert_eq!(
        tail_got[0].as_ref().map(|it| it.value.as_slice()),
        Some(tail_val.as_slice())
    );
}

fn decode_queue_stats_body(body: &[u8]) -> QueueStatsResp {
    let mut r = BinReader::new(body);
    let resp = QueueStatsResp {
        queued: r.read_u64().unwrap(),
        in_flight: r.read_u64().unwrap(),
        total_enqueued: r.read_u64().unwrap(),
        total_acked: r.read_u64().unwrap(),
        total_redelivered: r.read_u64().unwrap(),
        single_reader: r.read_u8().unwrap() != 0,
        oldest_queued_age: r.read_opt_u64().unwrap().map(Duration::from_millis),
        total_expired: r.read_u64().unwrap(),
    };
    r.finish().unwrap();
    resp
}

fn stale_queue_stats(c: &mut DataClient, object_id: u64) -> QueueStatsResp {
    let hdr = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: FLAG_STALE_OK,
        opcode: Opcode::QueueStats as u16,
        status: 0,
        stream_id: 11,
        payload_len: 8,
    };
    let mut raw = hdr.encode().to_vec();
    raw.extend_from_slice(&object_id.to_le_bytes());
    c.write_raw_bytes(&raw).expect("write stale QueueStats");
    let (resp_hdr, body) = c
        .read_raw_unvalidated()
        .expect("read stale QueueStats")
        .expect("non-eof");
    assert_eq!(resp_hdr.status, 0, "stale QueueStats failed");
    decode_queue_stats_body(&body)
}

fn sm_queue_stats(sm: &DataRaftStateMachine, object_id: u64) -> QueueStatsResp {
    let mut out = BinWriter::new();
    let (res, _) = sm.service().dispatch_frame(
        Opcode::QueueStats,
        0,
        1,
        object_id.to_le_bytes().to_vec(),
        &mut out,
    );
    res.expect("state machine QueueStats");
    decode_queue_stats_body(out.as_slice())
}

#[test]
fn raft_3node_queue_max_wait_failover_preserves_expiry_and_replicates_drops() {
    let mut cluster =
        RaftDataCluster::start_3node("queue-max-wait-failover", WalDurability::Fdatasync, 50_000);
    let old_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");

    let mut cli = cluster.replicas[&old_leader_id].client();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "app", "mw"))
        .unwrap()
        .object_id;

    // Put two messages with max_wait_ms = 1_000 (expire at 51_000) and one unlimited message.
    cli.queue_put_batch_with_max_wait(
        queue,
        &[b"exp-1".as_slice(), b"exp-2".as_slice()],
        1_000,
        true,
    )
    .unwrap();
    cli.queue_put_batch_with_max_wait(queue, &[b"keep".as_slice()], 0, true)
        .unwrap();

    // Advance 700 ms (before expiry at 51_000), then kill the leader.
    cluster.clock.advance_ms(700);
    let st = cli.queue_stats(queue).unwrap();
    assert_eq!((st.queued, st.total_expired), (3, 0));

    drop(cli);
    cluster.kill_node(old_leader_id);
    let new_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), Some(old_leader_id))
        .expect("new leader elected");

    let mut cli = cluster.replicas[&new_leader_id].client();
    let st = cli.queue_stats(queue).unwrap();
    assert_eq!((st.queued, st.total_expired), (3, 0));

    // Advance only 300 ms more to reach the original 51_000 expiry (NOT restarted from 50_700!).
    cluster.clock.advance_ms(300);
    let st = cli.queue_stats(queue).unwrap();
    assert_eq!((st.queued, st.total_expired), (1, 2));

    // Wait for background tick on the leader to commit WAL_CMD_QUEUE_EXPIRE_SEQS BEFORE any
    // durable get/put/ack could piggyback it, so the replicated state machine drops exp-1/exp-2
    // strictly via tick_reaper while "keep" remains queued.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let sm_st = cluster.replicas[&new_leader_id]
            .raft
            .query_state(move |sm| sm_queue_stats(sm, queue))
            .expect("query_state");
        if sm_st.queued == 1 && sm_st.total_expired == 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "replicated state machine did not drop expired messages after tick: {sm_st:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Only "keep" is delivered; exp-1 and exp-2 are never delivered.
    let got = cli.queue_get(queue, "c1", 10, 0, 500, true).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].payload, b"keep");

    // Both leader and replicated state machine count each expired message once (no double count).
    let st = cli.queue_stats(queue).unwrap();
    assert_eq!((st.queued, st.total_acked, st.total_expired), (0, 1, 2));
    let sm_final = cluster.replicas[&new_leader_id]
        .raft
        .query_state(move |sm| sm_queue_stats(sm, queue))
        .expect("query_state final");
    assert_eq!(
        (
            sm_final.queued,
            sm_final.total_acked,
            sm_final.total_expired
        ),
        (0, 1, 2)
    );
}

#[test]
fn raft_3node_queue_max_wait_uncommitted_local_expiry_on_leader_death_and_stale_follower() {
    let mut cluster = RaftDataCluster::start_3node(
        "queue-max-wait-uncommitted",
        WalDurability::Fdatasync,
        60_000,
    );
    let old_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");

    let mut cli = cluster.replicas[&old_leader_id].client();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "app", "mw-die"))
        .unwrap()
        .object_id;

    cli.queue_put_batch_with_max_wait(queue, &[b"e1".as_slice(), b"e2".as_slice()], 500, true)
        .unwrap();
    cli.queue_put_batch_with_max_wait(queue, &[b"survive".as_slice()], 0, true)
        .unwrap();
    let put_commit = cluster.replicas[&old_leader_id].raft.commit_index();
    cluster.wait_all_applied(put_commit, Duration::from_secs(5));

    // Check follower FLAG_STALE_OK before expiry.
    let followers: Vec<NodeId> = cluster
        .replicas
        .keys()
        .copied()
        .filter(|&id| id != old_leader_id)
        .collect();
    assert_eq!(followers.len(), 2);
    {
        let mut fcli = cluster.replicas[&followers[0]].client();
        let fst = stale_queue_stats(&mut fcli, queue);
        assert_eq!((fst.queued, fst.total_expired), (3, 0));
    }

    // Kill both followers so the old leader has no quorum and CANNOT commit any
    // WAL_CMD_QUEUE_EXPIRE_SEQS record.
    for &fid in &followers {
        cluster.kill_node(fid);
    }

    // Advance past the 500 ms wait and expire e1/e2 locally on the old leader via FLAG_STALE_OK.
    cluster.clock.set_ms(60_500);
    let local_st = stale_queue_stats(&mut cli, queue);
    assert_eq!((local_st.queued, local_st.total_expired), (1, 2));

    // Confirm the replicated state machine STILL holds all 3 messages (expiry not committed).
    let sm_before = cluster.replicas[&old_leader_id]
        .raft
        .query_state(move |sm| sm_queue_stats(sm, queue))
        .expect("query_state before leader death");
    assert_eq!((sm_before.queued, sm_before.total_expired), (3, 0));

    // Kill the old leader before its expiry record can ever commit, and restart the two followers.
    drop(cli);
    cluster.kill_node(old_leader_id);
    for &fid in &followers {
        cluster.restart_node(fid);
    }

    let new_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), Some(old_leader_id))
        .expect("new leader elected from restarted followers");
    let survivor_follower_id = followers
        .iter()
        .copied()
        .find(|&id| id != new_leader_id)
        .unwrap();

    // New leader restores e1/e2 with their original expire_at_ms (60_500), immediately treats
    // them as expired, and counts each once (total_expired == 2).
    let mut new_cli = cluster.replicas[&new_leader_id].client();
    let st = new_cli.queue_stats(queue).unwrap();
    assert_eq!((st.queued, st.total_expired), (1, 2));

    // Wait for background tick on the new leader to replicate WAL_CMD_QUEUE_EXPIRE_SEQS to both
    // the leader's and follower's state machines.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let l_sm = cluster.replicas[&new_leader_id]
            .raft
            .query_state(move |sm| sm_queue_stats(sm, queue))
            .expect("leader query_state");
        let f_sm = cluster.replicas[&survivor_follower_id]
            .raft
            .query_state(move |sm| sm_queue_stats(sm, queue))
            .expect("follower query_state");
        if l_sm.queued == 1
            && l_sm.total_expired == 2
            && f_sm.queued == 1
            && f_sm.total_expired == 2
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "state machines did not converge after tick: leader={l_sm:?} follower={f_sm:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Neither leader nor FLAG_STALE_OK follower double-counts after the drop record commits.
    let st_after = new_cli.queue_stats(queue).unwrap();
    assert_eq!((st_after.queued, st_after.total_expired), (1, 2));
    let mut fcli = cluster.replicas[&survivor_follower_id].client();
    let fst_after = stale_queue_stats(&mut fcli, queue);
    assert_eq!((fst_after.queued, fst_after.total_expired), (1, 2));

    // Only "survive" is delivered.
    let got = new_cli.queue_get(queue, "c1", 10, 0, 500, true).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].payload, b"survive");
}

#[test]
fn raft_lock_wait_expiry_returns_lock_contended_and_proposal_timeout_returns_timeout() {
    use rvisor_infra_data::{FLAG_DURABLE, StatusCode};

    let mut cluster = RaftDataCluster::start_3node_configured(
        "lock-wait-vs-propose-timeout",
        WalDurability::InMemory,
        10_000,
        |rcfg| {
            rcfg.default_timeout = Duration::from_millis(1000);
            rcfg.check_quorum_timeout_ms = 10_000;
        },
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader elected");
    let mut cli = cluster.replicas[&leader_id].client();

    let send_raw_lock_acquire = |c: &mut DataClient,
                                 object_id: u64,
                                 holder_id: &str,
                                 mode: LockMode,
                                 ttl_ms: u64,
                                 wait_ms: u32|
     -> (RawFrameHeader, Vec<u8>) {
        let mut w = BinWriter::new();
        w.write_u64(object_id);
        w.write_str(holder_id);
        w.write_u8(mode as u8);
        w.write_u64(ttl_ms);
        w.write_u32(wait_ms);
        c.send_pipelined(Opcode::LockAcquire, FLAG_DURABLE, w.as_slice())
            .expect("send raw LockAcquire");
        c.flush().expect("flush raw LockAcquire");
        c.read_raw_unvalidated()
            .expect("read raw LockAcquire reply")
            .expect("expected raw reply frame")
    };

    // 1. Wait expiry on 3-node Raft leader returns LockContended (status 7), and the original
    //    holder keeps the lock afterwards (verified across Lock, RLock, and RWLock).
    let lk = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "raft-lock",
            "excl",
        ))
        .unwrap();
    let held = cli
        .lock_acquire(lk.object_id, "holder-a", LockMode::Exclusive, 60_000, 0)
        .unwrap();

    let err = cli
        .lock_acquire(lk.object_id, "holder-b", LockMode::Exclusive, 60_000, 35)
        .unwrap_err();
    assert_eq!(err.status_code(), StatusCode::LockContended);
    assert!(!err.outcome_unknown());
    assert!(
        matches!(
            err,
            DataError::LockContended { current_token, .. } if current_token == held.fencing_token
        ),
        "expected LockContended on Raft leader wait expiry, got {err:?}"
    );
    let (raw_hdr, _) = send_raw_lock_acquire(
        &mut cli,
        lk.object_id,
        "holder-raw",
        LockMode::Exclusive,
        60_000,
        25,
    );
    assert_eq!(raw_hdr.status, StatusCode::LockContended as u16);

    // Original holder MUST still hold the lock cleanly.
    let chk = cli
        .lock_check(lk.object_id, "holder-a", held.fencing_token)
        .expect("holder-a must still hold lock after waiter's wait expired");
    assert_eq!(chk.fencing_token, held.fencing_token);

    // RLock and RWLock wait expiry on Raft leader also return LockContended (status 7).
    let rlk = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RLock,
            "raft-lock",
            "reent",
        ))
        .unwrap();
    let r_held = cli
        .lock_acquire(rlk.object_id, "r-a", LockMode::Reentrant, 60_000, 0)
        .unwrap();
    let r_err = cli
        .lock_acquire(rlk.object_id, "r-b", LockMode::Reentrant, 60_000, 30)
        .unwrap_err();
    assert_eq!(r_err.status_code(), StatusCode::LockContended);
    assert!(!r_err.outcome_unknown());
    assert!(matches!(
        r_err,
        DataError::LockContended { current_token, .. } if current_token == r_held.fencing_token
    ));

    let rw = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RWLock,
            "raft-lock",
            "rw",
        ))
        .unwrap();
    let rw_held = cli
        .lock_acquire(rw.object_id, "reader-a", LockMode::Shared, 60_000, 0)
        .unwrap();
    let rw_err = cli
        .lock_acquire(rw.object_id, "writer-b", LockMode::Exclusive, 60_000, 30)
        .unwrap_err();
    assert_eq!(rw_err.status_code(), StatusCode::LockContended);
    assert!(!rw_err.outcome_unknown());
    assert!(matches!(
        rw_err,
        DataError::LockContended { current_token, .. } if current_token == rw_held.fencing_token
    ));

    // Release Lock so it is uncontended before forcing a proposal timeout.
    cli.lock_release(lk.object_id, "holder-a", held.fencing_token)
        .unwrap();

    // 2. Kill both followers so the leader loses quorum while still believing it leads
    //    (check_quorum_timeout_ms = 10s >> default_timeout = 1s). An uncontended LockAcquire
    //    now proposes to Raft and times out -> MUST return ambiguous status 16 (Timeout).
    let followers: Vec<NodeId> = cluster
        .replicas
        .keys()
        .copied()
        .filter(|&id| id != leader_id)
        .collect();
    assert_eq!(followers.len(), 2);
    for fid in followers {
        cluster.kill_node(fid);
    }

    let prop_err = cli
        .lock_acquire(lk.object_id, "holder-c", LockMode::Exclusive, 60_000, 0)
        .unwrap_err();
    assert_eq!(
        prop_err.status_code(),
        StatusCode::Timeout,
        "expected status 16 (Timeout) on Raft proposal timeout, got {prop_err:?}"
    );
    assert!(prop_err.outcome_unknown());

    let (raw_to_hdr, _) = send_raw_lock_acquire(
        &mut cli,
        lk.object_id,
        "holder-d",
        LockMode::Exclusive,
        60_000,
        0,
    );
    assert_eq!(
        raw_to_hdr.status,
        StatusCode::Timeout as u16,
        "expected raw status 16 (Timeout) on Raft proposal timeout"
    );
}

#[test]
fn raft_3node_dict_scan_leader_follower_stale_and_no_log_append() {
    let cluster = RaftDataCluster::start_3node("dict-scan", WalDurability::Fdatasync, 50_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let leader_addr = cluster.replicas[&leader_id].client_addr.clone();
    let follower_id = *cluster
        .replicas
        .keys()
        .find(|&&id| id != leader_id)
        .expect("follower");

    let mut leader_cli = cluster.replicas[&leader_id].client();
    let mut follower_cli = cluster.replicas[&follower_id].client();

    let dict = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "raft", "scan"))
        .unwrap();
    let mut expected: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut to_delete: Vec<Vec<u8>> = Vec::new();
    for i in 0..50u32 {
        let prefix = if i % 2 == 0 { "a/" } else { "b/" };
        let k = format!("{prefix}{i:03}").into_bytes();
        let v = format!("raft-value-{i:03}-0123456789abcdef0123456789").into_bytes();
        leader_cli
            .dict_put(dict.object_id, &[(k.as_slice(), v.as_slice())], true)
            .unwrap();
        if i % 5 == 0 {
            to_delete.push(k);
        } else {
            expected.push((k, v));
        }
    }
    leader_cli
        .dict_delete(dict.object_id, &to_delete, true)
        .unwrap();
    expected.sort_by(|a, b| a.0.cmp(&b.0));

    let commit_before = cluster.replicas[&leader_id].raft.commit_index();
    let applied_before = cluster.replicas[&leader_id].raft.applied_index();
    cluster.wait_all_applied(commit_before, Duration::from_secs(30));

    // Helper to walk all pages on a given client.
    let walk = |cli: &mut DataClient, stale_ok: bool| -> Vec<(Vec<u8>, u64, Vec<u8>)> {
        let mut out = Vec::new();
        let mut after: Option<Vec<u8>> = None;
        loop {
            let page = cli
                .dict_scan(dict.object_id, b"", after.as_deref(), 15, 20, stale_ok)
                .expect("dict_scan");
            assert_eq!(page.live_len, expected.len() as u64);
            for e in &page.entries {
                out.push((e.key.clone(), e.value_len, e.preview.clone()));
            }
            if page.done {
                break;
            }
            after = Some(page.entries.last().unwrap().key.clone());
        }
        out
    };

    // 1. Leader serves non-stale DictScan.
    let leader_rows = walk(&mut leader_cli, false);
    assert_eq!(leader_rows.len(), expected.len());
    for ((got_k, got_len, got_prev), (exp_k, exp_v)) in leader_rows.iter().zip(&expected) {
        assert_eq!(got_k, exp_k);
        assert_eq!(*got_len, exp_v.len() as u64);
        assert_eq!(got_prev.as_slice(), &exp_v[..20]);
    }

    // 2. Follower rejects non-stale DictScan with NotLeader naming the leader.
    let err = follower_cli
        .dict_scan(dict.object_id, b"", None, 15, 20, false)
        .unwrap_err();
    assert!(
        matches!(err, DataError::NotLeader { leader_addr: ref hint, .. } if hint == &leader_addr),
        "expected NotLeader({leader_addr}) from follower, got {err:?}"
    );

    // 3. Follower answers DictScan under FLAG_STALE_OK.
    let follower_rows = walk(&mut follower_cli, true);
    assert_eq!(follower_rows, leader_rows);

    // 4. Nothing was appended to the Raft log by any of the DictScan calls.
    assert_eq!(
        cluster.replicas[&leader_id].raft.commit_index(),
        commit_before,
        "DictScan must not append to the Raft log"
    );
    assert_eq!(
        cluster.replicas[&leader_id].raft.applied_index(),
        applied_before
    );
    for rep in cluster.replicas.values() {
        assert_eq!(rep.raft.commit_index(), commit_before);
        assert_eq!(rep.raft.applied_index(), applied_before);
    }
}

#[test]
fn raft_open_object_and_object_scan_read_routing_and_failover() {
    let mut cluster = RaftDataCluster::start_3node("obj-scan", WalDurability::InMemory, 10_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("initial leader");
    let follower_id = cluster
        .replicas
        .keys()
        .copied()
        .find(|&id| id != leader_id)
        .expect("follower");

    let mut leader_cli = cluster.replicas[&leader_id].client();
    let d1 = leader_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "raft-ns",
            "a-dict",
        ))
        .expect("create dict");
    leader_cli
        .dict_put(
            d1.object_id,
            &[(&b"k1"[..], &b"v1"[..]), (&b"k2"[..], &b"v2"[..])],
            true,
        )
        .expect("dict_put");
    let q1 = leader_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "raft-ns",
            "b-queue",
        ))
        .expect("create queue");
    leader_cli
        .queue_put_batch(q1.object_id, &[&b"m1"[..]], true)
        .expect("queue_put");
    let _c1 = leader_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "raft-ns",
            "c-ctr",
        ))
        .expect("create counter");

    let idx_before_reads = cluster.replicas[&leader_id].raft.last_index();
    cluster.wait_all_applied(idx_before_reads, Duration::from_secs(15));

    // Leader answers both OpenObject and ObjectScan, and neither appends to the Raft log.
    let opened = leader_cli
        .open_object("raft-ns", "a-dict", Some(ObjectKind::Dict))
        .expect("leader open_object");
    assert!(!opened.created);
    assert_eq!(opened.object_id, d1.object_id);

    let scanned = leader_cli
        .object_scan("raft-ns", None, "", None, 10)
        .expect("leader object_scan");
    assert!(scanned.done);
    assert_eq!(scanned.entries.len(), 3);
    assert_eq!(scanned.entries[0].name, "a-dict");
    assert_eq!(scanned.entries[0].count, 2);
    assert_eq!(scanned.entries[1].name, "b-queue");
    assert_eq!(scanned.entries[1].count, 1);
    assert_eq!(scanned.entries[2].name, "c-ctr");
    assert_eq!(scanned.entries[2].count, 0);

    assert_eq!(
        cluster.replicas[&leader_id].raft.last_index(),
        idx_before_reads,
        "OpenObject and ObjectScan must not append to the Raft log"
    );

    // Follower refuses both without FLAG_STALE_OK (NotLeader), and answers both with FLAG_STALE_OK.
    let mut follower_cli = cluster.replicas[&follower_id].client();
    assert!(matches!(
        follower_cli.open_object("raft-ns", "a-dict", None),
        Err(DataError::NotLeader { .. })
    ));
    assert!(matches!(
        follower_cli.object_scan("raft-ns", None, "", None, 10),
        Err(DataError::NotLeader { .. })
    ));

    let stale_open = follower_cli
        .open_object_with_flags("raft-ns", "a-dict", None, FLAG_STALE_OK)
        .expect("follower stale_ok open_object");
    assert_eq!(stale_open, opened);
    let stale_scan = follower_cli
        .object_scan_with_flags("raft-ns", None, "", None, 10, FLAG_STALE_OK)
        .expect("follower stale_ok object_scan");
    assert_eq!(stale_scan, scanned);

    assert_eq!(
        cluster.replicas[&leader_id].raft.last_index(),
        idx_before_reads,
        "stale reads must not append to the Raft log"
    );

    // Kill leader, elect a new leader, and verify both reads answer the same without appending.
    drop(leader_cli);
    drop(follower_cli);
    cluster.kill_node(leader_id);
    let new_leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), Some(leader_id))
        .expect("new leader after failover");
    let mut new_leader_cli = cluster.replicas[&new_leader_id].client();
    let idx_after_election = cluster.replicas[&new_leader_id].raft.last_index();

    let after_open = new_leader_cli
        .open_object("raft-ns", "a-dict", Some(ObjectKind::Dict))
        .expect("new leader open_object");
    assert_eq!(after_open, opened);
    let after_scan = new_leader_cli
        .object_scan("raft-ns", None, "", None, 10)
        .expect("new leader object_scan");
    assert_eq!(after_scan, scanned);

    assert_eq!(
        cluster.replicas[&new_leader_id].raft.last_index(),
        idx_after_election,
        "reads on new leader must not append to the Raft log"
    );
}

#[test]
fn raft_3node_queue_peek_leader_follower_stale_and_failover() {
    use rvisor_infra_data::QueuePeekState;

    let mut cluster =
        RaftDataCluster::start_3node("queue-peek-raft", WalDurability::Fdatasync, 60_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");
    let follower_id = *cluster
        .replicas
        .keys()
        .find(|&&id| id != leader_id)
        .expect("follower");

    let mut leader_cli = cluster.replicas[&leader_id].client();
    let q = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "raft-peek", "q"))
        .unwrap()
        .object_id;

    let payloads: Vec<Vec<u8>> = (0..12u32)
        .map(|i| format!("raft-msg-{i:02}").into_bytes())
        .collect();
    leader_cli
        .queue_put_batch_with_max_wait(q, &payloads, 0, true)
        .unwrap();

    // Claim 3 messages into in_flight on the leader (delivery state stays leader-only).
    let deliveries = leader_cli
        .queue_get(q, "raft-worker-1", 3, 0, 30_000, false)
        .unwrap();
    assert_eq!(deliveries.len(), 3);

    let applied_before = cluster.replicas[&leader_id].raft.applied_index();
    cluster.wait_all_applied(applied_before, Duration::from_secs(10));

    // 1. Leader serves QueuePeek with live delivery state, matching QueueStats.
    let leader_stats = leader_cli.queue_stats(q).unwrap();
    let mut after = None;
    let mut leader_entries = Vec::new();
    loop {
        let page = leader_cli.queue_peek(q, after, 5, 64, false).unwrap();
        assert_eq!(
            (page.queued, page.in_flight),
            (leader_stats.queued, leader_stats.in_flight)
        );
        if let Some(last) = page.entries.last() {
            after = Some(last.seq);
        }
        leader_entries.extend(page.entries);
        if page.done {
            break;
        }
    }
    assert_eq!(leader_entries.len(), 12);
    for (i, e) in leader_entries.iter().enumerate() {
        assert_eq!(e.seq, i as u64);
        assert_eq!(e.preview, payloads[i]);
        if i < 3 {
            assert_eq!(e.state, QueuePeekState::InFlight);
            assert_eq!(e.consumer_id, "raft-worker-1");
            assert_eq!(e.attempts, 1);
            assert!(e.visible_at_ms > 0);
        } else {
            assert_eq!(e.state, QueuePeekState::Waiting);
            assert!(e.consumer_id.is_empty());
            assert_eq!(e.attempts, 0);
            assert_eq!(e.visible_at_ms, 0);
        }
    }

    // 2. Follower refuses QueuePeek without FLAG_STALE_OK (NotLeader).
    let mut follower_cli = cluster.replicas[&follower_id].client();
    let err = follower_cli.queue_peek(q, None, 10, 64, false).unwrap_err();
    assert!(
        matches!(err, DataError::NotLeader { .. }),
        "expected NotLeader from follower without FLAG_STALE_OK, got {err:?}"
    );

    // 3. Follower answers QueuePeek with FLAG_STALE_OK; because delivery state stays on the
    //    leader, every committed message is reported as Waiting with attempts=0 and in_flight=0.
    let stale_page = follower_cli.queue_peek(q, None, 50, 64, true).unwrap();
    assert!(stale_page.done);
    assert_eq!((stale_page.queued, stale_page.in_flight), (12, 0));
    assert_eq!(stale_page.entries.len(), 12);
    for (i, e) in stale_page.entries.iter().enumerate() {
        assert_eq!(e.seq, i as u64);
        assert_eq!(e.state, QueuePeekState::Waiting);
        assert_eq!(e.attempts, 0);
        assert_eq!(e.visible_at_ms, 0);
        assert!(e.consumer_id.is_empty());
        assert_eq!(e.preview, payloads[i]);
    }

    // 4. QueuePeek must not append anything to the Raft log on any node.
    assert_eq!(
        cluster.replicas[&leader_id].raft.applied_index(),
        applied_before,
        "QueuePeek appended to leader Raft log"
    );
    assert_eq!(
        cluster.replicas[&follower_id].raft.applied_index(),
        applied_before,
        "QueuePeek appended to follower Raft log"
    );

    // 5. Kill the leader and verify a full walk on the new leader returns all 12 messages cleanly.
    drop(leader_cli);
    drop(follower_cli);
    cluster.kill_node(leader_id);
    let new_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), Some(leader_id))
        .expect("new leader elected");

    let mut new_cli = cluster.replicas[&new_leader_id].client();
    let mut after = None;
    let mut failover_entries = Vec::new();
    loop {
        let page = new_cli.queue_peek(q, after, 4, 64, false).unwrap();
        assert_eq!((page.queued, page.in_flight), (12, 0));
        if let Some(last) = page.entries.last() {
            after = Some(last.seq);
        }
        failover_entries.extend(page.entries);
        if page.done {
            break;
        }
    }
    assert_eq!(failover_entries.len(), 12);
    for (i, e) in failover_entries.iter().enumerate() {
        assert_eq!(e.seq, i as u64);
        assert_eq!(e.state, QueuePeekState::Waiting);
        assert_eq!(e.preview, payloads[i]);
    }
}

fn run_follower_queue_counts_scenario(with_snapshot_provider: bool) {
    let mode_label = if with_snapshot_provider {
        "snapshot"
    } else {
        "incremental"
    };
    let def = DataServiceConfig::default();
    let cluster = RaftDataCluster::start_3node_with_mode(
        &format!("follower-queue-counts-{mode_label}"),
        WalDurability::InMemory,
        50_000,
        def.raft_compact_bytes,
        def.raft_compact_entries,
        def.raft_compact_trailing_entries,
        def.raft_max_snapshot_bytes,
        false,
        with_snapshot_provider,
        |_| {},
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");
    let follower_id = *cluster
        .replicas
        .keys()
        .find(|&&id| id != leader_id)
        .unwrap();

    let mut lcli = cluster.replicas[&leader_id].client();
    let mut fcli = cluster.replicas[&follower_id].client();

    let assert_follower_consistent =
        |fcli: &mut DataClient, ns: &str, name: &str, qid: u64, prev: Option<&QueueStatsResp>| {
            let st = stale_queue_stats(fcli, qid);
            assert_eq!(
                st.total_enqueued,
                st.queued + st.in_flight + st.total_acked + st.total_expired,
                "[{mode_label}/{name}] conservation violated: {st:?}"
            );
            if let Some(p) = prev {
                assert!(
                    st.total_acked >= p.total_acked,
                    "[{mode_label}/{name}] total_acked decreased: prev={p:?} now={st:?}"
                );
                assert!(
                    st.total_expired >= p.total_expired,
                    "[{mode_label}/{name}] total_expired decreased: prev={p:?} now={st:?}"
                );
            }
            let peek = fcli.queue_peek(qid, None, 50, 64, true).unwrap();
            assert!(peek.done);
            assert_eq!(
                (peek.queued, peek.in_flight),
                (st.queued, st.in_flight),
                "[{mode_label}/{name}] QueuePeek counts disagree with QueueStats: peek=({}, {}) stats={st:?}",
                peek.queued,
                peek.in_flight
            );
            assert_eq!(
                peek.entries.len() as u64,
                st.queued + st.in_flight,
                "[{mode_label}/{name}] QueuePeek entries disagree with QueueStats"
            );
            let scan = fcli
                .object_scan_with_flags(ns, Some(ObjectKind::Queue), name, None, 10, FLAG_STALE_OK)
                .unwrap();
            let row = scan
                .entries
                .iter()
                .find(|e| e.name == name)
                .expect("queue present in ObjectScan");
            assert_eq!(
                row.count,
                st.queued + st.in_flight,
                "[{mode_label}/{name}] ObjectScan count {} disagrees with QueueStats {st:?}",
                row.count
            );
            st
        };

    // Variant 1: put with max_wait_ms, deliver on leader inside wait, advance clock past
    // wait, read follower stats/peek/scan, ack on leader, wait for follower to apply, read
    // follower again.
    let q_ack = lcli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "fc-ns", "q-ack"))
        .unwrap()
        .object_id;
    lcli.queue_put_batch_with_max_wait(q_ack, &[b"deliver-then-ack".as_slice()], 500, true)
        .unwrap();
    let put_idx = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(put_idx, Duration::from_secs(5));

    let delivered = lcli.queue_get(q_ack, "c1", 1, 0, 30_000, false).unwrap();
    assert_eq!(delivered.len(), 1);

    // Advance past max_wait_ms (500) while delivery is in flight on the leader.
    cluster.clock.advance_ms(600);
    let fst1 = assert_follower_consistent(&mut fcli, "fc-ns", "q-ack", q_ack, None);

    // Leader acks the in-flight delivery and commits WAL_CMD_QUEUE_ACK_SEQS.
    let acked = lcli
        .queue_ack(q_ack, &[delivered[0].delivery_id], true)
        .unwrap();
    assert_eq!(acked, 1);
    let ack_idx = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(ack_idx, Duration::from_secs(5));

    let fst2 = assert_follower_consistent(&mut fcli, "fc-ns", "q-ack", q_ack, Some(&fst1));
    assert_eq!(
        (
            fst1.queued,
            fst1.in_flight,
            fst1.total_enqueued,
            fst1.total_acked,
            fst1.total_expired
        ),
        (1, 0, 1, 0, 0),
        "[{mode_label}/q-ack] follower must not locally expire waiting entry: {fst1:?}"
    );
    assert!(fst1.oldest_queued_age.is_some());
    assert_eq!(
        (
            fst2.queued,
            fst2.in_flight,
            fst2.total_enqueued,
            fst2.total_acked,
            fst2.total_expired
        ),
        (0, 0, 1, 1, 0),
        "[{mode_label}/q-ack] unexpected counts after ack applied: {fst2:?}"
    );
    assert_eq!(fst2.oldest_queued_age, None);

    // Variant 2: undelivered message with max_wait_ms; clock passes wait; follower reads
    // before leader ticks; leader ticks and commits WAL_CMD_QUEUE_EXPIRE_SEQS; follower
    // applies and reads again (never double-counted, monotonic, consistent).
    let q_exp = lcli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "fc-ns", "q-exp"))
        .unwrap()
        .object_id;
    lcli.queue_put_batch_with_max_wait(q_exp, &[b"expire-me".as_slice()], 500, true)
        .unwrap();
    let put_exp_idx = cluster.replicas[&leader_id].raft.commit_index();
    cluster.wait_all_applied(put_exp_idx, Duration::from_secs(5));

    cluster.clock.advance_ms(600);
    let est1 = assert_follower_consistent(&mut fcli, "fc-ns", "q-exp", q_exp, None);

    // Leader ticks and commits WAL_CMD_QUEUE_EXPIRE_SEQS.
    cluster.replicas[&leader_id].service.tick_reaper();
    let exp_idx = cluster.replicas[&leader_id].raft.commit_index();
    assert!(
        exp_idx > put_exp_idx,
        "leader tick must commit expire record"
    );
    cluster.wait_all_applied(exp_idx, Duration::from_secs(5));

    let est2 = assert_follower_consistent(&mut fcli, "fc-ns", "q-exp", q_exp, Some(&est1));
    assert_eq!(
        (
            est1.queued,
            est1.in_flight,
            est1.total_enqueued,
            est1.total_acked,
            est1.total_expired
        ),
        (1, 0, 1, 0, 0),
        "[{mode_label}/q-exp] follower must report queued until leader expire arrives: {est1:?}"
    );
    assert!(est1.oldest_queued_age.is_some());
    assert_eq!(
        (
            est2.queued,
            est2.in_flight,
            est2.total_enqueued,
            est2.total_acked,
            est2.total_expired
        ),
        (0, 0, 1, 0, 1),
        "[{mode_label}/q-exp] unexpected counts after expire applied: {est2:?}"
    );
    assert_eq!(est2.oldest_queued_age, None);
}

#[test]
fn raft_3node_follower_queue_counts_consistent_and_monotonic_across_ack_and_expiry() {
    run_follower_queue_counts_scenario(true);
}

#[test]
fn raft_3node_follower_queue_counts_incremental_replay_consistent_and_monotonic() {
    run_follower_queue_counts_scenario(false);
}

#[test]
fn raft_3node_deposed_leader_in_flight_removed_on_ack_and_expire_replay() {
    let def = DataServiceConfig::default();
    // Use RaftDataLog::new (no snapshot provider) so sync_from_log applies new leader records
    // incrementally via replay_from onto the deposed leader's live queues without snapshot
    // replacement, and disable the background reaper for deterministic timing.
    let cluster = RaftDataCluster::start_3node_with_mode(
        "deposed-leader-inflight",
        WalDurability::InMemory,
        80_000,
        def.raft_compact_bytes,
        def.raft_compact_entries,
        def.raft_compact_trailing_entries,
        def.raft_max_snapshot_bytes,
        false,
        false,
        |_| {},
    );
    let old_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");
    let target_leader_id = *cluster
        .replicas
        .keys()
        .find(|&&id| id != old_leader_id)
        .unwrap();

    let mut old_cli = cluster.replicas[&old_leader_id].client();
    let q_ack = old_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "dep-ns",
            "q-ack",
        ))
        .unwrap()
        .object_id;
    let q_exp = old_cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "dep-ns",
            "q-exp",
        ))
        .unwrap()
        .object_id;

    // Put one expiring-wait and one unlimited-wait message into q_ack, and one expiring-wait
    // message into q_exp, then claim all of them into in_flight on the old leader with a 1_000ms
    // visibility lease.
    old_cli
        .queue_put_batch_with_max_wait(q_ack, &[b"ack-wait".as_slice()], 500, true)
        .unwrap();
    old_cli
        .queue_put_batch_with_max_wait(q_ack, &[b"ack-nolimit".as_slice()], 0, true)
        .unwrap();
    old_cli
        .queue_put_batch_with_max_wait(q_exp, &[b"exp-wait".as_slice()], 500, true)
        .unwrap();
    let old_ack_del = old_cli
        .queue_get(q_ack, "old-c", 2, 0, 1_000, false)
        .unwrap();
    assert_eq!(old_ack_del.len(), 2);
    let old_exp_del = old_cli
        .queue_get(q_exp, "old-c", 1, 0, 1_000, false)
        .unwrap();
    assert_eq!(old_exp_del.len(), 1);

    let pre_idx = cluster.replicas[&old_leader_id].raft.commit_index();
    cluster.wait_all_applied(pre_idx, Duration::from_secs(5));

    // Depose the old leader without restarting via planned leadership transfer.
    let new_leader_id = cluster.replicas[&old_leader_id]
        .raft_log
        .transfer_leadership(Some(target_leader_id), Duration::from_secs(5))
        .expect("transfer leadership");
    assert_ne!(new_leader_id, old_leader_id);
    let elected = cluster
        .wait_for_leader(Duration::from_secs(5), Some(old_leader_id))
        .expect("new leader ready");
    assert_eq!(elected, new_leader_id);

    // New leader delivers & acks both messages in q_ack.
    let mut new_cli = cluster.replicas[&new_leader_id].client();
    let new_got = new_cli
        .queue_get(q_ack, "new-c", 2, 0, 5_000, false)
        .unwrap();
    assert_eq!(new_got.len(), 2);
    let new_dids: Vec<u64> = new_got.iter().map(|d| d.delivery_id).collect();
    assert_eq!(new_cli.queue_ack(q_ack, &new_dids, true).unwrap(), 2);

    // Advance past max_wait_ms (500) while still inside old leader's 1_000ms visibility lease,
    // and let the new leader expire q_exp's message and replicate WAL_CMD_QUEUE_EXPIRE_SEQS.
    cluster.clock.advance_ms(600);
    cluster.replicas[&new_leader_id].service.tick_reaper();
    let new_exp_st = new_cli.queue_stats(q_exp).unwrap();
    assert_eq!((new_exp_st.queued, new_exp_st.total_expired), (0, 1));

    let post_idx = cluster.replicas[&new_leader_id].raft.commit_index();
    cluster.wait_all_applied(post_idx, Duration::from_secs(5));

    // Advance past the deposed leader's old 1_000ms visibility lease deadline.
    cluster.clock.advance_ms(600);

    // Query the deposed leader under FLAG_STALE_OK for stats, peek, and object scan.
    let dep_ack_st = stale_queue_stats(&mut old_cli, q_ack);
    assert_eq!(
        (
            dep_ack_st.queued,
            dep_ack_st.in_flight,
            dep_ack_st.total_enqueued,
            dep_ack_st.total_acked,
            dep_ack_st.total_expired,
            dep_ack_st.total_redelivered,
        ),
        (0, 0, 2, 2, 0, 0),
        "deposed leader must remove acked in-flight entries instead of requeuing or expiring them: {dep_ack_st:?}"
    );
    let dep_ack_peek = old_cli.queue_peek(q_ack, None, 10, 64, true).unwrap();
    assert!(dep_ack_peek.done);
    assert_eq!((dep_ack_peek.queued, dep_ack_peek.in_flight), (0, 0));
    assert!(dep_ack_peek.entries.is_empty());

    let dep_exp_st = stale_queue_stats(&mut old_cli, q_exp);
    assert_eq!(
        (
            dep_exp_st.queued,
            dep_exp_st.in_flight,
            dep_exp_st.total_enqueued,
            dep_exp_st.total_acked,
            dep_exp_st.total_expired,
            dep_exp_st.total_redelivered,
        ),
        (0, 0, 1, 0, 1, 0),
        "deposed leader must remove expired in-flight entry once without requeuing or double-counting: {dep_exp_st:?}"
    );
    let dep_exp_peek = old_cli.queue_peek(q_exp, None, 10, 64, true).unwrap();
    assert!(dep_exp_peek.done);
    assert_eq!((dep_exp_peek.queued, dep_exp_peek.in_flight), (0, 0));
    assert!(dep_exp_peek.entries.is_empty());

    let dep_scan = old_cli
        .object_scan_with_flags(
            "dep-ns",
            Some(ObjectKind::Queue),
            "",
            None,
            10,
            FLAG_STALE_OK,
        )
        .unwrap();
    assert_eq!(dep_scan.entries.len(), 2);
    for row in &dep_scan.entries {
        assert_eq!(row.count, 0, "deposed leader ObjectScan row {row:?}");
    }
}

/// Many clients write to one queue and one counter while leadership is transferred and the new
/// leader is then killed. Every acknowledged write is in the final state exactly once, a write
/// whose outcome was unknown at most once, a refused write only through its retry, and each
/// client's messages come out in the order it put them.
#[test]
fn raft_3node_concurrent_writes_to_one_object_keep_order_and_acks_across_transfer_and_kill() {
    const WRITERS: usize = 8;

    #[derive(Default)]
    struct Outcome {
        acked: HashSet<u64>,
        unknown: HashSet<u64>,
        adds_acked: i64,
        adds_unknown: i64,
    }

    let mut cluster =
        RaftDataCluster::start_3node("one-object-order", WalDurability::InMemory, 1_000);
    let first = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");
    let addrs: Vec<String> = cluster
        .replicas
        .values()
        .map(|r| r.client_addr.clone())
        .collect();
    let (queue, counter) = {
        let mut cli = cluster.replicas[&first].client();
        let queue = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "order", "q"))
            .expect("create queue")
            .object_id;
        let counter = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "order", "c"))
            .expect("create counter")
            .object_id;
        (queue, counter)
    };

    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| {
            let addrs = addrs.clone();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut out = Outcome::default();
                let mut at = w % addrs.len();
                let mut cli: Option<DataClient> = None;
                let mut i = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let Some(c) = cli.as_mut() else {
                        cli = DataClient::connect_str(&addrs[at]).ok();
                        if cli.is_none() {
                            at = (at + 1) % addrs.len();
                            thread::sleep(Duration::from_millis(5));
                        }
                        continue;
                    };
                    match c.queue_put_batch(queue, &[format!("{w}:{i}")], true) {
                        Ok(_) => {
                            out.acked.insert(i);
                            i += 1;
                        }
                        Err(DataError::NotLeader { leader_addr, .. }) => {
                            // Refused before it entered the log: the same message goes again.
                            at = addrs
                                .iter()
                                .position(|a| *a == leader_addr)
                                .unwrap_or((at + 1) % addrs.len());
                            cli = None;
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(_) => {
                            out.unknown.insert(i);
                            i += 1;
                            at = (at + 1) % addrs.len();
                            cli = None;
                            continue;
                        }
                    }
                    match c.counter_add(counter, 1, true) {
                        Ok(_) => out.adds_acked += 1,
                        Err(DataError::NotLeader { .. }) => {}
                        Err(_) => {
                            out.adds_unknown += 1;
                            cli = None;
                        }
                    }
                }
                out
            })
        })
        .collect();

    thread::sleep(Duration::from_millis(400));
    let target = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != first)
        .expect("transfer target");
    cluster.replicas[&first]
        .raft_log
        .transfer_leadership(Some(target), Duration::from_secs(5))
        .expect("transfer leadership under load");
    thread::sleep(Duration::from_millis(400));
    let second = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader after the transfer");
    cluster.kill_node(second);
    let last = cluster
        .wait_for_leader(Duration::from_secs(10), Some(second))
        .expect("leader after the kill");
    thread::sleep(Duration::from_millis(400));
    stop.store(true, Ordering::Relaxed);
    let outcomes: Vec<Outcome> = writers
        .into_iter()
        .map(|h| h.join().expect("writer thread"))
        .collect();

    let mut cli = cluster.replicas[&last].client();
    let mut delivered: Vec<(usize, u64)> = Vec::new();
    loop {
        let batch = cli
            .queue_get(queue, "check", 256, 0, 600_000, false)
            .expect("drain the queue on the last leader");
        if batch.is_empty() {
            break;
        }
        for d in batch {
            let body = String::from_utf8(d.payload).expect("utf8 payload");
            let (w, i) = body.split_once(':').expect("writer:index");
            delivered.push((w.parse().expect("writer"), i.parse().expect("index")));
        }
    }

    let unique: HashSet<(usize, u64)> = delivered.iter().copied().collect();
    assert_eq!(
        unique.len(),
        delivered.len(),
        "a message is in the queue twice"
    );
    for (w, out) in outcomes.iter().enumerate() {
        let got: Vec<u64> = delivered
            .iter()
            .filter(|(dw, _)| *dw == w)
            .map(|&(_, i)| i)
            .collect();
        assert!(
            got.windows(2).all(|p| p[0] < p[1]),
            "writer {w}: messages out of the order they were put: {got:?}"
        );
        let got_set: HashSet<u64> = got.iter().copied().collect();
        let missing: Vec<&u64> = out.acked.difference(&got_set).collect();
        assert!(
            missing.is_empty(),
            "writer {w}: acknowledged messages missing: {missing:?}"
        );
        let stray: Vec<&u64> = got_set
            .iter()
            .filter(|i| !out.acked.contains(i) && !out.unknown.contains(i))
            .collect();
        assert!(
            stray.is_empty(),
            "writer {w}: messages never sent to completion: {stray:?}"
        );
        assert!(
            out.acked.len() >= 3,
            "writer {w} made no progress: {} acknowledged",
            out.acked.len()
        );
    }

    let adds_acked: i64 = outcomes.iter().map(|o| o.adds_acked).sum();
    let adds_unknown: i64 = outcomes.iter().map(|o| o.adds_unknown).sum();
    let value = cli.counter_get(counter, false).expect("counter_get");
    assert!(
        (adds_acked..=adds_acked + adds_unknown).contains(&value),
        "counter is {value}; {adds_acked} adds acknowledged, {adds_unknown} unknown"
    );
}

/// A stale read on a follower returns committed state. A linearizable read on the leader that
/// starts after it must not be behind it, although the leader's own object gets a pipelined write
/// only when the writer's thread reaches its turn.
#[test]
fn raft_3node_leader_read_is_never_behind_an_earlier_stale_read_on_a_follower() {
    const WRITERS: usize = 8;

    let cluster = RaftDataCluster::start_3node("read-not-behind", WalDurability::InMemory, 1_000);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader");
    let counter = cluster.replicas[&leader]
        .client()
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "reads", "c"))
        .expect("create counter")
        .object_id;
    cluster.wait_all_applied(
        cluster.replicas[&leader].raft.applied_index(),
        Duration::from_secs(10),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..WRITERS)
        .map(|_| {
            let mut cli = cluster.replicas[&leader].client();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut acked = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    cli.counter_add(counter, 1, true).expect("counter_add");
                    acked += 1;
                }
                acked
            })
        })
        .collect();

    // Two readers against each follower: a pair of reads is one chance to catch the leader
    // behind, and the window is the time a committed write waits for its turn on the leader.
    let checkers: Vec<_> = [1u64, 2, 3]
        .into_iter()
        .filter(|&id| id != leader)
        .flat_map(|id| [id, id])
        .map(|follower| {
            let mut on_follower = cluster.replicas[&follower].client();
            let mut on_leader = cluster.replicas[&leader].client();
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut compared = 0u32;
                while Instant::now() < deadline {
                    let seen = on_follower
                        .counter_get(counter, true)
                        .expect("stale read on the follower");
                    let now = on_leader
                        .counter_get(counter, false)
                        .expect("linearizable read on the leader");
                    if now < seen {
                        return (compared, Some((seen, now)));
                    }
                    compared += 1;
                }
                (compared, None)
            })
        })
        .collect();
    let checked: Vec<(u32, Option<(i64, i64)>)> = checkers
        .into_iter()
        .map(|h| h.join().expect("reader thread"))
        .collect();
    stop.store(true, Ordering::Relaxed);
    let acked: u64 = writers
        .into_iter()
        .map(|h| h.join().expect("writer thread"))
        .sum();

    let behind: Vec<(i64, i64)> = checked.iter().filter_map(|&(_, b)| b).collect();
    assert!(
        behind.is_empty(),
        "(follower's stale read, leader's later linearizable read): {behind:?}"
    );
    let compared: u32 = checked.iter().map(|&(n, _)| n).sum();
    assert!(
        compared >= 40 && acked >= 100,
        "too little happened to mean anything: {compared} comparisons, {acked} adds"
    );
}

/// `CounterCas` decides on the applied value under the object's gate; an add to an unbounded
/// counter leaves the gate before it commits. A compare-and-set that looked at the value before
/// the adds submitted ahead of it were applied would succeed against a value that is gone and
/// overwrite those adds.
#[test]
fn raft_3node_counter_cas_racing_pipelined_adds_overwrites_no_add() {
    const ADDERS: usize = 6;
    const SWAPPERS: usize = 2;
    const STEP: i64 = 1_000_000;

    let cluster = RaftDataCluster::start_3node("cas-vs-adds", WalDurability::InMemory, 1_000);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader");
    let counter = cluster.replicas[&leader]
        .client()
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "cas", "c"))
        .expect("create counter")
        .object_id;

    // One swap that must succeed and one that must not, before anything races: the race below
    // may legitimately end without a successful swap.
    let mut cli = cluster.replicas[&leader].client();
    let seen = cli.counter_get(counter, false).expect("counter_get");
    let alone = cli
        .counter_cas(counter, seen, seen + STEP, true)
        .expect("counter_cas alone");
    assert!(alone.swapped, "a swap with no writer beside it");
    let seen = cli.counter_get(counter, false).expect("counter_get");
    cli.counter_add(counter, 1, true).expect("counter_add");
    let stale = cli
        .counter_cas(counter, seen, seen + STEP, true)
        .expect("counter_cas after an add");
    assert!(!stale.swapped, "a swap against a value an add has replaced");

    let stop = Arc::new(AtomicBool::new(false));
    let adders: Vec<_> = (0..ADDERS)
        .map(|_| {
            let mut cli = cluster.replicas[&leader].client();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut adds = 0i64;
                while !stop.load(Ordering::Relaxed) {
                    cli.counter_add(counter, 1, true).expect("counter_add");
                    adds += 1;
                }
                adds
            })
        })
        .collect();
    let swappers: Vec<_> = (0..SWAPPERS)
        .map(|_| {
            let mut cli = cluster.replicas[&leader].client();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut swaps = 0i64;
                while !stop.load(Ordering::Relaxed) {
                    let seen = cli.counter_get(counter, false).expect("counter_get");
                    let resp = cli
                        .counter_cas(counter, seen, seen + STEP, true)
                        .expect("counter_cas");
                    swaps += i64::from(resp.swapped);
                }
                swaps
            })
        })
        .collect();

    thread::sleep(Duration::from_millis(1_500));
    stop.store(true, Ordering::Relaxed);
    let raced_adds: i64 = adders
        .into_iter()
        .map(|h| h.join().expect("adder thread"))
        .sum();
    let raced_swaps: i64 = swappers
        .into_iter()
        .map(|h| h.join().expect("swapper thread"))
        .sum();
    let (adds, swaps) = (raced_adds + 1, raced_swaps + 1);

    let value = cluster.replicas[&leader]
        .client()
        .counter_get(counter, false)
        .expect("final counter_get");
    assert!(
        raced_adds >= 100,
        "too little happened to mean anything: {raced_adds} adds raced {raced_swaps} swaps"
    );
    assert_eq!(
        value,
        adds + swaps * STEP,
        "{adds} adds and {swaps} swaps of {STEP} were acknowledged"
    );
}

/// A `ReplicatedLog` with no snapshots and no queue of its own. It keeps what is proposed; the
/// test moves its term to stand for this node being elected again.
struct TermLog {
    term: AtomicU64,
    entries: std::sync::Mutex<Vec<CommittedEntry>>,
}

impl ReplicatedLog for TermLog {
    fn propose(&self, payload: Vec<u8>) -> Result<CommitReceipt, RaftError> {
        Ok(self.propose_batch(vec![payload])?.remove(0))
    }

    fn propose_batch(&self, payloads: Vec<Vec<u8>>) -> Result<Vec<CommitReceipt>, RaftError> {
        let term = self.leader_term();
        let mut entries = self.entries.lock().unwrap();
        Ok(payloads
            .into_iter()
            .map(|payload| {
                let index = entries.len() as u64 + 1;
                entries.push(CommittedEntry {
                    index,
                    term,
                    payload,
                });
                CommitReceipt {
                    index,
                    term,
                    response: Vec::new(),
                }
            })
            .collect())
    }

    fn read_index(&self) -> Result<u64, RaftError> {
        Ok(self.last_index())
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<CommittedEntry>, RaftError> {
        let entries = self.entries.lock().unwrap();
        Ok(entries
            .iter()
            .filter(|e| e.index >= from_index)
            .cloned()
            .collect())
    }

    fn leader_term(&self) -> LeaderTerm {
        LeaderTerm(self.term.load(Ordering::Acquire))
    }

    fn last_index(&self) -> u64 {
        self.entries.lock().unwrap().len() as u64
    }

    fn compact_up_to(&self, _up_to_index: u64) -> Result<(), RaftError> {
        Ok(())
    }

    fn add_learner(&self, _node_id: NodeId, _addr: SocketAddr) -> Result<u64, RaftError> {
        Err(RaftError::ConfChangeInProgress)
    }

    fn promote_learner(&self, _node_id: NodeId) -> Result<u64, RaftError> {
        Err(RaftError::ConfChangeInProgress)
    }

    fn remove_voter(&self, _node_id: NodeId) -> Result<u64, RaftError> {
        Err(RaftError::ConfChangeInProgress)
    }

    fn is_leader(&self) -> bool {
        true
    }

    fn leader_id(&self) -> Option<NodeId> {
        Some(1)
    }

    fn node_id(&self) -> NodeId {
        1
    }

    fn local_addr(&self) -> SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    fn shutdown(&self) {}
    fn kill(&self) {}
}

/// A log without snapshots keeps the service's objects when the node is elected again, so a
/// write through an object from an earlier term has to be accepted in the later one.
#[test]
fn replicated_log_without_snapshots_accepts_writes_through_objects_of_an_earlier_term() {
    let log = Arc::new(TermLog {
        term: AtomicU64::new(1),
        entries: std::sync::Mutex::new(Vec::new()),
    });
    let svc = Arc::new(
        DataService::from_replicated_log(
            DataServiceConfig::default(),
            Arc::clone(&log),
            HashMap::new(),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1_000)) as Arc<dyn rvisor_infra_data::Clock>,
        )
        .expect("open DataService on a log without snapshots"),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind DataServer")
        .spawn();
    let mut cli = DataClient::connect_str(&server.bound_addr().to_string()).expect("connect");

    let counter = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "terms", "c"))
        .expect("create counter")
        .object_id;
    assert_eq!(cli.counter_add(counter, 1, true).expect("add in term 1"), 1);

    log.term.store(2, Ordering::Release);
    assert_eq!(cli.counter_add(counter, 1, true).expect("add in term 2"), 2);
    assert_eq!(cli.counter_get(counter, false).expect("counter_get"), 2);
    server.shutdown();
}

/// A leadership transfer whose target cannot be reached is abandoned, and the leader goes on in
/// the same term. While it lasted, writes were refused before they entered the log; the writes
/// after it go through the same object in the same term. A refused write must leave nothing
/// behind that the log does not have: a refused put only a gap in sequence numbers, which the
/// next put's record carries, and a refused removal a message that is still delivered, once.
#[test]
fn raft_3node_writes_refused_during_an_abandoned_transfer_leave_the_queue_as_the_log_has_it() {
    let cluster =
        RaftDataCluster::start_3node("abandoned-transfer", WalDurability::InMemory, 1_000);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader");
    let mut others = [1u64, 2, 3].into_iter().filter(|&id| id != leader);
    let target = others.next().expect("transfer target");
    let witness = others.next().expect("third member");
    let mut cli = cluster.replicas[&leader].client();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "abandon", "q"))
        .expect("create queue")
        .object_id;
    let before: Vec<String> = (0..5).map(|i| format!("before-{i}")).collect();
    cli.queue_put_batch(queue, &before, true)
        .expect("puts before the transfer");
    let term = cluster.replicas[&leader].raft.leader_term();

    cluster.replicas[&target].raft.set_partitioned(true);
    let transfer = {
        let log = Arc::clone(&cluster.replicas[&leader].raft_log);
        thread::spawn(move || log.transfer_leadership(Some(target), Duration::from_millis(1_500)))
    };

    // Puts until one is refused: from then on the transfer is in progress.
    let mut early: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        assert!(
            Instant::now() < deadline,
            "no put was refused while the transfer ran"
        );
        let body = format!("early-{}", early.len());
        match cli.queue_put_batch(queue, &[body.as_str()], true) {
            Ok(_) => early.push(body),
            Err(DataError::NotLeader { .. }) => break,
            Err(other) => panic!("put during the transfer: {other:?}"),
        }
    }
    match cli.queue_get(queue, "reader", 1, 0, 60_000, true) {
        Err(DataError::NotLeader { .. }) => {}
        other => panic!("a removal during the transfer was not refused: {other:?}"),
    }

    let transferred = transfer.join().expect("transfer thread");
    assert!(
        transferred.is_err(),
        "a transfer to an unreachable member succeeded: {transferred:?}"
    );
    cluster.replicas[&target].raft.set_partitioned(false);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(
        cluster.replicas[&leader].raft.leader_term(),
        term,
        "the leader's term moved; the writes below would not be in the term of the refused ones"
    );

    cli.queue_put_batch(queue, &["after-0", "after-1"], true)
        .expect("put after the transfer");
    let removed = cli
        .queue_get(queue, "reader", 1, 0, 60_000, true)
        .expect("removal after the transfer");
    let removed: Vec<&[u8]> = removed.iter().map(|d| d.payload.as_slice()).collect();
    assert_eq!(removed, vec![b"before-0".as_slice()]);

    let mut expected: Vec<String> = before[1..].to_vec();
    expected.extend(early);
    expected.extend(["after-0".to_owned(), "after-1".to_owned()]);

    // The leader's memory against the committed log as a follower has applied it.
    cluster.wait_all_applied(
        cluster.replicas[&leader].raft.applied_index(),
        Duration::from_secs(10),
    );
    let shape = |r: &rvisor_infra_data::QueuePeekResp| -> Vec<(u64, String)> {
        r.entries
            .iter()
            .map(|e| (e.seq, String::from_utf8_lossy(&e.preview).into_owned()))
            .collect()
    };
    let on_leader = shape(
        &cli.queue_peek(queue, None, 100, 64, false)
            .expect("peek on the leader"),
    );
    let on_follower = shape(
        &cluster.replicas[&witness]
            .client()
            .queue_peek(queue, None, 100, 64, true)
            .expect("stale peek on a follower"),
    );
    assert_eq!(on_leader, on_follower, "leader's memory, follower's log");
    let bodies: Vec<&str> = on_leader.iter().map(|(_, b)| b.as_str()).collect();
    assert_eq!(bodies, expected);
    let seqs: Vec<u64> = on_leader.iter().map(|&(seq, _)| seq).collect();
    let n = seqs.len();
    assert_eq!(
        seqs[n - 2],
        seqs[n - 3] + 2,
        "the refused put's sequence number belongs to no message: {seqs:?}"
    );

    let drained = cli
        .queue_get(queue, "reader", 100, 0, 60_000, true)
        .expect("drain");
    let drained: Vec<String> = drained
        .into_iter()
        .map(|d| String::from_utf8(d.payload).expect("utf8 payload"))
        .collect();
    assert_eq!(drained, expected);
}

/// A cluster whose leader keeps leading while its followers are cut off for longer than a
/// write waits: the write is answered `Timeout`, and commits when the followers are back.
fn cluster_with_short_write_wait(label: &str) -> (RaftDataCluster, NodeId, Vec<NodeId>) {
    let cluster =
        RaftDataCluster::start_3node_configured(label, WalDurability::InMemory, 1_000, |cfg| {
            cfg.default_timeout = Duration::from_millis(300)
        });
    let leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader");
    let followers = [1u64, 2, 3]
        .into_iter()
        .filter(|&id| id != leader)
        .collect();
    (cluster, leader, followers)
}

fn set_partitioned(cluster: &RaftDataCluster, nodes: &[NodeId], isolated: bool) {
    for id in nodes {
        cluster.replicas[id].raft.set_partitioned(isolated);
    }
}

/// Reconnect `followers` and wait until every member has applied `entries` entries more than
/// `applied_before`: the writes that timed out while they were cut off have committed.
fn reconnect_and_wait(
    cluster: &RaftDataCluster,
    followers: &[NodeId],
    applied_before: u64,
    entries: u64,
) {
    set_partitioned(cluster, followers, false);
    cluster.wait_all_applied(applied_before + entries, Duration::from_secs(10));
}

/// #1991. A write answered `Timeout` that commits afterwards, on a leader that goes on leading
/// in the same term, has to reach the leader's own object: the next answer computed from the
/// object, and the next read, must agree with the log.
#[test]
fn raft_3node_a_write_answered_timeout_that_commits_later_reaches_the_leaders_object() {
    let (cluster, leader, followers) = cluster_with_short_write_wait("timeout-then-commit");
    let mut cli = cluster.replicas[&leader].client();
    let counter = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "late", "adds"))
        .expect("create counter")
        .object_id;
    let read_only = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "late", "read"))
        .expect("create counter")
        .object_id;
    let serial = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "late",
            "serial",
        ))
        .unwrap()
        .object_id;
    for c in [counter, read_only, serial] {
        assert_eq!(cli.counter_add(c, 1, true).expect("first add"), 1);
    }
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();

    set_partitioned(&cluster, &followers, true);
    for c in [counter, read_only] {
        let res = cli.counter_add(c, 1, true);
        assert!(
            matches!(res, Err(DataError::Timeout(_))),
            "an add with no quorum: {res:?}"
        );
    }
    assert!(matches!(
        cli.counter_set(serial, 20, true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cluster, &followers, applied, 3);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);

    // Reached by a later write: its answer counts the add that timed out.
    let mut cli = cluster.replicas[&leader].client();
    assert_eq!(cli.counter_add(counter, 1, true).expect("third add"), 3);
    // Reached by a read alone.
    assert_eq!(cli.counter_get(read_only, false).expect("counter_get"), 2);

    cluster.wait_all_applied(
        cluster.replicas[&leader].raft.last_index(),
        Duration::from_secs(10),
    );
    let mut on_follower = cluster.replicas[&followers[0]].client();
    for (c, want) in [(counter, 3), (read_only, 2), (serial, 20)] {
        assert_eq!(on_follower.counter_get(c, true).expect("stale read"), want);
        assert_eq!(cli.counter_get(c, false).expect("counter_get"), want);
    }
}

/// #1991 for a queue: a put and a one-call removal answered `Timeout` both commit later. The
/// leader must then hold what the log holds: the put's message is there to deliver, and the
/// removed message is gone, not delivered a second time.
#[test]
fn raft_3node_queue_writes_answered_timeout_that_commit_later_are_in_the_leaders_queue() {
    let (cluster, leader, followers) = cluster_with_short_write_wait("timeout-then-commit-q");
    let mut cli = cluster.replicas[&leader].client();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "late", "q"))
        .expect("create queue")
        .object_id;
    cli.queue_put_batch(queue, &["m0", "m1"], true)
        .expect("puts with a quorum");
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();

    set_partitioned(&cluster, &followers, true);
    let removal = cli.queue_get(queue, "reader", 1, 0, 60_000, true);
    assert!(
        matches!(removal, Err(DataError::Timeout(_))),
        "a removal with no quorum: {removal:?}"
    );
    let put = cli.queue_put_batch(queue, &["m2"], true);
    assert!(
        matches!(put, Err(DataError::Timeout(_))),
        "a put with no quorum: {put:?}"
    );
    reconnect_and_wait(&cluster, &followers, applied, 2);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);

    let shape = |r: &rvisor_infra_data::QueuePeekResp| -> Vec<(u64, String)> {
        r.entries
            .iter()
            .map(|e| (e.seq, String::from_utf8_lossy(&e.preview).into_owned()))
            .collect()
    };
    let mut cli = cluster.replicas[&leader].client();
    let on_leader = shape(
        &cli.queue_peek(queue, None, 100, 64, false)
            .expect("peek on the leader"),
    );
    let on_follower = shape(
        &cluster.replicas[&followers[0]]
            .client()
            .queue_peek(queue, None, 100, 64, true)
            .expect("stale peek on a follower"),
    );
    assert_eq!(on_leader, on_follower, "leader's memory, follower's log");
    let bodies: Vec<&str> = on_leader.iter().map(|(_, b)| b.as_str()).collect();
    assert_eq!(bodies, ["m1", "m2"]);

    let drained = cli
        .queue_get(queue, "reader", 100, 0, 60_000, true)
        .expect("drain");
    let drained: Vec<&[u8]> = drained.iter().map(|d| d.payload.as_slice()).collect();
    assert_eq!(drained, [b"m1".as_slice(), b"m2".as_slice()]);
    // Each was delivered once: nothing is left on the leader or in the log.
    let again = cli
        .queue_get(queue, "reader", 100, 0, 60_000, true)
        .expect("second drain");
    assert!(again.is_empty(), "delivered twice: {again:?}");
    cluster.wait_all_applied(
        cluster.replicas[&leader].raft.last_index(),
        Duration::from_secs(10),
    );
    let left = cluster.replicas[&followers[0]]
        .client()
        .queue_peek(queue, None, 100, 64, true)
        .expect("stale peek on a follower");
    assert!(left.entries.is_empty(), "{:?}", shape(&left));
}

/// A write answered `Timeout` whose entry is lost with the leadership leaves nothing on the node
/// that proposed it, and the object goes on serving when that node leads again.
#[test]
fn raft_3node_a_write_answered_timeout_and_then_lost_is_not_applied() {
    let (mut cluster, leader, followers) = cluster_with_short_write_wait("timeout-then-lost");
    let client = |replica: &RaftDataReplica| {
        let client = replica.client();
        bound_client_waits(&client);
        client
    };
    let mut cli = client(&cluster.replicas[&leader]);
    let counter = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "late", "lost"))
        .expect("create counter")
        .object_id;
    assert_eq!(cli.counter_add(counter, 1, true).expect("first add"), 1);
    cluster.wait_all_applied(
        cluster.replicas[&leader].raft.applied_index(),
        Duration::from_secs(10),
    );

    // The leader alone proposes an add that nobody else ever sees, then is replaced.
    cluster.replicas[&leader].raft.set_partitioned(true);
    let res = cli.counter_add(counter, 1, true);
    assert!(
        matches!(res, Err(DataError::Timeout(_))),
        "an add with no quorum: {res:?}"
    );
    let next = cluster
        .wait_for_leader(Duration::from_secs(20), Some(leader))
        .expect("a follower takes over");
    assert!(followers.contains(&next));
    assert_eq!(
        client(&cluster.replicas[&next])
            .counter_add(counter, 10, true)
            .expect("add on the new leader"),
        11
    );
    cluster.replicas[&leader].raft.set_partitioned(false);
    cluster.wait_all_applied(
        cluster.replicas[&next].raft.last_index(),
        Duration::from_secs(20),
    );

    // A stale wire read refreshes the follower. Sample its serving catalog first,
    // after polling the lost receipt, to check the old incarnation itself.
    let old = cluster.replicas[&leader].server.as_ref().unwrap().service();
    old.tick_reaper();
    let image = old.encode_snapshot(0, LeaderTerm(0)).unwrap();
    let observed = DataService::in_memory();
    observed.restore_snapshot(&image).unwrap();
    let mut out = BinWriter::new();
    observed
        .dispatch_frame(
            Opcode::CounterGet,
            0,
            1,
            counter.to_le_bytes().to_vec(),
            &mut out,
        )
        .0
        .unwrap();
    assert_eq!(BinReader::new(out.as_slice()).read_i64().unwrap(), 1);

    // Refresh from the committed log, then continue writing after another election.
    assert_eq!(
        client(&cluster.replicas[&leader])
            .counter_get(counter, true)
            .expect("stale read on the old leader"),
        11
    );
    cluster.kill_node(next);
    let last = cluster
        .wait_for_leader(Duration::from_secs(20), Some(next))
        .expect("a leader after the kill");
    let mut cli = client(&cluster.replicas[&last]);
    assert_eq!(cli.counter_add(counter, 100, true).expect("add"), 111);
}

/// An operation that decides on the applied state waits for a write ahead of it whose outcome is
/// not known yet. A `CounterCas` issued while an add answered `Timeout` is still in the log must
/// compare against the value with that add once it has committed.
#[test]
fn raft_3node_a_compare_and_set_waits_for_a_write_whose_outcome_is_unknown() {
    let (cluster, leader, followers) = cluster_with_short_write_wait("cas-behind-unknown");
    let mut cli = cluster.replicas[&leader].client();
    let counter = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "late", "cas"))
        .expect("create counter")
        .object_id;
    assert_eq!(cli.counter_add(counter, 1, true).expect("first add"), 1);
    let applied = cluster.replicas[&leader].raft.applied_index();

    set_partitioned(&cluster, &followers, true);
    let res = cli.counter_add(counter, 1, true);
    assert!(
        matches!(res, Err(DataError::Timeout(_))),
        "an add with no quorum: {res:?}"
    );
    let swap = {
        let mut cli = cluster.replicas[&leader].client();
        thread::spawn(move || cli.counter_cas(counter, 2, 50, true))
    };
    thread::sleep(Duration::from_millis(100));
    assert!(
        !swap.is_finished(),
        "the compare-and-set answered while the add ahead of it was undecided"
    );
    reconnect_and_wait(&cluster, &followers, applied, 2);

    let resp = swap
        .join()
        .expect("swap thread")
        .expect("compare-and-set after the followers are back");
    assert!(
        resp.swapped,
        "compared against a value without the add: {resp:?}"
    );
    let mut cli = cluster.replicas[&leader].client();
    assert_eq!(cli.counter_get(counter, false).expect("counter_get"), 50);
    assert_eq!(
        cluster.replicas[&followers[0]]
            .client()
            .counter_get(counter, true)
            .expect("stale read on a follower"),
        50
    );
}

/// From the orchestrator's fleet run on #1991. The only put to a queue is answered `Timeout` and
/// commits later; nothing touches the queue on the leader in between. A long poll must find the
/// message, not come back empty and leave it for the next call.
#[test]
fn long_poll_consumes_a_late_put_already_applied_on_a_follower() {
    let (cluster, leader, followers) = cluster_with_short_write_wait("late-put-long-poll");
    let mut cli = cluster.replicas[&leader].client();
    let q = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "late", "lonely"))
        .expect("create queue")
        .object_id;
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();
    set_partitioned(&cluster, &followers, true);
    assert!(matches!(
        cli.queue_put_batch(q, &["only"], true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cluster, &followers, applied, 1);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);
    let held = cluster.replicas[&followers[0]]
        .client()
        .queue_peek(q, None, 10, 64, true)
        .expect("stale peek on a follower");
    assert_eq!(held.entries[0].preview.as_slice(), b"only");

    let first = cli
        .queue_get(q, "single-reader", 1, 300, 60_000, true)
        .expect("long poll");
    let second = cli
        .queue_get(q, "single-reader", 1, 0, 60_000, true)
        .expect("immediate get");
    let bodies = |items: Vec<rvisor_infra_data::QueueDelivery>| {
        items.into_iter().map(|i| i.payload).collect::<Vec<_>>()
    };
    assert_eq!(
        (bodies(first), bodies(second)),
        (vec![b"only".to_vec()], vec![])
    );
}

/// A consumer already asleep in a long poll when a put answered `Timeout` commits is woken with
/// the message, by one-call removal (`auto_ack`) and by claim.
fn waiting_consumer_wakes_when_a_timed_out_put_commits(label: &str, auto_ack: bool) {
    let (cluster, leader, followers) = cluster_with_short_write_wait(label);
    let mut cli = cluster.replicas[&leader].client();
    let q = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "late",
            "future-message",
        ))
        .expect("create queue")
        .object_id;
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();
    set_partitioned(&cluster, &followers, true);
    assert!(matches!(
        cli.queue_put_batch(q, &["only"], true),
        Err(DataError::Timeout(_))
    ));

    let mut consumer = cluster.replicas[&leader].client();
    let (started, running) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        started.send(()).unwrap();
        consumer.queue_get(q, "only-reader", 1, 1500, 60_000, auto_ack)
    });
    running.recv().unwrap();
    thread::sleep(Duration::from_millis(250));
    assert!(!waiter.is_finished());

    reconnect_and_wait(&cluster, &followers, applied, 1);
    let got = waiter
        .join()
        .expect("consumer thread")
        .expect("long poll across the reconnection");
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);
    assert_eq!(
        got.into_iter().map(|i| i.payload).collect::<Vec<_>>(),
        vec![b"only".to_vec()]
    );
}

#[test]
fn a_waiting_consumer_wakes_when_a_timed_out_put_commits() {
    waiting_consumer_wakes_when_a_timed_out_put_commits("late-put-wake-sleeper", true);
}

#[test]
fn a_waiting_claim_wakes_when_a_timed_out_put_commits() {
    waiting_consumer_wakes_when_a_timed_out_put_commits("late-put-wake-claim", false);
}

/// A put with a maximum wait is answered `Timeout`, commits later, and is applied on the leader
/// with nobody touching the queue. The leader's reaper still expires the message: the expiry
/// reaches the replicated state.
#[test]
fn a_timed_out_put_with_a_maximum_wait_expires_after_it_commits() {
    let (cluster, leader, followers) = cluster_with_short_write_wait("late-put-expires");
    let mut cli = cluster.replicas[&leader].client();
    let q = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "late",
            "expiring",
        ))
        .expect("create queue")
        .object_id;
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();

    set_partitioned(&cluster, &followers, true);
    assert!(matches!(
        cli.queue_put_batch_with_max_wait(q, &[b"m".as_slice()], 500, true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cluster, &followers, applied, 1);

    cluster.clock.advance_ms(600);
    cluster.wait_all_applied(applied + 2, Duration::from_secs(10));
    let st = cluster.replicas[&leader]
        .raft
        .query_state(move |sm| sm_queue_stats(sm, q))
        .expect("query_state");
    assert_eq!((st.queued, st.total_expired), (0, 1));
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);
}

/// Several queues each have a put answered `Timeout` and a consumer asleep in a long poll when
/// the puts commit: every consumer is woken with its own message.
#[test]
fn consumers_on_several_queues_wake_when_their_timed_out_puts_commit() {
    const QUEUES: usize = 4;
    let (cluster, leader, followers) = cluster_with_short_write_wait("late-puts-many-queues");
    let mut cli = cluster.replicas[&leader].client();
    bound_client_waits(&cli);
    let queues: Vec<u64> = (0..QUEUES)
        .map(|i| {
            cli.create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Queue,
                "late",
                format!("q{i}"),
            ))
            .expect("create queue")
            .object_id
        })
        .collect();
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();
    set_partitioned(&cluster, &followers, true);
    // Together, so that the followers are cut off for one write wait and not four, which is
    // longer than the shortest election timeout.
    thread::scope(|scope| {
        let puts: Vec<_> = queues
            .iter()
            .enumerate()
            .map(|(i, &q)| {
                let mut writer = cluster.replicas[&leader].client();
                bound_client_waits(&writer);
                scope.spawn(move || writer.queue_put_batch(q, &[format!("m{i}")], true))
            })
            .collect();
        for put in puts {
            assert!(matches!(
                put.join().expect("writer thread"),
                Err(DataError::Timeout(_))
            ));
        }

        let waiters: Vec<_> = queues
            .iter()
            .map(|&q| {
                let mut consumer = cluster.replicas[&leader].client();
                bound_client_waits(&consumer);
                scope.spawn(move || {
                    let got = consumer.queue_get(q, "reader", 1, 30_000, 60_000, true);
                    (Instant::now(), got)
                })
            })
            .collect();
        let service = cluster.replicas[&leader].server.as_ref().unwrap().service();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !queues.iter().all(|&q| service.queue_has_waiters(q)) {
            assert!(
                Instant::now() < deadline,
                "consumers did not enter their long polls"
            );
            thread::sleep(Duration::from_millis(1));
        }

        let reconnected = Instant::now();
        set_partitioned(&cluster, &followers, false);
        for (i, waiter) in waiters.into_iter().enumerate() {
            let (returned, got) = waiter.join().expect("consumer thread");
            let elapsed = returned.duration_since(reconnected);
            assert!(
                elapsed < Duration::from_secs(5),
                "queue {i} took {elapsed:?} after reconnect"
            );
            let got = got.expect("long poll across the reconnection");
            assert_eq!(
                got.into_iter().map(|d| d.payload).collect::<Vec<_>>(),
                vec![format!("m{i}").into_bytes()],
                "queue {i}"
            );
        }
    });
    cluster.wait_all_applied(applied + QUEUES as u64, Duration::from_secs(10));
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);
}

#[path = "schedules/empty_write.rs"]
mod empty_write;

#[path = "schedules/parked_receipt.rs"]
mod parked_receipt;

fn bound_client_waits(client: &DataClient) {
    let limit = Some(Duration::from_secs(8));
    client.set_timeouts(limit, limit).unwrap();
}
fn service_without_snapshots_or_reaper(
    cluster: &RaftDataCluster,
    leader: NodeId,
) -> (DataServerHandle, DataClient) {
    let replica = &cluster.replicas[&leader];
    let log = RaftDataLog::new(replica.raft.clone())
        .with_proposal_timeout(replica.raft_log.proposal_timeout());
    let svc = DataService::with_raft_log(
        DataServiceConfig::default(),
        Arc::new(log),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::new(svc))
        .unwrap()
        .with_reaper(false)
        .spawn();
    let client = DataClient::connect_str(&server.bound_addr().to_string()).unwrap();
    (server, client)
}

#[test]
fn parked_write_replay_delivers_a_committed_put_once() {
    let (cl, l, fs) = cluster_with_short_write_wait("review-replay");
    let (s, mut c) = service_without_snapshots_or_reaper(&cl, l);
    bound_client_waits(&c);
    let q = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "r", "q"))
        .unwrap()
        .object_id;
    c.queue_put_batch(q, &["seed"], true).unwrap();
    c.queue_get(q, "c", 1, 0, 60_000, true).unwrap();
    let idx = cl.replicas[&l].raft.applied_index();
    set_partitioned(&cl, &fs, true);
    assert!(matches!(
        c.queue_put_batch(q, &["only"], true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cl, &fs, idx, 1);
    let next = fs[0];
    let budget = Duration::from_secs(8);
    cl.replicas[&l]
        .raft_log
        .transfer_leadership(Some(next), budget)
        .unwrap();
    assert_eq!(
        c.queue_peek(q, None, 10, 64, true).unwrap().entries.len(),
        1
    );
    s.service().tick_reaper(); // old leader, now a follower
    cl.replicas[&next]
        .raft_log
        .transfer_leadership(Some(l), budget)
        .unwrap();
    let mut got = Vec::new();
    for _ in 0..2 {
        got.extend(
            c.queue_get(q, "c", 1, 0, 60_000, true)
                .unwrap()
                .into_iter()
                .map(|d| (d.seq, d.payload)),
        );
    }
    assert_eq!(got, vec![(1, b"only".to_vec())]);
}

#[test]
fn parked_write_wakes_a_gate_waiter_for_the_next_poll() {
    let (cl, l, fs) = cluster_with_short_write_wait("review-wake");
    let (s, mut c) = service_without_snapshots_or_reaper(&cl, l);
    bound_client_waits(&c);
    let q = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "r", "c"))
        .unwrap()
        .object_id;
    c.counter_add(q, 1, true).unwrap();
    let idx = cl.replicas[&l].raft.applied_index();
    let mut cas = DataClient::connect_str(&s.bound_addr().to_string()).unwrap();
    bound_client_waits(&cas);
    set_partitioned(&cl, &fs, true);
    let add = thread::spawn(move || c.counter_add(q, 1, true));
    thread::sleep(Duration::from_millis(100));
    let cas = thread::spawn(move || cas.counter_cas(q, 2, 50, true));
    assert!(matches!(add.join().unwrap(), Err(DataError::Timeout(_))));
    reconnect_and_wait(&cl, &fs, idx, 1);
    thread::sleep(Duration::from_millis(500));
    let before_tick = cas.is_finished();
    s.service().tick_reaper(); // rescue the worker before teardown
    assert!(cas.join().unwrap().unwrap().swapped);
    assert!(
        before_tick,
        "CAS still needed a manual tick after quorum recovery"
    );
}

#[test]
fn parked_write_shutdown_releases_the_log() {
    let (cl, l, fs) = cluster_with_short_write_wait("review-drop");
    let (s, mut c) = service_without_snapshots_or_reaper(&cl, l);
    let log = Arc::downgrade(s.service().log());
    bound_client_waits(&c);
    let q = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "r", "drop"))
        .unwrap()
        .object_id;
    c.queue_put_batch(q, &["seed"], true).unwrap();
    set_partitioned(&cl, &fs, true);
    assert!(matches!(
        c.queue_get(q, "c", 1, 0, 60_000, true),
        Err(DataError::Timeout(_))
    ));
    drop(c);
    s.shutdown();
    drop(cl);
    assert!(
        log.upgrade().is_none(),
        "parked removal still owns the service's adapter"
    );
}

#[test]
fn parked_write_serial_set_precedes_the_next_add() {
    let (cl, l, fs) = cluster_with_short_write_wait("review-late-set");
    let mut c = cl.replicas[&l].client();
    bound_client_waits(&c);
    let q = c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "r", "s"))
        .unwrap()
        .object_id;
    assert_eq!(c.counter_add(q, 1, true).unwrap(), 1);
    let idx = cl.replicas[&l].raft.applied_index();
    let term = cl.replicas[&l].raft.leader_term();
    set_partitioned(&cl, &fs, true);
    assert!(matches!(
        c.counter_set(q, 20, true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cl, &fs, idx, 1);
    let mut observer = cl.replicas[&fs[0]].client();
    bound_client_waits(&observer);
    let follower = observer.counter_get(q, true).unwrap();
    let reply = c.counter_add(q, 1, true).unwrap();
    assert_eq!(cl.replicas[&l].raft.leader_term(), term);
    assert_eq!((follower, reply), (20, 21));
}

#[test]
fn parked_write_read_index_can_split_a_two_record_proposal() {
    use rvisor_infra_log::raft::{
        MAX_APPEND_ENTRIES_BYTES, PersistAck, RaftCore, RaftCoreConfig, RaftEffect as E,
        RecoveredState, Role,
    };
    use std::collections::VecDeque;
    // Third voter is isolated. Nodes 1 and 2 exchange the unmodified core's own effects.
    fn pump(
        nodes: &mut [RaftCore; 2],
        origin: usize,
        effects: Vec<E>,
        now: u64,
        hold: u64,
        read: &mut Option<u64>,
    ) {
        let mut work: VecDeque<_> = effects.into_iter().map(|e| (origin, e)).collect();
        let limit = Instant::now() + Duration::from_secs(5);
        while let Some((i, eff)) = work.pop_front() {
            assert!(Instant::now() < limit);
            let mut more = vec![];
            let mut target = i;
            match eff {
                E::SendRpc { to: 3, .. } => continue,
                E::SendRpc { to, rpc } => {
                    target = to as usize - 1;
                    nodes[target].handle_rpc(rpc, now, &mut more);
                }
                E::BroadcastRpc { targets, rpc } => {
                    work.extend(targets.into_iter().map(|to| {
                        (
                            i,
                            E::SendRpc {
                                to,
                                rpc: rpc.clone(),
                            },
                        )
                    }));
                }
                E::Persist(req) => {
                    if i == 1 && req.entries.iter().any(|e| e.index >= hold) {
                        continue;
                    }
                    nodes[i].on_persisted(
                        PersistAck {
                            persist_id: req.persist_id,
                        },
                        now,
                        &mut more,
                    );
                }
                E::ApplyCommitted { up_to_index, .. } => {
                    nodes[i].on_applied(up_to_index, &mut more)
                }
                E::CompleteReadIndex { result, .. } => *read = Some(result.unwrap()),
                _ => {}
            }
            work.extend(more.into_iter().map(|e| (target, e)));
        }
    }

    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let group = ClusterConfig::voters_only(vec![(1, addr), (2, addr), (3, addr)]);
    let mut nodes = [1, 2].map(|id| {
        let mut cfg = RaftCoreConfig::new(id);
        cfg.heartbeat_interval_ms = 20;
        cfg.check_quorum_timeout_ms = 480;
        RaftCore::new(cfg, group.clone(), RecoveredState::default(), 0)
    });
    let mut now = 1000;
    let mut read = None;
    let mut e = vec![];
    nodes[0].tick(now, &mut e);
    pump(&mut nodes, 0, e, now, u64::MAX, &mut read);
    assert_eq!(nodes[0].role(), Role::Leader);
    let term = nodes[0].current_term();
    let mut e = vec![];
    let entries = nodes[0]
        .propose_batch(
            vec![vec![1; MAX_APPEND_ENTRIES_BYTES], vec![2]],
            Some(term),
            now,
            &mut e,
        )
        .unwrap();
    let (first, last) = (entries[0].0, entries[1].0);
    pump(&mut nodes, 0, e, now, last, &mut read);
    for _ in 0..250 {
        now += 20;
        for i in 0..2 {
            let mut e = vec![];
            nodes[i].tick(now, &mut e);
            pump(&mut nodes, i, e, now, last, &mut read);
        }
    }
    let mut e = vec![];
    nodes[0].read_index(9, now, &mut e);
    pump(&mut nodes, 0, e, now, last, &mut read);
    assert_eq!(nodes[0].role(), Role::Leader);
    assert_eq!(nodes[0].current_term(), term);
    assert_eq!(
        (nodes[1].applied_index(), nodes[0].commit_index(), read),
        (first, first, Some(first))
    );
    assert_eq!(last, first + 1);
}

#[test]
fn delete_by_follower_handle_after_a_timed_out_create_deletes_the_committed_object() {
    let (cl, leader, followers) = cluster_with_short_write_wait("delete-after-create-timeout");
    let replica = &cl.replicas[&leader];
    let mut publisher = replica.client();
    let mut follower = cl.replicas[&followers[0]].client();
    bound_client_waits(&publisher);
    bound_client_waits(&follower);
    publisher
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "late", "seed"))
        .unwrap();
    let req = CreateOrOpenReq::named(ObjectKind::Dict, "late", "dict");
    let term = replica.raft.leader_term();
    let before = replica.raft.commit_index();
    set_partitioned(&cl, &followers, true);
    let answer = publisher.create_or_open(&req);
    reconnect_and_wait(&cl, &followers, before, 1);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
    let id = follower
        .open_object_with_flags("late", "dict", Some(ObjectKind::Dict), FLAG_STALE_OK)
        .unwrap()
        .object_id;
    let committed = replica.raft.commit_index();
    let deleted = publisher.delete_object(id).unwrap();
    let after_delete = replica.raft.commit_index();
    replica
        .server
        .as_ref()
        .unwrap()
        .service()
        .recover_leadership()
        .unwrap();
    let reopened = publisher.open_object("late", "dict", Some(ObjectKind::Dict));
    assert_eq!(replica.raft.leader_term(), term);
    assert_eq!(
        (deleted, committed, after_delete),
        (true, before + 1, committed + 1)
    );
    assert!(
        matches!(reopened, Err(DataError::NotFound(_))),
        "deleted object must stay absent after recovery, got {reopened:?}"
    );
}

#[test]
fn replay_after_a_lost_create_installs_the_winning_counter_on_the_old_member() {
    let (cl, leader, _) = cluster_with_short_write_wait("replay-lost-create");
    let (_server, mut old) = service_without_snapshots_or_reaper(&cl, leader);
    bound_client_waits(&old);
    let seed = old
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "lost", "seed"))
        .unwrap()
        .object_id;
    cl.wait_all_applied(
        cl.replicas[&leader].raft.commit_index(),
        Duration::from_secs(8),
    );
    let lost = CreateOrOpenReq::named(ObjectKind::Dict, "lost", "dict");
    set_partitioned(&cl, &[leader], true);
    let answer = old.create_or_open(&lost);
    let next = cl
        .wait_for_leader(Duration::from_secs(12), Some(leader))
        .unwrap();
    let mut client = cl.replicas[&next].client();
    bound_client_waits(&client);
    let winner = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "won",
            "counter",
        ))
        .unwrap();
    let id = winner.object_id;
    let added = client.counter_add(id, 7, true).unwrap();
    let retry = client.create_or_open(&lost).unwrap();
    set_partitioned(&cl, &[leader], false);
    cl.wait_all_applied(
        cl.replicas[&next].raft.commit_index(),
        Duration::from_secs(8),
    );
    let mut read = |stale| {
        let flags = if stale { FLAG_STALE_OK } else { 0 };
        (
            old.open_object_with_flags("won", "counter", Some(ObjectKind::Counter), flags)
                .map(|r| r.object_id)
                .map_err(|e| e.status_code()),
            old.counter_get(id, stale).map_err(|e| e.status_code()),
        )
    };
    let follower_read = read(true);
    cl.replicas[&next]
        .raft_log
        .transfer_leadership(Some(leader), Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        cl.wait_for_leader(Duration::from_secs(8), Some(next)),
        Some(leader)
    );
    let leader_read = read(false);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
    assert!(winner.created && retry.created);
    assert_eq!((id, added, retry.object_id), (seed + 1, 7, id + 1));
    assert_eq!(
        (follower_read, leader_read),
        ((Ok(id), Ok(7)), (Ok(id), Ok(7)))
    );
}
