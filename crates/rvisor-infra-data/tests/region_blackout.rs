#![forbid(unsafe_code)]

//! Phase 2 P2.5 fault-injection tests for multi-region `(job_id, placement_epoch)` session
//! fencing and peer region blackout / recovery (`Healthy -> Degraded -> Blackout -> Recovering`).
//!
//! All tests use unique per-test temporary directories cleaned up on drop, ephemeral TCP ports
//! (`127.0.0.1:0`) or unique temp Unix domain sockets, and RAII server/cluster handles.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinWriter, Consistency, CreateOrOpenReq, DataClient, DataError, DataLog, DataRaftStateMachine,
    DataServer, DataServerHandle, DataService, DataServiceConfig, DurabilityMode, FLAG_DURABLE,
    JobFence, JobId, ListenEndpoint, LocalWalDataLog, LockMode, MAX_SINGLE_ITEM_PAYLOAD_LEN,
    ManualClock, ObjectKind, Opcode, RaftDataLog, RegionHealth, SystemClock, session_holder_id,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_svid::{DataGrantIssuer, DataGrantKeyPair, DataGrantVerifier};
use rvisor_protocol::{Attempt, DataGrant, PlacementEpoch};

const SLOW_DISK_CHECK_QUORUM_MS: u64 = 5_000;
const ELECTION_TIMEOUT_MIN_MS: u64 = 400;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-blackout-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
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

fn connect_client(addr: &str) -> DataClient {
    let c = DataClient::connect_str(addr).expect("connect DataClient");
    c.set_timeouts(Some(Duration::from_secs(10)), Some(Duration::from_secs(10)))
        .expect("set DataClient timeouts");
    c
}

fn wait_until<F>(timeout: Duration, desc: &str, mut pred: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out after {timeout:?} waiting for: {desc}");
}

struct RaftReplica {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    svc: Arc<DataService>,
    server: Option<DataServerHandle>,
    client_addr: String,
    stopped: bool,
}

impl RaftReplica {
    fn client(&self) -> DataClient {
        connect_client(&self.client_addr)
    }
}

struct RaftCluster {
    replicas: HashMap<NodeId, RaftReplica>,
    clock: Arc<ManualClock>,
    _temp_dir: TempDirGuard,
}

impl RaftCluster {
    fn start_3node(label: &str, start_ms: u64) -> Self {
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
            let mut rcfg = RaftConfig::new(
                id,
                cluster_cfg.clone(),
                WalDurability::Fdatasync,
                Some(state_dir),
            );
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = ELECTION_TIMEOUT_MIN_MS;
            rcfg.election_timeout_max_ms = ELECTION_TIMEOUT_MIN_MS * 2;
            rcfg.check_quorum_timeout_ms = SLOW_DISK_CHECK_QUORUM_MS;
            let sm = DataRaftStateMachine::new("us-east", 1);
            let node = Arc::new(RaftNode::spawn(rcfg, sm, Some(b)).expect("spawn RaftNode"));
            nodes.push((id, node));
        }

        let mut replicas = HashMap::new();
        let mut peer_addrs = HashMap::new();
        for (id, node) in nodes {
            let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&node)));
            let cfg = DataServiceConfig {
                region_name: "us-east".into(),
                region_id: 1,
                raft_compact_bytes: 0,
                ..DataServiceConfig::default()
            };
            let svc = Arc::new(
                DataService::with_raft_log(
                    cfg,
                    Arc::clone(&raft_log),
                    Arc::new(MemoryStore::new()),
                    Arc::clone(&clock) as Arc<dyn rvisor_infra_data::Clock>,
                )
                .expect("open DataService on Raft"),
            );
            let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
                .expect("bind DataServer")
                .spawn();
            let client_addr = srv.bound_addr().to_string();
            peer_addrs.insert(id, client_addr.clone());
            replicas.insert(
                id,
                RaftReplica {
                    raft: node,
                    raft_log,
                    svc,
                    server: Some(srv),
                    client_addr,
                    stopped: false,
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
            _temp_dir: temp_dir,
        };
        let _ = cluster.wait_for_leader(Duration::from_secs(10));
        cluster
    }

    fn wait_for_leader(&self, timeout: Duration) -> NodeId {
        let mut found = None;
        wait_until(timeout, "Raft leader election", || {
            for (&id, r) in &self.replicas {
                if !r.stopped && r.raft.is_leader() && r.raft.read_index().is_ok() {
                    found = Some(id);
                    return true;
                }
            }
            false
        });
        found.unwrap()
    }

    fn stop_node(&mut self, id: NodeId) {
        if let Some(r) = self.replicas.get_mut(&id) {
            r.stopped = true;
            if let Some(srv) = r.server.take() {
                srv.shutdown();
            }
            r.raft.kill();
        }
    }

    fn add_learner(&mut self, leader_id: NodeId, new_id: NodeId) -> NodeId {
        let state_dir = self._temp_dir.path().join(format!("node-{new_id}"));
        let b = BoundRaftNode::bind_ephemeral().expect("bind learner raft port");
        let new_addr = b.addr;

        let mut init_cfg = self.replicas[&leader_id]
            .raft
            .membership()
            .expect("query leader membership");
        if !init_cfg.learners.contains(&new_id) {
            init_cfg.learners.push(new_id);
        }
        if !init_cfg.addrs.iter().any(|&(id, _)| id == new_id) {
            init_cfg.addrs.push((new_id, new_addr));
        }

        let mut rcfg = RaftConfig::new(new_id, init_cfg, WalDurability::Fdatasync, Some(state_dir));
        rcfg.heartbeat_interval_ms = 25;
        rcfg.election_timeout_min_ms = ELECTION_TIMEOUT_MIN_MS;
        rcfg.election_timeout_max_ms = ELECTION_TIMEOUT_MIN_MS * 2;
        rcfg.check_quorum_timeout_ms = SLOW_DISK_CHECK_QUORUM_MS;
        let sm = DataRaftStateMachine::new("us-east", 1);
        let node = Arc::new(RaftNode::spawn(rcfg, sm, Some(b)).expect("spawn learner RaftNode"));

        let leader = self.replicas.get(&leader_id).expect("leader exists");
        leader
            .raft
            .add_learner(new_id, new_addr)
            .expect("add_learner");

        let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&node)));
        let cfg = DataServiceConfig {
            region_name: "us-east".into(),
            region_id: 1,
            raft_compact_bytes: 0,
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::with_raft_log(
                cfg,
                Arc::clone(&raft_log),
                Arc::new(MemoryStore::new()),
                Arc::clone(&self.clock) as Arc<dyn rvisor_infra_data::Clock>,
            )
            .expect("open learner DataService"),
        );
        let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("bind learner DataServer")
            .spawn();
        let client_addr = srv.bound_addr().to_string();

        self.replicas.insert(
            new_id,
            RaftReplica {
                raft: node,
                raft_log,
                svc,
                server: Some(srv),
                client_addr,
                stopped: false,
            },
        );
        new_id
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

fn spawn_wal_region(
    region_name: &str,
    region_id: u32,
    wal_dir: &Path,
    sock_path: &Path,
    remote_regions: HashMap<String, String>,
    blackout_failure_threshold: u32,
) -> (Arc<DataService>, DataServerHandle) {
    let log =
        Arc::new(LocalWalDataLog::open(wal_dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap());
    let cfg = DataServiceConfig {
        region_name: region_name.into(),
        region_id,
        remote_regions,
        blackout_failure_threshold,
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg,
            log as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open regional DataService"),
    );
    let srv = DataServer::bind(
        ListenEndpoint::Unix(sock_path.to_path_buf()),
        Arc::clone(&svc),
    )
    .expect("bind regional Unix DataServer")
    .spawn();
    (svc, srv)
}

// ---------------------------------------------------------------------------
// Test 1: Epoch-fenced session supersedes origin lock & ephemeral objects
// ---------------------------------------------------------------------------

#[test]
fn epoch_fenced_session_supersedes_origin_lock_and_ephemeral_objects() {
    let dir = TempDirGuard::new("fenced-supersede");
    let log = Arc::new(
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let mut cli = connect_client(&srv.bound_addr().to_string());

    let job = JobId::new(1, 42);
    let other_job = JobId::new(1, 99);

    // Open fenced session for (1, 42) at epoch=1, plus a second connection at the same epoch.
    let (sid1, _exp1) = cli
        .session_open_fenced(60_000, job, 1, 1)
        .expect("open epoch=1 fenced session");
    let (sid1b, _) = cli
        .session_open_fenced(60_000, job, 1, 1)
        .expect("same-epoch multi-connection session allowed");
    assert_ne!(sid1, sid1b);

    // Unrelated job at epoch=1 must remain unaffected.
    let (other_sid, _) = cli
        .session_open_fenced(60_000, other_job, 1, 1)
        .expect("open unrelated job session");

    // Create a shared durable lock and an ephemeral Dict owned by sid1.
    let lock = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "ns", "job-lock"))
        .expect("create lock");
    let eph_dict = cli
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "ns", sid1))
        .expect("create ephemeral dict");
    cli.dict_put(eph_dict.object_id, &[(b"k", b"v")], false)
        .expect("write ephemeral dict");

    // Epoch 1 acquires the lock using its session-bound holder ID.
    let h1 = session_holder_id(sid1);
    let g1 = cli
        .lock_acquire(lock.object_id, &h1, LockMode::Exclusive, 60_000, 0)
        .expect("epoch=1 lock acquire");
    assert!(g1.fencing_token >= 1);

    // Rescheduled sandbox opens fenced session at epoch=2 -> immediately revokes epoch=1 sessions,
    // releases sid1's lock, and deletes sid1's ephemeral Dict!
    let (sid2, _exp2) = cli
        .session_open_fenced(60_000, job, 1, 2)
        .expect("open epoch=2 fenced session");
    assert_eq!(svc.highest_fence(job).map(|f| f.epoch), Some(2));

    // Ephemeral Dict owned by sid1 is gone.
    let eph_err = cli
        .dict_get(eph_dict.object_id, &[b"k"], false)
        .unwrap_err();
    assert!(
        matches!(eph_err, DataError::NotFound(_)),
        "ephemeral dict should be deleted on epoch revocation, got {eph_err:?}"
    );

    // Epoch 2 immediately acquires the same lock with strictly higher fencing token.
    let h2 = session_holder_id(sid2);
    let g2 = cli
        .lock_acquire(lock.object_id, &h2, LockMode::Exclusive, 60_000, 0)
        .expect("epoch=2 lock acquire after epoch=1 revocation");
    assert!(
        g2.fencing_token > g1.fencing_token,
        "fencing token must strictly advance: {} > {}",
        g2.fencing_token,
        g1.fencing_token
    );

    // Late heartbeat / lock renew / lock acquire from revoked epoch=1 sessions fail cleanly.
    let hb1 = cli.heartbeat_session(sid1, 60_000).unwrap_err();
    assert!(
        matches!(hb1, DataError::FencingTokenStale(_)),
        "revoked sid1 heartbeat must fail with FencingTokenStale, got {hb1:?}"
    );
    let hb1b = cli.heartbeat_session(sid1b, 60_000).unwrap_err();
    assert!(
        matches!(hb1b, DataError::FencingTokenStale(_)),
        "revoked sid1b heartbeat must fail with FencingTokenStale, got {hb1b:?}"
    );
    let renew1 = cli
        .lock_renew(lock.object_id, &h1, g1.fencing_token, 60_000)
        .unwrap_err();
    assert!(
        matches!(renew1, DataError::FencingTokenStale(_)),
        "revoked epoch=1 lock_renew must fail with FencingTokenStale, got {renew1:?}"
    );
    let acq1 = cli
        .lock_acquire(lock.object_id, &h1, LockMode::Exclusive, 60_000, 0)
        .unwrap_err();
    assert!(
        matches!(acq1, DataError::FencingTokenStale(_)),
        "revoked epoch=1 lock_acquire must fail with FencingTokenStale, got {acq1:?}"
    );

    // Late SessionOpenFenced(epoch=1) is rejected with FencingTokenStale.
    let stale_open = cli.session_open_fenced(60_000, job, 1, 1).unwrap_err();
    assert!(
        matches!(&stale_open, DataError::FencingTokenStale(msg)
            if msg == "job-000g00000000001a incarnation 1 placement_epoch 1 < active incarnation 1 placement_epoch 2"),
        "stale epoch=1 open must fail with FencingTokenStale and name the job, got {stale_open:?}"
    );

    // Unrelated job's session is still healthy.
    cli.heartbeat_session(other_sid, 60_000)
        .expect("unrelated job session remains active");

    srv.shutdown();
}

// ---------------------------------------------------------------------------
// Test 2: Epoch fencing persists across WAL restart & Raft failover/snapshot
// ---------------------------------------------------------------------------

#[test]
fn epoch_fencing_persists_across_wal_restart_and_raft_failover() {
    // Part A: Single-node WAL restart (`WalFdatasyncGroupCommit`).
    {
        let dir = TempDirGuard::new("wal-restart");
        let job = JobId::new(2, 7);

        {
            let log = Arc::new(
                LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
            );
            let svc = Arc::new(
                DataService::open(
                    DataServiceConfig::default(),
                    log as Arc<dyn DataLog>,
                    Arc::new(MemoryStore::new()),
                    Arc::new(SystemClock::new()),
                )
                .unwrap(),
            );
            let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
                .unwrap()
                .spawn();
            let mut cli = connect_client(&srv.bound_addr().to_string());

            let _ = cli.session_open_fenced(60_000, job, 1, 1).unwrap();
            let _ = cli.session_open_fenced(60_000, job, 1, 3).unwrap();
            assert_eq!(svc.highest_fence(job).map(|f| f.epoch), Some(3));
            srv.shutdown();
        }

        // Reopen from the same WAL directory and verify epoch=3 survived.
        {
            let log = Arc::new(
                LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
            );
            let svc = Arc::new(
                DataService::open(
                    DataServiceConfig::default(),
                    log as Arc<dyn DataLog>,
                    Arc::new(MemoryStore::new()),
                    Arc::new(SystemClock::new()),
                )
                .unwrap(),
            );
            assert_eq!(svc.highest_fence(job).map(|f| f.epoch), Some(3));
            let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
                .unwrap()
                .spawn();
            let mut cli = connect_client(&srv.bound_addr().to_string());

            assert!(matches!(
                cli.session_open_fenced(60_000, job, 1, 1),
                Err(DataError::FencingTokenStale(_))
            ));
            assert!(matches!(
                cli.session_open_fenced(60_000, job, 1, 2),
                Err(DataError::FencingTokenStale(_))
            ));
            let _ = cli
                .session_open_fenced(60_000, job, 1, 3)
                .expect("equal epoch=3 allowed after restart");
            let _ = cli
                .session_open_fenced(60_000, job, 1, 4)
                .expect("higher epoch=4 allowed after restart");
            srv.shutdown();
        }
    }

    // Part B: 3-node Raft leader kill + failover + snapshot compaction + InstallSnapshot catch-up.
    {
        let mut cluster = RaftCluster::start_3node("raft-fencing", 1_000_000);
        let leader1 = cluster.wait_for_leader(Duration::from_secs(10));
        let job = JobId::new(3, 100);

        let (sid5, lock_id, eph_id, token5) = {
            let mut cli = cluster.replicas[&leader1].client();
            let _ = cli.session_open_fenced(60_000, job, 1, 1).unwrap();
            let (sid5, _) = cli.session_open_fenced(60_000, job, 1, 5).unwrap();
            let lock = cli
                .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "ns", "raft-lock"))
                .unwrap();
            let eph = cli
                .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "ns", sid5))
                .unwrap();
            cli.dict_put(eph.object_id, &[(b"phase", b"epoch5")], true)
                .unwrap();
            let g = cli
                .lock_acquire(
                    lock.object_id,
                    &session_holder_id(sid5),
                    LockMode::Exclusive,
                    60_000,
                    0,
                )
                .unwrap();
            (sid5, lock.object_id, eph.object_id, g.fencing_token)
        };

        // Compact the Raft log on leader1 into an RVDS snapshot.
        let compact_idx = cluster.replicas[&leader1].raft.last_index();
        assert!(compact_idx >= 4);
        cluster.replicas[&leader1]
            .raft
            .compact_up_to(compact_idx)
            .expect("compact Raft log into RVDS snapshot");

        // Add a fresh learner (node 4) so it MUST catch up via InstallSnapshot of that RVDS.
        let learner_id = cluster.add_learner(leader1, 4);
        wait_until(
            Duration::from_secs(10),
            "learner catches up via InstallSnapshot",
            || {
                cluster.replicas[&learner_id]
                    .raft
                    .query_state(move |sm| {
                        sm.service().highest_fence(job).map(|f| f.epoch) == Some(5)
                    })
                    .unwrap_or(false)
            },
        );

        // Kill leader1 and wait for a new leader among the remaining voters.
        cluster.stop_node(leader1);
        let leader2 = cluster.wait_for_leader(Duration::from_secs(10));
        assert_ne!(leader2, leader1);

        let mut cli2 = cluster.replicas[&leader2].client();
        // Stale epoch=4 is rejected on the new leader.
        let stale = cli2.session_open_fenced(60_000, job, 1, 4).unwrap_err();
        assert!(
            matches!(stale, DataError::FencingTokenStale(_)),
            "new Raft leader must reject stale epoch=4, got {stale:?}"
        );

        // Epoch=6 succeeds on the new leader, revoking epoch=5's session, lock, and ephemeral dict!
        let (sid6, _) = cli2.session_open_fenced(60_000, job, 1, 6).unwrap();
        assert!(matches!(
            cli2.dict_get(eph_id, &[b"phase"], false),
            Err(DataError::NotFound(_))
        ));
        let g6 = cli2
            .lock_acquire(
                lock_id,
                &session_holder_id(sid6),
                LockMode::Exclusive,
                60_000,
                0,
            )
            .expect("epoch=6 acquires lock after failover revocation");
        assert!(g6.fencing_token > token5);
        assert!(matches!(
            cli2.heartbeat_session(sid5, 60_000),
            Err(DataError::FencingTokenStale(_))
        ));
    }
}

