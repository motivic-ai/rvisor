#![forbid(unsafe_code)]

//! End-to-end integration tests for bounded `Dict` capacity (`CreateOrOpenReq::capacity`) and
//! deterministic entry TTL (`CreateOrOpenReq::ttl_ms`) (#1636):
//! - Bounded recent exited-job history table (`capacity = 64, ttl_ms = 500`):
//!   - Writing 200 jobs retains strictly the newest 64 jobs (`DictLen == 64`), deterministically
//!     evicting the oldest 136.
//!   - Advancing `ManualClock` past `ttl_ms` hides expired entries on `DictGet`/`DictLen`/
//!     `DictKeys`/`DictScan`, proactively reaps them on `tick_reaper()`, and releases spilled
//!     blobs from `live_blob_roots()`.
//! - 3-node Raft cluster + compaction + snapshot install onto a restarted node preserves exact
//!   `capacity` eviction order, `expires_at_ms`, and `epoch` identically across leader & followers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataRaftStateMachine, DataServer, DataServerHandle, DataService,
    DataServiceConfig, ListenEndpoint, LocalWalDataLog, ManualClock, ObjectKind, RaftDataLog,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};

#[test]
fn bounded_exited_job_history_capacity_ttl_reap_and_blob_release() {
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg = DataServiceConfig {
        // Low spill threshold so every job exit record spills to BlobStore.
        blob_spill_threshold: 16,
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
        )
        .expect("DataService::open"),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind")
        .with_reaper(false)
        .spawn();
    let mut client = DataClient::connect(server.bound_addr()).expect("connect");

    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "rvisor.control", "exited-jobs");
    req.capacity = 64;
    req.ttl_ms = 500;
    let oid = client.create_or_open(&req).expect("create").object_id;

    // Write 200 exited-job records at t = 10_000..10_199 (all unexpired at t = 10_200).
    for i in 0..200u64 {
        clock.set_ms(10_000 + i);
        let key = format!("job-{i:04}").into_bytes();
        let val = format!("exit-record-payload-for-job-{i:04}-status-0").into_bytes();
        client
            .dict_put(oid, &[(&key[..], &val[..])], true)
            .expect("put");
    }

    clock.set_ms(10_200);
    assert_eq!(client.dict_len(oid, false).expect("len"), 64);

    // Strictly newest 64 (job-0136..job-0199) retained; oldest 136 evicted.
    let old_keys: Vec<Vec<u8>> = (0..136)
        .map(|i| format!("job-{i:04}").into_bytes())
        .collect();
    let old_got = client.dict_get(oid, &old_keys, false).expect("get old");
    assert!(
        old_got.iter().all(Option::is_none),
        "all 136 oldest jobs must be deterministically evicted"
    );

    let new_keys: Vec<Vec<u8>> = (136..200)
        .map(|i| format!("job-{i:04}").into_bytes())
        .collect();
    let new_got = client.dict_get(oid, &new_keys, false).expect("get new");
    assert!(
        new_got.iter().all(Option::is_some),
        "all 64 newest jobs must be retained"
    );

    assert_eq!(
        svc.live_blob_roots().len(),
        64,
        "evicted entries must not retain spilled blob roots"
    );

    // Advance clock to 10_650:
    // - job-0136..job-0150 (written at 10_136..10_150) have expires_at_ms = 10_636..10_650 <= 10_650 -> 15 expired.
    // - job-0151..job-0199 (written at 10_151..10_199) have expires_at_ms = 10_651..10_699 > 10_650 -> 49 live.
    clock.set_ms(10_650);
    assert_eq!(client.dict_len(oid, false).expect("len at 10_650"), 49);
    let check_150 = client
        .dict_get(oid, &[b"job-0150", b"job-0151"], false)
        .expect("get boundary");
    assert!(check_150[0].is_none(), "job-0150 must be hidden as expired");
    assert!(check_150[1].is_some(), "job-0151 must still be live");

    let keys_resp = client.dict_keys(oid, b"job-", 0, 200, false).expect("keys");
    assert_eq!(keys_resp.total_len, 49);
    assert_eq!(
        keys_resp.keys.first().map(Vec::as_slice),
        Some(&b"job-0151"[..])
    );

    let scan_resp = client
        .dict_scan(oid, b"job-", None, 200, 32, false)
        .expect("scan");
    assert!(scan_resp.done);
    assert_eq!(scan_resp.live_len, 49);
    assert_eq!(scan_resp.entries.len(), 49);
    assert_eq!(scan_resp.entries[0].key, b"job-0151");

    // Advance clock past all remaining entries' TTL (10_700) and run tick_reaper():
    // expired entries and their spilled blobs must be proactively reclaimed!
    clock.set_ms(10_700);
    assert_eq!(client.dict_len(oid, false).expect("len at 10_700"), 0);
    svc.tick_reaper();
    assert_eq!(client.dict_len(oid, false).expect("len after reap"), 0);
    assert!(
        svc.live_blob_roots().is_empty(),
        "tick_reaper must proactively delete expired entries and release their spilled blobs"
    );

    server.shutdown();
}

