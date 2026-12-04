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

#[path = "../schedules/empty_write.rs"]
mod empty_write;

#[path = "../schedules/parked_receipt.rs"]
mod parked_receipt;

mod auto_compaction;
mod cli_and_leases;
mod core_failover;
mod large_snapshots;
mod ordering_and_transfer;
mod parked_writes;
mod queue_expiry_and_locks;
mod scans_and_follower_counts;
mod timed_out_writes;
