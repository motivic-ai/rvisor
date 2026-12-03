#![forbid(unsafe_code)]

//! Real 3-node Raft cluster and `"RVMB"` TCP RPC integration tests for M5 Package C0
//! (`rvisor-infra-membership`).
//!
//! Uses ephemeral loopback sockets (`127.0.0.1:0`), unique PID+counter temp dirs
//! cleaned on drop, and RAII cluster teardown so every test is isolated on shared hosts.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{BoundRaftNode, ClusterConfig, NodeId, RaftConfig, WalDurability};
use rvisor_infra_membership::{
    DepartureReason, GroupId, Locality, MAX_MEMBERSHIP_FRAME_PAYLOAD, MEMBERSHIP_FRAME_HEADER_LEN,
    MEMBERSHIP_FRAME_MAGIC, MEMBERSHIP_PROTOCOL_VERSION, MembershipClient, MembershipConfig,
    MembershipError, MembershipEvent, MembershipFrameHeader, MembershipMessage, MembershipNode,
    MembershipServer, MembershipServerConfig, MembershipStateMachine, RegionState,
    RegionStatusEvent, ReplicaEndpoint, ReplicaRole, RpcErrorCode, WorkerStatus,
    read_membership_frame, write_membership_frame,
};
use rvisor_protocol::{HostArch, HostProbe, JoinRequest, LeaseTerm, PROTOCOL_VERSION, WorkerId};

// --- Test isolation helpers ---

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-membership-cluster-{label}-{}-{n}",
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

fn sample_probe(reclaimable: bool, idx: u8) -> HostProbe {
    HostProbe {
        arch: if idx.is_multiple_of(2) {
            HostArch::Arm64
        } else {
            HostArch::X86_64
        },
        cpu_feature_fingerprint: [idx; 32],
        total_memory_mib: 65_536,
        total_cpu_millis: 16_000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        gpu_count: u16::from(idx % 4),
        kernel_major: 6,
        kernel_minor: 18,
        page_size_bytes: 4096,
        user_va_bits: if idx.is_multiple_of(2) { 48 } else { 47 },
        warden_build_digest: [idx.wrapping_add(0x40); 32],
        gpu_classes: Vec::new(),
    }
}

fn make_join_request(identity: &str, port: u16, reclaimable: bool, idx: u8) -> JoinRequest {
    JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.to_owned(),
        listen_addr: format!("127.0.0.1:{port}"),
        tunnel_addr: String::new(),
        probe: sample_probe(reclaimable, idx),
    }
}

struct MembershipCluster {
    durability: WalDurability,
    membership_cfg: MembershipConfig,
    nodes: HashMap<NodeId, Arc<MembershipNode>>,
    servers: HashMap<NodeId, MembershipServer>,
    temp_dir: TempDirGuard,
}

impl MembershipCluster {
    fn start_3node(label: &str, durability: WalDurability, cfg: MembershipConfig) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<BoundRaftNode<MembershipStateMachine>> = Vec::with_capacity(3);
        let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = MembershipNode::bind_ephemeral().expect("bind ephemeral raft peer");
            addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(addrs);
        let mut nodes = HashMap::new();
        let mut servers = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = if durability == WalDurability::InMemory {
                None
            } else {
                Some(temp_dir.path().join(format!("node-{id}")))
            };
            let raft_cfg = RaftConfig::new(id, cluster_cfg.clone(), durability, state_dir);
            let node = Arc::new(
                MembershipNode::spawn(cfg.clone(), raft_cfg, Some(b))
                    .expect("spawn membership replica"),
            );
            let server =
                MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind membership rpc");
            nodes.insert(id, node);
            servers.insert(id, server);
        }
        let cluster = Self {
            durability,
            membership_cfg: cfg,
            nodes,
            servers,
            temp_dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .expect("initial leader elected");
        cluster
    }

    fn wait_for_leader(
        &self,
        timeout: Duration,
        exclude: Option<NodeId>,
    ) -> Option<Arc<MembershipNode>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let candidate = self
                .nodes
                .iter()
                .filter(|&(&id, n)| Some(id) != exclude && n.is_leader())
                .map(|(_, n)| n)
                .max_by_key(|n| n.leader_term())
                .cloned();
            if let Some(l) = candidate {
                return Some(l);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    fn rpc_addr(&self, node_id: NodeId) -> SocketAddr {
        self.servers[&node_id].local_addr()
    }

    fn follower_id(&self, leader_id: NodeId) -> NodeId {
        *self
            .nodes
            .keys()
            .find(|&&id| id != leader_id && !self.nodes[&id].is_stopped())
            .expect("at least one live follower")
    }

    fn spawn_blank_learner(&mut self, new_id: NodeId) -> SocketAddr {
        let b = MembershipNode::bind_ephemeral().expect("bind learner");
        let addr = b.addr;
        let mut addrs: Vec<(NodeId, SocketAddr)> = self
            .nodes
            .iter()
            .map(|(&id, n)| (id, n.local_addr()))
            .collect();
        addrs.push((new_id, addr));
        let cfg = ClusterConfig {
            voters: self.nodes.keys().copied().collect(),
            learners: vec![new_id],
            addrs,
        };
        let state_dir = if self.durability == WalDurability::InMemory {
            None
        } else {
            Some(self.temp_dir.path().join(format!("node-{new_id}")))
        };
        let raft_cfg = RaftConfig::new(new_id, cfg, self.durability, state_dir);
        let node = Arc::new(
            MembershipNode::spawn(self.membership_cfg.clone(), raft_cfg, Some(b))
                .expect("spawn learner"),
        );
        let server =
            MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind learner server");
        self.nodes.insert(new_id, node);
        self.servers.insert(new_id, server);
        addr
    }

    fn wait_all_applied(&self, node_ids: &[NodeId], min_index: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if node_ids
                .iter()
                .all(|id| self.nodes[id].applied_index() >= min_index)
            {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("nodes {node_ids:?} did not apply up to index {min_index}");
    }
}

impl Drop for MembershipCluster {
    fn drop(&mut self) {
        for srv in self.servers.values() {
            srv.shutdown();
        }
        for node in self.nodes.values() {
            node.shutdown();
        }
    }
}

// --- Test 1: 1-RTT join commits & immediately pushes WorkerJoined to scheduler subscriber (< 50 ms) ---

#[test]
fn one_rtt_join_commits_and_pushes_immediately_to_scheduler_subscriber() {
    let cfg = MembershipConfig {
        default_locality: Locality::new("us-east-1", "us-east-1a", "vpc-default"),
        ..MembershipConfig::default()
    };
    let cluster = MembershipCluster::start_3node("instant-join", WalDurability::WriteOnly, cfg);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_addr = cluster.rpc_addr(leader.node_id());
    let follower_addr = cluster.rpc_addr(cluster.follower_id(leader.node_id()));

    // Ping leader & follower over RVMB TCP RPC.
    let mut leader_client = MembershipClient::connect(leader_addr).expect("connect leader");
    let pong = leader_client.ping().expect("ping leader");
    assert!(pong.is_leader);
    assert_eq!(pong.node_id, leader.node_id());

    let mut follower_client = MembershipClient::connect(follower_addr).expect("connect follower");
    let fpong = follower_client.ping().expect("ping follower");
    assert!(!fpong.is_leader);
    assert_eq!(fpong.leader_id, Some(leader.node_id()));

    // Follower rejects Join writes cleanly with NotLeader + leader_hint.
    let err = follower_client
        .join(make_join_request("w-follower-reject", 9001, true, 1))
        .expect_err("follower must reject join");
    assert!(matches!(
        err,
        MembershipError::NotLeader {
            leader_hint: Some(hid),
            ..
        } if hid == leader.node_id()
    ));

    // Scheduler shard connects and subscribes over TCP BEFORE the worker joins.
    let sub_client = MembershipClient::connect(leader_addr).expect("connect subscriber");
    let mut event_stream = sub_client
        .subscribe_events(false)
        .expect("subscribe events");

    // Worker performs 1-RTT join over TCP; measure end-to-end join + push latency!
    let locality = Locality::new("us-east-1", "us-east-1b", "vpc-prod");
    let join_req = make_join_request("i-spot-fast-1", 10_001, true, 2);
    let t0 = Instant::now();
    let outcome = leader_client
        .join_with_locality(join_req.clone(), locality.clone())
        .expect("1-RTT join");
    let pushed = event_stream
        .recv_timeout(Duration::from_millis(500))
        .expect("immediate WorkerJoined push");
    let total_elapsed = t0.elapsed();

    assert!(
        total_elapsed < Duration::from_millis(250),
        "1-RTT join + immediate scheduler push took {:?} (expected < 250 ms on loopback)",
        total_elapsed
    );
    assert_eq!(outcome.response.worker_id, 1);
    assert_eq!(outcome.response.lease_term, LeaseTerm(1));
    assert_eq!(
        outcome.response.negotiated_protocol_version,
        PROTOCOL_VERSION
    );
    assert_eq!(outcome.response.lease_duration_ms, 30_000);
    assert_eq!(outcome.response.fence_margin_ms, 5_000);
    assert_ne!(outcome.response.tunnel_key, [0u8; 32]);
    assert_eq!(outcome.record.locality, locality);
    assert_eq!(outcome.record.probe, join_req.probe);
    assert_eq!(outcome.record.status, WorkerStatus::Active);
    assert_eq!(
        pushed,
        MembershipEvent::WorkerJoined(outcome.record.clone())
    );

    // Verify a late-connecting subscriber with `send_initial_workers = true` receives the worker immediately.
    let late_sub_client = MembershipClient::connect(leader_addr).expect("connect late subscriber");
    let mut late_stream = late_sub_client
        .subscribe_events(true)
        .expect("subscribe with initial snapshot");
    let initial_ev = late_stream
        .recv_timeout(Duration::from_millis(200))
        .expect("initial WorkerJoined");
    assert_eq!(initial_ev, MembershipEvent::WorkerJoined(outcome.record));

    event_stream.close();
    late_stream.close();
}

// --- Test 2: Leader kill + failover preserves WorkerIds, monotonic LeaseTerms, draining-until-T, and group directory ---

#[test]
fn leader_kill_failover_preserves_state_draining_and_monotonic_lease_terms() {
    let cfg = MembershipConfig {
        lease_duration_ms: 60_000,
        fence_margin_ms: 5_000,
        ..MembershipConfig::default()
    };
    let cluster = MembershipCluster::start_3node("failover", WalDurability::Fdatasync, cfg);
    let old_leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("initial leader");
    let old_leader_id = old_leader.node_id();
    let old_term = old_leader.leader_term();

    let mut client = MembershipClient::connect(cluster.rpc_addr(old_leader_id)).expect("connect");

    let j1 = client
        .join_with_locality(
            make_join_request("worker-alpha", 11_001, false, 1),
            Locality::new("us-west-2", "us-west-2a", "vpc-w"),
        )
        .expect("join alpha");
    let j2 = client
        .join_with_locality(
            make_join_request("worker-beta", 11_002, true, 2),
            Locality::new("us-west-2", "us-west-2b", "vpc-w"),
        )
        .expect("join beta");
    let j3 = client
        .join_with_locality(
            make_join_request("worker-gamma", 11_003, true, 3),
            Locality::new("us-west-2", "us-west-2c", "vpc-w"),
        )
        .expect("join gamma");
    assert_eq!(
        (j1.response.worker_id, j1.response.lease_term),
        (1, LeaseTerm(1))
    );
    assert_eq!(
        (j2.response.worker_id, j2.response.lease_term),
        (2, LeaseTerm(2))
    );
    assert_eq!(
        (j3.response.worker_id, j3.response.lease_term),
        (3, LeaseTerm(3))
    );

    // Mark worker-beta as "draining until T" (90 seconds monotonic).
    let draining_rec = client
        .mark_draining(2, LeaseTerm(2), 90_000)
        .expect("mark_draining");
    assert_eq!(
        draining_rec.status,
        WorkerStatus::Draining {
            drain_until_ms: 90_000
        }
    );

    // Populate group-to-replica-set directory (for M11 region evacuation).
    let shard0 = GroupId::log_shard(0);
    let shard0_reps = vec![
        ReplicaEndpoint {
            node_id: 1,
            raft_addr: "10.0.1.1:7000".into(),
            client_addr: "10.0.1.1:7100".into(),
            region_id: "us-west-2".into(),
            az_id: "us-west-2a".into(),
            role: ReplicaRole::Voter,
        },
        ReplicaEndpoint {
            node_id: 2,
            raft_addr: "10.0.1.2:7000".into(),
            client_addr: "10.0.1.2:7100".into(),
            region_id: "us-west-2".into(),
            az_id: "us-west-2b".into(),
            role: ReplicaRole::Voter,
        },
        ReplicaEndpoint {
            node_id: 3,
            raft_addr: "10.0.1.3:7000".into(),
            client_addr: "10.0.1.3:7100".into(),
            region_id: "us-west-2".into(),
            az_id: "us-west-2c".into(),
            role: ReplicaRole::Voter,
        },
    ];
    let vol42 = GroupId::volume(42);
    let vol42_reps = vec![ReplicaEndpoint {
        node_id: 10,
        raft_addr: "10.0.2.10:7500".into(),
        client_addr: "10.0.2.10:7600".into(),
        region_id: "us-west-2".into(),
        az_id: "us-west-2a".into(),
        role: ReplicaRole::Voter,
    }];
    client
        .set_group_replicas(shard0, shard0_reps.clone())
        .expect("set shard0 replicas");
    client
        .set_group_replicas(vol42, vol42_reps.clone())
        .expect("set vol42 replicas");

    // Hard-kill the leader!
    cluster.servers[&old_leader_id].shutdown();
    old_leader.kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(old_leader_id))
        .expect("surviving 2 voters elect a new leader");
    assert_ne!(new_leader.node_id(), old_leader_id);
    assert!(new_leader.leader_term() > old_term);

    let mut new_client = MembershipClient::connect(cluster.rpc_addr(new_leader.node_id()))
        .expect("connect new leader");

    // Verify linearizable reads preserve every worker, draining state, and group directory entry.
    let workers = new_client.list_workers(true).expect("list_workers");
    assert_eq!(workers.len(), 3);
    assert_eq!(workers[0], j1.record);
    assert_eq!(workers[1], draining_rec);
    assert_eq!(workers[2], j3.record);
    assert_eq!(
        new_client.get_group_replicas(shard0).expect("get shard0"),
        Some(shard0_reps)
    );
    assert_eq!(
        new_client.get_group_replicas(vol42).expect("get vol42"),
        Some(vol42_reps)
    );

    // Rejoining worker-alpha keeps WorkerId(1) and strictly bumps LeaseTerm -> 4!
    let rejoin_alpha = new_client
        .join_with_locality(
            make_join_request("worker-alpha", 11_101, false, 1),
            Locality::new("us-west-2", "us-west-2a", "vpc-w"),
        )
        .expect("rejoin alpha");
    assert_eq!(rejoin_alpha.response.worker_id, 1);
    assert_eq!(rejoin_alpha.response.lease_term, LeaseTerm(4));
    assert_ne!(rejoin_alpha.response.tunnel_key, j1.response.tunnel_key);

    // Stale renewal using pre-rejoin LeaseTerm(1) MUST be rejected!
    let stale_err = new_client
        .renew_lease(1, LeaseTerm(1), false, 0)
        .expect_err("stale lease term must be rejected");
    assert!(matches!(
        stale_err,
        MembershipError::Remote {
            code: RpcErrorCode::StaleLeaseTerm,
            ..
        }
    ));

    // Brand-new worker-delta receives next monotonic WorkerId(4) and LeaseTerm(5).
    let j4 = new_client
        .join(make_join_request("worker-delta", 11_004, true, 4))
        .expect("join delta");
    assert_eq!(j4.response.worker_id, 4);
    assert_eq!(j4.response.lease_term, LeaseTerm(5));
}

