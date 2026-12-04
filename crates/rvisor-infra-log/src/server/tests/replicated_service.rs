use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    HashAlgorithm, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
    PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
};

use super::super::*;
use crate::raft::{ClusterConfig, NodeId, RaftConfig, ReplicatedShardLog, WalDurability};
use crate::rpc::RpcError;

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-log-repl-svc-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_create(seed: u8) -> JobCreateRequest {
    let mut req_id = [0u8; 16];
    req_id[0] = seed;
    req_id[15] = seed.wrapping_mul(17).wrapping_add(3);
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 42,
        request_id: req_id,
        manifest_digest: [0x11; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 500,
        memory_mib: 256,
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        deadline_unix_ms: 1_900_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Stop,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

struct TestCluster {
    _dir: TempDir,
    nodes: Vec<Arc<ReplicatedShardLog>>,
    servers: Vec<LogServer>,
    rpc_addrs: Vec<SocketAddr>,
}

impl TestCluster {
    fn start(label: &str, op_timeout: Duration) -> Self {
        let dir = TempDir::new(label);
        let mut bound_raft = Vec::with_capacity(3);
        let mut peers = Vec::with_capacity(3);
        for i in 0..3u64 {
            let id = i + 1;
            let b = ReplicatedShardLog::bind_ephemeral().expect("bind raft ephemeral");
            peers.push((id, b.addr));
            bound_raft.push(b);
        }
        let initial_cluster = ClusterConfig::voters_only(peers);

        // Reserve 3 distinct loopback RPC addresses first so peer_rpc_addrs is populated.
        let rpc_listeners: Vec<TcpListener> = (0..3)
            .map(|_| TcpListener::bind("127.0.0.1:0").expect("bind rpc probe"))
            .collect();
        let rpc_addrs: Vec<SocketAddr> = rpc_listeners
            .iter()
            .map(|l| l.local_addr().expect("local_addr"))
            .collect();
        drop(rpc_listeners);

        let mut peer_rpc_addrs: HashMap<NodeId, SocketAddr> = HashMap::new();
        for (i, addr) in rpc_addrs.iter().enumerate() {
            peer_rpc_addrs.insert((i as u64) + 1, *addr);
        }

        let mut nodes = Vec::with_capacity(3);
        let mut servers = Vec::with_capacity(3);
        for (i, b) in bound_raft.into_iter().enumerate() {
            let id = (i as u64) + 1;
            let mut cfg = RaftConfig::new(
                id,
                initial_cluster.clone(),
                WalDurability::WriteOnly,
                Some(dir.0.join(format!("node-{id}"))),
            );
            cfg.default_timeout = op_timeout;
            let node = Arc::new(
                ReplicatedShardLog::spawn(3, cfg, Some(b)).expect("spawn replicated shard"),
            );
            let server =
                LogServer::bind_replicated(rpc_addrs[i], Arc::clone(&node), peer_rpc_addrs.clone())
                    .expect("bind replicated log server");
            nodes.push(node);
            servers.push(server);
        }

        Self {
            _dir: dir,
            nodes,
            servers,
            rpc_addrs,
        }
    }

    fn wait_leader(&self, timeout: Duration) -> usize {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(idx) = self.nodes.iter().position(|n| n.is_leader()) {
                // Wait until at least one follower also learns the leader_id for hint checks.
                let leader_id = (idx as u64) + 1;
                let follower_knows = self
                    .nodes
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != idx)
                    .all(|(_, n)| n.leader_id() == Some(leader_id));
                if follower_knows {
                    return idx;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("timed out waiting for Raft leader election");
    }
}

impl Drop for TestCluster {
    fn drop(&mut self) {
        self.servers.clear();
        for n in &self.nodes {
            n.shutdown();
        }
    }
}

#[test]
fn replicated_follower_rejects_all_linearizable_read_rpcs_with_not_leader() {
    let cluster = TestCluster::start("follower-reads", Duration::from_secs(2));
    let leader_idx = cluster.wait_leader(Duration::from_secs(5));
    let follower_idx = (leader_idx + 1) % 3;

    let mut leader_client =
        LogClient::connect(cluster.rpc_addrs[leader_idx], Duration::from_secs(2))
            .expect("connect leader");
    let created = leader_client
        .append_create(None, make_create(1), 1_700_000_000_000)
        .expect("append_create rpc")
        .expect("append_create committed");
    let manifest = [0xAB; 32];
    leader_client
        .record_manifest_owner(created.job_id, manifest, 0)
        .expect("record_manifest_owner rpc")
        .expect("record_manifest_owner committed");

    // Confirm the leader sees the job, live roots, and manifest ownership.
    assert!(
        leader_client
            .query_job(created.job_id)
            .expect("leader query_job")
            .found
    );
    assert_eq!(
        leader_client.list_jobs().expect("leader list_jobs").len(),
        1
    );
    assert!(
        !leader_client
            .live_job_roots()
            .expect("leader live_job_roots")
            .is_empty()
    );
    assert!(
        leader_client
            .manifest_owned(42, manifest)
            .expect("leader manifest_owned")
    );

    // Wait until the follower has applied the committed entries locally so any
    // accidental fallback to local `query_state` would return stale `Ok(...)` data!
    let leader_applied = cluster.nodes[leader_idx].applied_index();
    let deadline = Instant::now() + Duration::from_secs(3);
    while cluster.nodes[follower_idx].applied_index() < leader_applied && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        cluster.nodes[follower_idx].applied_index() >= leader_applied,
        "follower must have applied committed entries before testing follower read rejection"
    );

    let expected_hint = format!("leader_rpc={}", cluster.rpc_addrs[leader_idx]);
    let mut follower_client =
        LogClient::connect(cluster.rpc_addrs[follower_idx], Duration::from_secs(2))
            .expect("connect follower");

    let assert_not_leader = |op: &str, res: Result<(), RpcError>| {
        let err = res
            .expect_err(&format!(
                "{op} on follower must return Err(NotLeader), never Ok(...)"
            ))
            .to_string();
        assert!(
            err.contains("not leader"),
            "{op} error must mention not leader, got: {err}"
        );
        assert!(
            err.contains(&expected_hint),
            "{op} error must contain {expected_hint}, got: {err}"
        );
    };

    assert_not_leader(
        "query_job",
        follower_client.query_job(created.job_id).map(|_| ()),
    );
    assert_not_leader("list_jobs", follower_client.list_jobs().map(|_| ()));
    assert_not_leader(
        "live_job_roots",
        follower_client.live_job_roots().map(|_| ()),
    );
    assert_not_leader(
        "manifest_owned",
        follower_client.manifest_owned(42, manifest).map(|_| ()),
    );
    assert_not_leader(
        "poll_pending_creates",
        follower_client.poll_pending_creates(0, 50).map(|_| ()),
    );
    assert_not_leader(
        "wait_ready",
        follower_client.wait_ready(created.job_id, 50).map(|_| ()),
    );
}

#[test]
fn replicated_stopped_and_partitioned_nodes_never_swallow_read_errors() {
    let cluster = TestCluster::start("stopped-partitioned", Duration::from_millis(350));
    let leader_idx = cluster.wait_leader(Duration::from_secs(5));
    let follower_idx = (leader_idx + 1) % 3;

    let mut leader_client =
        LogClient::connect(cluster.rpc_addrs[leader_idx], Duration::from_secs(3))
            .expect("connect leader");
    let created = leader_client
        .append_create(None, make_create(2), 1_700_000_000_000)
        .expect("append_create rpc")
        .expect("append_create committed");
    let manifest = [0xCD; 32];
    leader_client
        .record_manifest_owner(created.job_id, manifest, 0)
        .expect("record_manifest_owner rpc")
        .expect("record_manifest_owner committed");

    // 1. Partition the leader from the quorum: linearizable reads must fail with an
    //    error rather than returning `found: false` or empty `LiveJobRoots`!
    cluster.nodes[leader_idx].set_partitioned(true);
    assert!(
        leader_client.query_job(created.job_id).is_err(),
        "partitioned leader must fail query_job instead of returning found: false"
    );
    assert!(
        leader_client.list_jobs().is_err(),
        "partitioned leader must fail list_jobs instead of returning empty vec"
    );
    assert!(
        leader_client.live_job_roots().is_err(),
        "partitioned leader must fail live_job_roots instead of returning empty vec"
    );
    assert!(
        leader_client.manifest_owned(42, manifest).is_err(),
        "partitioned leader must fail manifest_owned instead of returning false"
    );
    assert!(
        leader_client.poll_pending_creates(0, 0).is_err(),
        "partitioned leader must fail poll_pending_creates instead of returning empty batch"
    );
    assert!(
        leader_client.wait_ready(created.job_id, 0).is_err(),
        "partitioned leader must fail wait_ready instead of returning found: false"
    );

    // 2. Shut down the follower's Raft node while its RPC server is still bound:
    //    every read RPC must return Err(NodeStopped) instead of a fabricated empty reply!
    cluster.nodes[follower_idx].shutdown();
    let mut stopped_client =
        LogClient::connect(cluster.rpc_addrs[follower_idx], Duration::from_secs(2))
            .expect("connect stopped node rpc");
    for (op, res) in [
        (
            "query_job",
            stopped_client.query_job(created.job_id).map(|_| ()),
        ),
        ("list_jobs", stopped_client.list_jobs().map(|_| ())),
        (
            "live_job_roots",
            stopped_client.live_job_roots().map(|_| ()),
        ),
        (
            "manifest_owned",
            stopped_client.manifest_owned(42, manifest).map(|_| ()),
        ),
        (
            "poll_pending_creates",
            stopped_client.poll_pending_creates(0, 0).map(|_| ()),
        ),
        (
            "wait_ready",
            stopped_client.wait_ready(created.job_id, 0).map(|_| ()),
        ),
    ] {
        let err = res
            .expect_err(&format!(
                "{op} on stopped node must return an error, never a fabricated empty reply"
            ))
            .to_string();
        assert!(
            err.contains("stopped") || err.contains("not leader"),
            "{op} on stopped node returned unexpected error: {err}"
        );
    }
}

#[test]
fn replicated_wait_ready_returns_error_when_leadership_lost() {
    let cluster = TestCluster::start("wait-ready-loss", Duration::from_millis(300));
    let leader_idx = cluster.wait_leader(Duration::from_secs(5));

    let mut leader_client =
        LogClient::connect(cluster.rpc_addrs[leader_idx], Duration::from_secs(2))
            .expect("connect leader");
    let created = leader_client
        .append_create(None, make_create(3), 1_700_000_000_000)
        .expect("append_create rpc")
        .expect("append_create committed");
    drop(leader_client);

    let leader_addr = cluster.rpc_addrs[leader_idx];
    let job_id = created.job_id;
    let waiter = thread::spawn(move || {
        let mut client =
            LogClient::connect(leader_addr, Duration::from_secs(3)).expect("connect waiter");
        client.wait_ready(job_id, 5_000)
    });

    // Give the waiter a moment to enter the WaitReady poll loop, then shut down the leader.
    thread::sleep(Duration::from_millis(80));
    cluster.nodes[leader_idx].shutdown();

    let res = waiter.join().expect("waiter thread panicked");
    assert!(
        res.is_err(),
        "wait_ready must return Err when leadership/node is lost while waiting, got: {res:?}"
    );
}

#[test]
fn replicated_expected_term_fencing_rejects_stale_writes() {
    let cluster = TestCluster::start("expected-term", Duration::from_secs(2));
    let leader_idx = cluster.wait_leader(Duration::from_secs(5));

    let mut leader_client =
        LogClient::connect(cluster.rpc_addrs[leader_idx], Duration::from_secs(2))
            .expect("connect leader");
    let (_, current_term, _) = leader_client.ping().expect("ping leader");
    let stale_term = LeaderTerm(current_term.0 + 99);

    let create_err = leader_client
        .append_create(Some(stale_term), make_create(4), 1_700_000_000_000)
        .expect("append_create rpc")
        .expect_err("stale leader_term on append_create must be rejected");
    assert!(
        create_err.contains("stale leader term"),
        "unexpected create error: {create_err}"
    );

    let created = leader_client
        .append_create(Some(current_term), make_create(4), 1_700_000_000_000)
        .expect("append_create rpc")
        .expect("append_create with current term must commit");

    let placement = PlacementRecord::assigned(
        created.job_id,
        1,
        Attempt(1),
        PlacementEpoch(1),
        1,
        1,
        1_000,
    );
    let placement_err = leader_client
        .append_placement(stale_term, placement)
        .expect("append_placement rpc")
        .expect_err("stale leader_term on append_placement must be rejected");
    assert!(
        placement_err.contains("stale leader term"),
        "unexpected placement error: {placement_err}"
    );

    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: created.job_id,
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        exit_code: 0,
        reason: ExitReason::Exited,
        exited_at_unix_ms: 1_700_000_001_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let exit_err = leader_client
        .append_exit(stale_term, exit)
        .expect("append_exit rpc")
        .expect_err("stale leader_term on append_exit must be rejected");
    assert!(
        exit_err.contains("stale leader term"),
        "unexpected exit error: {exit_err}"
    );
}