struct RaftReplica {
    node_id: NodeId,
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    server: Option<DataServerHandle>,
    client_addr: String,
    raft_addr: SocketAddr,
}

impl RaftReplica {
    fn client(&self) -> DataClient {
        DataClient::connect_str(&self.client_addr).expect("connect DataClient")
    }
}

struct RaftCluster {
    replicas: HashMap<NodeId, RaftReplica>,
    clock: Arc<ManualClock>,
    _tmp: tempfile::TempDir,
}

impl RaftCluster {
    fn start(label: &str, start_ms: u64) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(&format!("rvisor-data-dict-ret-{label}-"))
            .tempdir()
            .expect("tempdir");
        let clock = Arc::new(ManualClock::new(start_ms));
        let ids: [NodeId; 3] = [1, 2, 3];

        let mut bounds = Vec::with_capacity(3);
        let mut raft_addrs = Vec::with_capacity(3);
        for &id in &ids {
            let b = BoundRaftNode::bind_ephemeral().expect("bind ephemeral raft");
            raft_addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);

        let mut nodes = Vec::with_capacity(3);
        for (id, b) in ids.into_iter().zip(bounds) {
            let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = 1_000;
            rcfg.election_timeout_max_ms = 2_000;
            rcfg.check_quorum_timeout_ms = 5_000;
            let timeout = rcfg.default_timeout;
            let node = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-west", 1), Some(b))
                    .expect("spawn RaftNode"),
            );
            nodes.push((id, node, timeout));
        }

        let mut replicas = HashMap::new();
        let mut peer_addrs = HashMap::new();
        for (id, raft, timeout) in nodes {
            let raft_addr = raft.local_addr();
            let raft_log =
                Arc::new(RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(timeout));
            let svc_cfg = DataServiceConfig {
                region_name: "us-west".into(),
                region_id: 1,
                // Disable auto-compaction so the test triggers explicit compaction at a known point.
                raft_compact_bytes: 0,
                ..DataServiceConfig::default()
            };
            let svc = Arc::new(
                DataService::with_raft_log(
                    svc_cfg,
                    Arc::clone(&raft_log),
                    Arc::new(MemoryStore::new()),
                    Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
                )
                .expect("DataService::with_raft_log"),
            );
            let server =
                DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
                    .expect("bind")
                    .with_reaper(false)
                    .spawn();
            let client_addr = server.bound_addr().to_string();
            peer_addrs.insert(id, client_addr.clone());
            replicas.insert(
                id,
                RaftReplica {
                    node_id: id,
                    raft,
                    raft_log,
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
            _tmp: tmp,
        };
        cluster
            .wait_for_leader(Duration::from_secs(30), None)
            .expect("initial leader");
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

    fn stop_follower(&mut self, id: NodeId) {
        if let Some(rep) = self.replicas.get_mut(&id) {
            if let Some(srv) = rep.server.take() {
                srv.shutdown();
            }
            rep.raft.kill();
        }
    }

    fn restart_fresh_follower(&mut self, id: NodeId) {
        self.stop_follower(id);
        let raft_addr = self.replicas[&id].raft_addr;
        let mut voter_addrs: Vec<(NodeId, SocketAddr)> = self
            .replicas
            .values()
            .map(|r| (r.node_id, r.raft_addr))
            .collect();
        voter_addrs.sort_unstable_by_key(|&(nid, _)| nid);
        let cluster_cfg = ClusterConfig::voters_only(voter_addrs);

        let bound = {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match BoundRaftNode::<DataRaftStateMachine>::bind(raft_addr) {
                    Ok(b) => break b,
                    Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                    Err(e) => panic!("rebind node {id}: {e}"),
                }
            }
        };
        let mut rcfg = RaftConfig::new(id, cluster_cfg, WalDurability::InMemory, None);
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = 1_000;
        rcfg.election_timeout_max_ms = 2_000;
        rcfg.check_quorum_timeout_ms = 5_000;
        let timeout = rcfg.default_timeout;
        let raft = Arc::new(
            RaftNode::spawn(rcfg, DataRaftStateMachine::new("us-west", 1), Some(bound))
                .expect("respawn RaftNode"),
        );
        let raft_log =
            Arc::new(RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(timeout));
        let svc_cfg = DataServiceConfig {
            region_name: "us-west".into(),
            region_id: 1,
            raft_compact_bytes: 0,
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::with_raft_log(
                svc_cfg,
                Arc::clone(&raft_log),
                Arc::new(MemoryStore::new()),
                Arc::clone(&self.clock) as Arc<dyn rvisor_infra_data::Clock>,
            )
            .expect("DataService::with_raft_log"),
        );
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("bind")
            .with_reaper(false)
            .spawn();
        let client_addr = server.bound_addr().to_string();

        let peer_addrs: HashMap<NodeId, String> = self
            .replicas
            .iter()
            .map(|(&pid, r)| {
                (
                    pid,
                    if pid == id {
                        client_addr.clone()
                    } else {
                        r.client_addr.clone()
                    },
                )
            })
            .collect();
        for (&pid, addr) in &peer_addrs {
            raft_log.set_peer_addr(pid, addr.clone());
        }
        for r in self.replicas.values() {
            r.raft_log.set_peer_addr(id, client_addr.clone());
        }

        self.replicas.insert(
            id,
            RaftReplica {
                node_id: id,
                raft,
                raft_log,
                server: Some(server),
                client_addr,
                raft_addr,
            },
        );
    }
}