// ---------------------------------------------------------------------------
// Test 3: Regional CRDT blackout partition & recovery convergence
// ---------------------------------------------------------------------------

#[test]
fn regional_crdt_blackout_partition_and_recovery_convergence() {
    let dir = TempDirGuard::new("crdt-blackout");
    let east_wal = dir.path().join("east-wal");
    let west_wal = dir.path().join("west-wal");
    let east_sock = dir.path().join("us-east.sock");
    let west_sock = dir.path().join("us-west.sock");
    let east_uri = format!("unix://{}", east_sock.display());
    let west_uri = format!("unix://{}", west_sock.display());

    let (east_svc, east_srv) = spawn_wal_region(
        "us-east",
        1,
        &east_wal,
        &east_sock,
        HashMap::from([("us-west".into(), west_uri.clone())]),
        3,
    );
    let (west_svc, west_srv) = spawn_wal_region(
        "us-west",
        2,
        &west_wal,
        &west_sock,
        HashMap::from([("us-east".into(), east_uri.clone())]),
        3,
    );

    // East's reaper may probe west before west has bound its socket, and is then `Degraded`
    // until its next pass.
    wait_until(Duration::from_secs(5), "east sees west healthy", || {
        east_svc.remote_region_health("us-west") == Some(RegionHealth::Healthy)
    });
    assert_eq!(
        west_svc.remote_region_health("us-east"),
        Some(RegionHealth::Healthy)
    );

    let mut east_cli = connect_client(&east_uri);
    let mut west_cli = connect_client(&west_uri);

    // Create durable regional Dict & Counter on both regions.
    let mut dict_req = CreateOrOpenReq::named(ObjectKind::Dict, "app", "shared-dict");
    dict_req.consistency = Consistency::Regional;
    dict_req.durable_default = true;
    let east_dict = east_cli.create_or_open(&dict_req).unwrap();
    let _west_dict = west_cli.create_or_open(&dict_req).unwrap();

    let mut ctr_req = CreateOrOpenReq::named(ObjectKind::Counter, "app", "shared-counter");
    ctr_req.consistency = Consistency::Regional;
    ctr_req.durable_default = true;
    let east_ctr = east_cli.create_or_open(&ctr_req).unwrap();
    let west_ctr = west_cli.create_or_open(&ctr_req).unwrap();

    // Baseline pre-blackout writes + sync.
    east_cli
        .dict_put(east_dict.object_id, &[(b"base", b"from-east")], true)
        .unwrap();
    east_cli.counter_add(east_ctr.object_id, 10, true).unwrap();
    east_svc.sync_cross_region_once();

    assert_eq!(west_cli.counter_get(west_ctr.object_id, false).unwrap(), 10);

    // Simulate confirmed blackout of `us-west` by shutting down its server.
    drop(west_cli);
    west_srv.shutdown();

    // Reset any background reaper ticks that fired during shutdown so we can assert the exact
    // 1st/2nd/3rd failure transitions (`Healthy -> Degraded -> Blackout`) deterministically.
    east_svc.set_remote_region_health("us-west", RegionHealth::Healthy);
    assert!(east_svc.probe_remote_region("us-west").is_err());
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Degraded)
    );
    assert!(east_svc.probe_remote_region("us-west").is_err());
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Degraded)
    );
    assert!(east_svc.probe_remote_region("us-west").is_err());
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Blackout)
    );

    // While partitioned, `us-east` continues accepting independent regional writes.
    east_cli
        .dict_put(
            east_dict.object_id,
            &[(b"east_during_blackout", b"v_east")],
            true,
        )
        .unwrap();
    east_cli.counter_add(east_ctr.object_id, 25, true).unwrap();
    // Sync attempt during blackout leaves `us-west` in Blackout and preserves dirty deltas.
    let _ = east_svc.sync_cross_region_once();
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Blackout)
    );

    // Restart `us-west` on the same Unix socket path (from its persistent WAL), and write
    // independent `us-west` mutations before full convergence.
    let (west_svc2, west_srv2) = spawn_wal_region(
        "us-west",
        2,
        &west_wal,
        &west_sock,
        HashMap::from([("us-east".into(), east_uri.clone())]),
        3,
    );
    let mut west_cli2 = connect_client(&west_uri);
    let west_dict2 = west_cli2.create_or_open(&dict_req).unwrap();
    let west_ctr2 = west_cli2.create_or_open(&ctr_req).unwrap();

    west_cli2
        .dict_put(
            west_dict2.object_id,
            &[(b"west_after_restart", b"v_west")],
            true,
        )
        .unwrap();
    west_cli2.counter_add(west_ctr2.object_id, 7, true).unwrap();

    // Probe transitions `Blackout -> Recovering`, then full anti-entropy sync transitions
    // `Recovering -> Healthy`!
    east_svc.set_remote_region_health("us-west", RegionHealth::Blackout);
    let probed = east_svc
        .probe_remote_region("us-west")
        .expect("probe succeeds once us-west is back");
    assert_eq!(probed, RegionHealth::Recovering);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Recovering)
    );

    // A background sync tick may overlap the manual pass and temporarily hold the peer's
    // durable gate, returning `TxConflict` until the in-flight sync finishes.
    wait_until(
        Duration::from_secs(5),
        "east and west reach Healthy and converge after blackout",
        || {
            east_svc.sync_cross_region_once();
            west_svc2.sync_cross_region_once();
            east_svc.remote_region_health("us-west") == Some(RegionHealth::Healthy)
                && west_svc2.remote_region_health("us-east") == Some(RegionHealth::Healthy)
                && east_cli
                    .dict_get(east_dict.object_id, &[b"west_after_restart"], false)
                    .ok()
                    .and_then(|v| v.into_iter().next().flatten())
                    .is_some()
                && west_cli2
                    .dict_get(west_dict2.object_id, &[b"east_during_blackout"], false)
                    .ok()
                    .and_then(|v| v.into_iter().next().flatten())
                    .is_some()
        },
    );
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Healthy)
    );
    assert_eq!(
        west_svc2.remote_region_health("us-east"),
        Some(RegionHealth::Healthy)
    );

    // Both regions converge to exact identical Dict and Counter state!
    let keys: [&[u8]; 3] = [b"base", b"east_during_blackout", b"west_after_restart"];
    let east_vals: Vec<Option<Vec<u8>>> = east_cli
        .dict_get(east_dict.object_id, &keys, false)
        .unwrap()
        .into_iter()
        .map(|o| o.map(|i| i.value))
        .collect();
    let west_vals: Vec<Option<Vec<u8>>> = west_cli2
        .dict_get(west_dict2.object_id, &keys, false)
        .unwrap()
        .into_iter()
        .map(|o| o.map(|i| i.value))
        .collect();
    assert_eq!(
        east_vals,
        vec![
            Some(b"from-east".to_vec()),
            Some(b"v_east".to_vec()),
            Some(b"v_west".to_vec()),
        ]
    );
    assert_eq!(east_vals, west_vals);

    let east_sum = east_cli.counter_get(east_ctr.object_id, false).unwrap();
    let west_sum = west_cli2.counter_get(west_ctr2.object_id, false).unwrap();
    assert_eq!(east_sum, 42);
    assert_eq!(west_sum, 42);

    west_srv2.shutdown();
    east_srv.shutdown();
}

// ---------------------------------------------------------------------------
// Test 4: Global object home-region blackout degrades writes, preserves stale
//         reads, and recovers cleanly
// ---------------------------------------------------------------------------

#[test]
fn global_object_home_region_blackout_degrades_writes_preserves_stale_reads_and_recovers() {
    let dir = TempDirGuard::new("global-blackout");
    let east_wal = dir.path().join("east-wal");
    let west_wal = dir.path().join("west-wal");
    let east_sock = dir.path().join("us-east.sock");
    let west_sock = dir.path().join("us-west.sock");
    let east_uri = format!("unix://{}", east_sock.display());
    let west_uri = format!("unix://{}", west_sock.display());

    let (_east_svc, east_srv) =
        spawn_wal_region("us-east", 1, &east_wal, &east_sock, HashMap::new(), 3);
    let (west_svc, west_srv) = spawn_wal_region(
        "us-west",
        2,
        &west_wal,
        &west_sock,
        HashMap::from([("us-east".into(), east_uri.clone())]),
        3,
    );

    let mut west_cli = connect_client(&west_uri);

    // Create Global Dict & Counter homed in `us-east`, accessed via `us-west`.
    let mut dict_req = CreateOrOpenReq::named(ObjectKind::Dict, "global-ns", "config");
    dict_req.consistency = Consistency::Global;
    dict_req.durable_default = true;
    dict_req.home_region = "us-east".into();
    let g_dict = west_cli.create_or_open(&dict_req).unwrap();

    let mut ctr_req = CreateOrOpenReq::named(ObjectKind::Counter, "global-ns", "quota");
    ctr_req.consistency = Consistency::Global;
    ctr_req.durable_default = true;
    ctr_req.home_region = "us-east".into();
    let g_ctr = west_cli.create_or_open(&ctr_req).unwrap();

    // Healthy: strong writes & reads succeed and populate `us-west`'s local replica cache.
    west_cli
        .dict_put(g_dict.object_id, &[(b"feature", b"enabled")], true)
        .unwrap();
    let strong_read = west_cli
        .dict_get(g_dict.object_id, &[b"feature"], false)
        .unwrap();
    assert_eq!(strong_read[0].as_ref().unwrap().value, b"enabled");

    assert_eq!(
        west_cli.counter_add(g_ctr.object_id, 100, true).unwrap(),
        100
    );
    assert_eq!(west_cli.counter_get(g_ctr.object_id, false).unwrap(), 100);

    // Stop `us-east` (home region blackout).
    east_srv.shutdown();

    // Drive `us-west` to detect `Healthy -> Degraded -> Blackout` deterministically.
    west_svc.set_remote_region_health("us-east", RegionHealth::Healthy);
    assert!(
        west_cli
            .dict_put(g_dict.object_id, &[(b"k", b"1")], true)
            .is_err()
    );
    assert_eq!(
        west_svc.remote_region_health("us-east"),
        Some(RegionHealth::Degraded)
    );
    assert!(
        west_cli
            .dict_put(g_dict.object_id, &[(b"k", b"2")], true)
            .is_err()
    );
    assert!(
        west_cli
            .dict_put(g_dict.object_id, &[(b"k", b"3")], true)
            .is_err()
    );
    assert_eq!(
        west_svc.remote_region_health("us-east"),
        Some(RegionHealth::Blackout)
    );

    // While `us-east` is in Blackout: strong writes/reads fail FAST without hanging.
    let t0 = Instant::now();
    let err_put = west_cli
        .dict_put(g_dict.object_id, &[(b"feature", b"blocked")], true)
        .unwrap_err();
    let err_get = west_cli
        .dict_get(g_dict.object_id, &[b"feature"], false)
        .unwrap_err();
    let err_ctr = west_cli.counter_add(g_ctr.object_id, 1, true).unwrap_err();
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "blackout fast-fail should return immediately, took {:?}",
        t0.elapsed()
    );
    assert!(
        err_put.to_string().contains("blackout")
            && err_get.to_string().contains("blackout")
            && err_ctr.to_string().contains("blackout"),
        "expected blackout fast-fail errors, got put={err_put:?}, get={err_get:?}, ctr={err_ctr:?}"
    );

    // Meanwhile, `FLAG_STALE_OK` reads on `us-west` continue serving the last replicated value!
    let stale_dict = west_cli
        .dict_get(g_dict.object_id, &[b"feature"], true)
        .expect("FLAG_STALE_OK dict read must succeed during home-region blackout");
    assert_eq!(stale_dict[0].as_ref().unwrap().value, b"enabled");
    let stale_ctr = west_cli
        .counter_get(g_ctr.object_id, true)
        .expect("FLAG_STALE_OK counter read must succeed during home-region blackout");
    assert_eq!(stale_ctr, 100);

    // Restart `us-east` from its persistent WAL on the same Unix socket -> Recovering -> Healthy.
    let (_east_svc2, east_srv2) =
        spawn_wal_region("us-east", 1, &east_wal, &east_sock, HashMap::new(), 3);
    west_svc.set_remote_region_health("us-east", RegionHealth::Blackout);
    assert_eq!(
        west_svc.probe_remote_region("us-east").unwrap(),
        RegionHealth::Recovering
    );
    west_svc.sync_cross_region_once();
    assert_eq!(
        west_svc.remote_region_health("us-east"),
        Some(RegionHealth::Healthy)
    );

    // Strong reads and writes resume cleanly with zero data loss!
    let post_read = west_cli
        .dict_get(g_dict.object_id, &[b"feature"], false)
        .expect("strong read resumes after recovery");
    assert_eq!(post_read[0].as_ref().unwrap().value, b"enabled");
    west_cli
        .dict_put(g_dict.object_id, &[(b"after_recovery", b"ok")], true)
        .expect("strong write resumes after recovery");
    assert_eq!(
        west_cli.counter_add(g_ctr.object_id, 50, true).unwrap(),
        150
    );
    assert_eq!(west_cli.counter_get(g_ctr.object_id, false).unwrap(), 150);

    west_srv.shutdown();
    east_srv2.shutdown();
}

// ---------------------------------------------------------------------------
// Test 5: Raft region blackout evacuation with epoch-fenced failover
// ---------------------------------------------------------------------------

#[test]
fn raft_region_blackout_evacuation_with_epoch_fenced_failover() {
    let mut cluster = RaftCluster::start_3node("raft-evac-fenced", 2_000_000);
    let leader1 = cluster.wait_for_leader(Duration::from_secs(10));
    let job = JobId::new(7, 777);

    // Epoch 1 opens fenced session, acquires a durable lock, and creates an ephemeral Dict.
    let (sid1, lock_id, eph_id, token1) = {
        let mut cli = cluster.replicas[&leader1].client();
        let (sid1, _) = cli.session_open_fenced(60_000, job, 1, 1).unwrap();
        let lock = cli
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Lock,
                "evac",
                "sandbox-lease",
            ))
            .unwrap();
        let eph = cli
            .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "evac", sid1))
            .unwrap();
        cli.dict_put(eph.object_id, &[(b"state", b"origin")], true)
            .unwrap();
        let g1 = cli
            .lock_acquire(
                lock.object_id,
                &session_holder_id(sid1),
                LockMode::Exclusive,
                60_000,
                0,
            )
            .unwrap();
        (sid1, lock.object_id, eph.object_id, g1.fencing_token)
    };

    // First Raft leader failover: verify epoch=1 lease survives leadership change intact.
    cluster.stop_node(leader1);
    let leader2 = cluster.wait_for_leader(Duration::from_secs(10));
    assert_ne!(leader2, leader1);

    let mut cli2 = cluster.replicas[&leader2].client();
    let h1 = session_holder_id(sid1);
    let chk1 = cli2
        .lock_check(lock_id, &h1, token1)
        .expect("epoch=1 lock still valid after first Raft failover");
    assert_eq!(chk1.fencing_token, token1);

    // Rescheduled sandbox at epoch=2 opens fenced session on leader2 -> supersedes epoch=1!
    let (sid2, _) = cli2
        .session_open_fenced(60_000, job, 1, 2)
        .expect("epoch=2 fenced session open");
    assert!(matches!(
        cli2.dict_get(eph_id, &[b"state"], false),
        Err(DataError::NotFound(_))
    ));

    let h2 = session_holder_id(sid2);
    let g2 = cli2
        .lock_acquire(lock_id, &h2, LockMode::Exclusive, 60_000, 0)
        .expect("epoch=2 acquires lock with strictly higher fencing token");
    assert!(g2.fencing_token > token1);

    // Resurrected epoch=1 client attempting any fenced operation is cleanly rejected.
    assert!(matches!(
        cli2.session_open_fenced(60_000, job, 1, 1),
        Err(DataError::FencingTokenStale(_))
    ));
    assert!(matches!(
        cli2.heartbeat_session(sid1, 60_000),
        Err(DataError::FencingTokenStale(_))
    ));
    assert!(matches!(
        cli2.lock_renew(lock_id, &h1, token1, 60_000),
        Err(DataError::FencingTokenStale(_))
    ));
    assert!(matches!(
        cli2.lock_acquire(lock_id, &h1, LockMode::Exclusive, 60_000, 0),
        Err(DataError::FencingTokenStale(_))
    ));

    // Epoch 2 renews, releases, and re-acquires with strictly monotonic fencing tokens.
    let ren2 = cli2
        .lock_renew(lock_id, &h2, g2.fencing_token, 60_000)
        .expect("epoch=2 renew succeeds");
    assert_eq!(ren2.fencing_token, g2.fencing_token);
    cli2.lock_release(lock_id, &h2, g2.fencing_token)
        .expect("epoch=2 release succeeds");
    let g3 = cli2
        .lock_acquire(lock_id, &h2, LockMode::Exclusive, 60_000, 0)
        .expect("epoch=2 re-acquire succeeds");
    assert!(
        g3.fencing_token > g2.fencing_token,
        "fencing tokens must stay strictly monotonic: {} > {} > {}",
        g3.fencing_token,
        g2.fencing_token,
        token1
    );
}