// --- Test 3: Monotonic lease expiration vs active renewal vs fast-path cloud termination ---

#[test]
fn monotonic_lease_expiry_and_cloud_termination_emit_worker_departed() {
    // Part A: Short monotonic lease (250 ms) verifies lease expiration sweep & renewal liveness.
    {
        let cfg = MembershipConfig {
            lease_duration_ms: 250,
            fence_margin_ms: 50,
            telemetry_interval_ms: 1_000,
            sweep_interval: Duration::from_millis(15),
            default_locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        };
        let cluster = MembershipCluster::start_3node("lease-expiry", WalDurability::WriteOnly, cfg);
        let leader = cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .expect("leader");
        let leader_addr = cluster.rpc_addr(leader.node_id());

        // Wire up both a TCP event subscriber AND a local `on_worker_departed` hook (Issue #12).
        let hook_departures: Arc<Mutex<Vec<(WorkerId, LeaseTerm, DepartureReason)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let hook_clone = Arc::clone(&hook_departures);
        let _hook_id = leader.on_worker_departed(move |wid, lt, reason| {
            hook_clone.lock().unwrap().push((wid, lt, reason));
        });

        let sub_client = MembershipClient::connect(leader_addr).expect("connect sub");
        let mut events = sub_client.subscribe_events(false).expect("subscribe");

        let mut client = MembershipClient::connect(leader_addr).expect("connect rpc");
        let renew_worker = client
            .join(make_join_request("w-renew-live", 12_001, false, 1))
            .expect("join renew worker");
        let before_expire_join = Instant::now();
        let expire_worker = client
            .join(make_join_request("w-silent-expire", 12_002, true, 2))
            .expect("join expiring worker");

        // Drain the two initial WorkerJoined events.
        let ev1 = events
            .recv_timeout(Duration::from_millis(500))
            .expect("ev1");
        let ev2 = events
            .recv_timeout(Duration::from_millis(500))
            .expect("ev2");
        assert!(matches!(ev1, MembershipEvent::WorkerJoined(_)));
        assert!(matches!(ev2, MembershipEvent::WorkerJoined(_)));

        // Background renewer keeps `w-renew-live` alive every 60 ms.
        let stop_renew = Arc::new(AtomicBool::new(false));
        let stop_renew_bg = Arc::clone(&stop_renew);
        let wid_live = renew_worker.response.worker_id;
        let lt_live = renew_worker.response.lease_term;
        let renewer = thread::spawn(move || {
            let mut c = MembershipClient::connect(leader_addr).expect("renewer connect");
            while !stop_renew_bg.load(Ordering::Acquire) {
                let _ = c.renew_lease(wid_live, lt_live, false, 0);
                thread::sleep(Duration::from_millis(60));
            }
        });

        // Wait for `w-silent-expire` to depart via monotonic lease expiration!
        let departed_ev = events
            .recv_timeout(Duration::from_secs(2))
            .expect("WorkerDeparted event on lease expiry");
        let elapsed = before_expire_join.elapsed();

        assert_eq!(
            departed_ev,
            MembershipEvent::WorkerDeparted {
                worker_id: expire_worker.response.worker_id,
                lease_term: expire_worker.response.lease_term,
                reason: DepartureReason::LeaseExpired,
            }
        );
        // Causality guarantee: `apply()` could not precede `before_expire_join`, so
        // the monotonic 250 ms lease MUST NOT expire before 250 ms has elapsed!
        assert!(
            elapsed >= Duration::from_millis(250),
            "lease expired prematurely after {:?}",
            elapsed
        );

        // Verify `on_worker_departed` hook was invoked for switch tunnel cache eviction!
        let recorded = hook_departures.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![(
                expire_worker.response.worker_id,
                expire_worker.response.lease_term,
                DepartureReason::LeaseExpired,
            )]
        );

        // Confirm `w-renew-live` stayed Active throughout, while `w-silent-expire` is Departed.
        let live_only = client.list_workers(false).expect("list active");
        assert_eq!(live_only.len(), 1);
        assert_eq!(live_only[0].worker_id, wid_live);
        assert_eq!(live_only[0].status, WorkerStatus::Active);

        // Departed worker cannot silently renew its expired lease.
        let err = client
            .renew_lease(
                expire_worker.response.worker_id,
                expire_worker.response.lease_term,
                false,
                0,
            )
            .expect_err("departed worker renewal must fail");
        assert!(matches!(
            err,
            MembershipError::Remote {
                code: RpcErrorCode::WorkerDeparted,
                ..
            }
        ));

        stop_renew.store(true, Ordering::Release);
        renewer.join().expect("join renewer");
        events.close();
    }

    // Part B: Cloud-confirmed termination bypasses a 60-second lease and fires immediately!
    {
        let cfg = MembershipConfig {
            lease_duration_ms: 60_000,
            fence_margin_ms: 5_000,
            ..MembershipConfig::default()
        };
        let cluster = MembershipCluster::start_3node("cloud-term", WalDurability::WriteOnly, cfg);
        let leader = cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .expect("leader");
        let leader_addr = cluster.rpc_addr(leader.node_id());

        let sub_client = MembershipClient::connect(leader_addr).expect("connect sub");
        let mut events = sub_client.subscribe_events(false).expect("subscribe");

        let mut client = MembershipClient::connect(leader_addr).expect("connect rpc");
        let joined = client
            .join(make_join_request("i-aws-reclaimed", 12_099, true, 9))
            .expect("join spot worker");
        let _ = events
            .recv_timeout(Duration::from_millis(500))
            .expect("join ev");

        let t0 = Instant::now();
        let rec = client
            .mark_cloud_terminated(joined.response.worker_id)
            .expect("mark_cloud_terminated");
        let ev = events
            .recv_timeout(Duration::from_millis(500))
            .expect("immediate cloud termination event");
        let fast_elapsed = t0.elapsed();

        assert!(
            fast_elapsed < Duration::from_millis(200),
            "cloud termination must bypass 60s lease and fire immediately (took {:?})",
            fast_elapsed
        );
        assert_eq!(
            rec.status,
            WorkerStatus::Departed {
                reason: DepartureReason::CloudTerminated
            }
        );
        assert_eq!(
            ev,
            MembershipEvent::WorkerDeparted {
                worker_id: joined.response.worker_id,
                lease_term: joined.response.lease_term,
                reason: DepartureReason::CloudTerminated,
            }
        );

        // Calling mark_cloud_terminated a second time is idempotent and emits no duplicate event.
        let rec2 = client
            .mark_cloud_terminated(joined.response.worker_id)
            .expect("idempotent mark_cloud_terminated");
        assert_eq!(rec2, rec);
        assert!(matches!(
            events.recv_timeout(Duration::from_millis(60)),
            Err(MembershipError::Timeout)
        ));

        events.close();
    }
}

