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

#[path = "../support/pause_on_wal_cmd.rs"]
mod pause_on_wal_cmd;
use pause_on_wal_cmd::{LogPause, PauseOnWalCmdLog};

/// One direction of a relayed connection: a handle to shut it down, and its thread.
type Pump = (UnixStream, thread::JoinHandle<()>);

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

mod fencing_and_blackout;
mod grant_admission;
mod grant_raise_races;
mod handoff_reads;
mod races_and_forwarding;
mod undecodable;