impl Drop for RaftCluster {
    fn drop(&mut self) {
        for r in self.replicas.values_mut() {
            if let Some(srv) = r.server.take() {
                srv.shutdown();
            }
            r.raft.kill();
        }
    }
}

#[test]
fn raft_compaction_and_snapshot_install_preserves_capacity_ttl_and_epoch() {
    let mut cluster = RaftCluster::start("snap-install", 50_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("leader");
    let follower_id = *cluster
        .replicas
        .keys()
        .find(|&&id| id != leader_id)
        .expect("follower");

    let mut leader_client = cluster.replicas[&leader_id].client();
    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "rvisor.control", "bounded-snap");
    req.capacity = 4;
    req.ttl_ms = 500;
    let oid = leader_client
        .create_or_open(&req)
        .expect("create")
        .object_id;

    let init = leader_client
        .dict_changes(oid, 0, b"", 10, 0, false)
        .expect("init watch");
    let expected_epoch = init.epoch;
    assert_ne!(expected_epoch, 0);

    // Stop `follower_id` BEFORE writing k0..k5 and compacting so its log genuinely trails the
    // leader's RVDS v5 snapshot and Raft MUST stream InstallSnapshot upon restart.
    cluster.stop_follower(follower_id);

    // Write 6 keys (k0..k5): capacity=4 evicts k0, k1; retains k2 (t=50_002), k3 (50_003),
    // k4 (50_004), k5 (50_005).
    for i in 0..6u64 {
        cluster.clock.set_ms(50_000 + i);
        let k = format!("k{i}").into_bytes();
        let v = format!("v{i}").into_bytes();
        leader_client
            .dict_put(oid, &[(&k[..], &v[..])], true)
            .expect("put");
    }

    // Compact Raft log on leader into an RVDS v5 snapshot, then restart `follower_id` so it MUST
    // catch up via Raft InstallSnapshot!
    let applied = cluster.replicas[&leader_id].raft.applied_index();
    cluster.replicas[&leader_id]
        .raft_log
        .inner()
        .compact_up_to(applied)
        .expect("compact leader into RVDS v5 snapshot");

    cluster.restart_fresh_follower(follower_id);
    let deadline = Instant::now() + Duration::from_secs(15);
    while cluster.replicas[&follower_id].raft.applied_index() < applied {
        assert!(
            Instant::now() < deadline,
            "follower did not install snapshot"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Verify follower received exact epoch and exact 4 keys via stale_ok read.
    let mut follower_client = cluster.replicas[&follower_id].client();
    let f_watch = follower_client
        .dict_changes(oid, 0, b"", 10, 0, true)
        .expect("follower stale watch");
    assert_eq!(f_watch.epoch, expected_epoch);
    assert_eq!(
        follower_client.dict_len(oid, true).expect("follower len"),
        4
    );

    // Promote follower (by transferring/killing old leader) and verify capacity eviction order
    // AND expires_at_ms survived snapshot install identically!
    drop(leader_client);
    drop(follower_client);
    let new_leader = cluster.replicas[&leader_id]
        .raft_log
        .transfer_leadership(Some(follower_id), Duration::from_secs(15))
        .expect("transfer leadership to snapshot-installed follower");
    assert_eq!(new_leader, follower_id);
    let elected = cluster
        .wait_for_leader(Duration::from_secs(15), Some(leader_id))
        .expect("new leader");
    assert_eq!(elected, follower_id);
    let mut nl_client = cluster.replicas[&new_leader].client();

    // At t = 50_503: k2 (exp 50_502) and k3 (exp 50_503) are expired; k4 (50_504) and k5 (50_505) live!
    cluster.clock.set_ms(50_503);
    assert_eq!(nl_client.dict_len(oid, false).expect("new leader len"), 2);
    let boundary = nl_client
        .dict_get(oid, &[b"k2", b"k3", b"k4", b"k5"], false)
        .expect("boundary get");
    assert!(boundary[0].is_none());
    assert!(boundary[1].is_none());
    assert!(boundary[2].is_some());
    assert!(boundary[3].is_some());

    // Inserting k6, k7, k8 at t = 50_503 sweeps k2 & k3 first, leaving 5 keys -> capacity=4 evicts k4!
    for i in 6..=8u64 {
        let k = format!("k{i}").into_bytes();
        let v = format!("v{i}").into_bytes();
        nl_client
            .dict_put(oid, &[(&k[..], &v[..])], true)
            .expect("put post-snapshot");
    }
    assert_eq!(nl_client.dict_len(oid, false).expect("post-put len"), 4);
    let after = nl_client
        .dict_get(oid, &[b"k4", b"k5", b"k6", b"k7", b"k8"], false)
        .expect("after eviction");
    assert!(after[0].is_none(), "k4 must be evicted first by FIFO order");
    assert!(after[1].is_some());
    assert!(after[2].is_some());
    assert!(after[3].is_some());
    assert!(after[4].is_some());

    let nl_watch = nl_client
        .dict_changes(oid, 0, b"", 10, 0, false)
        .expect("new leader watch");
    assert_eq!(nl_watch.epoch, expected_epoch);
}