// --- Test 4: Burst of 32 concurrent worker joins (reclaim wave hazard) ---

#[test]
fn burst_32_concurrent_worker_joins_unique_monotonic_ids_and_32_events() {
    let cluster = MembershipCluster::start_3node(
        "burst-32",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_addr = cluster.rpc_addr(leader.node_id());

    let sub_client = MembershipClient::connect(leader_addr).expect("connect subscriber");
    let mut events = sub_client.subscribe_events(false).expect("subscribe");

    const BURST: usize = 32;
    let barrier = Arc::new(Barrier::new(BURST));
    let mut threads = Vec::with_capacity(BURST);
    for i in 0..BURST {
        let bar = Arc::clone(&barrier);
        threads.push(thread::spawn(move || {
            let mut client = MembershipClient::connect(leader_addr).expect("connect worker");
            bar.wait();
            client
                .join_with_locality(
                    make_join_request(
                        &format!("burst-worker-{i:02}"),
                        13_000 + i as u16,
                        true,
                        i as u8,
                    ),
                    Locality::new("us-east-1", "us-east-1a", "vpc-burst"),
                )
                .expect("concurrent join succeeds")
        }));
    }

    let mut worker_ids = HashSet::new();
    let mut lease_terms = HashSet::new();
    let mut identities = HashSet::new();
    let mut max_raft_index = 0u64;
    for h in threads {
        let out = h.join().expect("worker join thread");
        max_raft_index = max_raft_index.max(out.raft_index);
        assert!(
            worker_ids.insert(out.response.worker_id),
            "duplicate worker_id {}",
            out.response.worker_id
        );
        assert!(
            lease_terms.insert(out.response.lease_term),
            "duplicate lease_term {:?}",
            out.response.lease_term
        );
        assert!(identities.insert(out.record.identity));
    }

    // Monotonic IDs cover exact range 1..=32 with zero gaps or duplicates.
    let expected_ids: HashSet<WorkerId> = (1..=BURST as u64).collect();
    let expected_terms: HashSet<LeaseTerm> = (1..=BURST as u64).map(LeaseTerm).collect();
    assert_eq!(worker_ids, expected_ids);
    assert_eq!(lease_terms, expected_terms);

    // Subscriber must receive all 32 WorkerJoined events promptly!
    let mut seen_events = HashSet::new();
    for _ in 0..BURST {
        match events
            .recv_timeout(Duration::from_secs(2))
            .expect("burst WorkerJoined event")
        {
            MembershipEvent::WorkerJoined(rec) => {
                assert!(
                    seen_events.insert(rec.worker_id),
                    "duplicate WorkerJoined event for {}",
                    rec.worker_id
                );
            }
            other => panic!("unexpected event during join burst: {other:?}"),
        }
    }
    assert_eq!(seen_events, expected_ids);

    // Verify all 3 replicas converged to exact 32 workers.
    cluster.wait_all_applied(&[1, 2, 3], max_raft_index, Duration::from_secs(5));
    for id in [1u64, 2, 3] {
        assert_eq!(
            cluster.nodes[&id].list_workers_local(true).unwrap().len(),
            BURST
        );
    }

    events.close();
}

// --- Test 5: Snapshot compaction + InstallSnapshot to new learner preserves worker table & group directory ---

#[test]
fn snapshot_compaction_and_install_snapshot_to_new_replica() {
    let mut cluster = MembershipCluster::start_3node(
        "install-snapshot",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");

    // 1. Join 20 workers via join_batch + individual joins.
    let batch: Vec<(JoinRequest, Locality)> = (1..=16u8)
        .map(|i| {
            (
                make_join_request(
                    &format!("snap-w-{i:02}"),
                    14_000 + u16::from(i),
                    i % 2 == 0,
                    i,
                ),
                Locality::new(
                    "eu-west-1",
                    format!("eu-west-1{}", if i % 2 == 0 { "a" } else { "b" }),
                    "vpc-eu",
                ),
            )
        })
        .collect();
    let batch_out = leader.join_batch(batch).expect("join_batch 16");
    assert_eq!(batch_out.len(), 16);

    for i in 17..=20u8 {
        leader
            .join_with_locality(
                make_join_request(&format!("snap-w-{i:02}"), 14_000 + u16::from(i), true, i),
                Locality::new("eu-west-1", "eu-west-1c", "vpc-eu"),
            )
            .expect("join extra");
    }

    // Mark 3 draining, 2 cloud-terminated, and rejoin 2 identities (bumping LeaseTerm).
    leader
        .mark_draining(2, LeaseTerm(2), 45_000)
        .expect("drain 2");
    leader
        .mark_draining(3, LeaseTerm(3), 60_000)
        .expect("drain 3");
    leader
        .mark_draining(4, LeaseTerm(4), 75_000)
        .expect("drain 4");
    leader.mark_cloud_terminated(5).expect("terminate 5");
    leader.mark_cloud_terminated(6).expect("terminate 6");
    let rejoined1 = leader
        .join_with_locality(
            make_join_request("snap-w-01", 14_501, false, 1),
            Locality::new("eu-west-1", "eu-west-1a", "vpc-eu"),
        )
        .expect("rejoin 1");
    assert_eq!(rejoined1.response.worker_id, 1);
    assert_eq!(rejoined1.response.lease_term, LeaseTerm(21));

    // Populate 4 group directory entries.
    let g_shard = GroupId::log_shard(9);
    let g_vol = GroupId::volume(777);
    let g_mem = GroupId::membership();
    let g_reg = GroupId::registry(0);
    for (gid, base_port) in [
        (g_shard, 7000u16),
        (g_vol, 7100),
        (g_mem, 7200),
        (g_reg, 7300),
    ] {
        leader
            .set_group_replicas(
                gid,
                vec![
                    ReplicaEndpoint {
                        node_id: 1,
                        raft_addr: format!("10.9.0.1:{base_port}"),
                        client_addr: format!("10.9.0.1:{}", base_port + 1),
                        region_id: "eu-west-1".into(),
                        az_id: "eu-west-1a".into(),
                        role: ReplicaRole::Voter,
                    },
                    ReplicaEndpoint {
                        node_id: 2,
                        raft_addr: format!("10.9.0.2:{base_port}"),
                        client_addr: format!("10.9.0.2:{}", base_port + 1),
                        region_id: "eu-west-1".into(),
                        az_id: "eu-west-1b".into(),
                        role: ReplicaRole::Voter,
                    },
                ],
            )
            .expect("set group replicas");
    }

    // 2. Compact leader Raft log into a durable RVMS snapshot!
    leader.compact().expect("compact leader");
    assert!(
        leader.snapshot_index() > 0,
        "leader snapshot_index must advance after compact"
    );

    // 3. Commit additional mutations AFTER compaction (verifies snapshot + suffix replay).
    let post_join = leader
        .join_with_locality(
            make_join_request("snap-w-post-compact", 14_999, false, 21),
            Locality::new("eu-west-1", "eu-west-1a", "vpc-eu"),
        )
        .expect("post compact join");
    assert_eq!(post_join.response.worker_id, 21);
    assert_eq!(post_join.response.lease_term, LeaseTerm(22));

    let g_egress = GroupId::egress_pool(3);
    let target_idx = leader
        .set_group_replicas(
            g_egress,
            vec![ReplicaEndpoint {
                node_id: 3,
                raft_addr: "10.9.0.3:7400".into(),
                client_addr: "10.9.0.3:7401".into(),
                region_id: "eu-west-1".into(),
                az_id: "eu-west-1c".into(),
                role: ReplicaRole::Voter,
            }],
        )
        .expect("post compact set group");

    // 4. Add a brand-new blank replica (node 4) -> MUST receive InstallSnapshot + suffix!
    let addr4 = cluster.spawn_blank_learner(4);
    leader.add_learner(4, addr4).expect("add learner 4");
    leader
        .wait_learner_caught_up(4, target_idx, Duration::from_secs(5))
        .expect("learner 4 caught up via InstallSnapshot");
    cluster.wait_all_applied(&[4], target_idx, Duration::from_secs(5));

    let node4 = Arc::clone(&cluster.nodes[&4]);
    assert!(
        node4.snapshot_index() > 0,
        "brand-new replica must install snapshot (snapshot_index={})",
        node4.snapshot_index()
    );

    // Verify node 4's worker table and group directory match the leader identically!
    let leader_workers = leader.list_workers(true).expect("leader workers");
    let node4_workers = node4.list_workers_local(true).expect("node4 workers");
    assert_eq!(node4_workers, leader_workers);
    assert_eq!(node4_workers.len(), 21);
    assert_eq!(
        node4.get_worker_local(2).unwrap().unwrap().status,
        WorkerStatus::Draining {
            drain_until_ms: 45_000
        }
    );
    assert_eq!(
        node4.get_worker_local(5).unwrap().unwrap().status,
        WorkerStatus::Departed {
            reason: DepartureReason::CloudTerminated
        }
    );
    assert_eq!(
        node4.get_worker_local(1).unwrap().unwrap().lease_term,
        LeaseTerm(21)
    );

    let leader_groups = leader.list_groups().expect("leader groups");
    let node4_groups = node4.list_groups_local().expect("node4 groups");
    assert_eq!(node4_groups, leader_groups);
    assert_eq!(node4_groups.len(), 5);

    // Promote node 4 to voter and confirm it participates cleanly in future commits.
    leader.promote_learner(4).expect("promote learner 4");
    let w22 = leader
        .join(make_join_request("snap-w-22", 15_000, false, 22))
        .expect("post promote join");
    assert_eq!(w22.response.worker_id, 22);
    assert_eq!(w22.response.lease_term, LeaseTerm(23));
    cluster.wait_all_applied(&[4], w22.raft_index, Duration::from_secs(5));
    assert_eq!(node4.get_worker_local(22).unwrap(), Some(w22.record));
}

// --- Test 6: Server rejects spoofed headers safely & shuts down cleanly with active subscribers ---

#[test]
fn rpc_server_rejects_spoofed_frames_and_shuts_down_cleanly_with_active_subscribers() {
    let cluster = MembershipCluster::start_3node(
        "server-hygiene",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_addr = cluster.rpc_addr(leader.node_id());

    // Open 3 live event subscribers so the server has blocked streaming threads.
    let mut streams = Vec::new();
    for _ in 0..3 {
        let c = MembershipClient::connect(leader_addr).expect("connect sub");
        streams.push(c.subscribe_events(false).expect("subscribe"));
    }

    // Send a spoofed oversized RVMB header (claiming payload > MAX_MEMBERSHIP_FRAME_PAYLOAD) on raw TCP.
    {
        let mut raw = TcpStream::connect(leader_addr).expect("raw connect");
        let mut spoofed = [0u8; MEMBERSHIP_FRAME_HEADER_LEN];
        spoofed[0..4].copy_from_slice(&MEMBERSHIP_FRAME_MAGIC);
        spoofed[4..6].copy_from_slice(&MEMBERSHIP_PROTOCOL_VERSION.to_le_bytes());
        spoofed[6..8].copy_from_slice(&1u16.to_le_bytes());
        spoofed[8..12].copy_from_slice(&(MAX_MEMBERSHIP_FRAME_PAYLOAD + 1).to_le_bytes());
        raw.write_all(&spoofed).expect("write spoofed header");
    }

    // Send a spoofed 15 MiB header followed by immediate EOF (must not OOM server).
    {
        let mut raw = TcpStream::connect(leader_addr).expect("raw connect 2");
        let hdr = MembershipFrameHeader {
            version: MEMBERSHIP_PROTOCOL_VERSION,
            msg_type: 3,
            payload_len: 15 * 1024 * 1024,
            correlation_id: 99,
        };
        raw.write_all(&hdr.encode()).expect("write large header");
        raw.write_all(&[0u8; 8]).expect("write short body");
    }

    // Healthy client still joins cleanly and all 3 subscribers receive the event!
    let mut healthy = MembershipClient::connect(leader_addr).expect("healthy client");
    let joined = healthy
        .join(make_join_request("healthy-after-spoof", 16_001, false, 1))
        .expect("healthy join succeeds");
    for s in &mut streams {
        let ev = s
            .recv_timeout(Duration::from_millis(500))
            .expect("subscriber received join");
        assert_eq!(ev, MembershipEvent::WorkerJoined(joined.record.clone()));
    }

    // Shutting down the server while all 3 subscribers are still connected MUST complete promptly!
    let t0 = Instant::now();
    cluster.servers[&leader.node_id()].shutdown();
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "server shutdown stalled with active subscribers: {:?}",
        t0.elapsed()
    );
    for s in streams {
        s.close();
    }
}

// --- Test 7: Lease expiry across leader failover, incompatible version rejection, & region evacuation ---

#[test]
fn lease_expiry_survives_leader_failover_and_region_evacuation_directory_check() {
    let cfg = MembershipConfig {
        lease_duration_ms: 400,
        fence_margin_ms: 80,
        telemetry_interval_ms: 1_000,
        sweep_interval: Duration::from_millis(15),
        default_locality: Locality::new("ap-south-1", "ap-south-1a", "vpc-ap"),
    };
    let cluster = MembershipCluster::start_3node("failover-expiry", WalDurability::WriteOnly, cfg);
    let old_leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("old leader");
    let old_id = old_leader.node_id();

    let mut client = MembershipClient::connect(cluster.rpc_addr(old_id)).expect("connect");

    // Incompatible worker protocol version is rejected before Raft commit.
    let mut bad_req = make_join_request("bad-proto", 17_000, false, 1);
    bad_req.min_protocol_version = 99;
    bad_req.max_protocol_version = 100;
    let ver_err = client
        .join(bad_req)
        .expect_err("incompatible protocol version must fail");
    assert!(matches!(
        ver_err,
        MembershipError::Remote {
            code: RpcErrorCode::IncompatibleProtocolVersion,
            ..
        }
    ));

    // Join worker and register a shard group in `ap-south-1`.
    let joined = client
        .join(make_join_request("w-evac", 17_001, true, 1))
        .expect("join w-evac");
    let gid = GroupId::log_shard(12);
    client
        .set_group_replicas(
            gid,
            vec![ReplicaEndpoint {
                node_id: 1,
                raft_addr: "10.5.0.1:7000".into(),
                client_addr: "10.5.0.1:7100".into(),
                region_id: "ap-south-1".into(),
                az_id: "ap-south-1a".into(),
                role: ReplicaRole::Voter,
            }],
        )
        .expect("set group in ap-south-1");
    assert!(!old_leader.is_region_empty("ap-south-1").unwrap());

    // Kill old leader; new leader MUST inherit monotonic lease tracker and expire `w-evac`!
    cluster.servers[&old_id].shutdown();
    old_leader.kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(old_id))
        .expect("new leader");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(Some(rec)) = new_leader.get_worker(joined.response.worker_id)
            && rec.status
                == (WorkerStatus::Departed {
                    reason: DepartureReason::LeaseExpired,
                })
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "new leader did not expire unrenewed worker lease after failover"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Region still has a consensus group replica until we move/remove it.
    assert!(!new_leader.is_region_empty("ap-south-1").unwrap());

    let mut new_client =
        MembershipClient::connect(cluster.rpc_addr(new_leader.node_id())).expect("connect new");
    // Move shard 12 replicas to `us-east-1` -> `ap-south-1` becomes empty!
    new_client
        .set_group_replicas(
            gid,
            vec![ReplicaEndpoint {
                node_id: 2,
                raft_addr: "10.6.0.2:7000".into(),
                client_addr: "10.6.0.2:7100".into(),
                region_id: "us-east-1".into(),
                az_id: "us-east-1a".into(),
                role: ReplicaRole::Voter,
            }],
        )
        .expect("move group to us-east-1");
    assert!(new_leader.is_region_empty("ap-south-1").unwrap());
    assert!(!new_leader.is_region_empty("us-east-1").unwrap());

    // Setting empty replica set removes the group entry cleanly.
    new_client
        .set_group_replicas(gid, Vec::new())
        .expect("remove group");
    assert_eq!(new_client.get_group_replicas(gid).unwrap(), None);
    assert!(new_leader.is_region_empty("us-east-1").unwrap());
}

// --- Test 8 (Blocker #1): Slowloris DoS protection (idle, partial header, and 1-byte trickle) ---

#[test]
fn slowloris_idle_header_and_trickle_connections_disconnected_promptly() {
    let cluster = MembershipCluster::start_3node(
        "slowloris",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");

    let srv_cfg = MembershipServerConfig {
        max_connections: 8,
        idle_read_timeout: Duration::from_millis(120),
        frame_read_timeout: Duration::from_millis(150),
        subscriber_probe_interval: Duration::from_millis(30),
        ..MembershipServerConfig::default()
    };
    let server = MembershipServer::bind_with_config(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&leader),
        srv_cfg,
    )
    .expect("bind slowloris-hardened server");
    let addr = server.local_addr();

    let wait_for_conns = |expected: usize, label: &str| {
        let dl = Instant::now() + Duration::from_secs(2);
        while server.active_connections() != expected && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            server.active_connections(),
            expected,
            "{label}: expected active_connections={expected}"
        );
    };

    // 1. Idle slowloris: connect and send 0 bytes -> disconnected after idle_read_timeout (120 ms).
    let mut idle_sock = TcpStream::connect(addr).expect("connect idle");
    wait_for_conns(1, "idle accepted");
    let t_idle = Instant::now();
    wait_for_conns(0, "idle disconnected");
    assert!(t_idle.elapsed() >= Duration::from_millis(100));
    let mut eof_buf = [0u8; 1];
    assert_eq!(idle_sock.read(&mut eof_buf).unwrap_or(0), 0);
    drop(idle_sock);

    // 2. Partial-header slowloris: send 1 byte then stall -> disconnected after frame_read_timeout (150 ms).
    let mut partial_sock = TcpStream::connect(addr).expect("connect partial");
    partial_sock.write_all(b"R").expect("write 1 byte");
    wait_for_conns(1, "partial accepted");
    let t_partial = Instant::now();
    wait_for_conns(0, "partial-header disconnected");
    assert!(t_partial.elapsed() >= Duration::from_millis(100));
    drop(partial_sock);

    // 3. Trickle slowloris: send valid header claiming 1 MiB payload, then trickle 1 byte every 20 ms!
    //    Total monotonic frame_read_timeout (150 ms) MUST sever the connection despite continuous bytes.
    let trickle_accepted = Arc::new(AtomicBool::new(false));
    let trickle_accepted_bg = Arc::clone(&trickle_accepted);
    let trickle_handle = thread::spawn(move || {
        let mut sock = TcpStream::connect(addr).expect("connect trickle");
        let _ = sock.set_nodelay(true);
        let hdr = MembershipFrameHeader {
            version: MEMBERSHIP_PROTOCOL_VERSION,
            msg_type: 3, // Join
            payload_len: 1_000_000,
            correlation_id: 77,
        };
        let _ = sock.write_all(&hdr.encode());
        trickle_accepted_bg.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if sock.write_all(&[0x41]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });

    while !trickle_accepted.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(2));
    }
    wait_for_conns(1, "trickle accepted");
    let t_trickle = Instant::now();
    wait_for_conns(0, "1-byte-trickle disconnected");
    assert!(
        t_trickle.elapsed() < Duration::from_millis(900),
        "trickle slowloris stayed open too long: {:?}",
        t_trickle.elapsed()
    );
    trickle_handle.join().expect("join trickle thread");

    // Healthy client still joins cleanly!
    let mut healthy = MembershipClient::connect(addr).expect("healthy connect");
    let joined = healthy
        .join(make_join_request("after-slowloris", 18_001, false, 1))
        .expect("healthy join succeeds");
    assert_eq!(joined.response.worker_id, 1);

    server.shutdown();
}