// ---------------------------------------------------------------------------
// Test 6: Regression — no TOCTOU race between SessionOpenFenced and
//         concurrent session-bound LockAcquire / LockRenew
// ---------------------------------------------------------------------------

#[path = "support/pause_on_wal_cmd.rs"]
mod pause_on_wal_cmd;
use pause_on_wal_cmd::{LogPause, PauseOnWalCmdLog};

#[test]
fn session_open_fenced_races_concurrent_lock_acquire_and_renew_without_toctou() {
    const WAL_CMD_LOCK_GRANT: u8 = 14;
    const WAL_CMD_LOCK_RENEW: u8 = 15;

    let pause_log = Arc::new(PauseOnWalCmdLog::new());
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::clone(&pause_log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let addr = srv.bound_addr().to_string();

    let mut cli_main = connect_client(&addr);
    let job = JobId::new(7, 77);
    let lock = cli_main
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "race",
            "fenced-lock",
        ))
        .unwrap();

    // Part 1: Deterministic pause inside LockAcquire WAL append while SessionOpenFenced(epoch=2)
    // races concurrently. Without `fenced_session_gate` around LockAcquire, epoch=2 would return
    // while LockAcquire is mid-flight, and LockAcquire would then commit and leave epoch=1 holding
    // the lock (blocking epoch=2 with LockContended).
    let (sid1, _) = cli_main.session_open_fenced(60_000, job, 1, 1).unwrap();
    let h1 = session_holder_id(sid1);

    pause_log.arm(WAL_CMD_LOCK_GRANT);
    let addr_a = addr.clone();
    let h1_a = h1.clone();
    let t_acquire = thread::spawn(move || {
        let mut cli = connect_client(&addr_a);
        cli.lock_acquire(lock.object_id, &h1_a, LockMode::Exclusive, 60_000, 0)
    });

    pause_log.wait_until_paused(Duration::from_secs(5));

    let epoch2_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let epoch2_done_bg = Arc::clone(&epoch2_done);
    let addr_b = addr.clone();
    let t_open2 = thread::spawn(move || {
        let mut cli = connect_client(&addr_b);
        let res = cli.session_open_fenced(60_000, job, 1, 2);
        epoch2_done_bg.store(true, Ordering::Release);
        res
    });

    // SessionOpenFenced(epoch=2) must serialize behind the in-flight LockAcquire critical section.
    thread::sleep(Duration::from_millis(30));
    assert!(
        !epoch2_done.load(Ordering::Acquire),
        "SessionOpenFenced(epoch=2) must wait for in-flight session-bound LockAcquire"
    );

    pause_log.release();

    let g1 = t_acquire
        .join()
        .expect("acquire thread panicked")
        .expect("epoch=1 acquire committed before epoch=2 revocation");
    let (sid2, _) = t_open2
        .join()
        .expect("open2 thread panicked")
        .expect("epoch=2 SessionOpenFenced succeeded");

    // Once epoch=2 succeeds, epoch=1 must NOT hold the lock and epoch=2 must acquire immediately
    // with wait_ms=0 (never LockContended).
    assert!(
        cli_main
            .lock_check(lock.object_id, &h1, g1.fencing_token)
            .is_err(),
        "epoch=1 must no longer hold the lock after epoch=2 SessionOpenFenced"
    );
    let h2 = session_holder_id(sid2);
    let g2 = cli_main
        .lock_acquire(lock.object_id, &h2, LockMode::Exclusive, 60_000, 0)
        .expect("epoch=2 must acquire lock immediately without LockContended");
    assert!(g2.fencing_token > g1.fencing_token);
    assert!(matches!(
        cli_main.lock_renew(lock.object_id, &h1, g1.fencing_token, 60_000),
        Err(DataError::FencingTokenStale(_))
    ));
    assert!(matches!(
        cli_main.lock_acquire(lock.object_id, &h1, LockMode::Exclusive, 60_000, 0),
        Err(DataError::FencingTokenStale(_))
    ));

    // Part 2: Deterministic pause inside LockRenew WAL append while SessionOpenFenced(epoch=3)
    // races concurrently.
    pause_log.arm(WAL_CMD_LOCK_RENEW);
    let addr_a = addr.clone();
    let h2_a = h2.clone();
    let g2_tok = g2.fencing_token;
    let t_renew = thread::spawn(move || {
        let mut cli = connect_client(&addr_a);
        cli.lock_renew(lock.object_id, &h2_a, g2_tok, 60_000)
    });

    pause_log.wait_until_paused(Duration::from_secs(5));

    let epoch3_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let epoch3_done_bg = Arc::clone(&epoch3_done);
    let addr_b = addr.clone();
    let t_open3 = thread::spawn(move || {
        let mut cli = connect_client(&addr_b);
        let res = cli.session_open_fenced(60_000, job, 1, 3);
        epoch3_done_bg.store(true, Ordering::Release);
        res
    });

    thread::sleep(Duration::from_millis(30));
    assert!(
        !epoch3_done.load(Ordering::Acquire),
        "SessionOpenFenced(epoch=3) must wait for in-flight session-bound LockRenew"
    );

    pause_log.release();

    let _ = t_renew
        .join()
        .expect("renew thread panicked")
        .expect("epoch=2 renew committed before epoch=3 revocation");
    let (sid3, _) = t_open3
        .join()
        .expect("open3 thread panicked")
        .expect("epoch=3 SessionOpenFenced succeeded");

    assert!(
        cli_main
            .lock_check(lock.object_id, &h2, g2.fencing_token)
            .is_err(),
        "epoch=2 must no longer hold the lock after epoch=3 SessionOpenFenced"
    );
    let h3 = session_holder_id(sid3);
    let g3 = cli_main
        .lock_acquire(lock.object_id, &h3, LockMode::Exclusive, 60_000, 0)
        .expect("epoch=3 must acquire lock immediately without LockContended");
    assert!(g3.fencing_token > g2.fencing_token);
    cli_main
        .lock_release(lock.object_id, &h3, g3.fencing_token)
        .unwrap();

    // Part 3: Contention waiter (`wait_ms > 0`) MUST drop `fenced_session_gate` before parking in
    // `wait_until_retryable` so `SessionOpenFenced(epoch=4)` does not deadlock and the waking
    // epoch=3 waiter fails closed with `FencingTokenStale`.
    let ext = cli_main
        .lock_acquire(
            lock.object_id,
            "external-holder",
            LockMode::Exclusive,
            60_000,
            0,
        )
        .unwrap();
    let addr_a = addr.clone();
    let h3_wait = h3.clone();
    let t_waiter = thread::spawn(move || {
        let mut cli = connect_client(&addr_a);
        cli.lock_acquire(lock.object_id, &h3_wait, LockMode::Exclusive, 60_000, 5_000)
    });
    thread::sleep(Duration::from_millis(40));

    let (sid4, _) = cli_main
        .session_open_fenced(60_000, job, 1, 4)
        .expect("SessionOpenFenced(epoch=4) must not deadlock against parked LockAcquire waiter");
    cli_main
        .lock_release(lock.object_id, "external-holder", ext.fencing_token)
        .unwrap();
    let waiter_res = t_waiter.join().expect("waiter thread panicked");
    assert!(
        matches!(waiter_res, Err(DataError::FencingTokenStale(_))),
        "waking revoked waiter must fail with FencingTokenStale, got {waiter_res:?}"
    );
    let h4 = session_holder_id(sid4);
    let g4 = cli_main
        .lock_acquire(lock.object_id, &h4, LockMode::Exclusive, 60_000, 0)
        .expect("epoch=4 acquires lock cleanly after external holder releases");
    cli_main
        .lock_release(lock.object_id, &h4, g4.fencing_token)
        .unwrap();

    // Part 4: Multi-round concurrent barrier stress race between SessionOpenFenced(epoch=k+1)
    // and LockAcquire / LockRenew from epoch=k.
    let mut cur_sid = sid4;
    let mut cur_epoch = 4u64;
    for _ in 0..24 {
        let next_epoch = cur_epoch + 1;
        let cur_holder = session_holder_id(cur_sid);
        let barrier = Arc::new(std::sync::Barrier::new(3));

        let b1 = Arc::clone(&barrier);
        let addr1 = addr.clone();
        let h_acq = cur_holder.clone();
        let t1 = thread::spawn(move || {
            let mut cli = connect_client(&addr1);
            b1.wait();
            if let Ok(g) = cli.lock_acquire(lock.object_id, &h_acq, LockMode::Exclusive, 60_000, 0)
            {
                let _ = cli.lock_renew(lock.object_id, &h_acq, g.fencing_token, 60_000);
            }
        });

        let b2 = Arc::clone(&barrier);
        let addr2 = addr.clone();
        let t2 = thread::spawn(move || {
            let mut cli = connect_client(&addr2);
            b2.wait();
            cli.session_open_fenced(60_000, job, 1, next_epoch)
                .expect("next epoch SessionOpenFenced succeeds")
        });

        barrier.wait();
        let (next_sid, _) = t2.join().expect("open thread panicked");
        t1.join().expect("acquire/renew thread panicked");

        let next_holder = session_holder_id(next_sid);
        let g_next = cli_main
            .lock_acquire(lock.object_id, &next_holder, LockMode::Exclusive, 60_000, 0)
            .expect("new epoch must NEVER see LockContended after SessionOpenFenced succeeds");
        cli_main
            .lock_release(lock.object_id, &next_holder, g_next.fencing_token)
            .unwrap();

        cur_sid = next_sid;
        cur_epoch = next_epoch;
    }

    srv.shutdown();
}

// ---------------------------------------------------------------------------
// Test 7: The outcome a forwarding region reports when the home region's answer is lost
// ---------------------------------------------------------------------------

/// One direction of a relayed connection: a handle to shut it down, and its thread.
type Pump = (UnixStream, thread::JoinHandle<()>);

/// Carries bytes between a region and its peer's socket. While `drop_answers` is set, it closes a
/// connection when the peer's answer arrives instead of passing it back.
struct AnswerDroppingRelay {
    sock_path: PathBuf,
    drop_answers: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<Vec<Pump>>>,
}

impl AnswerDroppingRelay {
    fn spawn(sock_path: &Path, upstream: &Path) -> Self {
        let listener = UnixListener::bind(sock_path).expect("bind relay socket");
        let drop_answers = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let drop_answers = Arc::clone(&drop_answers);
            let stop = Arc::clone(&stop);
            let upstream = upstream.to_path_buf();
            thread::spawn(move || {
                let mut pumps = Vec::new();
                for down in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(down) = down else { break };
                    let Ok(up) = UnixStream::connect(&upstream) else {
                        continue;
                    };
                    let clone = |s: &UnixStream| s.try_clone().expect("clone relay stream");
                    let (mut down_read, mut up_write) = (clone(&down), clone(&up));
                    pumps.push((
                        clone(&down),
                        thread::spawn(move || {
                            let _ = std::io::copy(&mut down_read, &mut up_write);
                            let _ = up_write.shutdown(Shutdown::Both);
                        }),
                    ));
                    let drop_answers = Arc::clone(&drop_answers);
                    pumps.push((
                        clone(&up),
                        thread::spawn(move || {
                            let (mut up, mut down) = (up, down);
                            let mut buf = [0u8; 16 * 1024];
                            loop {
                                match up.read(&mut buf) {
                                    Ok(n) if n > 0 && !drop_answers.load(Ordering::SeqCst) => {
                                        if down.write_all(&buf[..n]).is_err() {
                                            break;
                                        }
                                    }
                                    _ => break,
                                }
                            }
                            let _ = down.shutdown(Shutdown::Both);
                            let _ = up.shutdown(Shutdown::Both);
                        }),
                    ));
                }
                pumps
            })
        };
        Self {
            sock_path: sock_path.to_path_buf(),
            drop_answers,
            stop,
            accept: Some(accept),
        }
    }
}

impl Drop for AnswerDroppingRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.sock_path);
        let pumps = self.accept.take().and_then(|accept| accept.join().ok());
        let pumps: Vec<Pump> = pumps.into_iter().flatten().collect();
        for (stream, _) in &pumps {
            let _ = stream.shutdown(Shutdown::Both);
        }
        for (_, pump) in pumps {
            let _ = pump.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

#[test]
fn forwarded_write_whose_answer_is_lost_is_timeout_and_was_applied() {
    let dir = TempDirGuard::new("forward-outcome");
    let east_sock = dir.path().join("us-east.sock");
    let west_sock = dir.path().join("us-west.sock");
    let relay_sock = dir.path().join("relay.sock");
    let east_uri = format!("unix://{}", east_sock.display());
    let west_uri = format!("unix://{}", west_sock.display());
    let relay_uri = format!("unix://{}", relay_sock.display());

    let (_east_svc, east_srv) = spawn_wal_region(
        "us-east",
        1,
        &dir.path().join("east-wal"),
        &east_sock,
        HashMap::new(),
        3,
    );
    let relay = AnswerDroppingRelay::spawn(&relay_sock, &east_sock);
    // The server's own probe of the region goes through the relay too; a threshold that is
    // never reached keeps its lost answers from putting the region into blackout.
    let (_west_svc, west_srv) = spawn_wal_region(
        "us-west",
        2,
        &dir.path().join("west-wal"),
        &west_sock,
        HashMap::from([("us-east".into(), relay_uri)]),
        u32::MAX,
    );

    let mut west_cli = connect_client(&west_uri);
    let mut ctr_req = CreateOrOpenReq::named(ObjectKind::Counter, "global-ns", "quota");
    ctr_req.consistency = Consistency::Global;
    ctr_req.durable_default = true;
    ctr_req.home_region = "us-east".into();
    let west_ctr = west_cli.create_or_open(&ctr_req).unwrap();
    assert_eq!(
        west_cli.counter_add(west_ctr.object_id, 100, true).unwrap(),
        100
    );

    // The home region applies the add and answers; the answer never reaches the forwarding region.
    relay.drop_answers.store(true, Ordering::SeqCst);
    let lost = west_cli
        .counter_add(west_ctr.object_id, 1, true)
        .unwrap_err();
    assert!(
        matches!(lost, DataError::Timeout(_)) && lost.outcome_unknown(),
        "an add whose answer was lost may have been applied, got {lost:?}"
    );

    let mut east_cli = connect_client(&east_uri);
    let east_ctr = east_cli.create_or_open(&ctr_req).unwrap();
    assert_eq!(
        east_cli.counter_get(east_ctr.object_id, false).unwrap(),
        101,
        "the home region applied the add whose answer was lost"
    );

    west_srv.shutdown();
    drop(relay);
    east_srv.shutdown();
}

fn direct_dict_put(svc: &DataService, object_id: u64, key: &[u8], value: &[u8], durable: bool) {
    let mut w = BinWriter::with_capacity(24 + key.len() + value.len());
    w.write_u64(object_id);
    w.write_u32(1);
    w.write_bytes(key);
    w.write_bytes(value);
    let flags = if durable { FLAG_DURABLE } else { 0 };
    let mut out = BinWriter::new();
    let (res, _) = svc.dispatch_frame(Opcode::DictPut, flags, 1, w.into_vec(), &mut out);
    res.expect("direct DictPut succeeds");
}

#[test]
fn oversized_regional_dict_batches_across_frames_and_converges_on_recovery() {
    let dir = TempDirGuard::new("oversized-dict-batch");
    let east_wal = dir.path().join("east-wal");
    let west_wal = dir.path().join("west-wal");
    let west_sock = dir.path().join("us-west.sock");
    let west_uri = format!("unix://{}", west_sock.display());

    let (_west_svc, west_srv) =
        spawn_wal_region("us-west", 2, &west_wal, &west_sock, HashMap::new(), 3);

    // Open `us-east` without a background reaper so every sync pass is driven explicitly.
    let east_log = Arc::new(
        LocalWalDataLog::open(&east_wal, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let east_svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "us-east".into(),
                region_id: 1,
                remote_regions: HashMap::from([("us-west".into(), west_uri.clone())]),
                blackout_failure_threshold: 3,
                ..DataServiceConfig::default()
            },
            east_log as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open east DataService"),
    );
    east_svc.start_serving().unwrap();

    let mut dict_req = CreateOrOpenReq::named(ObjectKind::Dict, "app", "large-dict");
    dict_req.consistency = Consistency::Regional;
    dict_req.durable_default = true;
    let east_dict = east_svc.create_or_open_internal(dict_req.clone()).unwrap();

    // Two 9 MiB values in one regional dict (> 16 MiB MAX_DATA_FRAME_LEN combined).
    let val_a = vec![0x11u8; 9 * 1024 * 1024];
    let val_b = vec![0x22u8; 9 * 1024 * 1024];
    direct_dict_put(&east_svc, east_dict.object_id, b"k1", &val_a, true);
    direct_dict_put(&east_svc, east_dict.object_id, b"k2", &val_b, true);

    // Phase A: Full-export anti-entropy sync during `Recovering` must split across frames and
    // complete recovery to `Healthy`.
    east_svc.set_remote_region_health("us-west", RegionHealth::Recovering);
    assert_eq!(east_svc.sync_cross_region_once(), 1);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Healthy)
    );
    // Dirty markers were cleared once all batches succeeded.
    assert_eq!(east_svc.sync_cross_region_once(), 0);

    let mut west_cli = connect_client(&west_uri);
    let west_dict = west_cli.create_or_open(&dict_req).unwrap();
    let got_a = west_cli
        .dict_get(west_dict.object_id, &[b"k1"], false)
        .unwrap();
    assert_eq!(got_a[0].as_ref().map(|i| &i.value), Some(&val_a));
    let got_b = west_cli
        .dict_get(west_dict.object_id, &[b"k2"], false)
        .unwrap();
    assert_eq!(got_b[0].as_ref().map(|i| &i.value), Some(&val_b));

    // Phase B: Dirty-delta sync while `Healthy` also batches across frames.
    let val_c = vec![0x33u8; 9 * 1024 * 1024];
    let val_d = vec![0x44u8; 9 * 1024 * 1024];
    direct_dict_put(&east_svc, east_dict.object_id, b"k3", &val_c, true);
    direct_dict_put(&east_svc, east_dict.object_id, b"k4", &val_d, true);
    assert_eq!(east_svc.sync_cross_region_once(), 1);
    assert_eq!(east_svc.sync_cross_region_once(), 0);

    let got_c = west_cli
        .dict_get(west_dict.object_id, &[b"k3"], false)
        .unwrap();
    assert_eq!(got_c[0].as_ref().map(|i| &i.value), Some(&val_c));
    let got_d = west_cli
        .dict_get(west_dict.object_id, &[b"k4"], false)
        .unwrap();
    assert_eq!(got_d[0].as_ref().map(|i| &i.value), Some(&val_d));

    drop(west_cli);
    west_srv.shutdown();
}

