#![forbid(unsafe_code)]

//! Real 3-node Raft cluster and `"RVMB"` TCP RPC integration tests for M5 Package C0
//! (`rvisor-infra-membership`).
//!
//! Uses ephemeral loopback sockets (`127.0.0.1:0`), unique PID+counter temp dirs
//! cleaned on drop, and RAII cluster teardown so every test is isolated on shared hosts.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{BoundRaftNode, ClusterConfig, NodeId, RaftConfig, WalDurability};
use rvisor_infra_membership::{
    DepartureReason, GroupId, Locality, MAX_MEMBERSHIP_FRAME_PAYLOAD, MEMBERSHIP_FRAME_HEADER_LEN,
    MEMBERSHIP_FRAME_MAGIC, MEMBERSHIP_PROTOCOL_VERSION, MembershipClient, MembershipConfig,
    MembershipError, MembershipEvent, MembershipFrameHeader, MembershipNode, MembershipServer,
    MembershipStateMachine, ReplicaEndpoint, ReplicaRole, RpcErrorCode, WorkerStatus,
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
        reclaimable,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        gpu_count: u16::from(idx % 4),
        kernel_major: 6,
        kernel_minor: 18,
        page_size_bytes: 4096,
        user_va_bits: if idx.is_multiple_of(2) { 48 } else { 47 },
        warden_build_digest: [idx.wrapping_add(0x40); 32],
    }
}

fn make_join_request(identity: &str, port: u16, reclaimable: bool, idx: u8) -> JoinRequest {
    JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.to_owned(),
        listen_addr: format!("127.0.0.1:{port}"),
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
        total_elapsed < Duration::from_millis(50),
        "1-RTT join + immediate scheduler push took {:?} (expected < 50 ms on loopback)",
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
    for h in threads {
        let out = h.join().expect("worker join thread");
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
    let target_idx = leader.commit_index();
    cluster.wait_all_applied(&[1, 2, 3], target_idx, Duration::from_secs(5));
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
    leader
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
    let target_idx = leader.commit_index();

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
    cluster.wait_all_applied(&[4], leader.commit_index(), Duration::from_secs(5));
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