// --- Test 9 (Major #2): Disconnected TCP SubscribeEvents clients cleaned up on quiet cluster ---

#[test]
fn disconnected_subscribe_client_cleaned_up_on_quiet_cluster() {
    let cluster = MembershipCluster::start_3node(
        "quiet-sub-cleanup",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");

    let server = MembershipServer::bind_with_config(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&leader),
        MembershipServerConfig {
            subscriber_probe_interval: Duration::from_millis(25),
            ..MembershipServerConfig::default()
        },
    )
    .expect("bind server");
    let addr = server.local_addr();

    let mut subs = Vec::new();
    for _ in 0..3 {
        let c = MembershipClient::connect(addr).expect("connect sub");
        subs.push(c.subscribe_events(false).expect("subscribe"));
    }
    assert_eq!(server.active_connections(), 3);
    assert_eq!(leader.subscriber_count(), 3);

    // Close all 3 subscribers while ZERO membership events happen on the cluster!
    for s in subs {
        s.close();
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while (server.active_connections() > 0 || leader.subscriber_count() > 0)
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        server.active_connections(),
        0,
        "disconnected subscriber connections leaked on quiet cluster"
    );
    assert_eq!(
        leader.subscriber_count(),
        0,
        "disconnected EventHub slots leaked on quiet cluster"
    );

    server.shutdown();
}