#[test]
fn recovering_peer_with_only_local_sync_failures_still_probes_to_blackout() {
    let dir = TempDirGuard::new("local-fail-probe");
    let east_wal = dir.path().join("east-wal");
    let west_wal = dir.path().join("west-wal");
    let west_sock = dir.path().join("us-west.sock");
    let west_uri = format!("unix://{}", west_sock.display());

    let (_west_svc, west_srv) =
        spawn_wal_region("us-west", 2, &west_wal, &west_sock, HashMap::new(), 3);

    // Drive `us-east` directly without a background reaper for deterministic per-pass assertions.
    let east_log = Arc::new(
        LocalWalDataLog::open(&east_wal, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let east_svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "us-east".into(),
                region_id: 1,
                remote_regions: HashMap::from([("us-west".into(), west_uri)]),
                blackout_failure_threshold: 3,
                ..DataServiceConfig::default()
            },
            east_log as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open east DataService"),
    );
    east_svc.start_serving().unwrap();

    // A single entry with value length = MAX_SINGLE_ITEM_PAYLOAD_LEN (16 MiB - 64) and a 100-byte
    // dict name fits in DictPut, but its SyncDictDelta frame exceeds MAX_DATA_FRAME_LEN locally
    // before any connection attempt.
    let long_name = "x".repeat(100);
    let mut dict_req = CreateOrOpenReq::named(ObjectKind::Dict, "app", long_name);
    dict_req.consistency = Consistency::Regional;
    dict_req.durable_default = false;
    let east_dict = east_svc.create_or_open_internal(dict_req).unwrap();
    let max_val = vec![0xABu8; MAX_SINGLE_ITEM_PAYLOAD_LEN];
    direct_dict_put(&east_svc, east_dict.object_id, b"k", &max_val, false);

    // While the peer is online, a local send failure still prevents false completion to `Healthy`.
    east_svc.set_remote_region_health("us-west", RegionHealth::Recovering);
    assert_eq!(east_svc.sync_cross_region_once(), 0);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Recovering)
    );

    // Take `us-west` offline. Even though every send fails locally before connecting, Phase 2 must
    // still probe `us-west` so it transitions `Recovering -> Degraded -> Blackout` instead of
    // staying `Recovering` forever.
    west_srv.shutdown();
    east_svc.set_remote_region_health("us-west", RegionHealth::Recovering);

    assert_eq!(east_svc.sync_cross_region_once(), 0);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Degraded)
    );
    assert_eq!(east_svc.sync_cross_region_once(), 0);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Degraded)
    );
    assert_eq!(east_svc.sync_cross_region_once(), 0);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Blackout)
    );
}

/// A grant's raise is a committed record: the member that takes over reads the fence from the
/// group's log before it admits a grant, and a member that does not lead raises nothing.
#[test]
fn a_fence_raised_by_a_grant_holds_on_the_next_leader() {
    let mut cluster = RaftCluster::start_3node("grant-fence", 2_000_000);
    let (job, signed) = signed_grants(&cluster);
    let leader1 = cluster.wait_for_leader(Duration::from_secs(10));
    // A member without its server applies nothing in the background, so what it knows of the
    // fence below is what admitting a grant made it read.
    for (id, replica) in cluster.replicas.iter_mut() {
        if *id != leader1
            && let Some(server) = replica.server.take()
        {
            server.shutdown();
        }
    }
    let first = &cluster.replicas[&leader1].svc;
    first
        .verify_grant(&signed(1), HOLDER)
        .expect("the first placement");
    first
        .verify_grant(&signed(2), HOLDER)
        .expect("the second placement");

    cluster.stop_node(leader1);
    let leader2 = cluster.wait_for_leader(Duration::from_secs(10));
    assert_ne!(leader2, leader1);
    let next = &cluster.replicas[&leader2].svc;
    let err = next.verify_grant(&signed(1), HOLDER).unwrap_err();
    assert!(matches!(err, DataError::FencingTokenStale(_)), "{err:?}");
    assert_eq!(
        next.highest_fence(job),
        Some(JobFence {
            incarnation: 1,
            epoch: 2
        })
    );
    next.verify_grant(&signed(2), HOLDER)
        .expect("the current placement");

    let follower = cluster
        .replicas
        .iter()
        .find(|(id, _)| **id != leader1 && **id != leader2)
        .unwrap()
        .1;
    for epoch in [1, 2, 3] {
        assert!(
            matches!(follower.svc.verify_grant(&signed(epoch), HOLDER), Err(DataError::NotLeader { leader_addr, .. }) if leader_addr == cluster.replicas[&leader2].client_addr)
        );
    }
}

const HOLDER: &str = "spiffe://rvisor.test/region/r/worker/w-1";

fn signed_grants(cluster: &RaftCluster) -> (JobId, impl Fn(u64) -> Vec<u8> + use<>) {
    placement_grants(
        &cluster
            .replicas
            .values()
            .map(|r| &*r.svc)
            .collect::<Vec<_>>(),
        vec![],
    )
}

fn placement_grants(
    services: &[&DataService],
    entries: Vec<rvisor_protocol::DataGrantEntry>,
) -> (JobId, impl Fn(u64) -> Vec<u8> + use<>) {
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
    for svc in services {
        assert!(svc.require_grants(DataGrantVerifier::new([issuer.active_public_key()]), "aud"));
    }
    let job = JobId::new(2, 9);
    let signed = move |epoch: u64| {
        issuer
            .issue(&DataGrant {
                kid: 1,
                job_id: job,
                incarnation: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(epoch),
                worker_id: 1,
                not_after_unix_ms: u64::MAX / 2,
                ephemeral_kinds: 0,
                audience: "aud".into(),
                namespace: "ns".into(),
                holder: HOLDER.into(),
                entries: entries.clone(),
            })
            .unwrap()
    };

    (job, signed)
}

#[test]
fn grant_admission_on_an_isolated_follower_redirects_even_an_equal_pair() {
    let cluster = RaftCluster::start_3node("grant-follower", 2_000_000);
    let (job, signed) = signed_grants(&cluster);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let head = &cluster.replicas[&leader];
    let follower = cluster
        .replicas
        .iter()
        .find(|(id, _)| **id != leader)
        .unwrap()
        .1;
    head.svc.verify_grant(&signed(1), HOLDER).unwrap();
    wait_until(Duration::from_secs(5), "follower learned epoch one", || {
        follower.svc.sync_from_log().unwrap();
        follower
            .svc
            .highest_fence(job)
            .is_some_and(|f| f.epoch == 1)
    });
    follower.raft.set_partitioned(true);
    head.svc.verify_grant(&signed(2), HOLDER).unwrap();
    for epoch in [1, 3] {
        assert!(
            matches!(follower.svc.verify_grant(&signed(epoch), HOLDER), Err(DataError::NotLeader { leader_addr, .. }) if leader_addr == head.client_addr)
        );
    }
}

#[test]
fn grant_admission_on_a_deposed_leader_requires_a_current_barrier() {
    let cluster = RaftCluster::start_3node("grant-old-leader", 2_000_000);
    let (_, signed) = signed_grants(&cluster);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let old = &cluster.replicas[&leader];
    old.svc.verify_grant(&signed(1), HOLDER).unwrap();
    old.raft.set_partitioned(true);
    let mut successor = None;
    wait_until(Duration::from_secs(10), "another majority leader", || {
        successor = cluster
            .replicas
            .iter()
            .find(|(id, member)| {
                **id != leader && member.raft.is_leader() && member.raft.read_index().is_ok()
            })
            .map(|(_, member)| member);
        successor.is_some()
    });
    successor
        .unwrap()
        .svc
        .verify_grant(&signed(2), HOLDER)
        .unwrap();
    assert!(old.raft.is_leader());
    assert!(!old.raft.has_lease());
    let refused = old.svc.verify_grant(&signed(1), HOLDER);
    old.raft.set_partitioned(false);
    assert!(matches!(
        refused,
        Err(DataError::NotLeader { .. } | DataError::Timeout(_))
    ));
}

#[test]
fn grant_ping_on_a_follower_after_the_raise_returns_only_liveness() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_GRANT, Opcode};
    let cluster = RaftCluster::start_3node("grant-follower-ping", 2_000_000);
    let (job, signed) = signed_grants(&cluster);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let old = &cluster.replicas[&leader];
    let low = old.svc.verify_grant(&signed(1), HOLDER).unwrap();
    let target = *cluster.replicas.keys().find(|id| **id != leader).unwrap();
    old.raft_log
        .transfer_leadership(Some(target), Duration::from_secs(5))
        .unwrap();
    assert_eq!(cluster.wait_for_leader(Duration::from_secs(10)), target);
    cluster.replicas[&target]
        .svc
        .verify_grant(&signed(2), HOLDER)
        .unwrap();
    // The old connection still has its member-local handle after this node becomes a follower.
    wait_until(
        Duration::from_secs(10),
        "follower applied epoch two",
        || {
            !old.raft.is_leader()
                && old
                    .raft
                    .query_state(move |sm| sm.service().highest_fence(job))
                    .unwrap()
                    .is_some_and(|f| f.epoch == 2)
        },
    );
    let ping = || {
        let mut out = BinWriter::new();
        old.svc
            .dispatch_frame_for_caller(
                8,
                Caller::Job(&low),
                Opcode::Ping,
                FLAG_GRANT,
                2,
                123u64.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
            .unwrap();
        assert_eq!(
            out.as_slice(),
            [123u64.to_le_bytes(), 2_000_000u64.to_le_bytes()].concat()
        );
    };
    ping();
    old.svc.sync_from_log().unwrap();
    assert_eq!(old.svc.highest_fence(job).unwrap().epoch, 2);
    ping();
}