// --- Test 10 (Major #3): Lagged TCP subscriber closes connection instead of silently losing departures ---

#[test]
fn lagged_tcp_subscriber_disconnects_instead_of_silently_dropping_departures() {
    let cluster = MembershipCluster::start_3node(
        "lag-disconnect",
        WalDurability::WriteOnly,
        MembershipConfig {
            lease_duration_ms: 150,
            fence_margin_ms: 20,
            sweep_interval: Duration::from_millis(50),
            ..MembershipConfig::default()
        },
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");

    // Join 12 workers on short leases so they expire together in one atomic
    // `ExpireLeases` Raft command (which publishes via `EventHub::publish_batch`).
    let batch: Vec<(JoinRequest, Locality)> = (1..=12u8)
        .map(|i| {
            (
                make_join_request(&format!("lag-w-{i:02}"), 19_000 + u16::from(i), true, i),
                Locality::new("us-east-1", "us-east-1a", "vpc-lag"),
            )
        })
        .collect();
    let _outcomes = leader.join_batch(batch).expect("join_batch 12");

    // Tiny subscriber queue (cap = 2): one 12-departure `publish_batch` deterministically
    // overflows the subscriber queue regardless of OS TCP buffering or scheduler speed!
    let server = MembershipServer::bind_with_config(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&leader),
        MembershipServerConfig {
            subscriber_queue_cap: 2,
            subscriber_probe_interval: Duration::from_millis(20),
            ..MembershipServerConfig::default()
        },
    )
    .expect("bind lag server");
    let addr = server.local_addr();

    let sub_client = MembershipClient::connect(addr).expect("connect sub");
    let mut stream = sub_client.subscribe_events(false).expect("subscribe");

    // Server MUST sever the lagged TCP connection as soon as the 12-worker lease-expiry
    // wave overflows the 2-slot subscriber queue!
    let mut disconnected = false;
    let mut received = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match stream.recv_timeout(Duration::from_millis(250)) {
            Ok(_) => received += 1,
            Err(MembershipError::Timeout) => continue,
            Err(MembershipError::Io(_)) | Err(MembershipError::ConnectionPoisoned) => {
                disconnected = true;
                break;
            }
            Err(other) => panic!("unexpected error draining lagged stream: {other:?}"),
        }
    }
    assert!(
        disconnected,
        "lagged TCP subscriber was not disconnected (received {received} events)"
    );
    assert!(
        received < 12,
        "lagged subscriber should have been cut off before delivering all 12 departures"
    );

    // Join one fresh healthy worker and reconnect with `send_initial_workers = true`
    // to verify clean state resync (all 12 expired workers absent, fresh worker present).
    let fresh = leader
        .join_with_locality(
            make_join_request("lag-fresh", 19_999, false, 99),
            Locality::new("us-east-1", "us-east-1a", "vpc-lag"),
        )
        .expect("join fresh worker");

    let resync_client = MembershipClient::connect(addr).expect("reconnect");
    let mut resync_stream = resync_client
        .subscribe_events(true)
        .expect("resync subscribe");
    let ev = resync_stream
        .recv_timeout(Duration::from_secs(1))
        .expect("initial resync event");
    match ev {
        MembershipEvent::WorkerJoined(rec) => {
            assert_eq!(rec.worker_id, fresh.response.worker_id);
        }
        other => panic!("unexpected event during resync: {other:?}"),
    }

    resync_stream.close();
    server.shutdown();
}

// --- Test 11 (Major #4): Race-free snapshot-to-stream handoff (no out-of-order Depart or dup Drain) ---

#[test]
fn subscribe_initial_snapshot_handoff_no_out_of_order_or_duplicate_draining() {
    let cluster = MembershipCluster::start_3node(
        "handoff-race",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let addr = cluster.rpc_addr(leader.node_id());

    // 1. Seed a draining worker and verify initial snapshot delivers Join + Drain once with zero duplicates.
    let w1 = leader
        .join(make_join_request("w-draining-seed", 20_001, true, 1))
        .expect("join seed");
    leader
        .mark_draining(w1.response.worker_id, w1.response.lease_term, 45_000)
        .expect("drain seed");

    let c = MembershipClient::connect(addr).expect("connect");
    let mut s = c.subscribe_events(true).expect("subscribe with snapshot");
    let e1 = s.recv_timeout(Duration::from_millis(500)).expect("join");
    let e2 = s.recv_timeout(Duration::from_millis(500)).expect("drain");
    assert!(matches!(e1, MembershipEvent::WorkerJoined(ref r) if r.worker_id == 1));
    assert_eq!(
        e2,
        MembershipEvent::WorkerDraining {
            worker_id: 1,
            lease_term: w1.response.lease_term,
            drain_until_ms: 45_000,
        }
    );
    assert!(matches!(
        s.recv_timeout(Duration::from_millis(60)),
        Err(MembershipError::Timeout)
    ));
    s.close();

    // 2. Churn `Join(T_k) -> Drain(T_k) -> CloudTerminated(T_k) -> Rejoin(T_{k+1})` concurrently
    //    while subscribing repeatedly with `send_initial_workers = true`.
    //    Monotonic `event_seq` cutoff guarantees LeaseTerm NEVER regresses on the stream!
    let stop_churn = Arc::new(AtomicBool::new(false));
    let stop_churn_bg = Arc::clone(&stop_churn);
    let leader_bg = Arc::clone(&leader);
    let churner = thread::spawn(move || {
        let mut iter = 0u64;
        while !stop_churn_bg.load(Ordering::Acquire) {
            iter += 1;
            let out = leader_bg
                .join(make_join_request("w-churn-identity", 20_002, true, 2))
                .expect("churn join");
            let _ = leader_bg.mark_draining(
                out.response.worker_id,
                out.response.lease_term,
                30_000 + iter,
            );
            let _ = leader_bg.mark_cloud_terminated(out.response.worker_id);
        }
    });

    for _ in 0..8 {
        let sub_c = MembershipClient::connect(addr).expect("sub connect");
        let mut sub_s = sub_c.subscribe_events(true).expect("subscribe churn");
        let mut max_term_seen: HashMap<WorkerId, LeaseTerm> = HashMap::new();
        let mut seen_draining: HashSet<(WorkerId, LeaseTerm, u64)> = HashSet::new();

        for _ in 0..12 {
            let ev = sub_s
                .recv_timeout(Duration::from_secs(2))
                .expect("churn event");
            match ev {
                MembershipEvent::WorkerJoined(rec) => {
                    let prev = max_term_seen.entry(rec.worker_id).or_insert(LeaseTerm(0));
                    assert!(
                        rec.lease_term > *prev,
                        "out-of-order or duplicate WorkerJoined: {:?} after {:?}",
                        rec.lease_term,
                        *prev
                    );
                    *prev = rec.lease_term;
                }
                MembershipEvent::WorkerDraining {
                    worker_id,
                    lease_term,
                    drain_until_ms,
                } => {
                    let prev = max_term_seen
                        .get(&worker_id)
                        .copied()
                        .unwrap_or(LeaseTerm(0));
                    assert!(
                        lease_term >= prev,
                        "stale WorkerDraining({lease_term:?}) arrived after newer term {prev:?}"
                    );
                    assert!(
                        seen_draining.insert((worker_id, lease_term, drain_until_ms)),
                        "duplicate WorkerDraining for ({worker_id}, {lease_term:?}, {drain_until_ms})"
                    );
                }
                MembershipEvent::WorkerDeparted {
                    worker_id,
                    lease_term,
                    ..
                } => {
                    let prev = max_term_seen
                        .get(&worker_id)
                        .copied()
                        .unwrap_or(LeaseTerm(0));
                    assert!(
                        lease_term >= prev,
                        "out-of-order WorkerDeparted({lease_term:?}) arrived after newer Join({prev:?})!"
                    );
                }
                MembershipEvent::WorkerCordoned { .. }
                | MembershipEvent::WorkerUncordoned { .. }
                | MembershipEvent::GroupReplicasUpdated { .. }
                | MembershipEvent::RegionStatusChanged(_) => {}
            }
        }
        sub_s.close();
    }

    stop_churn.store(true, Ordering::Release);
    churner.join().expect("join churner");
}

// --- Test 12 (Major #5): Stream poisoning on MembershipClient & RemoteEventStream ---

#[test]
fn client_and_event_stream_poisoning_on_timeout_and_partial_frames() {
    // Part A: MembershipClient timeout poisons stream so stale replies can never desync future calls.
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock stall server");
        let addr = listener.local_addr().unwrap();
        let mock = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_membership_frame(&mut s);
                // Hold open without replying until client disconnects.
                let mut buf = [0u8; 16];
                let _ = s.read(&mut buf);
            }
        });

        let mut client =
            MembershipClient::connect_timeout(addr, Duration::from_millis(80)).expect("connect");
        assert!(matches!(client.ping(), Err(MembershipError::Timeout)));
        assert!(client.is_poisoned());
        assert!(matches!(
            client.ping(),
            Err(MembershipError::ConnectionPoisoned)
        ));
        drop(client);
        mock.join().expect("join mock");
    }

    // Part B: MembershipClient correlation_id mismatch poisons stream immediately.
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock corr server");
        let addr = listener.local_addr().unwrap();
        let mock = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_membership_frame(&mut s);
                let wrong_reply = MembershipMessage::Pong {
                    node_id: 1,
                    is_leader: true,
                    leader_id: Some(1),
                    leader_term: rvisor_protocol::LeaderTerm(1),
                    commit_index: 1,
                };
                let _ = write_membership_frame(&mut s, 9999, &wrong_reply);
            }
        });

        let mut client = MembershipClient::connect(addr).expect("connect");
        assert!(matches!(client.ping(), Err(MembershipError::Wire(_))));
        assert!(client.is_poisoned());
        assert!(matches!(
            client.ping(),
            Err(MembershipError::ConnectionPoisoned)
        ));
        drop(client);
        mock.join().expect("join mock");
    }

    // Part C: RemoteEventStream keeps stream healthy on byte-0 idle timeout,
    //         and poisons stream on mid-frame partial-header timeout!
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock event server");
        let addr = listener.local_addr().unwrap();
        let mock = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let (hdr, _) = read_membership_frame(&mut s).expect("read subscribe");
                write_membership_frame(
                    &mut s,
                    hdr.correlation_id,
                    &MembershipMessage::SubscribeEventsAck {
                        ok: true,
                        error: None,
                    },
                )
                .expect("write ack");

                // Pause 90 ms (client polls with 30 ms idle timeout -> must NOT poison).
                thread::sleep(Duration::from_millis(90));
                let good_ev = MembershipEvent::WorkerDraining {
                    worker_id: 42,
                    lease_term: LeaseTerm(7),
                    drain_until_ms: 10_000,
                };
                write_membership_frame(&mut s, 1, &MembershipMessage::Event(good_ev))
                    .expect("write good event");

                // Now send ONLY 5 bytes of the next frame header and stall -> MUST poison stream!
                let _ = s.write_all(&MEMBERSHIP_FRAME_MAGIC);
                let _ = s.write_all(&[1]);
                let _ = s.flush();
                let mut sink = [0u8; 16];
                let _ = s.read(&mut sink);
            }
        });

        let client = MembershipClient::connect(addr).expect("connect event mock");
        let mut stream = client.subscribe_events(false).expect("subscribe");
        stream.set_frame_read_timeout(Duration::from_millis(80));

        // 1. Byte-0 idle timeout leaves stream clean and usable.
        assert!(matches!(
            stream.recv_timeout(Duration::from_millis(30)),
            Err(MembershipError::Timeout)
        ));
        assert!(
            !stream.is_poisoned(),
            "clean byte-0 idle timeout must not poison RemoteEventStream"
        );

        // 2. Subsequent full event frame arrives cleanly!
        let ev = stream
            .recv_timeout(Duration::from_millis(500))
            .expect("valid event after idle timeout");
        assert_eq!(
            ev,
            MembershipEvent::WorkerDraining {
                worker_id: 42,
                lease_term: LeaseTerm(7),
                drain_until_ms: 10_000,
            }
        );

        // 3. Partial 5-byte frame stalls past `frame_read_timeout` (80 ms) -> poisons stream!
        assert!(matches!(
            stream.recv_timeout(Duration::from_millis(500)),
            Err(MembershipError::Timeout)
        ));
        assert!(
            stream.is_poisoned(),
            "mid-frame timeout must poison RemoteEventStream"
        );
        assert!(matches!(
            stream.recv_timeout(Duration::from_millis(50)),
            Err(MembershipError::ConnectionPoisoned)
        ));
        stream.close();
        mock.join().expect("join event mock");
    }
}

// --- Test 13 (Major #7): InstallSnapshot on lagging follower disconnects subscriber & fires departure hook ---

#[test]
fn install_snapshot_on_lagging_follower_disconnects_subscriber_and_fires_departure_hook() {
    let cluster = MembershipCluster::start_3node(
        "snap-evict",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let follower_id = cluster.follower_id(leader.node_id());
    let follower = Arc::clone(&cluster.nodes[&follower_id]);
    let follower_addr = cluster.rpc_addr(follower_id);

    // 1. Join Worker 1 and wait for follower to apply it so follower sees Worker 1 Active.
    let w1 = leader
        .join(make_join_request("w-snap-depart", 21_001, true, 1))
        .expect("join w1");
    cluster.wait_all_applied(&[1, 2, 3], w1.raft_index, Duration::from_secs(5));
    assert_eq!(
        follower
            .get_worker_local(w1.response.worker_id)
            .unwrap()
            .unwrap()
            .status,
        WorkerStatus::Active
    );

    // Attach BOTH a TCP subscriber AND an `on_worker_departed` hook to the follower!
    let hook_fired: Arc<Mutex<Vec<(WorkerId, LeaseTerm, DepartureReason)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let hook_fired_c = Arc::clone(&hook_fired);
    follower.on_worker_departed(move |wid, lt, reason| {
        hook_fired_c.lock().unwrap().push((wid, lt, reason));
    });
    let sub_client = MembershipClient::connect(follower_addr).expect("connect follower sub");
    let mut follower_sub = sub_client
        .subscribe_events(false)
        .expect("subscribe follower");

    // 2. Partition follower, cloud-terminate Worker 1, join Worker 2, and compact leader log!
    follower.set_partitioned(true);
    leader
        .mark_cloud_terminated(w1.response.worker_id)
        .expect("cloud terminate w1");
    let w2 = leader
        .join(make_join_request("w-snap-live", 21_002, false, 2))
        .expect("join w2");
    let target_idx = w2.raft_index;
    leader.compact().expect("compact leader");
    assert!(
        leader.snapshot_index() >= target_idx,
        "leader snapshot_index ({}) should cover target_idx ({target_idx})",
        leader.snapshot_index()
    );
    // Compact the other healthy voter too so a leader change before heal cannot
    // catch up the partitioned follower from an uncompacted log via AppendEntries.
    let other_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader.node_id() && id != follower_id)
        .expect("other healthy voter");
    cluster.wait_all_applied(&[other_id], target_idx, Duration::from_secs(5));
    cluster.nodes[&other_id]
        .compact()
        .expect("compact healthy follower");
    assert!(
        cluster.nodes[&other_id].snapshot_index() >= target_idx,
        "healthy follower snapshot_index ({}) should cover target_idx ({target_idx})",
        cluster.nodes[&other_id].snapshot_index()
    );

    // 3. Heal follower -> follower receives InstallSnapshot!
    follower.set_partitioned(false);
    cluster.wait_all_applied(&[follower_id], target_idx, Duration::from_secs(5));
    // `RaftNode::applied_index()` advances immediately when `on_install_snapshot` restores
    // the snapshot in memory, while `snapshot_index()` publishes `persisted_snapshot_index()`
    // asynchronously once the WAL writer acknowledges `raft.snap` persistence.
    let snap_deadline = Instant::now() + Duration::from_secs(5);
    while follower.snapshot_index() < target_idx && Instant::now() < snap_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        follower.snapshot_index() >= target_idx,
        "lagging follower should have installed compacted snapshot >= {target_idx} (got {})",
        follower.snapshot_index()
    );

    // Existing TCP subscriber on follower MUST be disconnected so it reconnects to resync!
    let sub_res = follower_sub.recv_timeout(Duration::from_secs(1));
    assert!(
        matches!(sub_res, Err(MembershipError::Io(_))),
        "follower subscriber should disconnect on InstallSnapshot, got {sub_res:?}"
    );
    follower_sub.close();

    // Follower's `on_worker_departed` hook MUST have fired for Worker 1!
    let departures = hook_fired.lock().unwrap().clone();
    assert_eq!(
        departures,
        vec![(
            w1.response.worker_id,
            w1.response.lease_term,
            DepartureReason::CloudTerminated,
        )]
    );

    // Reconnecting to follower with `send_initial_workers = true` cleanly resyncs Worker 2!
    let resync_client = MembershipClient::connect(follower_addr).expect("reconnect follower");
    let mut resync_sub = resync_client
        .subscribe_events(true)
        .expect("resync follower");
    let ev = resync_sub
        .recv_timeout(Duration::from_millis(500))
        .expect("resync event");
    assert_eq!(ev, MembershipEvent::WorkerJoined(w2.record));
    resync_sub.close();
}