#[test]
fn forced_resync_hides_the_snapshot_fence_until_the_suffix_is_applied() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_GRANT, Opcode};
    let log = Arc::new(PauseOnWalCmdLog::new());
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let (job, signed) = placement_grants(&[&svc], vec![]);
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let snapshot = svc.encode_snapshot(1, log.leader_term()).unwrap();
    svc.verify_grant(&signed(2), HOLDER).unwrap();
    let read = || {
        svc.dispatch_frame_for_caller(
            1,
            Caller::Job(&low),
            Opcode::DictLen,
            FLAG_GRANT,
            1,
            1u64.to_le_bytes().to_vec(),
            &mut BinWriter::new(),
        )
        .0
    };
    assert!(matches!(read(), Err(DataError::FencingTokenStale(_))));
    *log.snapshot.lock().unwrap() = Some((1, snapshot));
    log.state.lock().unwrap().pause_at = Some(LogPause::Replay);
    thread::scope(|scope| {
        let sync = scope.spawn(|| svc.recover_leadership().unwrap());
        log.wait_until_paused(Duration::from_secs(5));
        assert_eq!(svc.highest_fence(job).unwrap().epoch, 1);
        let (tx, rx) = std::sync::mpsc::channel();
        let (start, started) = std::sync::mpsc::channel();
        scope.spawn(move || {
            start.send(()).unwrap();
            tx.send(read()).unwrap()
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let early = rx.recv_timeout(Duration::from_millis(250));
        log.release();
        assert_eq!(sync.join().unwrap(), 2);
        assert!(matches!(
            early,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(DataError::FencingTokenStale(_))
        ));
    });
    log.fail_replay.store(true, Ordering::Relaxed);
    assert!(matches!(svc.recover_leadership(), Err(DataError::Io(_))));
    assert!(matches!(read(), Err(DataError::Draining(_))));
    assert!(matches!(
        svc.verify_grant(&signed(1), HOLDER),
        Err(DataError::Draining(_))
    ));
    svc.sync_from_log().unwrap();
    assert!(matches!(read(), Err(DataError::FencingTokenStale(_))));
}

#[test]
fn a_raise_waits_for_an_old_writers_wal_handoff() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    let log = Arc::new(PauseOnWalCmdLog::new());
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let (_, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_WRITE,
        )],
    );
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let high = signed(2);
    const COUNTER_ADD: u8 = 12;
    log.arm(COUNTER_ADD);
    thread::scope(|scope| {
        let svc = &svc;
        let write = scope.spawn(move || {
            let mut body = BinWriter::new();
            body.write_u64(oid);
            body.write_i64(7);
            svc.dispatch_frame_for_caller(
                1,
                Caller::Job(&low),
                Opcode::CounterAdd,
                FLAG_GRANT | FLAG_DURABLE,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
            .unwrap();
        });
        log.wait_until_paused(Duration::from_secs(5));
        let (start, started) = std::sync::mpsc::channel();
        let (done, reply) = std::sync::mpsc::channel();
        scope.spawn(move || {
            start.send(()).unwrap();
            done.send(svc.verify_grant(&high, HOLDER)).unwrap();
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let early = reply.recv_timeout(Duration::from_millis(250));
        log.release();
        write.join().unwrap();
        assert!(matches!(
            early,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        reply.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    });
    let records = log.replay_from(1).unwrap();
    let tail = &records[records.len() - 2..];
    assert_eq!([tail[0].payload[0], tail[1].payload[0]], [COUNTER_ADD, 28]);
}

#[test]
fn review_raise_waits_for_serial_counter_set() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    let log = Arc::new(PauseOnWalCmdLog::new());
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let (_, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_WRITE,
        )],
    );
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let high = signed(2);
    const COUNTER_SET: u8 = 11;
    log.arm(COUNTER_SET);
    thread::scope(|scope| {
        let svc = &svc;
        let write = scope.spawn(move || {
            let mut body = BinWriter::new();
            body.write_u64(oid);
            body.write_i64(7);
            svc.dispatch_frame_for_caller(
                1,
                Caller::Job(&low),
                Opcode::CounterSet,
                FLAG_GRANT | FLAG_DURABLE,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
            .unwrap();
        });
        log.wait_until_paused(Duration::from_secs(5));
        let (start, started) = std::sync::mpsc::channel();
        let (done, reply) = std::sync::mpsc::channel();
        scope.spawn(move || {
            start.send(()).unwrap();
            done.send(svc.verify_grant(&high, HOLDER)).unwrap();
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let early = reply.recv_timeout(Duration::from_millis(250));
        log.release();
        write.join().unwrap();
        assert!(matches!(
            early,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        reply.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    });
    let records = log.replay_from(1).unwrap();
    let tail = &records[records.len() - 2..];
    assert_eq!([tail[0].payload[0], tail[1].payload[0]], [COUNTER_SET, 28]);
}

#[test]
fn review_ambiguous_raise_same_term() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    use rvisor_protocol::LeaderTerm;
    const WAL_FENCE_RAISE: u8 = 28;
    struct ShortDeadline {
        raft: Arc<RaftNode<DataRaftStateMachine>>,
        log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
        arm: AtomicBool,
    }
    impl DataLog for ShortDeadline {
        fn append(&self, bytes: &[u8]) -> Result<u64, DataError> {
            if bytes.first() == Some(&WAL_FENCE_RAISE) && self.arm.swap(false, Ordering::SeqCst) {
                self.raft.set_partitioned(true);
                let r =
                    self.raft
                        .propose_with_timeout(bytes.to_vec(), None, Duration::from_millis(25));
                self.raft.set_partitioned(false);
                assert!(
                    matches!(r, Err(rvisor_infra_log::raft::RaftError::Timeout)),
                    "{r:?}"
                );
                return Err(DataError::Timeout("proposal receipt timed out".into()));
            }
            self.log.append(bytes)
        }
        fn append_enqueue_for_term(
            &self,
            payload: &[u8],
            expected_term: Option<LeaderTerm>,
            unless_refused_since: Option<u64>,
        ) -> Result<(u64, u64), DataError> {
            self.log
                .append_enqueue_for_term(payload, expected_term, unless_refused_since)
        }
        fn append_enqueue_prefixed_for_term(
            &self,
            prefix: &[u8],
            payload: &[u8],
            expected_term: Option<LeaderTerm>,
            unless_refused_since: Option<u64>,
        ) -> Result<(u64, u64), DataError> {
            self.log.append_enqueue_prefixed_for_term(
                prefix,
                payload,
                expected_term,
                unless_refused_since,
            )
        }
        fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
            self.log.wait_synced(sync_token)
        }
        fn wait_synced_index(&self, sync_token: u64) -> Result<u64, DataError> {
            self.log.wait_synced_index(sync_token)
        }
        fn append_batch(&self, bytes: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            self.log.append_batch(bytes)
        }
        fn replay_from(
            &self,
            from: u64,
        ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
            self.log.replay_from(from)
        }
        fn leader_term(&self) -> LeaderTerm {
            self.log.leader_term()
        }
        fn advance_leader_term(&self, t: LeaderTerm) -> Result<LeaderTerm, DataError> {
            self.log.advance_leader_term(t)
        }
        fn last_index(&self) -> u64 {
            self.log.last_index()
        }
        fn compact_up_to(&self, idx: u64) -> Result<(), DataError> {
            self.log.compact_up_to(idx)
        }
        fn flush(&self) -> Result<(), DataError> {
            self.log.flush()
        }
        fn is_replicated(&self) -> bool {
            true
        }
        fn is_leader(&self) -> bool {
            self.log.is_leader()
        }
        fn check_leader(&self) -> Result<(), DataError> {
            self.log.check_leader()
        }
        fn linearize_barrier(&self) -> Result<u64, DataError> {
            self.log.linearize_barrier()
        }
        fn actor_read_index(&self) -> Result<u64, DataError> {
            self.log.actor_read_index()
        }
        fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
            self.log.state_snapshot()
        }
        fn has_state_snapshot(&self) -> bool {
            self.log.has_state_snapshot()
        }
    }

    let c = RaftCluster::start_3node("review-lost-raise", 2_000_000);
    let id = c.wait_for_leader(Duration::from_secs(10));
    let member = &c.replicas[&id];
    let log = Arc::new(ShortDeadline {
        raft: member.raft.clone(),
        log: member.raft_log.clone(),
        arm: AtomicBool::new(false),
    });
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        c.clock.clone(),
    )
    .unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "counter"))
        .unwrap()
        .object_id;
    let (job, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_WRITE,
        )],
    );
    let old = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let term = log.leader_term();
    log.arm.store(true, Ordering::SeqCst);
    assert!(matches!(
        svc.verify_grant(&signed(2), HOLDER),
        Err(DataError::Timeout(_))
    ));
    wait_until(
        Duration::from_secs(5),
        "actor applied timed-out fence",
        || {
            member
                .raft
                .query_state(move |sm| sm.service().highest_fence(job))
                .unwrap()
                .is_some_and(|f| f.epoch == 2)
        },
    );
    let raised = log.replay_from(1).unwrap().last().unwrap().index;
    let admitted = svc.verify_grant(&signed(1), HOLDER);
    let mut body = BinWriter::new();
    body.write_u64(oid);
    body.write_i64(7);
    let mut out = BinWriter::new();
    let result = svc
        .dispatch_frame_for_caller(
            1,
            Caller::Job(&old),
            Opcode::CounterAdd,
            FLAG_GRANT | FLAG_DURABLE,
            1,
            body.into_vec(),
            &mut out,
        )
        .0;
    let records: Vec<_> = log
        .replay_from(raised)
        .unwrap()
        .iter()
        .map(|r| (r.index, r.term, r.payload.first().copied()))
        .collect();
    assert_eq!(log.leader_term(), term);
    assert_eq!(svc.highest_fence(job).unwrap().epoch, 2);
    assert_eq!(
        member
            .raft
            .query_state(move |sm| sm.service().highest_fence(job))
            .unwrap()
            .unwrap()
            .epoch,
        2
    );
    assert!(matches!(admitted, Err(DataError::FencingTokenStale(_))));
    assert!(matches!(result, Err(DataError::FencingTokenStale(_))));
    assert_eq!(records, vec![(raised, term, Some(WAL_FENCE_RAISE))]);
}

#[test]
fn unconfirmed_raise_that_did_not_commit_writes_record_on_retry() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    use rvisor_protocol::LeaderTerm;
    const WAL_SESSION_OPEN_FENCED: u8 = 24;
    const WAL_FENCE_RAISE: u8 = 28;
    struct DropOnceOnTagLog {
        inner: Arc<LocalWalDataLog>,
        drop_tag: std::sync::atomic::AtomicU8,
    }
    impl DropOnceOnTagLog {
        fn new() -> Self {
            Self {
                inner: Arc::new(LocalWalDataLog::in_memory()),
                drop_tag: std::sync::atomic::AtomicU8::new(0),
            }
        }
        fn arm(&self, tag: u8) {
            self.drop_tag.store(tag, Ordering::SeqCst);
        }
    }
    impl DataLog for DropOnceOnTagLog {
        fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
            let tag = payload.first().copied().unwrap_or(0);
            if tag != 0
                && self
                    .drop_tag
                    .compare_exchange(tag, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                return Err(DataError::Timeout(
                    "ambiguous timeout without commit".into(),
                ));
            }
            self.inner.append(payload)
        }
        fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            self.inner.append_batch(payloads)
        }
        fn replay_from(
            &self,
            from_index: u64,
        ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
            self.inner.replay_from(from_index)
        }
        fn leader_term(&self) -> LeaderTerm {
            self.inner.leader_term()
        }
        fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
            self.inner.advance_leader_term(term)
        }
        fn last_index(&self) -> u64 {
            self.inner.last_index()
        }
        fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
            self.inner.compact_up_to(up_to_index)
        }
        fn flush(&self) -> Result<(), DataError> {
            self.inner.flush()
        }
    }

    let log = Arc::new(DropOnceOnTagLog::new());
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let (job, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_WRITE,
        )],
    );
    let old = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let before = log.last_index();

    // First epoch-2 presentation times out WITHOUT committing to the log.
    log.arm(WAL_FENCE_RAISE);
    assert!(matches!(
        svc.verify_grant(&signed(2), HOLDER),
        Err(DataError::Timeout(_))
    ));
    assert_eq!(log.last_index(), before);
    assert_eq!(svc.highest_fence(job).unwrap().epoch, 2);

    // Lower pair is immediately refused on both presentation and held handle.
    assert!(matches!(
        svc.verify_grant(&signed(1), HOLDER),
        Err(DataError::FencingTokenStale(_))
    ));
    let mut body = BinWriter::new();
    body.write_u64(oid);
    body.write_i64(7);
    assert!(matches!(
        svc.dispatch_frame_for_caller(
            1,
            Caller::Job(&old),
            Opcode::CounterAdd,
            FLAG_GRANT | FLAG_DURABLE,
            1,
            body.into_vec(),
            &mut BinWriter::new(),
        )
        .0,
        Err(DataError::FencingTokenStale(_))
    ));
    assert_eq!(log.last_index(), before);

    // Retrying epoch 2 MUST NOT take the equal-fence shortcut; it must commit the raise record.
    svc.verify_grant(&signed(2), HOLDER).unwrap();
    assert_eq!(log.last_index(), before + 1);
    let committed = log.replay_from(before + 1).unwrap();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].payload[0], WAL_FENCE_RAISE);

    // Now that epoch 2 is confirmed committed, presenting it again takes the equal-fence shortcut.
    svc.verify_grant(&signed(2), HOLDER).unwrap();
    assert_eq!(log.last_index(), before + 1);

    // Second site: SessionOpenFenced timing out without committing also marks the fence unconfirmed.
    let job2 = JobId::new(9, 44);
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
    let svc2 = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc2.start_serving().unwrap();
    assert!(svc2.require_grants(DataGrantVerifier::new([issuer.active_public_key()]), "aud",));
    let signed2 = |epoch: u64| {
        issuer
            .issue(&rvisor_protocol::DataGrant {
                kid: 1,
                job_id: job2,
                incarnation: 1,
                attempt: rvisor_protocol::Attempt(1),
                epoch: rvisor_protocol::PlacementEpoch(epoch),
                worker_id: 1,
                not_after_unix_ms: u64::MAX / 2,
                ephemeral_kinds: 0,
                audience: "aud".into(),
                namespace: "ns".into(),
                holder: "spiffe://rvisor.test/region/r/worker/w-1".into(),
                entries: Vec::new(),
            })
            .unwrap()
    };
    svc2.verify_grant(&signed2(1), HOLDER).unwrap();
    let before2 = log.last_index();
    let mut fenced_req = BinWriter::new();
    fenced_req.write_u64(60_000);
    fenced_req.write_u32(u32::from(job2.shard));
    fenced_req.write_u64(job2.sequence);
    fenced_req.write_u64(1);
    fenced_req.write_u64(2);
    log.arm(WAL_SESSION_OPEN_FENCED);
    assert!(matches!(
        svc2.dispatch_frame_for_caller(
            2,
            Caller::None,
            Opcode::SessionOpenFenced,
            FLAG_DURABLE,
            1,
            fenced_req.into_vec(),
            &mut BinWriter::new(),
        )
        .0,
        Err(DataError::Timeout(_))
    ));
    assert_eq!(log.last_index(), before2);
    assert!(matches!(
        svc2.verify_grant(&signed2(1), HOLDER),
        Err(DataError::FencingTokenStale(_))
    ));
    svc2.verify_grant(&signed2(2), HOLDER).unwrap();
    assert_eq!(log.last_index(), before2 + 1);
    let committed2 = log.replay_from(before2 + 1).unwrap();
    assert_eq!(committed2[0].payload[0], WAL_FENCE_RAISE);
}

#[test]
fn three_voter_aba_leadership_rejects_paused_old_write() {
    use rvisor_infra_data::{BinReader, BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    use rvisor_protocol::LeaderTerm;
    use std::sync::{Condvar, Mutex};

    const COUNTER_ADD: u8 = 12;

    struct PauseBeforeEnqueueLog {
        log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
        state: Mutex<(Option<u8>, bool, bool)>, // (armed_tag, paused, released)
        cv: Condvar,
    }
    impl PauseBeforeEnqueueLog {
        fn new(log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>) -> Self {
            Self {
                log,
                state: Mutex::new((None, false, false)),
                cv: Condvar::new(),
            }
        }
        fn arm(&self, tag: u8) {
            let mut s = self.state.lock().unwrap();
            *s = (Some(tag), false, false);
        }
        fn wait_until_paused(&self, timeout: Duration) {
            let mut s = self.state.lock().unwrap();
            let (guard, res) = self.cv.wait_timeout_while(s, timeout, |st| !st.1).unwrap();
            s = guard;
            assert!(s.1 && !res.timed_out(), "writer did not reach log handoff");
        }
        fn release(&self) {
            let mut s = self.state.lock().unwrap();
            s.2 = true;
            self.cv.notify_all();
        }
        fn maybe_pause(&self, payload: &[u8]) {
            let mut s = self.state.lock().unwrap();
            if s.0.is_some_and(|tag| payload.first() == Some(&tag)) {
                s.0 = None;
                s.1 = true;
                self.cv.notify_all();
                let (guard, res) = self
                    .cv
                    .wait_timeout_while(s, Duration::from_secs(15), |st| !st.2)
                    .unwrap();
                assert!(
                    !res.timed_out(),
                    "paused writer timed out waiting for release"
                );
                drop(guard);
            }
        }
    }
    impl DataLog for PauseBeforeEnqueueLog {
        fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
            self.maybe_pause(payload);
            self.log.append(payload)
        }
        fn append_for_term(&self, payload: &[u8], term: LeaderTerm) -> Result<u64, DataError> {
            self.maybe_pause(payload);
            self.log.append_for_term(payload, term)
        }
        fn append_enqueue_for_term(
            &self,
            payload: &[u8],
            expected_term: Option<LeaderTerm>,
            unless_refused_since: Option<u64>,
        ) -> Result<(u64, u64), DataError> {
            self.maybe_pause(payload);
            self.log
                .append_enqueue_for_term(payload, expected_term, unless_refused_since)
        }
        fn append_enqueue_prefixed_for_term(
            &self,
            prefix: &[u8],
            payload: &[u8],
            expected_term: Option<LeaderTerm>,
            unless_refused_since: Option<u64>,
        ) -> Result<(u64, u64), DataError> {
            self.maybe_pause(payload);
            self.log.append_enqueue_prefixed_for_term(
                prefix,
                payload,
                expected_term,
                unless_refused_since,
            )
        }
        fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
            self.log.wait_synced(sync_token)
        }
        fn wait_synced_index(&self, sync_token: u64) -> Result<u64, DataError> {
            self.log.wait_synced_index(sync_token)
        }
        fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            self.log.append_batch(payloads)
        }
        fn replay_from(
            &self,
            from_index: u64,
        ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
            self.log.replay_from(from_index)
        }
        fn leader_term(&self) -> LeaderTerm {
            self.log.leader_term()
        }
        fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
            self.log.advance_leader_term(term)
        }
        fn last_index(&self) -> u64 {
            self.log.last_index()
        }
        fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
            self.log.compact_up_to(up_to_index)
        }
        fn flush(&self) -> Result<(), DataError> {
            self.log.flush()
        }
        fn is_replicated(&self) -> bool {
            true
        }
        fn is_leader(&self) -> bool {
            self.log.is_leader()
        }
        fn check_leader(&self) -> Result<(), DataError> {
            self.log.check_leader()
        }
        fn linearize_barrier(&self) -> Result<u64, DataError> {
            self.log.linearize_barrier()
        }
        fn actor_read_index(&self) -> Result<u64, DataError> {
            self.log.actor_read_index()
        }
        fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
            self.log.state_snapshot()
        }
        fn has_state_snapshot(&self) -> bool {
            self.log.has_state_snapshot()
        }
    }

    let cluster = RaftCluster::start_3node("aba-grant-fence", 2_000_000);
    let id_a = cluster.wait_for_leader(Duration::from_secs(10));
    let id_b = *cluster
        .replicas
        .keys()
        .find(|&&id| id != id_a)
        .expect("three voters");

    let paused_log_a = Arc::new(PauseBeforeEnqueueLog::new(
        cluster.replicas[&id_a].raft_log.clone(),
    ));
    let svc_a = DataService::open(
        DataServiceConfig::default(),
        paused_log_a.clone(),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    let oid = svc_a
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "aba"))
        .unwrap()
        .object_id;

    let mut all_services: Vec<&DataService> = vec![&svc_a];
    for replica in cluster.replicas.values() {
        all_services.push(&replica.svc);
    }
    let (job, signed) = placement_grants(
        &all_services,
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_READ | rvisor_protocol::DATA_GRANT_OP_WRITE,
        )],
    );

    // Term T1 on leader A: admit epoch 1 and pause a durable CounterAdd after the fence check,
    // right before proposing to Raft.
    let old = svc_a.verify_grant(&signed(1), HOLDER).unwrap();
    let term_1 = paused_log_a.leader_term();
    paused_log_a.arm(COUNTER_ADD);

    let old_result = thread::scope(|scope| {
        let svc_a_ref = &svc_a;
        let writer = scope.spawn(move || {
            let mut body = BinWriter::new();
            body.write_u64(oid);
            body.write_i64(7);
            svc_a_ref
                .dispatch_frame_for_caller(
                    1,
                    Caller::Job(&old),
                    Opcode::CounterAdd,
                    FLAG_GRANT | FLAG_DURABLE,
                    1,
                    body.into_vec(),
                    &mut BinWriter::new(),
                )
                .0
        });

        paused_log_a.wait_until_paused(Duration::from_secs(5));

        // Move leadership A -> B (term T2) and commit epoch 2 on B.
        cluster.replicas[&id_a]
            .raft
            .transfer_leadership(Some(id_b), Duration::from_secs(10))
            .unwrap();
        wait_until(Duration::from_secs(10), "B leads in term > T1", || {
            let b = &cluster.replicas[&id_b];
            b.raft.is_leader() && b.raft_log.leader_term() > term_1 && b.raft.read_index().is_ok()
        });
        let term_2 = cluster.replicas[&id_b].raft_log.leader_term();
        assert!(term_2 > term_1);
        cluster.replicas[&id_b]
            .svc
            .verify_grant(&signed(2), HOLDER)
            .unwrap();

        // Wait for A's Raft actor to apply epoch 2, then move leadership B -> A (term T3).
        wait_until(Duration::from_secs(5), "A applied epoch 2", || {
            cluster.replicas[&id_a]
                .raft
                .query_state(move |sm| sm.service().highest_fence(job))
                .unwrap()
                .is_some_and(|f| f.epoch == 2)
        });
        cluster.replicas[&id_b]
            .raft
            .transfer_leadership(Some(id_a), Duration::from_secs(10))
            .unwrap();
        wait_until(
            Duration::from_secs(10),
            "A leads again in term > T2",
            || {
                let a = &cluster.replicas[&id_a];
                a.raft.is_leader()
                    && a.raft_log.leader_term() > term_2
                    && a.raft.read_index().is_ok()
            },
        );
        let term_3 = paused_log_a.leader_term();
        assert!(term_3 > term_2);

        // Release the paused epoch-1 write from T1 on A in T3; it must be rejected.
        paused_log_a.release();
        writer.join().unwrap()
    });

    assert!(
        matches!(
            old_result,
            Err(DataError::NotLeader { .. } | DataError::FencingTokenStale(_))
        ),
        "expected paused T1 write to be rejected in T3, got {old_result:?}"
    );

    // Every replica must have counter == 0 and highest_fence == epoch 2.
    let read_counter_from = move |svc: &DataService| -> i64 {
        let mut out = BinWriter::new();
        svc.dispatch_frame_for_caller(
            99,
            Caller::None,
            Opcode::CounterGet,
            rvisor_infra_data::FLAG_STALE_OK,
            1,
            oid.to_le_bytes().to_vec(),
            &mut out,
        )
        .0
        .unwrap();
        BinReader::new(out.as_slice()).read_i64().unwrap()
    };

    for (&node_id, replica) in &cluster.replicas {
        wait_until(
            Duration::from_secs(5),
            "replica caught up to epoch 2",
            || {
                replica
                    .raft
                    .query_state(move |sm| sm.service().highest_fence(job))
                    .unwrap()
                    .is_some_and(|f| f.epoch == 2)
            },
        );
        let (val, fence) = replica
            .raft
            .query_state(move |sm| {
                (
                    read_counter_from(sm.service()),
                    sm.service().highest_fence(job),
                )
            })
            .unwrap();
        assert_eq!(val, 0, "replica {node_id} applied stale T1 write");
        assert_eq!(fence.unwrap().epoch, 2);
    }

    // Replaying the committed log from scratch must contain no CounterAdd and leave counter == 0.
    let records = cluster.replicas[&id_a].raft_log.replay_from(1).unwrap();
    assert!(
        !records
            .iter()
            .any(|r| r.payload.first() == Some(&COUNTER_ADD)),
        "committed log must not contain the rejected T1 CounterAdd"
    );
    let replayed = DataService::open(
        DataServiceConfig::default(),
        cluster.replicas[&id_a].raft_log.clone(),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    assert_eq!(read_counter_from(&replayed), 0);
    assert_eq!(replayed.highest_fence(job).unwrap().epoch, 2);
}