// --- Test 14: Atomic expected_lease_term fencing on MarkCloudTerminated across rejoins & failover ---

#[test]
fn fenced_cloud_termination_atomic_across_rejoins_and_leader_failover() {
    let cfg = MembershipConfig {
        lease_duration_ms: 60_000,
        fence_margin_ms: 5_000,
        ..MembershipConfig::default()
    };
    let cluster = MembershipCluster::start_3node("fenced-term", WalDurability::WriteOnly, cfg);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_id = leader.node_id();
    let leader_addr = cluster.rpc_addr(leader_id);

    let hook_departures: Arc<Mutex<Vec<(WorkerId, LeaseTerm, DepartureReason)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let hook_clone = Arc::clone(&hook_departures);
    let _hook_id = leader.on_worker_departed(move |wid, lt, reason| {
        hook_clone.lock().unwrap().push((wid, lt, reason));
    });

    let sub_client = MembershipClient::connect(leader_addr).expect("connect sub");
    let mut events = sub_client.subscribe_events(false).expect("subscribe");

    let mut client = MembershipClient::connect(leader_addr).expect("connect rpc");
    // Join twice with same identity so current lease_term is strictly > 1 (allowing < and > checks).
    let j1 = client
        .join(make_join_request("w-fenced-spot", 22_001, true, 1))
        .expect("join 1");
    let j2 = client
        .join(make_join_request("w-fenced-spot", 22_002, true, 1))
        .expect("rejoin 2");
    let wid = j2.response.worker_id;
    let lt1 = j1.response.lease_term;
    let lt2 = j2.response.lease_term;
    assert_eq!(wid, j1.response.worker_id);
    assert!(lt2 > lt1);

    // Drain the two WorkerJoined events.
    assert!(matches!(
        events.recv_timeout(Duration::from_millis(500)),
        Ok(MembershipEvent::WorkerJoined(_))
    ));
    assert!(matches!(
        events.recv_timeout(Duration::from_millis(500)),
        Ok(MembershipEvent::WorkerJoined(_))
    ));

    // Stale lower terms (< lt2) and bogus higher term (> lt2) MUST be rejected atomically
    // over both TCP RPC and direct MembershipNode API without mutating state or emitting events.
    for bad_lt in [LeaseTerm(0), lt1, LeaseTerm(lt2.0 + 1)] {
        let tcp_err = client
            .mark_cloud_terminated_fenced(wid, bad_lt)
            .expect_err("mismatched term must fail over TCP");
        assert!(
            matches!(
                tcp_err,
                MembershipError::Remote {
                    code: RpcErrorCode::StaleLeaseTerm,
                    ..
                }
            ),
            "expected Remote(StaleLeaseTerm) for {bad_lt:?}, got {tcp_err:?}"
        );

        let local_err = leader
            .mark_cloud_terminated_fenced(wid, bad_lt)
            .expect_err("mismatched term must fail on MembershipNode");
        assert!(
            matches!(
                local_err,
                MembershipError::StaleLeaseTerm {
                    worker_id,
                    expected,
                    actual,
                } if worker_id == wid && expected == lt2 && actual == bad_lt
            ),
            "expected StaleLeaseTerm for {bad_lt:?}, got {local_err:?}"
        );
    }

    // Worker must still be Active and ZERO WorkerDeparted events or hooks may have fired.
    let live = client.list_workers(false).expect("list live");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].worker_id, wid);
    assert_eq!(live[0].lease_term, lt2);
    assert_eq!(live[0].status, WorkerStatus::Active);
    assert!(hook_departures.lock().unwrap().is_empty());
    assert!(matches!(
        events.recv_timeout(Duration::from_millis(60)),
        Err(MembershipError::Timeout)
    ));

    // Exact matching LeaseTerm succeeds atomically and emits WorkerDeparted immediately!
    let departed_rec = client
        .mark_cloud_terminated_fenced(wid, lt2)
        .expect("matching fenced termination succeeds");
    assert_eq!(
        departed_rec.status,
        WorkerStatus::Departed {
            reason: DepartureReason::CloudTerminated,
        }
    );
    let ev = events
        .recv_timeout(Duration::from_millis(500))
        .expect("WorkerDeparted event");
    assert_eq!(
        ev,
        MembershipEvent::WorkerDeparted {
            worker_id: wid,
            lease_term: lt2,
            reason: DepartureReason::CloudTerminated,
        }
    );
    assert_eq!(
        *hook_departures.lock().unwrap(),
        vec![(wid, lt2, DepartureReason::CloudTerminated)]
    );

    // Idempotent retry on exact departed term succeeds without emitting a duplicate event;
    // mismatched term on already-departed worker is rejected with StaleLeaseTerm.
    let retry_ok = client
        .mark_cloud_terminated_fenced(wid, lt2)
        .expect("idempotent exact retry");
    assert_eq!(retry_ok, departed_rec);
    assert!(matches!(
        events.recv_timeout(Duration::from_millis(60)),
        Err(MembershipError::Timeout)
    ));
    assert!(matches!(
        client.mark_cloud_terminated_fenced(wid, lt1),
        Err(MembershipError::Remote {
            code: RpcErrorCode::StaleLeaseTerm,
            ..
        })
    ));

    // Rejoin bumps LeaseTerm -> lt3, then hard-kill leader and fail over!
    let j3 = client
        .join(make_join_request("w-fenced-spot", 22_003, true, 1))
        .expect("rejoin 3");
    let lt3 = j3.response.lease_term;
    assert_eq!(j3.response.worker_id, wid);
    assert!(lt3 > lt2);
    events.close();

    cluster.servers[&leader_id].shutdown();
    leader.kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(leader_id))
        .expect("new leader after failover");
    let new_addr = cluster.rpc_addr(new_leader.node_id());

    let new_sub_client = MembershipClient::connect(new_addr).expect("connect new sub");
    let mut new_events = new_sub_client
        .subscribe_events(false)
        .expect("subscribe new leader");
    let mut new_client = MembershipClient::connect(new_addr).expect("connect new leader");

    // Replaying old lt2 (or lt1) after rejoin + failover MUST be atomically fenced on the new leader!
    for stale_lt in [lt1, lt2] {
        let err = new_client
            .mark_cloud_terminated_fenced(wid, stale_lt)
            .expect_err("stale replay after rejoin + failover must fail");
        assert!(matches!(
            err,
            MembershipError::Remote {
                code: RpcErrorCode::StaleLeaseTerm,
                ..
            }
        ));
    }
    let still_live = new_client
        .list_workers(false)
        .expect("list live after failover");
    assert_eq!(still_live.len(), 1);
    assert_eq!(still_live[0].worker_id, wid);
    assert_eq!(still_live[0].lease_term, lt3);
    assert_eq!(still_live[0].status, WorkerStatus::Active);
    assert!(matches!(
        new_events.recv_timeout(Duration::from_millis(60)),
        Err(MembershipError::Timeout)
    ));

    // Exact lt3 on the new leader commits CloudTerminated and delivers WorkerDeparted!
    let final_rec = new_client
        .mark_cloud_terminated_fenced(wid, lt3)
        .expect("fenced termination on new leader");
    assert_eq!(
        final_rec.status,
        WorkerStatus::Departed {
            reason: DepartureReason::CloudTerminated,
        }
    );
    assert_eq!(
        new_events
            .recv_timeout(Duration::from_millis(500))
            .expect("new leader WorkerDeparted"),
        MembershipEvent::WorkerDeparted {
            worker_id: wid,
            lease_term: lt3,
            reason: DepartureReason::CloudTerminated,
        }
    );
    assert!(new_client.list_workers(false).unwrap().is_empty());
    new_events.close();
}