mod undecodable {
    use super::*;
    use rvisor_infra_data::BinWriter;
    use rvisor_infra_log::raft::NoopStateMachine;

    fn fenced_open() -> Vec<u8> {
        let mut wal = BinWriter::new();
        wal.write_u8(24);
        for x in [1, 60_000, 2_060_000] {
            wal.write_u64(x);
        }
        wal.write_u16(2);
        wal.write_u64(9);
        wal.write_u64(99);
        // This layout omits the final now_ms field required by this decoder.
        wal.into_vec()
    }

    fn check_open(log: Arc<dyn DataLog>, index: u64) {
        let reopened = DataService::open(
            DataServiceConfig::default(),
            log,
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(2_000_000)),
        );
        match reopened {
            Ok(svc) => panic!(
                "opened at {index} with fence {:?}",
                svc.highest_fence(JobId::new(2, 9))
            ),
            Err(err) => {
                let message = err.to_string();
                assert!(
                    message.contains(&format!("index {index}")) && message.contains("truncated"),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn review_raft_reopen_rejects_old_fenced_open_record() {
        let cluster = RaftCluster::start_3node("review-old-wal", 2_000_000);
        let leader = cluster.wait_for_leader(Duration::from_secs(10));
        let local = &cluster.replicas[&leader];
        let index = match local.raft.propose(fenced_open()) {
            Ok(r) => r.index,
            Err(rvisor_infra_log::raft::RaftError::StateMachineStopped(idx)) => idx,
            Err(err) => panic!("unexpected propose error: {err:?}"),
        };
        check_open(local.raft_log.clone(), index);
    }

    #[test]
    fn review_cold_recovery_from_a_legacy_fenced_open_in_the_raft_wal() {
        let dir = TempDirGuard::new("review-legacy-fenced-open");
        let writer_bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
        let config = |addr| {
            let voters = ClusterConfig::voters_only(vec![(1, addr)]);
            let mut cfg = RaftConfig::new(
                1,
                voters,
                WalDurability::Fdatasync,
                Some(dir.path().join("voter")),
            );
            cfg.heartbeat_interval_ms = 25;
            cfg.election_timeout_min_ms = 150;
            cfg.election_timeout_max_ms = 300;
            cfg
        };
        let writer = RaftNode::spawn(
            config(writer_bound.addr),
            NoopStateMachine,
            Some(writer_bound),
        )
        .unwrap();
        wait_until(Duration::from_secs(8), "elect writer", || {
            writer.is_leader() && writer.read_index().is_ok()
        });
        let index = writer.propose(fenced_open()).unwrap().index;
        assert_eq!(writer.snapshot_index(), 0);
        writer.shutdown();
        for _ in 0..2 {
            let bound = BoundRaftNode::bind_ephemeral().unwrap();
            let node = Arc::new(
                RaftNode::spawn(
                    config(bound.addr),
                    DataRaftStateMachine::default(),
                    Some(bound),
                )
                .unwrap(),
            );
            wait_until(
                Duration::from_secs(8),
                "restarted voter stops at bad record",
                || node.stopped_at() == Some(index),
            );
            check_open(Arc::new(RaftDataLog::from_node(node.clone())), index);
            assert_eq!(node.snapshot_index(), 0);
            node.shutdown();
        }
    }

    #[test]
    fn local_wal_open_reports_bad_index() {
        let dir = TempDirGuard::new("bad-local-record");
        let open =
            || LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        let wal = open();
        let index = wal.append(&fenced_open()).unwrap();
        wal.flush().unwrap();
        drop(wal);
        check_open(Arc::new(open()), index);
    }

    fn append_create(wal: &LocalWalDataLog, id: u64, kind: ObjectKind) {
        let mut w = BinWriter::new();
        w.write_u8(1);
        w.write_u64(id);
        let mut req = CreateOrOpenReq::named(kind, "ns", format!("object-{id}"));
        req.consistency = Consistency::Regional;
        req.durable_default = true;
        req.encode(&mut w);
        w.write_u128(0);
        w.write_u128(0);
        wal.append(w.as_slice()).unwrap();
    }

    fn replay_with_store_failure(
        kind: ObjectKind,
        prepare: impl FnOnce(&LocalWalDataLog, &mut BinWriter),
    ) -> (TempDirGuard, DataService) {
        let dir = TempDirGuard::new("wal-blob-error");
        let root = dir.path().join("blobs");
        let store = rvisor_blob::LocalDirStore::open(&root).unwrap();
        let wal = Arc::new(LocalWalDataLog::in_memory());
        let svc = DataService::open(
            DataServiceConfig {
                blob_spill_threshold: 0,
                ..Default::default()
            },
            wal.clone(),
            Arc::new(store),
            Arc::new(ManualClock::new(0)),
        )
        .unwrap();
        append_create(&wal, 1, kind);
        svc.sync_from_log().unwrap();
        let mut record = BinWriter::new();
        prepare(&wal, &mut record);
        let index = wal.append(record.as_slice()).unwrap();
        let backup = dir.path().join("backup");
        fs::rename(&root, &backup).unwrap();
        fs::write(&root, []).unwrap();
        let err = svc.sync_from_log().unwrap_err();
        assert!(
            matches!(err, DataError::InternalError(ref m) if m.contains("blob store error")),
            "{err}"
        );
        fs::remove_file(&root).unwrap();
        fs::rename(backup, &root).unwrap();
        assert_eq!(svc.sync_from_log().unwrap(), index);
        svc.start_serving().unwrap();
        (dir, svc)
    }

    fn dispatch(svc: &DataService, opcode: rvisor_infra_data::Opcode, body: Vec<u8>) -> Vec<u8> {
        let mut out = BinWriter::new();
        svc.dispatch_frame(opcode, 0, 1, body, &mut out).0.unwrap();
        out.into_vec()
    }

    #[test]
    fn replay_retries_a_blob_write_error() {
        use rvisor_infra_data::{BinReader, Opcode};
        let (_dir, svc) = replay_with_store_failure(ObjectKind::Ring, |wal, record| {
            append_create(wal, 2, ObjectKind::Counter);
            let mut add = BinWriter::new();
            add.write_u8(12);
            add.write_u64(2);
            add.write_i64(1);
            wal.append(add.as_slice()).unwrap();
            record.write_u8(3);
            record.write_u64(1);
            record.write_u32(1);
            record.write_u8(0);
            record.write_bytes(b"value");
        });
        let counter = dispatch(&svc, Opcode::CounterGet, 2u64.to_le_bytes().to_vec());
        assert_eq!(i64::from_le_bytes(counter.try_into().unwrap()), 1);
        let mut fetch = BinWriter::new();
        fetch.write_u64(1);
        fetch.write_str("");
        fetch.write_u64(0);
        fetch.write_u32(10);
        fetch.write_u32(0);
        fetch.write_u32(0);
        let page = dispatch(&svc, Opcode::RingFetch, fetch.into_vec());
        let mut r = BinReader::new(&page);
        assert_eq!(r.read_u64().unwrap(), 1);
        assert_eq!(r.read_u64().unwrap(), 1);
        assert_eq!(r.read_u32().unwrap(), 1);
        assert_eq!(r.read_u64().unwrap(), 0);
        assert_eq!(r.read_bytes_slice().unwrap(), b"value");
        r.finish().unwrap();
    }

    #[test]
    fn replay_retries_dict_delta_after_blob_write_error() {
        use rvisor_infra_data::{BinReader, Opcode};
        let (_dir, svc) = replay_with_store_failure(ObjectKind::Dict, |_, record| {
            record.write_u8(9);
            record.write_u64(1);
            record.write_u32(1);
            record.write_bytes(b"key");
            record.write_u8(0);
            record.write_u64(100);
            record.write_u32(0);
            record.write_u32(2);
            record.write_bytes(b"value");
        });
        let mut get = BinWriter::new();
        get.write_u64(1);
        get.write_u32(1);
        get.write_bytes(b"key");
        let page = dispatch(&svc, Opcode::DictGet, get.into_vec());
        let mut r = BinReader::new(&page);
        assert_eq!(r.read_u32().unwrap(), 1);
        assert_eq!(r.read_u8().unwrap(), 1);
        r.read_u64().unwrap();
        assert_eq!(r.read_bytes_slice().unwrap(), b"value");
        r.finish().unwrap();
    }

    fn assert_malformed_record_undecodable_under_broken_store(
        kind: ObjectKind,
        expected_reason: &str,
        prepare: impl FnOnce(&mut BinWriter),
    ) {
        let dir = TempDirGuard::new("wal-malformed-broken-store");
        let root = dir.path().join("blobs");
        let store = rvisor_blob::LocalDirStore::open(&root).unwrap();
        let wal = Arc::new(LocalWalDataLog::in_memory());
        let svc = DataService::open(
            DataServiceConfig {
                blob_spill_threshold: 0,
                ..Default::default()
            },
            wal.clone(),
            Arc::new(store),
            Arc::new(ManualClock::new(0)),
        )
        .unwrap();
        append_create(&wal, 1, kind);
        svc.sync_from_log().unwrap();

        let mut record = BinWriter::new();
        prepare(&mut record);
        let index = wal.append(record.as_slice()).unwrap();

        // Break the blob store so any premature spill fails with a storage error.
        let backup = dir.path().join("backup");
        fs::rename(&root, &backup).unwrap();
        fs::write(&root, []).unwrap();

        let broken_err = svc.sync_from_log().unwrap_err();
        let broken_msg = broken_err.to_string();
        assert!(
            matches!(broken_err, DataError::InvalidFrame(_))
                && broken_msg.contains(&format!("index {index}:"))
                && broken_msg.contains(expected_reason),
            "expected undecodable InvalidFrame at index {index} ({expected_reason}) under broken blob store, got: {broken_err:?}"
        );

        // Restore the blob store and confirm the exact same decode error is reported.
        fs::remove_file(&root).unwrap();
        fs::rename(backup, &root).unwrap();
        let restored_err = svc.sync_from_log().unwrap_err();
        assert_eq!(restored_err, broken_err);
    }

    #[test]
    fn broken_blob_store_does_not_mask_malformed_ring_append() {
        // Trailing garbage byte after a 1-item inline value that would spill.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Ring,
            "trailing bytes",
            |r| {
                r.write_u8(3); // WAL_CMD_RING_APPEND
                r.write_u64(1);
                r.write_u32(1);
                r.write_u8(0);
                r.write_bytes(b"would-spill");
                r.write_u8(0xAA);
            },
        );

        // 2-item batch where item 1 would spill and item 2 is truncated.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Ring,
            "truncated",
            |r| {
                r.write_u8(3); // WAL_CMD_RING_APPEND
                r.write_u64(1);
                r.write_u32(2);
                r.write_u8(0);
                r.write_bytes(b"item-1-would-spill");
                r.write_u8(0);
                r.write_u32(10); // claims 10 bytes, provides only 2
                r.write_raw(b"ab");
            },
        );

        // 2-item batch where item 1 would spill and item 2 has an unknown StoredValue tag.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Ring,
            "invalid WAL StoredValue tag 99",
            |r| {
                r.write_u8(3); // WAL_CMD_RING_APPEND
                r.write_u64(1);
                r.write_u32(2);
                r.write_u8(0);
                r.write_bytes(b"item-1-would-spill");
                r.write_u8(99);
            },
        );

        // 2-item batch where item 1 would spill and item 2 has a spilled tag with invalid BlobTag.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Ring,
            "invalid WAL StoredValue blob tag 255",
            |r| {
                r.write_u8(3); // WAL_CMD_RING_APPEND
                r.write_u64(1);
                r.write_u32(2);
                r.write_u8(0);
                r.write_bytes(b"item-1-would-spill");
                r.write_u8(1); // spilled
                r.write_u8(255); // invalid BlobTag
                r.write_raw(&[0u8; 32]);
                r.write_u32(4);
            },
        );
    }

    #[test]
    fn broken_blob_store_does_not_mask_malformed_ring_append_inline() {
        // count == 1 with trailing garbage byte.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Ring,
            "trailing bytes",
            |r| {
                r.write_u8(20); // WAL_CMD_RING_APPEND_INLINE
                r.write_u64(1);
                r.write_u32(1);
                r.write_bytes(b"would-spill");
                r.write_u8(0xFF);
            },
        );

        // count == 2 where item 1 would spill and item 2 is truncated.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Ring,
            "truncated",
            |r| {
                r.write_u8(20); // WAL_CMD_RING_APPEND_INLINE
                r.write_u64(1);
                r.write_u32(2);
                r.write_bytes(b"item-1-would-spill");
                r.write_u32(8);
                r.write_raw(b"hi");
            },
        );
    }

    #[test]
    fn broken_blob_store_does_not_mask_malformed_queue_put_v2() {
        // Standalone WAL_CMD_QUEUE_PUT_V2 with trailing garbage byte.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Queue,
            "trailing bytes",
            |r| {
                r.write_u8(25); // WAL_CMD_QUEUE_PUT_V2
                r.write_u64(1);
                r.write_u64(0);
                r.write_u64(0);
                r.write_u32(1);
                r.write_u8(0);
                r.write_bytes(b"would-spill");
                r.write_u8(0xEE);
            },
        );

        // Wrapped inside WAL_CMD_QUEUE_WITH_EXPIRY with trailing garbage byte.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Queue,
            "trailing bytes",
            |r| {
                r.write_u8(27); // WAL_CMD_QUEUE_WITH_EXPIRY
                r.write_u32(1);
                r.write_u64(42);
                r.write_u8(25); // WAL_CMD_QUEUE_PUT_V2
                r.write_u64(1);
                r.write_u64(0);
                r.write_u64(0);
                r.write_u32(1);
                r.write_u8(0);
                r.write_bytes(b"would-spill");
                r.write_u8(0xDD);
            },
        );

        // 2-item batch where item 1 would spill and item 2 has an unknown StoredValue tag.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Queue,
            "invalid WAL StoredValue tag 77",
            |r| {
                r.write_u8(25); // WAL_CMD_QUEUE_PUT_V2
                r.write_u64(1);
                r.write_u64(0);
                r.write_u64(0);
                r.write_u32(2);
                r.write_u8(0);
                r.write_bytes(b"item-1-would-spill");
                r.write_u8(77);
            },
        );
    }

    #[test]
    fn broken_blob_store_does_not_mask_malformed_dict_records() {
        // WAL_CMD_DICT_PUT with trailing garbage byte.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Dict,
            "trailing bytes",
            |r| {
                r.write_u8(6); // WAL_CMD_DICT_PUT
                r.write_u64(1);
                r.write_u64(100);
                r.write_u32(1);
                r.write_bytes(b"k1");
                r.write_u8(0);
                r.write_bytes(b"would-spill");
                r.write_u8(0xCC);
            },
        );

        // WAL_CMD_DICT_PUT 2-pair batch where pair 1 would spill and pair 2 is truncated.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Dict,
            "truncated",
            |r| {
                r.write_u8(6); // WAL_CMD_DICT_PUT
                r.write_u64(1);
                r.write_u64(100);
                r.write_u32(2);
                r.write_bytes(b"k1");
                r.write_u8(0);
                r.write_bytes(b"would-spill");
                r.write_bytes(b"k2");
                r.write_u8(0);
                r.write_u32(10);
                r.write_raw(b"xy");
            },
        );

        // WAL_CMD_DICT_MERGE_DELTA with trailing garbage byte.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Dict,
            "trailing bytes",
            |r| {
                r.write_u8(9); // WAL_CMD_DICT_MERGE_DELTA
                r.write_u64(1);
                r.write_u32(1);
                r.write_bytes(b"k1");
                r.write_u8(0);
                r.write_u64(100);
                r.write_u32(0);
                r.write_u32(2);
                r.write_bytes(b"would-spill");
                r.write_u8(0xBB);
            },
        );

        // WAL_CMD_DICT_MERGE_DELTA 2-delta batch where delta 2 is truncated after delta 1.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Dict,
            "truncated",
            |r| {
                r.write_u8(9); // WAL_CMD_DICT_MERGE_DELTA
                r.write_u64(1);
                r.write_u32(2);
                r.write_bytes(b"k1");
                r.write_u8(0);
                r.write_u64(100);
                r.write_u32(0);
                r.write_u32(2);
                r.write_bytes(b"would-spill");
                r.write_bytes(b"k2");
                r.write_u8(0);
                r.write_u64(101);
                r.write_u32(0);
                r.write_u32(2);
                r.write_u32(10); // claims 10 bytes, provides only 2
                r.write_raw(b"xy");
            },
        );

        // WAL_CMD_DICT_TX: valid Put op followed by invalid op tag.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Dict,
            "invalid WAL_CMD_DICT_TX op 99",
            |r| {
                r.write_u8(10); // WAL_CMD_DICT_TX
                r.write_u64(1);
                r.write_u64(100);
                r.write_u32(2);
                r.write_u8(1); // Put
                r.write_bytes(b"k1");
                r.write_u8(0);
                r.write_bytes(b"would-spill");
                r.write_u8(99); // invalid op
                r.write_bytes(b"k2");
            },
        );

        // WAL_CMD_DICT_TX: valid Put op followed by trailing garbage byte.
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Dict,
            "trailing bytes",
            |r| {
                r.write_u8(10); // WAL_CMD_DICT_TX
                r.write_u64(1);
                r.write_u64(100);
                r.write_u32(1);
                r.write_u8(1); // Put
                r.write_bytes(b"k1");
                r.write_u8(0);
                r.write_bytes(b"would-spill");
                r.write_u8(0xAA);
            },
        );
    }

    #[test]
    fn broken_blob_store_does_not_mask_malformed_future_resolve() {
        assert_malformed_record_undecodable_under_broken_store(
            ObjectKind::Future,
            "trailing bytes",
            |r| {
                r.write_u8(17); // WAL_CMD_FUTURE_RESOLVE
                r.write_u64(1);
                r.write_u64(100);
                r.write_u8(0);
                r.write_u32(0);
                r.write_u8(0);
                r.write_bytes(b"would-spill");
                r.write_u8(0x99);
            },
        );
    }
}

const WAL_CMD_COUNTER_ADD: u8 = 12;

/// The first read of a counter under `high`, started while a writer under an older placement is
/// stopped between its add's commit and its apply. Returns what the read answered and whether
/// it answered before the writer was let go.
fn first_read_after_a_handoff(
    svc: &DataService,
    oid: u64,
    low: &rvisor_infra_data::JobGrant,
    high: impl FnOnce() -> rvisor_infra_data::JobGrant + Send,
    pause: &PauseOnWalCmdLog,
) -> (i64, bool) {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    thread::scope(|scope| {
        let write = scope.spawn(move || {
            let mut body = BinWriter::new();
            body.write_u64(oid);
            body.write_i64(7);
            svc.dispatch_frame_for_caller(
                1,
                Caller::Job(low),
                Opcode::CounterAdd,
                FLAG_GRANT | FLAG_DURABLE,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
            .unwrap();
        });
        pause.wait_until_paused(Duration::from_secs(5));
        let high = high();
        let (done, reply) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame_for_caller(
                2,
                Caller::Job(&high),
                Opcode::CounterGet,
                FLAG_GRANT,
                1,
                oid.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
            .unwrap();
            let _ = done.send(i64::from_le_bytes(out.as_slice().try_into().unwrap()));
        });
        let early = reply.recv_timeout(Duration::from_millis(250));
        pause.release();
        write.join().unwrap();
        match early {
            Ok(value) => (value, true),
            Err(_) => (reply.recv_timeout(Duration::from_secs(5)).unwrap(), false),
        }
    })
}

fn counter_grant_entry(oid: u64) -> Vec<rvisor_protocol::DataGrantEntry> {
    vec![rvisor_protocol::DataGrantEntry::new(
        oid,
        ObjectKind::Counter as u8,
        rvisor_protocol::DATA_GRANT_OP_READ | rvisor_protocol::DATA_GRANT_OP_WRITE,
    )]
}

#[test]
fn the_new_placements_first_read_waits_for_an_add_the_local_log_took_before_the_raise() {
    let dir = TempDirGuard::new("grant-handoff-read-local");
    let log = Arc::new(PauseOnWalCmdLog::on(
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    ));
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let (_, signed) = placement_grants(&[&svc], counter_grant_entry(oid));
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    log.arm_at(LogPause::Synced);
    let (first, early) = first_read_after_a_handoff(
        &svc,
        oid,
        &low,
        || svc.verify_grant(&signed(2), HOLDER).unwrap(),
        &log,
    );
    assert_eq!((first, early), (7, false));
    let records = log.replay_from(1).unwrap();
    let tail = &records[records.len() - 2..];
    assert_eq!(
        [tail[0].payload[0], tail[1].payload[0]],
        [WAL_CMD_COUNTER_ADD, 28]
    );
}

/// A Raft log that can stop a writer between its record's commit and its apply: at the first
/// question the service asks the log once the append has returned, which is after the job's
/// ordering lock is released and while the object's gate is still held.
struct PauseAfterRaftAppend {
    raft: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    pause: PauseOnWalCmdLog,
    appended_by: std::sync::Mutex<Option<(u8, thread::ThreadId)>>,
}

impl DataLog for PauseAfterRaftAppend {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        let index = self.raft.append(payload)?;
        if let Some(&cmd) = payload.first() {
            *self.appended_by.lock().unwrap() = Some((cmd, thread::current().id()));
        }
        Ok(index)
    }
    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.raft.append_batch(payloads)
    }
    fn replay_from(
        &self,
        from_index: u64,
    ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
        self.raft.replay_from(from_index)
    }
    fn leader_term(&self) -> rvisor_protocol::LeaderTerm {
        self.raft.leader_term()
    }
    fn advance_leader_term(
        &self,
        term: rvisor_protocol::LeaderTerm,
    ) -> Result<rvisor_protocol::LeaderTerm, DataError> {
        self.raft.advance_leader_term(term)
    }
    fn last_index(&self) -> u64 {
        self.raft.last_index()
    }
    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
        self.raft.compact_up_to(up_to_index)
    }
    fn flush(&self) -> Result<(), DataError> {
        self.raft.flush()
    }
    fn is_replicated(&self) -> bool {
        let appended = self
            .appended_by
            .lock()
            .unwrap()
            .take_if(|(_, by)| *by == thread::current().id());
        if let Some((cmd, _)) = appended {
            self.pause.pause(LogPause::Appended(cmd)).unwrap();
        }
        true
    }
    fn is_leader(&self) -> bool {
        self.raft.is_leader()
    }
    fn check_leader(&self) -> Result<(), DataError> {
        self.raft.check_leader()
    }
    fn linearize_barrier(&self) -> Result<u64, DataError> {
        self.raft.linearize_barrier()
    }
    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
        self.raft.state_snapshot()
    }
}

#[test]
fn the_new_placements_first_read_waits_for_an_add_the_leader_committed_before_the_raise() {
    let mut cluster = RaftCluster::start_3node("grant-handoff-read-raft", 2_000_000);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let head = cluster.replicas.get_mut(&leader).unwrap();
    let oid = head
        .client()
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    head.server.take().unwrap().shutdown();
    let log = Arc::new(PauseAfterRaftAppend {
        raft: head.raft_log.clone(),
        pause: PauseOnWalCmdLog::new(),
        appended_by: Default::default(),
    });
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let (_, signed) = placement_grants(&[&svc], counter_grant_entry(oid));
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    log.pause.arm_at(LogPause::Appended(WAL_CMD_COUNTER_ADD));
    let (first, early) = first_read_after_a_handoff(
        &svc,
        oid,
        &low,
        || svc.verify_grant(&signed(2), HOLDER).unwrap(),
        &log.pause,
    );
    assert_eq!((first, early), (7, false));
}

fn counter_get_for_grant(
    svc: &DataService,
    oid: u64,
    grant: &rvisor_infra_data::JobGrant,
) -> Result<i64, DataError> {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_GRANT, Opcode};
    let mut out = BinWriter::new();
    svc.dispatch_frame_for_caller(
        2,
        Caller::Job(grant),
        Opcode::CounterGet,
        FLAG_GRANT,
        1,
        oid.to_le_bytes().to_vec(),
        &mut out,
    )
    .0?;
    Ok(i64::from_le_bytes(out.as_slice().try_into().unwrap()))
}

fn delete_before_raise_scenario(
    svc: &DataService,
    oid: u64,
    low: &rvisor_infra_data::JobGrant,
    raise: impl FnOnce() -> rvisor_infra_data::JobGrant,
    pause: &PauseOnWalCmdLog,
) -> (Result<i64, DataError>, bool) {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    const WAL_CMD_DELETE_OBJECT: u8 = 2;

    let mut add_body = BinWriter::new();
    add_body.write_u64(oid);
    add_body.write_i64(7);
    svc.dispatch_frame_for_caller(
        1,
        Caller::Job(low),
        Opcode::CounterAdd,
        FLAG_GRANT | FLAG_DURABLE,
        1,
        add_body.into_vec(),
        &mut BinWriter::new(),
    )
    .0
    .unwrap();

    pause.arm_at(LogPause::Appended(WAL_CMD_DELETE_OBJECT));
    thread::scope(|scope| {
        let delete = scope.spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame_for_caller(
                1,
                Caller::Job(low),
                Opcode::DeleteObject,
                FLAG_GRANT,
                1,
                oid.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
            .unwrap();
        });
        pause.wait_until_paused(Duration::from_secs(5));
        let high = raise();
        let (done, reply) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let _ = done.send(counter_get_for_grant(svc, oid, &high));
        });
        let early = reply.recv_timeout(Duration::from_millis(250));
        pause.release();
        delete.join().unwrap();
        match early {
            Ok(read) => (read, true),
            Err(_) => (reply.recv_timeout(Duration::from_secs(5)).unwrap(), false),
        }
    })
}

#[test]
fn the_new_placements_first_read_waits_for_a_delete_the_local_log_committed_before_the_raise() {
    const WAL_CMD_DELETE_OBJECT: u8 = 2;
    const WAL_CMD_FENCE_RAISE: u8 = 28;
    let dir = TempDirGuard::new("grant-handoff-delete-local");
    let log = Arc::new(PauseOnWalCmdLog::on(
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    ));
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "d"))
        .unwrap()
        .object_id;
    let (_, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_READ
                | rvisor_protocol::DATA_GRANT_OP_WRITE
                | rvisor_protocol::DATA_GRANT_OP_DELETE,
        )],
    );
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let (read, early) = delete_before_raise_scenario(
        &svc,
        oid,
        &low,
        || svc.verify_grant(&signed(2), HOLDER).unwrap(),
        &log,
    );
    assert!(
        !early,
        "the new placement's first read returned {read:?} before the deleter finished"
    );
    assert!(
        matches!(read, Err(DataError::NotFound(_))),
        "expected NotFound for deleted counter, got {read:?}"
    );
    let records = log.replay_from(1).unwrap();
    let tail = &records[records.len() - 2..];
    assert_eq!(
        [tail[0].payload[0], tail[1].payload[0]],
        [WAL_CMD_DELETE_OBJECT, WAL_CMD_FENCE_RAISE]
    );
}

#[test]
fn the_new_placements_first_read_waits_for_a_delete_the_leader_committed_before_the_raise() {
    let mut cluster = RaftCluster::start_3node("grant-handoff-delete-raft", 2_000_000);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let head = cluster.replicas.get_mut(&leader).unwrap();
    let oid = head
        .client()
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "d"))
        .unwrap()
        .object_id;
    head.server.take().unwrap().shutdown();
    let log = Arc::new(PauseAfterRaftAppend {
        raft: head.raft_log.clone(),
        pause: PauseOnWalCmdLog::new(),
        appended_by: Default::default(),
    });
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let (_, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_READ
                | rvisor_protocol::DATA_GRANT_OP_WRITE
                | rvisor_protocol::DATA_GRANT_OP_DELETE,
        )],
    );
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let (read, early) = delete_before_raise_scenario(
        &svc,
        oid,
        &low,
        || svc.verify_grant(&signed(2), HOLDER).unwrap(),
        &log.pause,
    );
    assert!(
        !early,
        "the new placement's first read returned {read:?} before the deleter finished"
    );
    assert!(
        matches!(read, Err(DataError::NotFound(_))),
        "expected NotFound for deleted counter, got {read:?}"
    );
}