#[test]
fn region_status_replicates_across_cluster_streams_over_tcp_and_survives_failover_and_snapshot() {
    let mut cluster = MembershipCluster::start_3node(
        "region-status",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("initial leader");
    let leader_id = leader.node_id();
    let follower_id = cluster.follower_id(leader_id);

    let mut client = MembershipClient::connect(cluster.rpc_addr(leader_id)).expect("connect");
    let mut remote_events = MembershipClient::connect(cluster.rpc_addr(leader_id))
        .expect("connect stream")
        .subscribe_events(false)
        .expect("subscribe events");
    let follower_sub = cluster.nodes[&follower_id].subscribe();

    // Initially empty.
    assert!(client.list_region_statuses().unwrap().is_empty());

    // 1. Register us-east-1 as Healthy (epoch 0 -> 1) and verify instant push on both
    //    remote TCP stream and follower local EventHub.
    let r1 = client
        .update_region_status("us-east-1", RegionState::Healthy, Some(0), 1_000, "initial")
        .expect("register healthy");
    assert_eq!(r1.epoch, 1);
    assert_eq!(r1.state, RegionState::Healthy);

    let expected_ev1 = MembershipEvent::RegionStatusChanged(RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: None,
        state: RegionState::Healthy,
        epoch: 1,
        updated_at_unix_ms: 1_000,
        reason: "initial".into(),
    });
    assert_eq!(
        remote_events
            .recv_timeout(Duration::from_secs(2))
            .expect("remote event 1"),
        expected_ev1
    );
    assert_eq!(
        follower_sub
            .recv_timeout(Duration::from_secs(2))
            .expect("follower event 1"),
        expected_ev1
    );

    // 2. Healthy -> Degraded -> Blackout.
    let r2 = client
        .update_region_status("us-east-1", RegionState::Degraded, Some(1), 2_000, "5xx")
        .expect("degraded");
    assert_eq!(r2.epoch, 2);
    let _ = remote_events.recv_timeout(Duration::from_secs(2)).unwrap();
    let _ = follower_sub.recv_timeout(Duration::from_secs(2)).unwrap();

    let r3 = client
        .update_region_status(
            "us-east-1",
            RegionState::Blackout,
            Some(2),
            3_000,
            "blackout",
        )
        .expect("blackout");
    assert_eq!(r3.epoch, 3);
    assert_eq!(
        remote_events
            .recv_timeout(Duration::from_secs(2))
            .expect("remote blackout"),
        MembershipEvent::RegionStatusChanged(RegionStatusEvent {
            region_id: "us-east-1".into(),
            previous_state: Some(RegionState::Degraded),
            state: RegionState::Blackout,
            epoch: 3,
            updated_at_unix_ms: 3_000,
            reason: "blackout".into(),
        })
    );
    let _ = follower_sub.recv_timeout(Duration::from_secs(2)).unwrap();

    // 3. Stale CAS epoch and direct Blackout -> Healthy are both rejected over TCP RPC.
    let stale_err = client
        .update_region_status(
            "us-east-1",
            RegionState::Recovering,
            Some(2),
            3_500,
            "stale",
        )
        .expect_err("stale epoch rejected");
    assert!(matches!(
        stale_err,
        MembershipError::Remote {
            code: RpcErrorCode::RegionEpochConflict,
            ..
        }
    ));

    let bad_transition = client
        .update_region_status(
            "us-east-1",
            RegionState::Healthy,
            Some(3),
            3_600,
            "skip recovering",
        )
        .expect_err("direct blackout->healthy rejected");
    assert!(matches!(
        bad_transition,
        MembershipError::Remote {
            code: RpcErrorCode::InvalidRegionTransition,
            ..
        }
    ));

    // 4. Gated recovery: Blackout -> Recovering -> Healthy, plus second region eu-central-1.
    let r4 = client
        .update_region_status(
            "us-east-1",
            RegionState::Recovering,
            Some(3),
            4_000,
            "probes ok",
        )
        .expect("recovering");
    assert_eq!(r4.epoch, 4);
    let _ = remote_events.recv_timeout(Duration::from_secs(2)).unwrap();
    let _ = follower_sub.recv_timeout(Duration::from_secs(2)).unwrap();

    let r5 = client
        .update_region_status(
            "us-east-1",
            RegionState::Healthy,
            Some(4),
            5_000,
            "recovered",
        )
        .expect("healthy");
    assert_eq!(r5.epoch, 5);
    let _ = remote_events.recv_timeout(Duration::from_secs(2)).unwrap();
    let _ = follower_sub.recv_timeout(Duration::from_secs(2)).unwrap();

    let r_eu = client
        .update_region_status(
            "eu-central-1",
            RegionState::Degraded,
            None,
            5_500,
            "link flap",
        )
        .expect("eu-central-1");
    assert_eq!(r_eu.epoch, 1);
    let _ = remote_events.recv_timeout(Duration::from_secs(2)).unwrap();
    let _ = follower_sub.recv_timeout(Duration::from_secs(2)).unwrap();

    let listed = client.list_region_statuses().expect("list regions");
    assert_eq!(listed, vec![r_eu.clone(), r5.clone()]);
    assert_eq!(
        leader.get_region_status("us-east-1").unwrap(),
        Some(r5.clone())
    );
    assert_eq!(leader.get_region_status("unknown-1").unwrap(), None);

    // 5. Compact/snapshot on leader, kill leader, and verify state survives leader failover.
    leader.compact().expect("compact leader");
    remote_events.close();
    cluster.servers[&leader_id].shutdown();
    cluster.nodes[&leader_id].kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(leader_id))
        .expect("new leader after failover");
    let mut new_client =
        MembershipClient::connect(cluster.rpc_addr(new_leader.node_id())).expect("connect new");
    let after_failover = new_client
        .list_region_statuses()
        .expect("list after failover");
    assert_eq!(after_failover, vec![r_eu.clone(), r5.clone()]);

    // 6. Snapshot on new leader, add a blank learner (node 4), and verify snapshot install
    //    replicates region statuses to the fresh replica.
    new_leader.compact().expect("compact new leader");
    let learner_addr = cluster.spawn_blank_learner(4);
    let add_idx = new_leader
        .add_learner(4, learner_addr)
        .expect("add learner 4");
    new_leader
        .wait_learner_caught_up(4, add_idx, Duration::from_secs(5))
        .expect("learner caught up");
    cluster.wait_all_applied(&[4], add_idx, Duration::from_secs(5));

    let learner = &cluster.nodes[&4];
    assert_eq!(
        learner.list_region_statuses_local().unwrap(),
        vec![r_eu, r5.clone()]
    );
    assert_eq!(
        learner.get_region_status_local("us-east-1").unwrap(),
        Some(r5)
    );
}

#[test]
fn gpu_classes_replicate_across_raft_wire_events_and_snapshots() {
    use rvisor_protocol::{GpuClass, GpuSlotClass};

    let mut cluster = MembershipCluster::start_3node(
        "gpu-classes-repl",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_id = leader.node_id();
    let rpc_addr = cluster.rpc_addr(leader_id);

    let sub_client = MembershipClient::connect(rpc_addr).expect("connect sub");
    let mut events = sub_client
        .subscribe_events(false)
        .expect("subscribe events");

    let gpu_classes = vec![
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x2330,
                memory_mib: 10_240,
                driver_version: "580.105.08".into(),
                mig_profile: "1g.10gb".into(),
            },
            model: "NVIDIA H100 80GB HBM3".into(),
            count: 7,
        },
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x2330,
                memory_mib: 81_920,
                driver_version: "580.105.08".into(),
                mig_profile: String::new(),
            },
            model: "NVIDIA H100 80GB HBM3".into(),
            count: 4,
        },
    ];

    let mut req = make_join_request("gpu-worker-1", 19_100, false, 1);
    req.probe.gpu_count = 5;
    req.probe.gpu_classes = gpu_classes.clone();

    let mut client = MembershipClient::connect(rpc_addr).expect("connect client");
    let joined = client.join(req).expect("gpu worker join");
    assert_eq!(joined.record.probe.gpu_classes, gpu_classes);

    // Subscriber receives WorkerJoined with exact gpu_classes.
    let ev = events.next_event().expect("recv WorkerJoined");
    match ev {
        MembershipEvent::WorkerJoined(rec) => {
            assert_eq!(rec.worker_id, joined.record.worker_id);
            assert_eq!(rec.probe.gpu_classes, gpu_classes);
        }
        other => panic!("expected WorkerJoined, got {other:?}"),
    }

    // ListWorkers over RVMB returns exact gpu_classes.
    let listed = client.list_workers(false).expect("list_workers");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].probe.gpu_classes, gpu_classes);

    // Compact on leader and install snapshot onto a fresh learner (node 4).
    leader.compact().expect("compact leader");
    let learner_addr = cluster.spawn_blank_learner(4);
    let add_idx = leader.add_learner(4, learner_addr).expect("add learner 4");
    leader
        .wait_learner_caught_up(4, add_idx, Duration::from_secs(5))
        .expect("learner caught up");
    cluster.wait_all_applied(&[4], add_idx, Duration::from_secs(5));

    let learner = &cluster.nodes[&4];
    let learner_workers = learner.list_workers_local(false).expect("learner workers");
    assert_eq!(learner_workers.len(), 1);
    assert_eq!(learner_workers[0].probe.gpu_classes, gpu_classes);

    events.close();
}

#[test]
fn tunnel_addr_replicates_over_rvmb_and_invalid_values_are_refused() {
    let cluster = MembershipCluster::start_3node(
        "tunnel_addr_rvmb",
        WalDurability::WriteOnly,
        MembershipConfig::default(),
    );
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_id = leader.node_id();
    let rpc_addr = cluster.rpc_addr(leader_id);
    let mut client = MembershipClient::connect(rpc_addr).expect("connect to leader");

    // Invalid tunnel_addr values are refused over RVMB with a message naming `tunnel_addr`.
    for bad in [
        "not-a-socket",
        "0.0.0.0:45000",
        "[::]:45000",
        "[::ffff:0.0.0.0]:45000",
        "10.0.0.1:0",
        "[fd00::1]:0",
    ] {
        let mut req = make_join_request("bad-tunnel-worker", 41000, false, 1);
        req.tunnel_addr = bad.into();
        let err = client
            .join(req)
            .expect_err("invalid tunnel_addr must be refused");
        match err {
            MembershipError::Remote {
                code: RpcErrorCode::InvalidRequest,
                message,
                ..
            } => {
                assert!(
                    message.contains("tunnel_addr"),
                    "error for {bad:?} must name tunnel_addr, got {message:?}"
                );
            }
            other => panic!("expected Remote InvalidRequest for {bad:?}, got {other:?}"),
        }
    }

    // Valid tunnel_addr commits, replicates, and is returned by ListWorkers and WorkerJoined events.
    let mut events = MembershipClient::connect(rpc_addr)
        .expect("connect subscriber")
        .subscribe_events(false)
        .expect("subscribe events");
    let mut req = make_join_request("good-tunnel-worker", 41001, false, 2);
    req.tunnel_addr = "10.0.0.9:45000".into();
    let joined = client.join(req).expect("valid tunnel_addr joins");
    assert_eq!(joined.record.tunnel_addr, "10.0.0.9:45000");

    let ev = events.next_event().expect("recv WorkerJoined");
    match ev {
        MembershipEvent::WorkerJoined(rec) => {
            assert_eq!(rec.worker_id, joined.record.worker_id);
            assert_eq!(rec.tunnel_addr, "10.0.0.9:45000");
        }
        other => panic!("expected WorkerJoined, got {other:?}"),
    }

    cluster.wait_all_applied(&[1, 2, 3], joined.raft_index, Duration::from_secs(5));
    for nid in [1u64, 2, 3] {
        let workers = cluster.nodes[&nid]
            .list_workers_local(false)
            .expect("list_workers_local");
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].worker_id, joined.record.worker_id);
        assert_eq!(workers[0].tunnel_addr, "10.0.0.9:45000");
    }

    let listed = client.list_workers(false).expect("list_workers");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].tunnel_addr, "10.0.0.9:45000");

    events.close();
}