#[test]
fn the_new_placements_first_read_waits_for_a_session_close_the_leader_committed_before_the_raise() {
    use rvisor_infra_data::{BinReader, BinWriter, Caller, FLAG_GRANT, Opcode};
    const WAL_CMD_SESSION_CLOSE: u8 = 23;

    let mut cluster = RaftCluster::start_3node("grant-handoff-session-close-raft", 2_000_000);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let head = cluster.replicas.get_mut(&leader).unwrap();
    let lock_oid = head
        .client()
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "ns", "l"))
        .unwrap()
        .object_id;
    head.server.take().unwrap().shutdown();
    let log = Arc::new(PauseAfterRaftAppend {
        raft: head.raft_log.clone(),
        pause: PauseOnWalCmdLog::new(),
        appended_by: Default::default(),
    });
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    svc.start_serving().unwrap();

    // Open a session, create an ephemeral counter under it, and acquire `lock_oid` for it.
    let mut open_body = BinWriter::new();
    open_body.write_u64(30_000);
    open_body.write_str("sess");
    let mut open_out = BinWriter::new();
    svc.dispatch_frame_for_conn(
        1,
        Opcode::OpenSession,
        0,
        1,
        open_body.into_vec(),
        &mut open_out,
    )
    .0
    .unwrap();
    let sid = BinReader::new(open_out.as_slice()).read_u64().unwrap();

    let eph_req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "ns", sid);
    let eph_oid = svc.create_or_open_internal(eph_req).unwrap().object_id;

    let holder_id = format!("session:{sid}");
    let mut acq_body = BinWriter::new();
    acq_body.write_u64(lock_oid);
    acq_body.write_str(&holder_id);
    acq_body.write_u8(rvisor_infra_data::LockMode::Exclusive as u8);
    acq_body.write_u64(30_000);
    acq_body.write_u32(0);
    let mut acq_out = BinWriter::new();
    svc.dispatch_frame_for_conn(
        1,
        Opcode::LockAcquire,
        0,
        2,
        acq_body.into_vec(),
        &mut acq_out,
    )
    .0
    .unwrap();
    let fencing_token = BinReader::new(acq_out.as_slice()).read_u64().unwrap();

    let mut grant_entries = vec![
        rvisor_protocol::DataGrantEntry::new(
            lock_oid,
            ObjectKind::Lock as u8,
            rvisor_protocol::DATA_GRANT_OP_READ | rvisor_protocol::DATA_GRANT_OP_WRITE,
        ),
        rvisor_protocol::DataGrantEntry::new(
            eph_oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_READ | rvisor_protocol::DATA_GRANT_OP_WRITE,
        ),
    ];
    grant_entries.sort_by_key(|e| (e.object_id, e.kind));
    let (_, signed) = placement_grants(&[&svc], grant_entries);
    let _low = svc.verify_grant(&signed(1), HOLDER).unwrap();

    log.pause.arm_at(LogPause::Appended(WAL_CMD_SESSION_CLOSE));
    let ((eph_read, eph_early), (lock_check, lock_early)) = thread::scope(|scope| {
        let (svc, pause, holder_id) = (&svc, &log.pause, holder_id.as_str());
        let close = scope.spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame_for_conn(
                1,
                Opcode::CloseSession,
                0,
                3,
                sid.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
            .unwrap();
        });
        pause.wait_until_paused(Duration::from_secs(5));

        let (eph_tx, eph_rx) = std::sync::mpsc::channel();
        let (lock_tx, lock_rx) = std::sync::mpsc::channel();
        let high_bytes = signed(2);
        scope.spawn(move || {
            let high = Arc::new(svc.verify_grant(&high_bytes, HOLDER).unwrap());
            let _ = eph_tx.send(counter_get_for_grant(svc, eph_oid, &high));
            let mut body = BinWriter::new();
            body.write_u64(lock_oid);
            body.write_str(holder_id);
            body.write_u64(fencing_token);
            let mut out = BinWriter::new();
            let res = svc
                .dispatch_frame_for_caller(
                    2,
                    Caller::Job(&high),
                    Opcode::LockCheck,
                    FLAG_GRANT,
                    2,
                    body.into_vec(),
                    &mut out,
                )
                .0;
            let _ = lock_tx.send(res);
        });

        let eph_first = eph_rx.recv_timeout(Duration::from_millis(250));
        let lock_first = lock_rx.recv_timeout(Duration::from_millis(50));
        pause.release();
        close.join().unwrap();

        let eph_res = match eph_first {
            Ok(v) => (v, true),
            Err(_) => (eph_rx.recv_timeout(Duration::from_secs(5)).unwrap(), false),
        };
        let lock_res = match lock_first {
            Ok(v) => (v, true),
            Err(_) => (lock_rx.recv_timeout(Duration::from_secs(5)).unwrap(), false),
        };
        (eph_res, lock_res)
    });

    assert!(
        !eph_early,
        "ephemeral counter read returned {eph_read:?} before session close finished"
    );
    assert!(
        matches!(eph_read, Err(DataError::NotFound(_))),
        "expected NotFound for closed session's ephemeral counter, got {eph_read:?}"
    );
    assert!(
        !lock_early,
        "lock check returned {lock_check:?} before session close finished"
    );
    assert!(
        lock_check.is_err(),
        "lock held by closed session should be released before the new placement's first read, got {lock_check:?}"
    );
}

fn ungranted_writer_before_raise(sweep_fence_cell: bool) -> (i64, bool) {
    use rvisor_infra_data::{BinWriter, FLAG_DURABLE, Opcode};
    let dir = TempDirGuard::new(if sweep_fence_cell {
        "grant-handoff-swept-cell"
    } else {
        "grant-handoff-ungranted-writer"
    });
    let log = Arc::new(PauseOnWalCmdLog::on(
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    ));
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "s"))
        .unwrap()
        .object_id;
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
    assert!(svc.require_grants(DataGrantVerifier::new([issuer.active_public_key()]), "aud"));
    let signed = |job: u64, epoch: u64| {
        issuer
            .issue(&DataGrant {
                kid: 1,
                job_id: JobId::new(2, job),
                incarnation: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(epoch),
                worker_id: 1,
                not_after_unix_ms: u64::MAX / 2,
                ephemeral_kinds: 0,
                audience: "aud".into(),
                namespace: "ns".into(),
                holder: "spiffe://rvisor.test/region/r/worker/w-1".into(),
                entries: counter_grant_entry(oid),
            })
            .unwrap()
    };
    if sweep_fence_cell {
        for job in 1..=1023 {
            drop(svc.verify_grant(&signed(job, 1), HOLDER).unwrap());
        }
    }
    drop(svc.verify_grant(&signed(0, 1), HOLDER).unwrap());
    log.arm_at(LogPause::Synced);
    thread::scope(|scope| {
        let (svc, log) = (&svc, &log);
        let write = scope.spawn(move || {
            let mut body = BinWriter::new();
            body.write_u64(oid);
            body.write_i64(7);
            svc.dispatch_frame_for_conn(
                1,
                Opcode::CounterAdd,
                FLAG_DURABLE,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
            .unwrap();
        });
        log.wait_until_paused(Duration::from_secs(5));
        drop(svc.verify_grant(&signed(0, 2), HOLDER).unwrap());
        if sweep_fence_cell {
            drop(svc.verify_grant(&signed(5000, 1), HOLDER).unwrap());
        }
        let high = svc.verify_grant(&signed(0, 2), HOLDER).unwrap();
        let (done, reply) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let _ = done.send(counter_get_for_grant(svc, oid, &high).unwrap());
        });
        let early = reply.recv_timeout(Duration::from_millis(250));
        log.release();
        write.join().unwrap();
        match early {
            Ok(value) => (value, true),
            Err(_) => (reply.recv_timeout(Duration::from_secs(5)).unwrap(), false),
        }
    })
}

#[test]
fn the_new_placements_first_read_waits_for_an_ungranted_writer_before_the_raise() {
    assert_eq!(ungranted_writer_before_raise(false), (7, false));
}

#[test]
fn the_new_placements_first_read_waits_after_its_fence_cell_is_swept() {
    assert_eq!(ungranted_writer_before_raise(true), (7, false));
}

// ---------------------------------------------------------------------------
// Test 8: Remote Global create pre-forward session check and post-home local failure (#2345)
// ---------------------------------------------------------------------------

type CreateAnswerHook = Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// Relays RVDT v2 frames between a forwarding region and its home peer. When a one-shot hook is
/// armed, it runs right after the home peer sends a complete `CreateOrOpenObject` (opcode `0x0006`)
/// response frame and before those bytes are delivered back to the forwarding region.
struct CreateAnswerInterceptRelay {
    sock_path: PathBuf,
    on_create_answer: CreateAnswerHook,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<Vec<Pump>>>,
}

impl CreateAnswerInterceptRelay {
    fn spawn(sock_path: &Path, upstream: &Path) -> Self {
        let listener = UnixListener::bind(sock_path).expect("bind intercept relay socket");
        let on_create_answer: CreateAnswerHook = Arc::new(std::sync::Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let on_create_answer = Arc::clone(&on_create_answer);
            let stop = Arc::clone(&stop);
            let upstream = upstream.to_path_buf();
            thread::spawn(move || {
                let mut pumps = Vec::new();
                for down in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(down) = down else { break };
                    let Ok(up) = UnixStream::connect(&upstream) else {
                        continue;
                    };
                    let clone = |s: &UnixStream| s.try_clone().expect("clone relay stream");
                    let (mut down_read, mut up_write) = (clone(&down), clone(&up));
                    pumps.push((
                        clone(&down),
                        thread::spawn(move || {
                            let _ = std::io::copy(&mut down_read, &mut up_write);
                            let _ = up_write.shutdown(Shutdown::Both);
                        }),
                    ));
                    let on_create_answer = Arc::clone(&on_create_answer);
                    pumps.push((
                        clone(&up),
                        thread::spawn(move || {
                            let (mut up, mut down) = (up, down);
                            let mut hdr = [0u8; 24];
                            while up.read_exact(&mut hdr).is_ok() {
                                let payload_len =
                                    u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]])
                                        as usize;
                                let mut payload = vec![0u8; payload_len];
                                if up.read_exact(&mut payload).is_err() {
                                    break;
                                }
                                let opcode = u16::from_le_bytes([hdr[8], hdr[9]]);
                                if opcode == 0x0006 {
                                    let cb = on_create_answer
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .take();
                                    if let Some(cb) = cb {
                                        cb();
                                    }
                                }
                                if down.write_all(&hdr).is_err()
                                    || down.write_all(&payload).is_err()
                                {
                                    break;
                                }
                            }
                            let _ = down.shutdown(Shutdown::Both);
                            let _ = up.shutdown(Shutdown::Both);
                        }),
                    ));
                }
                pumps
            })
        };
        Self {
            sock_path: sock_path.to_path_buf(),
            on_create_answer,
            stop,
            accept: Some(accept),
        }
    }

    fn arm_on_create_answer(&self, f: impl FnOnce() + Send + 'static) {
        *self
            .on_create_answer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
    }
}

impl Drop for CreateAnswerInterceptRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.sock_path);
        let pumps = self.accept.take().and_then(|accept| accept.join().ok());
        let pumps: Vec<Pump> = pumps.into_iter().flatten().collect();
        for (stream, _) in &pumps {
            let _ = stream.shutdown(Shutdown::Both);
        }
        for (_, pump) in pumps {
            let _ = pump.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

#[test]
fn remote_global_ephemeral_create_refuses_missing_local_session_before_forwarding() {
    let dir = TempDirGuard::new("remote-create-missing-session");
    let east_sock = dir.path().join("us-east.sock");
    let west_sock = dir.path().join("us-west.sock");
    let east_uri = format!("unix://{}", east_sock.display());
    let west_uri = format!("unix://{}", west_sock.display());

    let (_east_svc, east_srv) = spawn_wal_region(
        "us-east",
        1,
        &dir.path().join("east-wal"),
        &east_sock,
        HashMap::new(),
        3,
    );
    let (_west_svc, west_srv) = spawn_wal_region(
        "us-west",
        2,
        &dir.path().join("west-wal"),
        &west_sock,
        HashMap::from([("us-east".into(), east_uri.clone())]),
        3,
    );

    // Session 1 exists at home (us-east) only, not on away (us-west).
    let mut east_cli = connect_client(&east_uri);
    let (east_sid, _) = east_cli.open_session(60_000, "home-only").unwrap();
    assert_eq!(east_sid, 1);

    let mut west_cli = connect_client(&west_uri);
    let mut ctr_req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "global-ns", east_sid);
    ctr_req.consistency = Consistency::Global;
    ctr_req.home_region = "us-east".into();

    // First and repeated attempts must fail locally with definite NotFound and leave zero objects
    // at home.
    for attempt in 1..=2 {
        let err = west_cli.create_or_open(&ctr_req).unwrap_err();
        assert!(
            matches!(err, DataError::NotFound(_)) && !err.outcome_unknown(),
            "attempt {attempt}: expected definite NotFound, got {err:?}"
        );
        let home_objs = east_cli.list_objects("global-ns", None).unwrap();
        assert!(
            home_objs.is_empty(),
            "attempt {attempt}: home must not have created any orphan objects, found {home_objs:?}"
        );
    }

    assert_eq!(east_cli.close_session(east_sid).unwrap(), 0);
    west_srv.shutdown();
    east_srv.shutdown();
}

#[test]
fn remote_global_ephemeral_create_returns_timeout_when_local_session_closes_after_home_creates() {
    let dir = TempDirGuard::new("remote-create-session-race");
    let east_sock = dir.path().join("us-east.sock");
    let west_sock = dir.path().join("us-west.sock");
    let relay_sock = dir.path().join("relay.sock");
    let east_uri = format!("unix://{}", east_sock.display());
    let west_uri = format!("unix://{}", west_sock.display());
    let relay_uri = format!("unix://{}", relay_sock.display());

    let (_east_svc, east_srv) = spawn_wal_region(
        "us-east",
        1,
        &dir.path().join("east-wal"),
        &east_sock,
        HashMap::new(),
        3,
    );
    let relay = CreateAnswerInterceptRelay::spawn(&relay_sock, &east_sock);
    let (_west_svc, west_srv) = spawn_wal_region(
        "us-west",
        2,
        &dir.path().join("west-wal"),
        &west_sock,
        HashMap::from([("us-east".into(), relay_uri)]),
        u32::MAX,
    );

    // Open session 1 on both home and away so pre-forward validation succeeds.
    let mut east_cli = connect_client(&east_uri);
    let (east_sid, _) = east_cli.open_session(60_000, "shared-session").unwrap();
    let mut west_cli = connect_client(&west_uri);
    let (west_sid, _) = west_cli.open_session(60_000, "shared-session").unwrap();
    assert_eq!(east_sid, 1);
    assert_eq!(west_sid, 1);

    // Close session 1 on away after home has created the object and answered, before away attaches.
    let west_uri_cb = west_uri.clone();
    relay.arm_on_create_answer(move || {
        let mut killer = connect_client(&west_uri_cb);
        killer
            .close_session(west_sid)
            .expect("close away session before local attach");
    });

    let mut ctr_req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "global-ns", west_sid);
    ctr_req.consistency = Consistency::Global;
    ctr_req.home_region = "us-east".into();

    let err = west_cli.create_or_open(&ctr_req).unwrap_err();
    assert!(
        matches!(err, DataError::Timeout(_)) && err.outcome_unknown(),
        "post-home local attachment failure must be unknown (Timeout), got {err:?}"
    );

    // Home did create the object before away failed to attach it.
    let home_objs = east_cli.list_objects("global-ns", None).unwrap();
    assert_eq!(
        home_objs.len(),
        1,
        "home should hold the created object, found {home_objs:?}"
    );

    west_srv.shutdown();
    drop(relay);
    east_srv.shutdown();
}

#[test]
fn remote_global_named_create_returns_timeout_when_local_kind_conflicts_after_home_creates() {
    let dir = TempDirGuard::new("remote-create-kind-race");
    let east_sock = dir.path().join("us-east.sock");
    let west_sock = dir.path().join("us-west.sock");
    let relay_sock = dir.path().join("relay.sock");
    let east_uri = format!("unix://{}", east_sock.display());
    let west_uri = format!("unix://{}", west_sock.display());
    let relay_uri = format!("unix://{}", relay_sock.display());

    let (_east_svc, east_srv) = spawn_wal_region(
        "us-east",
        1,
        &dir.path().join("east-wal"),
        &east_sock,
        HashMap::new(),
        3,
    );
    let relay = CreateAnswerInterceptRelay::spawn(&relay_sock, &east_sock);
    let (_west_svc, west_srv) = spawn_wal_region(
        "us-west",
        2,
        &dir.path().join("west-wal"),
        &west_sock,
        HashMap::from([("us-east".into(), relay_uri)]),
        u32::MAX,
    );

    // After home creates the Global Counter, insert a conflicting local Dict of the same name on
    // away before away receives home's reply.
    let west_uri_cb = west_uri.clone();
    relay.arm_on_create_answer(move || {
        let mut racer = connect_client(&west_uri_cb);
        let dict_req = CreateOrOpenReq::named(ObjectKind::Dict, "global-ns", "shared");
        racer
            .create_or_open(&dict_req)
            .expect("create conflicting local Dict before remote reply arrives");
    });

    let mut west_cli = connect_client(&west_uri);
    let mut ctr_req = CreateOrOpenReq::named(ObjectKind::Counter, "global-ns", "shared");
    ctr_req.consistency = Consistency::Global;
    ctr_req.home_region = "us-east".into();

    let err = west_cli.create_or_open(&ctr_req).unwrap_err();
    assert!(
        matches!(err, DataError::Timeout(_)) && err.outcome_unknown(),
        "post-home local KindMismatch must be unknown (Timeout), got {err:?}"
    );

    let mut east_cli = connect_client(&east_uri);
    let home_objs = east_cli
        .list_objects("global-ns", Some(ObjectKind::Counter))
        .unwrap();
    assert_eq!(
        home_objs.len(),
        1,
        "home should hold the created Global Counter, found {home_objs:?}"
    );

    west_srv.shutdown();
    drop(relay);
    east_srv.shutdown();
}
