#![forbid(unsafe_code)]

//! Real multi-node TCP integration tests for M5 Package C1 (`rvisor-infra-log::raft`).
//!
//! Uses ephemeral loopback TCP sockets (`127.0.0.1:0`), unique per-test temporary
//! directories cleaned up on drop, and RAII cluster teardown so tests are 100%
//! isolated on shared hosts.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, CreateBatchItem, MAX_PROPOSAL_BYTES, MIN_LEASE_MARGIN_MS, NodeId,
    NoopStateMachine, RaftConfig, RaftError, RaftNode, RaftRpc, ReplicatedLog, ReplicatedShardLog,
    ShardStateMachine, StateMachine, WalDurability, read_raft_frame, write_raft_frame,
};
use rvisor_infra_log::{
    ExitOutcome, JobState, LiveJobRoot, SHARD_SM_VERSION_V1, SHARD_SM_VERSION_V2,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, ExitReason,
    ExitRecord, HashAlgorithm, JobCreateRequest, JobId, JobKind, JobTier, LeaderTerm,
    PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION, RequestId, ShardId,
};

// --- Isolation helpers ---

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-raft-cluster-{label}-{}-{n}",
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn make_request(
    shard_id: ShardId,
    req_seq: u64,
    deadline_unix_ms: u64,
    manifest_seed: u8,
) -> JobCreateRequest {
    let mut request_id = [0u8; 16];
    request_id[0..2].copy_from_slice(&shard_id.to_le_bytes());
    request_id[2..10].copy_from_slice(&req_seq.to_le_bytes());
    let mut manifest_digest = [0u8; 32];
    let blob_tag = if manifest_seed != 0 {
        manifest_digest[0] = manifest_seed;
        manifest_digest[1..9].copy_from_slice(&req_seq.to_le_bytes());
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index)
    } else {
        BlobTag(0)
    };
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag,
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 77,
        request_id,
        manifest_digest,
        spec_digest: [0u8; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 1,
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

struct ShardCluster {
    shard_id: ShardId,
    durability: WalDurability,
    nodes: HashMap<NodeId, Arc<ReplicatedShardLog>>,
    temp_dir: TempDirGuard,
}

impl ShardCluster {
    fn start_3node(label: &str, shard_id: ShardId, durability: WalDurability) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<BoundRaftNode<ShardStateMachine>> = Vec::with_capacity(3);
        let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = ReplicatedShardLog::bind_ephemeral().expect("bind ephemeral");
            addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cfg = ClusterConfig::voters_only(addrs);
        let mut nodes = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = if durability == WalDurability::InMemory {
                None
            } else {
                Some(temp_dir.path().join(format!("node-{id}")))
            };
            let raft_cfg = RaftConfig::new(id, cfg.clone(), durability, state_dir);
            let node = ReplicatedShardLog::spawn(shard_id, raft_cfg, Some(b))
                .expect("spawn shard replica");
            nodes.insert(id, Arc::new(node));
        }
        let cluster = Self {
            shard_id,
            durability,
            nodes,
            temp_dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .expect("initial leader elected");
        cluster
    }

    fn current_leader(&self) -> Option<Arc<ReplicatedShardLog>> {
        self.nodes
            .values()
            .filter(|n| n.is_leader())
            .max_by_key(|n| n.leader_term())
            .cloned()
    }

    fn wait_for_leader(
        &self,
        timeout: Duration,
        exclude: Option<NodeId>,
    ) -> Option<Arc<ReplicatedShardLog>> {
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

    fn with_leader<T>(&self, mut f: impl FnMut(&ReplicatedShardLog) -> Result<T, RaftError>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut last_err = None;
        while Instant::now() < deadline {
            if let Some(leader) = self.wait_for_leader(Duration::from_secs(2), None) {
                match f(&leader) {
                    Ok(v) => return v,
                    Err(
                        RaftError::NotLeader { .. }
                        | RaftError::OutcomeUnknown { .. }
                        | RaftError::Timeout,
                    ) => {
                        last_err = Some("transient leader change".to_string());
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(e) => panic!("unexpected leader error: {e}"),
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("with_leader timed out (last_err={last_err:?})");
    }

    fn spawn_blank_learner(&mut self, new_id: NodeId) -> SocketAddr {
        let b = ReplicatedShardLog::bind_ephemeral().expect("bind learner");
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
        let node =
            ReplicatedShardLog::spawn(self.shard_id, raft_cfg, Some(b)).expect("spawn learner");
        self.nodes.insert(new_id, Arc::new(node));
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

impl Drop for ShardCluster {
    fn drop(&mut self) {
        for node in self.nodes.values() {
            node.shutdown();
        }
    }
}

// --- Test 1: Leader-kill failover under WalDurability::Fdatasync ---

#[test]
fn cluster_failover_leader_kill_fdatasync_zero_dups_zero_losses() {
    let cluster = Arc::new(ShardCluster::start_3node(
        "failover",
        1,
        WalDurability::Fdatasync,
    ));
    let initial_leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("initial leader");
    let initial_leader_id = initial_leader.node_id();
    let initial_term = initial_leader.leader_term();

    let stop = Arc::new(AtomicBool::new(false));
    let acked: Arc<Mutex<HashMap<RequestId, JobId>>> = Arc::new(Mutex::new(HashMap::new()));
    let retry_samples: Arc<Mutex<Vec<(JobCreateRequest, JobId)>>> =
        Arc::new(Mutex::new(Vec::with_capacity(32)));
    let duplicates = Arc::new(AtomicU64::new(0));
    let post_failover_commits = Arc::new(AtomicU64::new(0));

    let mut clients = Vec::new();
    for client_idx in 0..4u64 {
        let cluster_c = Arc::clone(&cluster);
        let stop_c = Arc::clone(&stop);
        let acked_c = Arc::clone(&acked);
        let samples_c = Arc::clone(&retry_samples);
        let dup_c = Arc::clone(&duplicates);
        let post_c = Arc::clone(&post_failover_commits);

        clients.push(thread::spawn(move || {
            let mut local_seq = 0u64;
            let now_ms = now_unix_ms();
            let deadline = now_ms + 120_000;
            while !stop_c.load(Ordering::Acquire) {
                local_seq += 1;
                let base_seq = (client_idx << 32) | (local_seq << 8);
                let reqs: Vec<JobCreateRequest> = (0..32u64)
                    .map(|i| make_request(1, base_seq + i, deadline, 0))
                    .collect();

                let retry_deadline = Instant::now() + Duration::from_secs(8);
                loop {
                    if Instant::now() > retry_deadline {
                        panic!("client {client_idx} timed out retrying batch {local_seq}");
                    }
                    if let Some(leader) = cluster_c.current_leader() {
                        match leader.append_creates(now_ms, reqs.clone()) {
                            Ok(outcome) => {
                                if outcome.leader_term > initial_term {
                                    post_c.fetch_add(1, Ordering::Relaxed);
                                }
                                assert_eq!(outcome.error_count, 0);
                                let mut map = acked_c.lock().unwrap();
                                let mut samples = samples_c.lock().unwrap();
                                for (req, item) in reqs.iter().zip(outcome.items.iter()) {
                                    let job_id = match *item {
                                        CreateBatchItem::Created(id)
                                        | CreateBatchItem::Deduplicated(id) => id,
                                        CreateBatchItem::Error(ref e) => {
                                            panic!("unexpected create error: {e}")
                                        }
                                    };
                                    if let Some(prev) = map.insert(req.request_id, job_id) {
                                        if prev != job_id {
                                            dup_c.fetch_add(1, Ordering::Relaxed);
                                        }
                                    } else if samples.len() < 32 {
                                        samples.push((*req, job_id));
                                    }
                                }
                                break;
                            }
                            Err(RaftError::NotLeader { .. })
                            | Err(RaftError::OutcomeUnknown { .. })
                            | Err(RaftError::NodeStopped)
                            | Err(RaftError::Timeout) => {
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(other) => panic!("unexpected raft error: {other}"),
                        }
                    } else {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }));
    }

    // Warm steady commits before killing leader.
    thread::sleep(Duration::from_millis(250));
    initial_leader.kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(initial_leader_id))
        .expect("new leader elected after kill");
    assert!(
        new_leader.leader_term() > initial_term,
        "new leader term {} must strictly exceed old term {}",
        new_leader.leader_term().0,
        initial_term.0
    );

    // Wait for sustained post-failover commits.
    let wait_post = Instant::now() + Duration::from_secs(5);
    while post_failover_commits.load(Ordering::Relaxed) < 8 && Instant::now() < wait_post {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        post_failover_commits.load(Ordering::Relaxed) >= 8,
        "expected post-failover commits on new leader"
    );

    stop.store(true, Ordering::Release);
    for h in clients {
        h.join().expect("client thread clean");
    }

    // Explicitly retry 32 already-acked requests against the new leader -> 100% deduplicated!
    let acked_map = acked.lock().unwrap().clone();
    assert!(acked_map.len() >= 256);
    let samples = retry_samples.lock().unwrap().clone();
    assert_eq!(samples.len(), 32);
    let retry_reqs: Vec<JobCreateRequest> = samples.iter().map(|(r, _)| *r).collect();
    let retry_out = new_leader
        .append_creates(now_unix_ms(), retry_reqs)
        .expect("retry 32 already-acked creates against new leader");
    assert_eq!(
        retry_out.created_count, 0,
        "retries must not create new jobs"
    );
    assert_eq!(
        retry_out.deduplicated_count, 32,
        "all 32 retries must deduplicate"
    );
    assert_eq!(retry_out.error_count, 0);
    for ((_, expected_job_id), item) in samples.iter().zip(retry_out.items.iter()) {
        assert_eq!(
            *item,
            CreateBatchItem::Deduplicated(*expected_job_id),
            "deduplicated retry must return exact original JobId"
        );
    }

    let survivors: Vec<NodeId> = [1u64, 2, 3]
        .into_iter()
        .filter(|&id| id != initial_leader_id)
        .collect();
    let target_idx = new_leader.commit_index();
    cluster.wait_all_applied(&survivors, target_idx, Duration::from_secs(5));

    let leader_sm = new_leader.snapshot_state().expect("leader snapshot");
    let mut losses = 0usize;
    let mut dup_count = duplicates.load(Ordering::Relaxed) as usize;
    let mut seen_jobs: HashMap<JobId, RequestId> = HashMap::new();

    for (&req_id, &job_id) in &acked_map {
        match leader_sm.lookup_request(&req_id) {
            Some(entry) if entry.job_id == job_id => {}
            _ => losses += 1,
        }
        if let Some(prev_req) = seen_jobs.insert(job_id, req_id)
            && prev_req != req_id
        {
            dup_count += 1;
        }
    }

    assert_eq!(dup_count, 0, "must have zero duplicate JobIds");
    assert_eq!(losses, 0, "must have zero lost acked creates");

    // Verify surviving follower matches new leader's ShardLog identically.
    for &sid in &survivors {
        if sid == new_leader.node_id() {
            continue;
        }
        let follower_sm = cluster.nodes[&sid]
            .snapshot_state()
            .expect("follower snapshot");
        assert_eq!(follower_sm.next_sequence(), leader_sm.next_sequence());
        assert_eq!(follower_sm.job_count(), leader_sm.job_count());
        assert_eq!(follower_sm.dedup_len(), leader_sm.dedup_len());
        assert_eq!(
            follower_sm.live_placement_count(),
            leader_sm.live_placement_count()
        );
    }
}

// --- Test 2: Dynamic membership (AddLearner -> PromoteLearner -> RemoveVoter + leader self-remove) ---

#[test]
fn cluster_dynamic_membership_add_promote_remove_and_converge() {
    let mut cluster = ShardCluster::start_3node("membership", 2, WalDurability::Fdatasync);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let now_ms = now_unix_ms();
    let deadline = now_ms + 120_000;

    // Commit creates, placement, two-phase move (commit + abort), and exit before reconfig.
    let batch1: Vec<JobCreateRequest> = (1..=32)
        .map(|i| make_request(2, i, deadline, 0xAB))
        .collect();
    let res1 = leader.append_creates(now_ms, batch1).expect("batch1");
    assert_eq!(res1.created_count, 32);

    let job1 = JobId::new(2, 1);
    let job2 = JobId::new(2, 2);
    leader
        .append_placement(PlacementRecord::assigned(
            job1,
            101,
            Attempt(1),
            PlacementEpoch(1),
            10,
            20,
            1_000,
        ))
        .expect("place job1");
    leader
        .append_placement(PlacementRecord::assigned(
            job2,
            101,
            Attempt(1),
            PlacementEpoch(1),
            10,
            21,
            1_000,
        ))
        .expect("place job2");

    // Two-phase live move commit on job1.
    leader
        .move_begin(job1, 101, 202, Attempt(2), PlacementEpoch(2))
        .expect("move_begin job1");
    leader
        .move_commit(job1, 202, Attempt(2), PlacementEpoch(2), 99, 8080)
        .expect("move_commit job1");

    // Two-phase live move abort on job2.
    leader
        .move_begin(job2, 101, 203, Attempt(2), PlacementEpoch(2))
        .expect("move_begin job2");
    leader
        .move_abort(job2, 203, Attempt(2), PlacementEpoch(2))
        .expect("move_abort job2");

    let target_idx = leader.commit_index();

    // Add node 4 as learner, wait catch-up, promote to voter, remove old non-leader voter.
    let addr4 = cluster.spawn_blank_learner(4);
    leader.add_learner(4, addr4).expect("add_learner(4)");
    leader
        .wait_learner_caught_up(4, target_idx, Duration::from_secs(5))
        .expect("learner 4 caught up");
    leader.promote_learner(4).expect("promote_learner(4)");

    let victim = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader.node_id())
        .unwrap();
    leader.remove_voter(victim).expect("remove_voter(victim)");
    cluster.nodes[&victim].kill();

    // Keep committing creates, placements, and exits on the new 3-node quorum!
    let batch2: Vec<JobCreateRequest> = (33..=64)
        .map(|i| make_request(2, i, deadline, 0xCD))
        .collect();
    let res2 = leader.append_creates(now_ms, batch2).expect("batch2");
    assert_eq!(res2.created_count, 32);

    let exit_out = leader
        .append_exit(ExitRecord {
            record_version: RECORD_VERSION,
            job_id: job2,
            reason: ExitReason::Exited,
            worker_id: 101,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: now_ms + 10,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        })
        .expect("exit job2");
    assert!(matches!(exit_out, ExitOutcome::Recorded { .. }));

    // Verify linearizable reads on leader.
    let p1 = leader
        .read_placement(job1)
        .expect("read_placement job1")
        .expect("job1 placed");
    assert_eq!(p1.worker_id, 202);
    assert_eq!(p1.egress_block, 99);
    assert!(
        leader
            .read_placement(job2)
            .expect("read_placement job2")
            .is_none()
    );
    let j2 = leader
        .read_job(job2)
        .expect("read_job job2")
        .expect("job2 exists");
    assert_eq!(j2.state, JobState::Exited);
    assert_eq!(leader.live_job_roots().expect("live_job_roots").len(), 63);

    // Wait for node 4 to apply and verify exact convergence!
    let final_idx = leader.commit_index();
    let active_nodes: Vec<NodeId> = [1u64, 2, 3, 4]
        .into_iter()
        .filter(|&id| id != victim)
        .collect();
    cluster.wait_all_applied(&active_nodes, final_idx, Duration::from_secs(5));

    let leader_sm = leader.snapshot_state().expect("leader sm");
    let node4_sm = cluster.nodes[&4].snapshot_state().expect("node4 sm");
    assert_eq!(node4_sm.next_sequence(), leader_sm.next_sequence());
    assert_eq!(node4_sm.job_count(), 64);
    assert_eq!(node4_sm.dedup_len(), leader_sm.dedup_len());
    assert_eq!(node4_sm.placement(job1), leader_sm.placement(job1));
    assert_eq!(node4_sm.placement(job2), None);
    assert_eq!(node4_sm.live_job_roots().len(), 63);

    // Also verify graceful leader self-removal: leader removes itself and remaining 2 voters elect a new leader!
    let old_leader_id = leader.node_id();
    leader
        .remove_voter(old_leader_id)
        .expect("leader removes itself cleanly");
    let wait_stepdown = Instant::now() + Duration::from_secs(3);
    while leader.is_leader() && Instant::now() < wait_stepdown {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !leader.is_leader(),
        "leader must step down gracefully after removing itself"
    );
    let next_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(old_leader_id))
        .expect("surviving 2 voters elect a new leader");
    assert_ne!(next_leader.node_id(), old_leader_id);
    let post_self_remove = next_leader
        .append_creates(now_ms, vec![make_request(2, 65, deadline, 0)])
        .expect("post self-remove commit succeeds");
    assert_eq!(post_self_remove.created_count, 1);
}

// --- Test 3: Compaction + InstallSnapshot to a brand-new learner after 2,500+ creates ---

#[test]
fn cluster_compaction_and_install_snapshot_to_new_learner() {
    let mut cluster = ShardCluster::start_3node("snapshot", 3, WalDurability::WriteOnly);

    let base_ms = 1_000_000u64;
    let short_deadline = base_ms + 1_000;
    let long_deadline = base_ms + 600_000;

    // 40 batches x 64 creates = 2,560 creates (first 2 batches expire before compaction, rest stay unexpired).
    let mut sample_unexpired_reqs: Vec<(JobCreateRequest, JobId)> = Vec::new();
    for b in 0..40u64 {
        let dl = if b < 2 { short_deadline } else { long_deadline };
        let reqs: Vec<JobCreateRequest> = (0..64u64)
            .map(|i| make_request(3, b * 64 + i + 1, dl, 0))
            .collect();
        let out = cluster.with_leader(|l| l.append_creates(base_ms, reqs.clone()));
        assert_eq!(out.created_count + out.deduplicated_count, 64);
        if b == 10 || b == 39 {
            for (r, item) in reqs.iter().take(4).zip(out.items.iter()) {
                match item {
                    CreateBatchItem::Created(id) | CreateBatchItem::Deduplicated(id) => {
                        sample_unexpired_reqs.push((*r, *id));
                    }
                    other => panic!("unexpected create item: {other:?}"),
                }
            }
        }
    }

    // Place 5 jobs and run a full MoveBegin + MoveCommit on job 1 so both active
    // placements AND `control_ports` are verified across compaction + InstallSnapshot.
    for seq in 1..=5u64 {
        let jid = JobId::new(3, seq);
        cluster.with_leader(|l| {
            l.append_placement(PlacementRecord::assigned(
                jid,
                500 + seq,
                Attempt(1),
                PlacementEpoch(1),
                42,
                1000 + seq,
                1_000,
            ))
        });
    }
    let moved_job = JobId::new(3, 1);
    cluster.with_leader(|l| l.move_begin(moved_job, 501, 601, Attempt(2), PlacementEpoch(2)));
    cluster
        .with_leader(|l| l.move_commit(moved_job, 601, Attempt(2), PlacementEpoch(2), 2001, 9191));
    assert_eq!(
        cluster.with_leader(|l| l.read_control_port(moved_job)),
        Some(9191)
    );

    // Compact at `base_ms + 5_000`: prunes the 128 short-deadline entries, retains 2,432 unexpired entries!
    let compact_ts = base_ms + 5_000;
    let (stats, compact_idx) = cluster.with_leader(|l| {
        let stats = l.compact(compact_ts)?;
        Ok((stats, l.commit_index()))
    });
    assert_eq!(stats.pruned_dedup_entries, 128);
    assert_eq!(stats.retained_dedup_entries, 2_560 - 128);
    assert_eq!(stats.job_count, 2_560);

    // Compact local Raft snapshots on ALL 3 voters so every potential leader has
    // truncated log entries `<= compact_idx` — guaranteeing blank learner 4 MUST
    // catch up via `InstallSnapshot` even if leadership changes on a busy CI runner.
    cluster.wait_all_applied(&[1, 2, 3], compact_idx, Duration::from_secs(5));
    for &id in &[1, 2, 3] {
        cluster.nodes[&id]
            .node()
            .compact_up_to(compact_idx)
            .expect("voter local compact_up_to");
        assert!(
            cluster.nodes[&id].snapshot_index() >= compact_idx,
            "voter {id} snapshot_index must advance to >= {compact_idx}"
        );
    }

    // Commit one more batch AFTER compaction (to test snapshot + suffix together).
    let post_reqs: Vec<JobCreateRequest> = (2_561..=2_576u64)
        .map(|i| make_request(3, i, long_deadline, 0))
        .collect();
    let (post_out, target_idx) = cluster.with_leader(|l| {
        let out = l.append_creates(compact_ts, post_reqs.clone())?;
        Ok((out, l.commit_index()))
    });
    assert_eq!(post_out.created_count + post_out.deduplicated_count, 16);

    // Add brand-new blank node 4 as a learner -> MUST catch up via InstallSnapshot + suffix!
    let addr4 = cluster.spawn_blank_learner(4);
    cluster.with_leader(|l| match l.add_learner(4, addr4) {
        Ok(_) | Err(RaftError::InvalidConfig(_)) => Ok(()),
        Err(e) => Err(e),
    });
    cluster.with_leader(|l| l.wait_learner_caught_up(4, target_idx, Duration::from_secs(5)));
    cluster.wait_all_applied(&[4], target_idx, Duration::from_secs(5));

    let node4 = &cluster.nodes[&4];
    assert!(
        node4.snapshot_index() > 0,
        "brand-new learner must receive InstallSnapshot (snapshot_index={})",
        node4.snapshot_index()
    );

    let snap4 = node4.snapshot_state().expect("node4 state");
    assert_eq!(snap4.job_count(), 2_576);
    assert_eq!(snap4.dedup_len(), 2_576 - 128);
    let p1 = snap4.placement(moved_job).expect("moved job 1 placement");
    assert_eq!(p1.worker_id, 601);
    assert_eq!(p1.egress_block, 2001);
    assert_eq!(
        node4.control_port(moved_job).expect("node4 control port"),
        Some(9191),
        "control_ports must survive compaction and InstallSnapshot"
    );
    for seq in 2..=5u64 {
        let jid = JobId::new(3, seq);
        let p = snap4.placement(jid).expect("active placement preserved");
        assert_eq!(p.worker_id, 500 + seq);
        assert_eq!(p.egress_block, 1000 + seq);
    }

    // Verify unexpired pre-compaction RequestIds deduplicate with ZERO duplicates!
    let retry_reqs: Vec<JobCreateRequest> = sample_unexpired_reqs.iter().map(|(r, _)| *r).collect();
    let (retry_out, after_idx) = cluster.with_leader(|l| {
        let out = l.append_creates(compact_ts + 100, retry_reqs.clone())?;
        Ok((out, l.commit_index()))
    });
    assert_eq!(retry_out.created_count, 0);
    assert_eq!(
        retry_out.deduplicated_count as usize,
        sample_unexpired_reqs.len()
    );
    for ((_, expected_id), item) in sample_unexpired_reqs.iter().zip(retry_out.items.iter()) {
        assert_eq!(*item, CreateBatchItem::Deduplicated(*expected_id));
    }

    // Also confirm node 4 sees exact same dedup & job count after retry!
    cluster.wait_all_applied(&[4], after_idx, Duration::from_secs(5));
    assert_eq!(node4.snapshot_state().unwrap().job_count(), 2_576);
}

// --- Test 4: Linearizable ReadIndex + replay_from (ReplicatedLog trait) + partitioned old leader rejection ---

#[test]
fn cluster_linearizable_read_index_replay_from_and_partitioned_leader_rejection() {
    let dir = TempDirGuard::new("replicated-log");
    let ids: [NodeId; 3] = [1, 2, 3];
    let mut bounds: Vec<BoundRaftNode<NoopStateMachine>> = Vec::with_capacity(3);
    let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
    for &id in &ids {
        let b = BoundRaftNode::bind_ephemeral().expect("bind");
        addrs.push((id, b.addr));
        bounds.push(b);
    }
    let cfg = ClusterConfig::voters_only(addrs);

    let mut nodes: HashMap<NodeId, Arc<RaftNode<NoopStateMachine>>> = HashMap::new();
    for (id, b) in ids.into_iter().zip(bounds) {
        let mut rcfg = RaftConfig::new(
            id,
            cfg.clone(),
            WalDurability::WriteOnly,
            Some(dir.path().join(format!("node-{id}"))),
        );
        // Tight CheckQuorum timeout so a partitioned old leader steps down promptly.
        rcfg.check_quorum = true;
        rcfg.check_quorum_timeout_ms = 240;
        let node = RaftNode::spawn(rcfg, NoopStateMachine, Some(b)).expect("spawn");
        nodes.insert(id, Arc::new(node));
    }

    // Wait for leader.
    let wait_leader = |exclude: Option<NodeId>| -> Arc<RaftNode<NoopStateMachine>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(l) = nodes
                .iter()
                .filter(|&(&id, n)| Some(id) != exclude && n.is_leader())
                .map(|(_, n)| n)
                .max_by_key(|n| n.leader_term())
                .cloned()
            {
                return l;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for leader");
    };

    let old_leader = wait_leader(None);
    let old_leader_id = old_leader.node_id();
    let old_term = old_leader.leader_term();

    // Exercise the generic `ReplicatedLog` trait (C0 membership / M9 VolumeLog surface).
    let log_trait: &dyn ReplicatedLog = old_leader.as_ref();
    let r1 = log_trait.propose(b"vol-op-1".to_vec()).expect("propose 1");
    let batch = log_trait
        .propose_batch(vec![
            b"vol-op-2".to_vec(),
            b"vol-op-3".to_vec(),
            b"vol-op-4".to_vec(),
        ])
        .expect("propose_batch");
    assert_eq!(batch.len(), 3);
    assert_eq!(log_trait.last_index(), batch[2].index);
    assert_eq!(log_trait.leader_term(), old_term);

    // Verify `replay_from` returns exact committed entries in ascending order.
    let replayed = log_trait.replay_from(r1.index).expect("replay_from");
    assert_eq!(replayed.len(), 4);
    assert_eq!(replayed[0].payload, b"vol-op-1");
    assert_eq!(replayed[3].payload, b"vol-op-4");

    // Verify linearizable `read_index` returns >= last_index.
    let read_idx = log_trait.read_index().expect("linearizable read_index");
    assert!(read_idx >= batch[2].index);

    // Compact prefix up to `batch[0].index` and verify `replay_from` retains exact suffix.
    log_trait
        .compact_up_to(batch[0].index)
        .expect("compact_up_to");
    let suffix = log_trait.replay_from(1).expect("replay_from after compact");
    assert_eq!(suffix.len(), 2);
    assert_eq!(suffix[0].index, batch[1].index);
    assert_eq!(suffix[0].payload, b"vol-op-3");
    assert_eq!(suffix[1].index, batch[2].index);
    assert_eq!(suffix[1].payload, b"vol-op-4");

    // Partition old leader WITHOUT killing it!
    old_leader.set_partitioned(true);

    // Remaining 2 voters must elect a new leader and commit a new write.
    let new_leader = wait_leader(Some(old_leader_id));
    assert!(new_leader.leader_term() > old_term);
    let r5 = new_leader
        .propose(b"vol-op-5-post-partition".to_vec())
        .expect("new leader commits");
    assert!(r5.index > batch[2].index);
    let new_read_idx = new_leader.read_index().expect("new leader read_index");
    assert!(new_read_idx >= r5.index);

    // Partitioned old leader MUST reject ReadIndex (never serve a stale read!).
    let stale_res = old_leader.read_index_with_timeout(Duration::from_millis(800));
    assert!(
        matches!(
            stale_res,
            Err(RaftError::NotLeader { .. }) | Err(RaftError::Timeout)
        ),
        "partitioned old leader must reject ReadIndex, got: {stale_res:?}"
    );

    // Heal partition -> old leader rejoins and catches up to r5!
    old_leader.set_partitioned(false);
    let heal_deadline = Instant::now() + Duration::from_secs(5);
    while old_leader.commit_index() < r5.index && Instant::now() < heal_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(old_leader.commit_index() >= r5.index);
    assert_eq!(old_leader.leader_term(), new_leader.leader_term());

    for node in nodes.values() {
        node.shutdown();
    }
}

// --- Test 5: Real WAL crash-restart recovery + torn-tail truncation ---

#[test]
fn cluster_wal_crash_restart_recovery_and_torn_tail_truncation() {
    let mut cluster = ShardCluster::start_3node("wal-restart", 5, WalDurability::Fdatasync);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let now_ms = now_unix_ms();
    let deadline = now_ms + 120_000;

    // Commit 100 creates + 1 placement while all 3 nodes are alive.
    let reqs1: Vec<JobCreateRequest> = (1..=100).map(|i| make_request(5, i, deadline, 0)).collect();
    let out1 = leader.append_creates(now_ms, reqs1).expect("reqs1");
    assert_eq!(out1.created_count, 100);
    leader
        .append_placement(PlacementRecord::assigned(
            JobId::new(5, 1),
            42,
            Attempt(1),
            PlacementEpoch(1),
            7,
            88,
            1_000,
        ))
        .expect("place job 1");

    let pre_crash_idx = leader.commit_index();
    cluster.wait_all_applied(&[1, 2, 3], pre_crash_idx, Duration::from_secs(5));

    // Pick a follower to crash, compact it first so both `raft.snap` and `raft.wal` exist,
    // commit one more entry after its snapshot, then hard-kill it!
    let victim_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader.node_id())
        .unwrap();
    let victim_addr = cluster.nodes[&victim_id].local_addr();
    cluster.nodes[&victim_id]
        .node()
        .compact_up_to(pre_crash_idx)
        .expect("compact victim");

    let reqs2: Vec<JobCreateRequest> = (101..=120)
        .map(|i| make_request(5, i, deadline, 0))
        .collect();
    leader.append_creates(now_ms, reqs2).expect("reqs2");
    let before_kill_idx = leader.commit_index();
    cluster.wait_all_applied(&[victim_id], before_kill_idx, Duration::from_secs(5));

    // Hard-kill victim and drop its Arc so its socket is completely released.
    let victim_node = cluster.nodes.remove(&victim_id).unwrap();
    victim_node.kill();
    drop(victim_node);

    // Leave a group commit in victim's `raft.wal` as a crash mid-write does: its first sector
    // on disk, the rest of the record still zero.
    let victim_dir = cluster.temp_dir.path().join(format!("node-{victim_id}"));
    let wal_path = victim_dir.join("raft.wal");
    {
        let raw = fs::read(&wal_path).expect("read victim raft.wal");
        let mut end = 32;
        while raw.get(end..end + 4) == Some(&b"RREC"[..]) {
            end += 24 + u32::from_le_bytes(raw[end + 4..end + 8].try_into().unwrap()) as usize;
        }
        assert!(end > 32 && raw[end..].iter().all(|&b| b == 0));
        let mut torn = Vec::new();
        torn.extend_from_slice(b"RREC");
        torn.extend_from_slice(&2048u32.to_le_bytes());
        torn.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        torn.extend_from_slice(&(end as u64).to_le_bytes());
        torn.resize((end / 512 + 1) * 512 - end, 0xAA);
        let mut f = OpenOptions::new()
            .write(true)
            .open(&wal_path)
            .expect("open victim raft.wal");
        f.seek(SeekFrom::Start(end as u64)).unwrap();
        f.write_all(&torn).unwrap();
        f.sync_all().unwrap();
    }

    // Commit 50 more creates while victim is offline!
    let reqs3: Vec<JobCreateRequest> = (121..=170)
        .map(|i| make_request(5, i, deadline, 0))
        .collect();
    leader
        .append_creates(now_ms, reqs3)
        .expect("reqs3 while victim offline");
    let final_idx = leader.commit_index();

    // Restart victim from the exact same `state_dir` and TCP address!
    let addrs: Vec<(NodeId, SocketAddr)> = [1u64, 2, 3]
        .into_iter()
        .map(|id| {
            if id == victim_id {
                (id, victim_addr)
            } else {
                (id, cluster.nodes[&id].local_addr())
            }
        })
        .collect();
    let cfg = ClusterConfig::voters_only(addrs);
    let bound = BoundRaftNode::bind(victim_addr).expect("rebind victim addr");
    let raft_cfg = RaftConfig::new(victim_id, cfg, WalDurability::Fdatasync, Some(victim_dir));
    let restarted = ReplicatedShardLog::spawn(5, raft_cfg, Some(bound))
        .expect("restart victim with WAL+snapshot recovery and torn-tail truncation");
    cluster.nodes.insert(victim_id, Arc::new(restarted));

    // Verify restarted victim catches up to `final_idx` and converges identically with leader!
    cluster.wait_all_applied(&[victim_id], final_idx, Duration::from_secs(5));

    let leader_sm = leader.snapshot_state().expect("leader sm");
    let victim_sm = cluster.nodes[&victim_id]
        .snapshot_state()
        .expect("restarted victim sm");
    assert_eq!(victim_sm.job_count(), 170);
    assert_eq!(victim_sm.next_sequence(), leader_sm.next_sequence());
    assert_eq!(victim_sm.dedup_len(), leader_sm.dedup_len());
    assert_eq!(
        victim_sm.placement(JobId::new(5, 1)),
        leader_sm.placement(JobId::new(5, 1))
    );
}

// --- Test 6: Critic safety regressions (WAL error halt, bad snapshot never ACKs, oversized reject, noop intent abort) ---

#[test]
fn cluster_safety_wal_error_halts_node_and_bad_snapshot_never_acks() {
    // 1. Blocker #3 + Major #2: WAL persistence error halts node cleanly & fails pending waiters;
    //    oversized proposals (> MAX_PROPOSAL_BYTES) are rejected cleanly without breaking the node.
    {
        let dir = TempDirGuard::new("wal-halt");
        let state_dir = dir.path().join("node-1");
        let bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().expect("bind");
        let cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
        let mut rcfg = RaftConfig::new(1, cfg, WalDurability::Fdatasync, Some(state_dir.clone()));
        rcfg.election_timeout_min_ms = 40;
        rcfg.election_timeout_max_ms = 80;
        let node = RaftNode::spawn(rcfg, NoopStateMachine, Some(bound)).expect("spawn");

        let deadline = Instant::now() + Duration::from_secs(3);
        while !node.is_leader() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(node.is_leader(), "single-node cluster elects leader");

        // Major #2: Oversized proposal must be rejected cleanly, leaving node healthy!
        let oversized = vec![0u8; MAX_PROPOSAL_BYTES + 1];
        let err = node
            .propose(oversized)
            .expect_err("must reject oversized proposal");
        assert!(matches!(err, RaftError::Wire(_)), "got: {err:?}");

        let ok = node.propose(b"valid-entry".to_vec()).expect("valid entry");
        assert!(ok.index >= 1);

        // Blocker #3: Placing a directory at `raft.snap.tmp` forces a guaranteed EISDIR I/O
        // error in `WalWriter::apply_persist_group` (even under root!).
        fs::create_dir(state_dir.join("raft.snap.tmp")).expect("create blocking dir");
        let compact_err = node
            .compact_up_to(ok.index)
            .expect_err("compact must fail with WAL I/O error");
        assert!(
            matches!(compact_err, RaftError::Io(_)),
            "expected RaftError::Io, got {compact_err:?}"
        );

        let halt_deadline = Instant::now() + Duration::from_secs(2);
        while !node.is_stopped() && Instant::now() < halt_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(node.is_stopped(), "node MUST halt cleanly after WAL error");
        assert!(!node.is_leader(), "halted node must not report is_leader()");
        assert!(matches!(
            node.propose(b"after-halt".to_vec()),
            Err(RaftError::NodeStopped)
        ));
    }

    // 2. Blocker #5: Wrong-shard `InstallSnapshot` fails restore, halts node cleanly,
    //    never writes `raft.snap`, and NEVER sends `InstallSnapshotResp { success: true }`.
    {
        let dir = TempDirGuard::new("bad-snap");
        let state_dir = dir.path().join("node-2");

        // Mock peer 1 listener to capture any RPC replies sent by node 2.
        let mock_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock peer 1");
        let mock_addr = mock_listener.local_addr().expect("mock addr");
        mock_listener.set_nonblocking(true).unwrap();

        let bound2 = BoundRaftNode::<ShardStateMachine>::bind_ephemeral().expect("bind node 2");
        let addr2 = bound2.addr;
        let cfg = ClusterConfig::voters_only(vec![(1, mock_addr), (2, addr2)]);
        let mut rcfg = RaftConfig::new(
            2,
            cfg.clone(),
            WalDurability::Fdatasync,
            Some(state_dir.clone()),
        );
        rcfg.election_timeout_min_ms = 5_000;
        rcfg.election_timeout_max_ms = 6_000;
        let node2 = RaftNode::spawn(rcfg, ShardStateMachine::new(1), Some(bound2)).expect("spawn");

        // Build a valid snapshot encoded from a DIFFERENT shard (shard_id = 99).
        let wrong_shard_snap = ShardStateMachine::new(99)
            .encode_snapshot()
            .expect("encode shard 99 snapshot");

        let rpc = RaftRpc::InstallSnapshot {
            term: LeaderTerm(5),
            leader_id: 1,
            last_included_index: 10,
            last_included_term: LeaderTerm(5),
            config: cfg,
            offset: 0,
            done: true,
            data: wrong_shard_snap,
        };
        let mut stream = TcpStream::connect(addr2).expect("connect to node 2");
        write_raft_frame(&mut stream, &rpc).expect("send bad InstallSnapshot");
        drop(stream);

        // Node 2 MUST observe restore_snapshot error and halt cleanly!
        let halt_deadline = Instant::now() + Duration::from_secs(3);
        while !node2.is_stopped() && Instant::now() < halt_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            node2.is_stopped(),
            "node 2 MUST halt cleanly when InstallSnapshot restore_snapshot fails"
        );
        assert!(
            !state_dir.join("raft.snap").exists(),
            "failed InstallSnapshot MUST NOT persist raft.snap"
        );

        // Drain any inbound connection on mock peer 1 and assert ZERO `InstallSnapshotResp { success: true }`.
        let check_until = Instant::now() + Duration::from_millis(100);
        while Instant::now() < check_until {
            if let Ok((mut conn, _)) = mock_listener.accept() {
                conn.set_read_timeout(Some(Duration::from_millis(50))).ok();
                while let Ok(msg) = read_raft_frame(&mut conn) {
                    assert!(
                        !matches!(msg, RaftRpc::InstallSnapshotResp { success: true, .. }),
                        "node MUST NEVER ACK a failed InstallSnapshot with success=true: {msg:?}"
                    );
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    // 3. Minor #2 + Major #4: Leader takeover `Noop` commits and immediately aborts open
    //    `MoveIntent`s BEFORE any new client command arrives; subsequent `move_commit` fails!
    {
        let cluster = ShardCluster::start_3node("noop-abort", 6, WalDurability::WriteOnly);
        let old_leader = cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .expect("leader");
        let old_leader_id = old_leader.node_id();
        let old_term = old_leader.leader_term();

        let now_ms = now_unix_ms();
        old_leader
            .append_creates(now_ms, vec![make_request(6, 1, now_ms + 60_000, 0)])
            .expect("create job 1");
        let job1 = JobId::new(6, 1);
        old_leader
            .append_placement(PlacementRecord::assigned(
                job1,
                100,
                Attempt(1),
                PlacementEpoch(1),
                10,
                20,
                1_000,
            ))
            .expect("place job 1");
        old_leader
            .move_begin(job1, 100, 200, Attempt(2), PlacementEpoch(2))
            .expect("open move_intent");
        let intent_idx = old_leader.commit_index();
        cluster.wait_all_applied(&[1, 2, 3], intent_idx, Duration::from_secs(5));

        // Hard-kill old leader and wait for a new leader in a strictly higher term.
        old_leader.kill();
        let new_leader = cluster
            .wait_for_leader(Duration::from_secs(5), Some(old_leader_id))
            .expect("new leader elected");
        assert!(new_leader.leader_term() > old_term);

        // Wait for the new leader's election Noop to apply (WITHOUT proposing any client command!).
        let wait_noop = Instant::now() + Duration::from_secs(3);
        while new_leader.applied_index() <= intent_idx && Instant::now() < wait_noop {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(new_leader.applied_index() > intent_idx);

        // Open MoveIntent from the old term MUST already be aborted by the Noop commit!
        let snap = new_leader.snapshot_state().expect("new leader snapshot");
        assert!(
            snap.open_move_intent(job1).is_none(),
            "leader takeover Noop must abort stale open MoveIntent immediately"
        );
        assert_eq!(snap.leader_term(), new_leader.leader_term());

        // Attempting `move_commit` without an open MoveIntent MUST fail!
        let err = new_leader
            .move_commit(job1, 200, Attempt(2), PlacementEpoch(2), 30, 8080)
            .expect_err("move_commit after aborted intent must fail");
        assert!(
            matches!(err, RaftError::StateMachine(_)),
            "expected StateMachine error, got {err:?}"
        );
    }
}

fn spawn_noop_cluster(
    tweak: impl Fn(&mut RaftConfig),
) -> HashMap<NodeId, Arc<RaftNode<NoopStateMachine>>> {
    let bounds: Vec<BoundRaftNode<NoopStateMachine>> = (0..3)
        .map(|_| BoundRaftNode::bind_ephemeral().expect("bind"))
        .collect();
    let cfg = ClusterConfig::voters_only((1..=3u64).zip(bounds.iter().map(|b| b.addr)).collect());
    (1..=3u64)
        .zip(bounds)
        .map(|(id, b)| {
            let mut rcfg = RaftConfig::new(id, cfg.clone(), WalDurability::InMemory, None);
            tweak(&mut rcfg);
            let node = RaftNode::spawn(rcfg, NoopStateMachine, Some(b)).expect("spawn");
            (id, Arc::new(node))
        })
        .collect()
}

fn wait_noop_leader(
    nodes: &HashMap<NodeId, Arc<RaftNode<NoopStateMachine>>>,
    exclude: Option<NodeId>,
) -> Arc<RaftNode<NoopStateMachine>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(l) = nodes
            .iter()
            .filter(|&(&id, n)| Some(id) != exclude && n.is_leader())
            .map(|(_, n)| n)
            .max_by_key(|n| n.leader_term())
        {
            return Arc::clone(l);
        }
        thread::sleep(Duration::from_millis(2));
    }
    panic!("timed out waiting for leader");
}

/// A proposal the leader appended and then could not commit before it was deposed must come
/// back as `OutcomeUnknown`, never as the clean `NotLeader` a client is free to resend on.
#[test]
fn cluster_appended_proposal_on_deposed_leader_reports_outcome_unknown() {
    let nodes = spawn_noop_cluster(|c| c.check_quorum_timeout_ms = 240);
    let old_leader = wait_noop_leader(&nodes, None);
    old_leader.propose(b"committed".to_vec()).expect("commit");

    old_leader.set_partitioned(true);
    let appended =
        old_leader.propose_with_timeout(b"in-doubt".to_vec(), None, Duration::from_secs(10));
    assert!(
        matches!(appended, Err(RaftError::OutcomeUnknown { .. })),
        "appended proposal on a deposed leader must be OutcomeUnknown, got {appended:?}"
    );

    let rejected = old_leader.propose(b"rejected".to_vec());
    assert!(
        matches!(rejected, Err(RaftError::NotLeader { .. })),
        "a proposal a follower never appended must be NotLeader, got {rejected:?}"
    );

    let new_leader = wait_noop_leader(&nodes, Some(old_leader.node_id()));
    new_leader.propose(b"after".to_vec()).expect("new leader");
}

/// Leader lease on real nodes: only the leader holds it, and a leader cut off from its
/// followers stops holding it before the new leader's first write commits.
#[test]
fn cluster_partitioned_leader_drops_lease_before_new_leader_commits() {
    let nodes = spawn_noop_cluster(|c| c.lease_reads = true);
    let old = wait_noop_leader(&nodes, None);
    old.propose(b"before".to_vec()).expect("commit");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !old.has_lease() {
        assert!(Instant::now() < deadline, "leader never got a lease");
        thread::sleep(Duration::from_millis(1));
    }
    for n in nodes.values().filter(|n| n.node_id() != old.node_id()) {
        assert!(!n.has_lease(), "a follower must not hold a lease");
    }

    old.set_partitioned(true);
    let watcher = {
        let old = Arc::clone(&old);
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while old.has_lease() {
                assert!(Instant::now() < deadline, "lease never ended");
                std::hint::spin_loop();
            }
            Instant::now()
        })
    };
    let new = wait_noop_leader(&nodes, Some(old.node_id()));
    new.propose(b"after".to_vec()).expect("new leader commits");
    let committed = Instant::now();
    let lease_end = watcher.join().expect("watcher");
    assert!(
        lease_end < committed,
        "old leader held its lease until after the new leader committed"
    );
}

/// Lease reads are opt-in, and a lease margin below the rounding the lease needs is refused.
#[test]
fn cluster_lease_reads_are_off_by_default_and_margin_is_checked() {
    let nodes = spawn_noop_cluster(|_| {});
    let leader = wait_noop_leader(&nodes, None);
    leader.propose(b"x".to_vec()).expect("commit");
    thread::sleep(Duration::from_millis(100));
    assert!(!leader.has_lease(), "no lease unless lease_reads is on");

    let bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().expect("bind");
    let cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let mut rcfg = RaftConfig::new(1, cfg, WalDurability::InMemory, None);
    rcfg.lease_reads = true;
    rcfg.lease_margin_ms = MIN_LEASE_MARGIN_MS - 1;
    assert!(matches!(
        RaftNode::spawn(rcfg, NoopStateMachine, Some(bound)),
        Err(RaftError::InvalidConfig(_))
    ));
}

/// Issue #426: planned leadership transfer completes well under an election timeout, drops the
/// old leader's lease, rejects non-leader/self calls, and resumes proposals after timeout.
#[test]
fn cluster_leadership_transfer_is_fast_and_resumes_after_timeout() {
    let nodes = spawn_noop_cluster(|c| {
        c.election_timeout_min_ms = 500;
        c.election_timeout_max_ms = 750;
        c.heartbeat_interval_ms = 25;
        c.lease_reads = true;
        c.lease_margin_ms = 30;
    });
    let old = wait_noop_leader(&nodes, None);
    let old_id = old.node_id();
    old.propose(b"before-transfer".to_vec()).expect("commit");

    // Wait for lease to establish on old leader.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !old.has_lease() {
        assert!(Instant::now() < deadline, "leader never got a lease");
        thread::sleep(Duration::from_millis(2));
    }

    let followers: Vec<NodeId> = nodes.keys().copied().filter(|&id| id != old_id).collect();
    let target = followers[0];
    let other = followers[1];

    // Follower and self transfers are refused immediately.
    assert!(matches!(
        nodes[&target].transfer_leadership(None, Duration::from_secs(1)),
        Err(RaftError::NotLeader { .. })
    ));
    assert!(matches!(
        old.transfer_leadership(Some(old_id), Duration::from_secs(1)),
        Err(RaftError::InvalidConfig(_))
    ));

    // Explicit target transfer completes well under the 500 ms minimum election timeout.
    let t0 = Instant::now();
    let elected = old
        .transfer_leadership(Some(target), Duration::from_secs(2))
        .expect("transfer to explicit target");
    let elapsed = t0.elapsed();
    assert_eq!(elected, target);
    assert!(
        elapsed < Duration::from_millis(450),
        "transfer took {elapsed:?}, expected well below 500 ms election timeout"
    );
    assert!(!old.has_lease(), "old leader must no longer hold a lease");

    // New leader commits immediately.
    let new_leader = &nodes[&target];
    new_leader
        .propose(b"after-explicit-transfer".to_vec())
        .expect("new leader commits");

    // Auto-select (`None`) transfer hands off cleanly to another caught-up voter.
    let elected2 = new_leader
        .transfer_leadership(None, Duration::from_secs(2))
        .expect("transfer with target=None");
    assert_ne!(elected2, target);
    let leader2 = &nodes[&elected2];
    leader2
        .propose(b"after-auto-transfer".to_vec())
        .expect("second leader commits");

    // Transfer to a partitioned target times out, and the leader resumes accepting proposals.
    let dead_target = if other != elected2 { other } else { old_id };
    nodes[&dead_target].set_partitioned(true);
    let res = leader2.transfer_leadership(Some(dead_target), Duration::from_millis(80));
    assert!(
        matches!(res, Err(RaftError::Timeout)),
        "transfer to partitioned target must time out, got {res:?}"
    );
    leader2
        .propose(b"after-timeout-abort".to_vec())
        .expect("leader resumes proposals after transfer timeout");
    nodes[&dead_target].set_partitioned(false);
}

/// Three current voters on fresh state directories, the leader, and the group's configuration.
fn fresh_voters(
    temp_dir: &TempDirGuard,
    shard_id: ShardId,
    learner: Option<(NodeId, SocketAddr)>,
) -> (
    HashMap<NodeId, Arc<ReplicatedShardLog>>,
    Arc<ReplicatedShardLog>,
    ClusterConfig,
) {
    let ids: [NodeId; 3] = [1, 2, 3];
    let mut bounds = Vec::with_capacity(3);
    let mut addrs = Vec::with_capacity(3);
    for &id in &ids {
        let b = ReplicatedShardLog::bind_ephemeral().expect("bind voter");
        addrs.push((id, b.addr));
        bounds.push(b);
    }
    let mut cluster_cfg = ClusterConfig::voters_only(addrs);
    if let Some((id, addr)) = learner {
        cluster_cfg.learners.push(id);
        cluster_cfg.addrs.push((id, addr));
    }
    let mut nodes: HashMap<NodeId, Arc<ReplicatedShardLog>> = HashMap::new();
    for (id, b) in ids.into_iter().zip(bounds) {
        let cfg = RaftConfig::new(
            id,
            cluster_cfg.clone(),
            WalDurability::Fdatasync,
            Some(temp_dir.path().join(format!("node-{id}"))),
        );
        nodes.insert(
            id,
            Arc::new(ReplicatedShardLog::spawn(shard_id, cfg, Some(b)).expect("spawn voter")),
        );
    }
    // A membership change needs the leader's own first entry committed.
    let deadline = Instant::now() + Duration::from_secs(10);
    let leader = loop {
        if let Some(l) = nodes
            .values()
            .filter(|n| n.is_leader() && n.commit_index() > 0)
            .max_by_key(|n| n.leader_term())
        {
            break Arc::clone(l);
        }
        assert!(Instant::now() < deadline, "timed out waiting for leader");
        thread::sleep(Duration::from_millis(10));
    };
    (nodes, leader, cluster_cfg)
}

/// The leader's capability probe has a short timeout, so on a busy host it may need another
/// try, and a leader refuses a membership change until its own first entry has committed.
fn add_learner_once_probed(leader: &ReplicatedShardLog, id: NodeId, addr: SocketAddr) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match leader.add_learner(id, addr) {
            Ok(index) => return index,
            Err(err) if may_pass_on_another_try(&err) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => panic!("a current learner must be admitted: {err:?}"),
        }
    }
}

fn may_pass_on_another_try(err: &RaftError) -> bool {
    is_unsupported_capability(err) || matches!(err, RaftError::ConfChangeInProgress)
}

fn is_unsupported_capability(err: &RaftError) -> bool {
    matches!(err, RaftError::StateMachine(m) if m.contains("shard capability unsupported"))
}

/// A group starts at its supported version, so from its first index it admits no replica
/// that supports less, or whose version it cannot learn.
#[test]
fn a_fresh_group_of_current_voters_refuses_a_learner_that_supports_less() {
    let temp_dir = TempDirGuard::new("learner-version");
    let shard_id: ShardId = 3;
    let (mut nodes, leader, cluster_cfg) = fresh_voters(&temp_dir, shard_id, None);

    let bound4_v1 = ReplicatedShardLog::bind_ephemeral().expect("bind v1 node 4");
    let addr4_v1 = bound4_v1.addr;
    let mut cfg4_v1 = cluster_cfg.clone();
    cfg4_v1.learners.push(4);
    cfg4_v1.addrs.push((4, addr4_v1));
    let node4_v1 = ReplicatedShardLog::spawn_with_version(
        shard_id,
        RaftConfig::new(
            4,
            cfg4_v1,
            WalDurability::Fdatasync,
            Some(temp_dir.path().join("node-4-v1")),
        ),
        Some(bound4_v1),
        SHARD_SM_VERSION_V1,
    )
    .expect("spawn v1 learner candidate 4");
    let err_v1 = leader
        .add_learner(4, addr4_v1)
        .expect_err("a replica that supports only version 1 is not admitted");
    assert!(is_unsupported_capability(&err_v1), "{err_v1:?}");
    node4_v1.shutdown();

    let silent = TcpListener::bind("127.0.0.1:0").expect("bind a listener that never answers");
    let err_unknown = leader
        .add_learner(5, silent.local_addr().unwrap())
        .expect_err("a replica that does not answer is not admitted");
    assert!(is_unsupported_capability(&err_unknown), "{err_unknown:?}");
    drop(silent);

    let bound4 = ReplicatedShardLog::bind_ephemeral().expect("bind v2 node 4");
    let addr4 = bound4.addr;
    let mut cfg4 = cluster_cfg;
    cfg4.learners.push(4);
    cfg4.addrs.push((4, addr4));
    let node4 = ReplicatedShardLog::spawn(
        shard_id,
        RaftConfig::new(
            4,
            cfg4,
            WalDurability::Fdatasync,
            Some(temp_dir.path().join("node-4-v2")),
        ),
        Some(bound4),
    )
    .expect("spawn current learner 4");
    nodes.insert(4, Arc::new(node4));
    let add_idx = add_learner_once_probed(&leader, 4, addr4);
    leader
        .wait_learner_caught_up(4, add_idx, Duration::from_secs(10))
        .expect("learner 4 caught up");
    leader
        .promote_learner(4)
        .expect("promote current learner 4");

    let created = leader
        .append_creates(1_000, vec![make_request(shard_id, 1, 60_000, 0)])
        .expect("create job");
    let job_id = match created.items[0] {
        CreateBatchItem::Created(id) => id,
        ref other => panic!("expected Created, got {other:?}"),
    };
    leader
        .record_manifest_owner(job_id, [0xCD; 32], 1)
        .expect("an owner record on the group of four");
    let target = leader.commit_index();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !nodes.values().all(|n| n.applied_index() >= target) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for index {target}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    for (&id, n) in &nodes {
        assert!(
            n.snapshot_state().unwrap().manifest_owned(77, &[0xCD; 32]),
            "node {id} missing the owner record"
        );
    }

    for (_, n) in nodes {
        n.shutdown();
    }
}

/// A group grown from one voter: each replica that joins starts with a different number of
/// voters in its configuration. All of them still run at one version and hold the same jobs.
#[test]
fn a_group_grown_from_one_voter_holds_the_same_jobs_on_every_voter() {
    let temp_dir = TempDirGuard::new("grown-group");
    let shard_id: ShardId = 15;
    let spawn = |id: NodeId, cfg: ClusterConfig, bound| {
        let raft_cfg = RaftConfig::new(
            id,
            cfg,
            WalDurability::Fdatasync,
            Some(temp_dir.path().join(format!("node-{id}"))),
        );
        Arc::new(ReplicatedShardLog::spawn(shard_id, raft_cfg, Some(bound)).expect("spawn"))
    };

    let bound1 = ReplicatedShardLog::bind_ephemeral().expect("bind voter 1");
    let mut cfg = ClusterConfig::voters_only(vec![(1, bound1.addr)]);
    let leader = spawn(1, cfg.clone(), bound1);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(leader.is_leader() && leader.commit_index() > 0) {
        assert!(Instant::now() < deadline, "timed out waiting for leader");
        thread::sleep(Duration::from_millis(10));
    }
    let mut nodes = HashMap::from([(1, Arc::clone(&leader))]);
    for id in [2, 3] {
        let bound = ReplicatedShardLog::bind_ephemeral().expect("bind joining replica");
        let addr = bound.addr;
        let mut joining = cfg.clone();
        joining.learners.push(id);
        joining.addrs.push((id, addr));
        nodes.insert(id, spawn(id, joining, bound));
        let add_idx = add_learner_once_probed(&leader, id, addr);
        leader
            .wait_learner_caught_up(id, add_idx, Duration::from_secs(10))
            .expect("learner caught up");
        leader.promote_learner(id).expect("promote");
        cfg.voters.push(id);
        cfg.addrs.push((id, addr));
        let membership = leader.node().membership().expect("membership");
        assert_eq!(membership.voters, cfg.voters, "voters after promoting {id}");
        assert!(
            membership.learners.is_empty(),
            "learners after promoting {id}"
        );
    }

    let created = leader
        .append_creates(1_000, vec![make_request(shard_id, 1, 60_000, 0)])
        .expect("create job");
    let job_id = match created.items[0] {
        CreateBatchItem::Created(id) => id,
        ref other => panic!("expected Created, got {other:?}"),
    };
    leader
        .append_placement(PlacementRecord::assigned(
            job_id,
            10,
            Attempt(1),
            PlacementEpoch(1),
            1,
            100,
            1_000,
        ))
        .expect("place job");
    leader
        .record_manifest_owner(job_id, [0xAB; 32], 1)
        .expect("owner record");
    let stop = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Moved,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        leader.append_exit(stop).expect("stop"),
        ExitOutcome::Recorded { .. }
    ));

    let target = leader.commit_index();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !nodes.values().all(|n| n.applied_index() >= target) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for index {target}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let encoded = |id: NodeId| {
        nodes[&id]
            .snapshot_state()
            .unwrap()
            .encode_snapshot()
            .unwrap()
    };
    for id in [1, 2, 3] {
        assert_eq!(
            nodes[&id].applied_state_machine_version().unwrap(),
            SHARD_SM_VERSION_V2,
            "node {id}"
        );
        let state = nodes[&id].snapshot_state().unwrap();
        let entry = state.job(job_id).expect("job replicated");
        assert_eq!(entry.state, JobState::Exited, "node {id} job not stopped");
        assert_eq!(entry.last_exit, Some(stop), "node {id}");
        assert!(state.manifest_owned(77, &[0xAB; 32]), "node {id} owner");
        assert_eq!(encoded(id), encoded(1), "node {id} and node 1 differ");
    }

    for (_, n) in nodes {
        n.shutdown();
    }
}

/// A learner that is in the group's first configuration never went through `add_learner`.
/// It is still not promoted if it supports less than the group runs at.
#[test]
fn promote_learner_refuses_a_learner_that_supports_less() {
    let temp_dir = TempDirGuard::new("promote-version");
    let shard_id: ShardId = 13;
    let bound4 = ReplicatedShardLog::bind_ephemeral().expect("bind v1 learner");
    let addr4 = bound4.addr;
    let (nodes, leader, cluster_cfg) = fresh_voters(&temp_dir, shard_id, Some((4, addr4)));
    let learner4 = ReplicatedShardLog::spawn_with_version(
        shard_id,
        RaftConfig::new(
            4,
            cluster_cfg,
            WalDurability::Fdatasync,
            Some(temp_dir.path().join("node-4-v1")),
        ),
        Some(bound4),
        SHARD_SM_VERSION_V1,
    )
    .expect("spawn v1 learner");

    let err = leader
        .promote_learner(4)
        .expect_err("a learner that supports only version 1 is not promoted");
    assert!(is_unsupported_capability(&err), "{err:?}");
    assert!(
        !leader
            .node()
            .membership()
            .expect("membership")
            .voters
            .contains(&4),
        "the refused learner must not be a voter"
    );

    learner4.shutdown();
    for (_, n) in nodes {
        n.shutdown();
    }
}

/// A group of several voters is at its supported version before its first record, on every
/// voter, so a stop and an owner record need no version record before them.
#[test]
fn a_fresh_group_of_three_voters_starts_at_its_supported_version_and_keeps_it_across_failover() {
    let temp_dir = TempDirGuard::new("homogeneous_v2_auto_failover");
    let shard_id: ShardId = 14;
    let ids: [NodeId; 3] = [1, 2, 3];
    let mut bounds = Vec::with_capacity(3);
    let mut addrs = Vec::with_capacity(3);
    for &id in &ids {
        let b = ReplicatedShardLog::bind_ephemeral().expect("bind voter");
        addrs.push((id, b.addr));
        bounds.push(b);
    }
    let cluster_cfg = ClusterConfig::voters_only(addrs);
    let mut nodes: HashMap<NodeId, Arc<ReplicatedShardLog>> = HashMap::new();
    for (id, b) in ids.into_iter().zip(bounds) {
        let cfg = RaftConfig::new(
            id,
            cluster_cfg.clone(),
            WalDurability::Fdatasync,
            Some(temp_dir.path().join(format!("node-{id}"))),
        );
        nodes.insert(
            id,
            Arc::new(ReplicatedShardLog::spawn(shard_id, cfg, Some(b)).expect("spawn v2 node")),
        );
    }

    let wait_leader =
        |nodes: &HashMap<NodeId, Arc<ReplicatedShardLog>>| -> (NodeId, Arc<ReplicatedShardLog>) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some((&id, l)) = nodes
                    .iter()
                    .filter(|(_, n)| n.is_leader())
                    .max_by_key(|(_, n)| n.leader_term())
                {
                    return (id, Arc::clone(l));
                }
                assert!(Instant::now() < deadline, "timed out waiting for leader");
                thread::sleep(Duration::from_millis(10));
            }
        };

    let (leader1_id, leader1) = wait_leader(&nodes);

    for (&id, n) in &nodes {
        assert_eq!(
            n.applied_state_machine_version().unwrap(),
            SHARD_SM_VERSION_V2,
            "node {id} must start at the supported version"
        );
    }
    assert_eq!(leader1.effective_version(), SHARD_SM_VERSION_V2);

    // The first record of the group that depends on the version is a stop.
    let out0 = leader1
        .append_creates(1_000, vec![make_request(shard_id, 3, 60_000, 0)])
        .expect("create job 0");
    let job0 = match out0.items[0] {
        CreateBatchItem::Created(id) => id,
        ref other => panic!("expected Created, got {other:?}"),
    };
    leader1
        .append_placement(PlacementRecord::assigned(
            job0,
            30,
            Attempt(1),
            PlacementEpoch(1),
            3,
            300,
            1_000,
        ))
        .expect("place job 0");
    let stop0 = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: job0,
        worker_id: 30,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Moved,
        exited_at_unix_ms: 1_500,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let before_stop = leader1.commit_index();
    assert!(matches!(
        leader1.append_exit(stop0).expect("stop job 0"),
        ExitOutcome::Recorded { .. }
    ));
    assert_eq!(
        leader1.commit_index(),
        before_stop + 1,
        "the first stop is one entry, with no version record before it"
    );

    // Commit a create, placement, manifest owner, and stop exit on leader1.
    let out1 = leader1
        .append_creates(1_000, vec![make_request(shard_id, 1, 60_000, 0)])
        .expect("create job 1");
    let job1 = match out1.items[0] {
        CreateBatchItem::Created(id) => id,
        ref other => panic!("expected Created, got {other:?}"),
    };
    leader1
        .append_placement(PlacementRecord::assigned(
            job1,
            10,
            Attempt(1),
            PlacementEpoch(1),
            1,
            100,
            1_000,
        ))
        .expect("place job 1");
    let before_owner = leader1.commit_index();
    leader1
        .record_manifest_owner(job1, [0xAA; 32], 1)
        .expect("record_manifest_owner on leader1");
    assert_eq!(
        leader1.commit_index(),
        before_owner + 1,
        "an owner record is one entry"
    );
    let stop1 = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: job1,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Moved,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        leader1.append_exit(stop1).expect("stop job 1"),
        ExitOutcome::Recorded { .. }
    ));

    let target1 = leader1.commit_index();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !nodes.values().all(|n| n.applied_index() >= target1) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for index {target1}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let encoded = |id: NodeId| {
        nodes[&id]
            .snapshot_state()
            .unwrap()
            .encode_snapshot()
            .unwrap()
    };
    assert_eq!(
        encoded(1),
        encoded(2),
        "node 1 and node 2 hold different state"
    );
    assert_eq!(
        encoded(1),
        encoded(3),
        "node 1 and node 3 hold different state"
    );

    // Kill leader1 and fail over to a remaining follower.
    nodes.remove(&leader1_id).unwrap().kill();
    let (leader2_id, leader2) = wait_leader(&nodes);
    assert_ne!(leader2_id, leader1_id);

    // leader2 is at V2 without reaching leader1.
    assert_eq!(
        leader2.applied_state_machine_version().unwrap(),
        SHARD_SM_VERSION_V2
    );
    assert_eq!(
        leader2.effective_version(),
        SHARD_SM_VERSION_V2,
        "a failover must not lower the version"
    );

    // Commit a second job + manifest owner + stop exit on leader2 after failover.
    let out2 = leader2
        .append_creates(3_000, vec![make_request(shard_id, 2, 60_000, 0)])
        .expect("create job 2");
    let job2 = match out2.items[0] {
        CreateBatchItem::Created(id) => id,
        ref other => panic!("expected Created, got {other:?}"),
    };
    leader2
        .append_placement(PlacementRecord::assigned(
            job2,
            20,
            Attempt(1),
            PlacementEpoch(1),
            2,
            200,
            1_000,
        ))
        .expect("place job 2");
    leader2
        .record_manifest_owner(job2, [0xBB; 32], 1)
        .expect("record_manifest_owner on leader2 after failover");
    let stop2 = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: job2,
        worker_id: 20,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Moved,
        exited_at_unix_ms: 4_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        leader2.append_exit(stop2).expect("stop job 2"),
        ExitOutcome::Recorded { .. }
    ));

    for (_, n) in nodes {
        n.shutdown();
    }
}

#[test]
fn first_create_that_claims_its_manifest_on_a_fresh_three_voter_shard_is_accepted() {
    for packed in [false, true] {
        let shard_id: ShardId = 21;
        let cluster = ShardCluster::start_3node("first-claim", shard_id, WalDurability::Fdatasync);
        let now_ms = now_unix_ms();
        cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .expect("leader");
        // The group starts at its supported version, so the claim is its first record.
        for (id, node) in &cluster.nodes {
            assert_eq!(
                node.applied_state_machine_version().unwrap(),
                SHARD_SM_VERSION_V2,
                "packed={packed}: voter {id} before the first record"
            );
        }

        let mut claim = make_request(shard_id, 1, now_ms + 60_000, 0xC1);
        claim.flags = claim.flags.with_claims_manifest(true);
        let record = claim.encode().expect("encode the claim");

        // A record that does not decode leaves no job and no claim behind it.
        let mut malformed = record;
        malformed[255] = 1;
        let refused = cluster.with_leader(|l| {
            l.append_packed_creates_timeout(now_ms, &malformed, Duration::from_secs(5))
        });
        assert!(
            matches!(refused.items[0], CreateBatchItem::Error(_)),
            "packed={packed}: {:?}",
            refused.items[0]
        );
        let leader = cluster.current_leader().expect("leader");
        cluster.wait_all_applied(&[1, 2, 3], leader.commit_index(), Duration::from_secs(10));
        for (id, node) in &cluster.nodes {
            let state = node.snapshot_state().unwrap();
            assert_eq!(state.job_count(), 0, "packed={packed}: voter {id}");
            assert!(
                !state.manifest_owned(claim.tenant_id, &claim.manifest_digest),
                "packed={packed}: voter {id} holds a claim from a record that did not decode"
            );
        }

        let append = |l: &ReplicatedShardLog| {
            if packed {
                l.append_packed_creates_timeout(now_ms, &record, Duration::from_secs(5))
            } else {
                l.append_creates(now_ms, vec![claim])
            }
        };
        let first = cluster.with_leader(append);
        let CreateBatchItem::Created(job_id) = first.items[0] else {
            panic!("packed={packed}: {:?}", first.items[0]);
        };
        let retry = cluster.with_leader(append);
        assert_eq!(
            retry.items[0],
            CreateBatchItem::Deduplicated(job_id),
            "packed={packed}"
        );

        let leader = cluster.current_leader().expect("leader");
        cluster.wait_all_applied(&[1, 2, 3], leader.commit_index(), Duration::from_secs(10));
        for (id, node) in &cluster.nodes {
            let state = node.snapshot_state().unwrap();
            assert_eq!(state.job_count(), 1, "packed={packed}: voter {id}");
            assert!(
                state.manifest_owned(claim.tenant_id, &claim.manifest_digest),
                "packed={packed}: voter {id} does not hold the claim"
            );
            assert!(
                !state.manifest_owned(claim.tenant_id ^ 1, &claim.manifest_digest),
                "packed={packed}: voter {id} gave the claim to another tenant"
            );
        }
    }
}

#[test]
fn cluster_append_exit_with_result_replicates_to_followers_and_rejects_stale() {
    let cluster = ShardCluster::start_3node("exit-result", 2, WalDurability::Fdatasync);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let now_ms = now_unix_ms();
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let r_stale = BlobId::new(tag, [0xA1; 32]);
    let r_cur = BlobId::new(tag, [0xA2; 32]);

    let mut req = make_request(2, 1, now_ms + 120_000, 0xAB);
    req.kind = JobKind::ImageBuild;
    let res = leader.append_creates(now_ms, vec![req]).expect("create");
    assert_eq!(res.created_count, 1);
    let job_id = JobId::new(2, 1);

    leader
        .append_placement(PlacementRecord::assigned(
            job_id,
            101,
            Attempt(2),
            PlacementEpoch(2),
            1,
            100,
            1_000,
        ))
        .expect("place");

    // Stale exit with result is rejected and leaves no result.
    let stale_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Exited,
        worker_id: 100,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: now_ms + 5,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(
        leader
            .append_exit_with_result(stale_exit, Some(r_stale))
            .is_err()
    );
    assert_eq!(leader.read_job(job_id).unwrap().unwrap().result, None);

    // Current placement exit replicates its result to all followers.
    let cur_exit = ExitRecord {
        worker_id: 101,
        epoch: PlacementEpoch(2),
        attempt: Attempt(2),
        exited_at_unix_ms: now_ms + 10,
        ..stale_exit
    };
    assert!(matches!(
        leader
            .append_exit_with_result(cur_exit, Some(r_cur))
            .expect("exit with result"),
        ExitOutcome::Recorded { .. }
    ));

    let target_idx = leader.commit_index();
    cluster.wait_all_applied(&[1, 2, 3], target_idx, Duration::from_secs(5));

    let expected_root = LiveJobRoot {
        job_id,
        manifest_blob: None,
        spec_blob: None,
        result_blob: Some(r_cur),
    };
    for id in [1u64, 2, 3] {
        let sm = cluster.nodes[&id].snapshot_state().expect("node snapshot");
        let entry = sm.job(job_id).expect("job replicated");
        assert_eq!(entry.state, JobState::Exited);
        assert_eq!(entry.result, Some(r_cur));
        assert_eq!(sm.live_job_roots(), vec![expected_root]);
    }
}

#[test]
fn cluster_sandbox_moved_exit_with_manifest_replicates_to_followers_and_deduplicates_repeats() {
    let cluster = ShardCluster::start_3node("stop-manifest-exit", 4, WalDurability::Fdatasync);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let now_ms = now_unix_ms();
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m1 = [0xB1; 32];
    let m2 = BlobId::new(tag, [0xB2; 32]);
    let m3 = BlobId::new(tag, [0xB3; 32]);
    let m_stale = BlobId::new(tag, [0xB4; 32]);
    let m_late = [0xB5; 32];

    let req = make_request(4, 1, now_ms + 120_000, 0xAC);
    let tenant_id = req.tenant_id;
    let res = leader.append_creates(now_ms, vec![req]).expect("create");
    assert_eq!(res.created_count, 1);
    let job_id = JobId::new(4, 1);

    leader
        .append_placement(PlacementRecord::assigned(
            job_id,
            101,
            Attempt(1),
            PlacementEpoch(1),
            1,
            100,
            1_000,
        ))
        .expect("place epoch 1");
    leader
        .append_placement(PlacementRecord::assigned(
            job_id,
            101,
            Attempt(2),
            PlacementEpoch(2),
            1,
            100,
            1_000,
        ))
        .expect("place epoch 2");

    // Earlier live snapshot M1 recorded by API.
    leader
        .record_manifest_owner(job_id, m1, 1)
        .expect("record live snapshot m1");

    // Stale epoch-1 Moved exit carrying a manifest is refused and does not record m_stale.
    let stale_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Moved,
        worker_id: 101,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: now_ms + 4,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(
        leader
            .append_exit_with_result(stale_exit, Some(m_stale))
            .is_err()
    );

    // Non-Moved exit with non-zero result on sandbox is refused.
    let bad_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Exited,
        worker_id: 101,
        epoch: PlacementEpoch(2),
        attempt: Attempt(2),
        exit_code: 0,
        exited_at_unix_ms: now_ms + 5,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(leader.append_exit_with_result(bad_exit, Some(m2)).is_err());

    // Moved exit with stop manifest M2 atomically sets owner, last_snapshot, and exit.
    let stop_exit = ExitRecord {
        reason: ExitReason::Moved,
        exited_at_unix_ms: now_ms + 10,
        ..bad_exit
    };
    assert!(matches!(
        leader
            .append_exit_with_result(stop_exit, Some(m2))
            .expect("stop exit with manifest"),
        ExitOutcome::Recorded { .. }
    ));

    // Repeats (same manifest or different manifest) deduplicate and leave state unchanged.
    assert!(matches!(
        leader
            .append_exit_with_result(stop_exit, Some(m2))
            .expect("duplicate stop exit with same manifest"),
        ExitOutcome::Deduplicated { .. }
    ));
    assert!(matches!(
        leader
            .append_exit_with_result(stop_exit, Some(m3))
            .expect("duplicate stop exit with different manifest"),
        ExitOutcome::Deduplicated { .. }
    ));

    // A late live-snapshot owner record after exit records ownership without moving last_snapshot.
    leader
        .record_manifest_owner(job_id, m_late, 1)
        .expect("late record_manifest_owner after exit");

    let target_idx = leader.commit_index();
    cluster.wait_all_applied(&[1, 2, 3], target_idx, Duration::from_secs(5));

    for id in [1u64, 2, 3] {
        let sm = cluster.nodes[&id].snapshot_state().expect("node snapshot");
        let entry = sm.job(job_id).expect("job replicated");
        assert_eq!(entry.state, JobState::Exited);
        assert_eq!(entry.last_exit, Some(stop_exit));
        assert_eq!(entry.last_snapshot, Some(m2.digest));
        assert_eq!(entry.last_snapshot_incarnation, 1);
        assert_eq!(entry.result, None);
        assert!(sm.manifest_owned(tenant_id, &m1));
        assert!(sm.manifest_owned(tenant_id, &m2.digest));
        assert!(sm.manifest_owned(tenant_id, &m_late));
        assert!(!sm.manifest_owned(tenant_id, &m3.digest));
        assert!(!sm.manifest_owned(tenant_id, &m_stale.digest));
        assert!(
            sm.live_job_roots().iter().any(|r| r.job_id == job_id
                && r.manifest_blob == Some(m2)
                && r.result_blob.is_none()),
            "node {id} must pin stop manifest M2 as manifest_blob"
        );
        assert!(
            !sm.live_job_roots()
                .iter()
                .any(|r| r.manifest_blob == Some(m3) || r.result_blob == Some(m3)),
            "node {id} must not pin repeat manifest M3"
        );
    }
}

/// A job that ended for good is not resumed on a shard of several voters, on any voter.
#[test]
fn cluster_of_three_current_voters_refuses_a_resume_of_a_terminal_job() {
    let cluster = ShardCluster::start_3node("terminal-resume", 4, WalDurability::Fdatasync);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let now_ms = now_unix_ms();

    let created = leader
        .append_creates(now_ms, vec![make_request(4, 1, now_ms + 120_000, 0)])
        .expect("create");
    assert_eq!(created.created_count, 1);
    let job_id = JobId::new(4, 1);
    leader
        .append_placement(PlacementRecord::assigned(
            job_id,
            101,
            Attempt(1),
            PlacementEpoch(1),
            1,
            100,
            1_000,
        ))
        .expect("place");
    let killed = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Killed,
        worker_id: 101,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: now_ms + 5,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        leader.append_exit(killed).expect("exit"),
        ExitOutcome::Recorded { .. }
    ));
    assert_eq!(
        leader.applied_state_machine_version().unwrap(),
        SHARD_SM_VERSION_V2
    );

    let mut resume = make_request(4, 2, now_ms + 120_000, 0);
    resume.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        false,
    );
    resume.job_id = job_id;
    let answer = leader
        .append_creates(now_ms + 10, vec![resume])
        .expect("resume answered");
    assert_eq!(answer.created_count, 0);
    match &answer.items[..] {
        [CreateBatchItem::Error(msg)] => {
            assert!(msg.starts_with("resume precondition failed"), "{msg}")
        }
        other => panic!("a killed job was resumed: {other:?}"),
    }

    cluster.wait_all_applied(&[1, 2, 3], leader.commit_index(), Duration::from_secs(5));
    for id in [1u64, 2, 3] {
        let sm = cluster.nodes[&id].snapshot_state().expect("node snapshot");
        let entry = sm.job(job_id).expect("job replicated");
        assert_eq!(entry.state, JobState::Exited, "node {id}");
        assert_eq!(entry.incarnation, 1, "node {id}");
        assert_eq!(entry.last_exit, Some(killed), "node {id}");
    }
}

#[test]
fn cluster_last_snapshot_incarnation_replicates_to_followers_and_survives_snapshot() {
    let cluster = ShardCluster::start_3node("snap-incarnation", 3, WalDurability::Fdatasync);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let now_ms = now_unix_ms();
    let m1 = [0xC1; 32];
    let m2 = [0xC2; 32];

    // Incarnation 1: create, place, record m1, stop.
    let res = leader
        .append_creates(now_ms, vec![make_request(3, 1, now_ms + 120_000, 0xAC)])
        .expect("create");
    assert_eq!(res.created_count, 1);
    let job_id = JobId::new(3, 1);

    leader
        .append_placement(PlacementRecord::assigned(
            job_id,
            101,
            Attempt(1),
            PlacementEpoch(1),
            1,
            100,
            1_000,
        ))
        .expect("place inc 1");
    leader
        .record_manifest_owner(job_id, m1, 1)
        .expect("record m1");
    leader
        .append_exit(ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Moved,
            worker_id: 101,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: now_ms + 10,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        })
        .expect("stop inc 1");

    // Resume into incarnation 2: last_snapshot stays m1 with tag 1 < incarnation 2.
    let mut resume_req = make_request(3, 2, now_ms + 120_000, 0xAD);
    resume_req.flags = rvisor_protocol::CreateFlags::new(
        rvisor_protocol::CreateMode::Resume,
        rvisor_protocol::JobTier::OnDemand,
        rvisor_protocol::PreemptionOutcome::Move,
        false,
    );
    resume_req.job_id = job_id;
    resume_req.manifest_digest = m1;
    let missing = JobCreateRequest {
        manifest_digest: [0; 32],
        ..resume_req
    };
    let stopped = leader.snapshot_state().unwrap();
    let foreign = JobCreateRequest {
        tenant_id: resume_req.tenant_id + 1,
        ..resume_req
    };
    let refused = leader
        .append_creates(now_ms + 20, vec![missing, foreign])
        .unwrap();
    assert_eq!(refused.created_count, 0);
    assert_eq!(
        refused.items,
        [
            CreateBatchItem::Error(
                rvisor_infra_log::LogError::ResumeMissingManifest(job_id).to_string()
            ),
            CreateBatchItem::Error(
                rvisor_infra_log::LogError::ResumeTenantMismatch(job_id).to_string()
            )
        ]
    );
    let unchanged = leader.snapshot_state().unwrap();
    assert_eq!(unchanged.log_index(), stopped.log_index());
    assert_eq!(unchanged.job(job_id), stopped.job(job_id));

    let res2 = leader
        .append_creates(now_ms + 20, vec![resume_req])
        .expect("resume");
    assert_eq!(res2.created_count, 1);
    assert_eq!(res2.items, [CreateBatchItem::Created(job_id)]);
    let replay = leader
        .append_creates(now_ms + 21, vec![missing, foreign])
        .unwrap();
    assert_eq!(
        replay.items,
        [
            CreateBatchItem::Deduplicated(job_id),
            CreateBatchItem::Deduplicated(job_id)
        ]
    );

    let idx_resumed = leader.commit_index();
    cluster.wait_all_applied(&[1, 2, 3], idx_resumed, Duration::from_secs(5));
    for id in [1u64, 2, 3] {
        let sm = cluster.nodes[&id].snapshot_state().expect("node snapshot");
        let entry = sm.job(job_id).expect("job replicated");
        assert_eq!(sm.log_index(), stopped.log_index() + 1);
        assert_eq!(entry.create_request.manifest_digest, m1);
        assert_eq!(entry.create_request.tenant_id, resume_req.tenant_id);
        assert_eq!(
            (
                entry.incarnation,
                entry.last_snapshot,
                entry.last_snapshot_incarnation
            ),
            (2, Some(m1), 1),
            "node {id} after resume"
        );
    }

    // Incarnation 2: place, record m2 -> tag becomes 2; compact and verify followers + snapshot restore.
    leader
        .append_placement(PlacementRecord::assigned(
            job_id,
            101,
            Attempt(1),
            PlacementEpoch(2),
            1,
            100,
            1_000,
        ))
        .expect("place inc 2");
    leader
        .record_manifest_owner(job_id, m2, 2)
        .expect("record m2");
    leader.compact(now_ms + 30).expect("compact");

    let idx_snap2 = leader.commit_index();
    cluster.wait_all_applied(&[1, 2, 3], idx_snap2, Duration::from_secs(5));
    for id in [1u64, 2, 3] {
        let sm = cluster.nodes[&id].snapshot_state().expect("node snapshot");
        let entry = sm.job(job_id).expect("job replicated");
        assert_eq!(
            (
                entry.incarnation,
                entry.last_snapshot,
                entry.last_snapshot_incarnation
            ),
            (2, Some(m2), 2),
            "node {id} after inc 2 snapshot"
        );
    }
}

#[test]
fn cluster_v2_create_record_fields_survive_wal_and_snapshot_reopen() {
    use rvisor_protocol::MESH_ID_BIT;

    let mut cluster = ShardCluster::start_3node("v2-records-reopen", 6, WalDurability::Fdatasync);
    let now_ms = 1_850_000_000_000u64;
    let deadline = now_ms + 600_000;

    let mut req = make_request(6, 1, deadline, 0);
    req.environment_id = 0x00AA_BBCC;
    req.mesh_ids = [
        MESH_ID_BIT | 0x11,
        MESH_ID_BIT | 0x22,
        MESH_ID_BIT | 0x33,
        MESH_ID_BIT | 0x44,
    ];
    req.attribution_id = [
        0xB0, 0xB1, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xBB, 0xBC, 0xBD, 0xBE,
        0xBF,
    ];
    let expected_create_wire = req.encode().unwrap();

    let (job_id, create_idx) = cluster.with_leader(|l| {
        let out = l.append_creates(now_ms, vec![req])?;
        assert_eq!(out.created_count, 1);
        let jid = match &out.items[0] {
            rvisor_infra_log::raft::CreateBatchItem::Created(id) => *id,
            other => panic!("expected Created, got {other:?}"),
        };
        Ok((jid, l.commit_index()))
    });

    let placement = PlacementRecord::assigned(
        job_id,
        42,
        Attempt(1),
        PlacementEpoch(1),
        0x1010,
        0x2020,
        1_850_000_001_234,
    );
    let expected_placement_wire = placement.encode().unwrap();
    let place_idx = cluster.with_leader(|l| {
        l.append_placement(placement)?;
        Ok(l.commit_index())
    });

    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Exited,
        worker_id: 42,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 1_850_000_005_678,
        cpu_usec_total: 42_424,
        mem_byte_ms_total: 987_654_321,
    };
    let expected_exit_wire = exit.encode().unwrap();
    let exit_idx = cluster.with_leader(|l| {
        l.append_exit(exit)?;
        Ok(l.commit_index())
    });
    let _ = (create_idx, place_idx);

    cluster.wait_all_applied(&[1, 2, 3], exit_idx, Duration::from_secs(5));

    // Pick a follower to restart from WAL, then compact and restart from snapshot.
    let leader_id = cluster.current_leader().expect("leader").node_id();
    let victim_id = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .unwrap();
    let victim_addr = cluster.nodes[&victim_id].local_addr();
    let victim_dir = cluster.temp_dir.path().join(format!("node-{victim_id}"));

    let restart_victim = |cluster: &mut ShardCluster| {
        if let Some(old) = cluster.nodes.remove(&victim_id) {
            old.shutdown();
        }
        let addrs: Vec<(NodeId, SocketAddr)> = [1u64, 2, 3]
            .into_iter()
            .map(|id| {
                if id == victim_id {
                    (id, victim_addr)
                } else {
                    (id, cluster.nodes[&id].local_addr())
                }
            })
            .collect();
        let cfg = ClusterConfig::voters_only(addrs);
        let bound = BoundRaftNode::bind(victim_addr).expect("rebind victim");
        let raft_cfg = RaftConfig::new(
            victim_id,
            cfg,
            WalDurability::Fdatasync,
            Some(victim_dir.clone()),
        );
        let node = ReplicatedShardLog::spawn(6, raft_cfg, Some(bound)).expect("reopen victim");
        cluster.nodes.insert(victim_id, Arc::new(node));
        cluster.wait_all_applied(&[victim_id], exit_idx, Duration::from_secs(5));
    };

    // 1. Reopen from Raft WAL (no snapshot yet).
    restart_victim(&mut cluster);
    let sm_wal = cluster.nodes[&victim_id].snapshot_state().unwrap();
    let entry_wal = sm_wal.job(job_id).unwrap();
    assert_eq!(entry_wal.create_request, req);
    assert_eq!(
        entry_wal.create_request.encode().unwrap(),
        expected_create_wire
    );
    assert_eq!(entry_wal.last_exit.unwrap(), exit);
    assert_eq!(
        entry_wal.last_exit.unwrap().encode().unwrap(),
        expected_exit_wire
    );

    // 2. Compact snapshot on the victim (and cluster) and reopen from snapshot.
    cluster.nodes[&victim_id]
        .node()
        .compact_up_to(exit_idx)
        .expect("compact victim");
    assert!(cluster.nodes[&victim_id].snapshot_index() >= exit_idx);

    restart_victim(&mut cluster);
    let sm_snap = cluster.nodes[&victim_id].snapshot_state().unwrap();
    let entry_snap = sm_snap.job(job_id).unwrap();
    assert_eq!(entry_snap.create_request, req);
    assert_eq!(
        entry_snap.create_request.encode().unwrap(),
        expected_create_wire
    );
    assert_eq!(entry_snap.last_exit.unwrap(), exit);
    assert_eq!(
        entry_snap.last_exit.unwrap().encode().unwrap(),
        expected_exit_wire
    );
    let _ = expected_placement_wire;
}

#[test]
fn cluster_repeat_exit_with_unusable_result_deduplicates_without_state_change() {
    let cluster = ShardCluster::start_3node("repeat-exit-unusable", 5, WalDurability::Fdatasync);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let now_ms = now_unix_ms();

    let mut req = make_request(5, 1, now_ms + 120_000, 0xD1);
    req.kind = JobKind::ImageBuild;
    let res = leader.append_creates(now_ms, vec![req]).expect("create");
    assert_eq!(res.created_count, 1);
    let job_id = JobId::new(5, 1);

    leader
        .append_placement(PlacementRecord::assigned(
            job_id,
            101,
            Attempt(1),
            PlacementEpoch(1),
            1,
            100,
            1_000,
        ))
        .expect("place");

    let killed = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Killed,
        worker_id: 101,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: -9,
        exited_at_unix_ms: now_ms + 10,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        leader
            .append_exit_with_result(killed, None)
            .expect("record killed"),
        ExitOutcome::Recorded { .. }
    ));

    let idx_after_killed = leader.commit_index();
    cluster.wait_all_applied(&[1, 2, 3], idx_after_killed, Duration::from_secs(5));
    let log_index_before = leader.snapshot_state().expect("snap").log_index();

    let wrong_class = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0xD2; 32],
    );
    let zero_digest = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0u8; 32],
    );

    for (label, bad_result) in [("wrong class", wrong_class), ("zero digest", zero_digest)] {
        let repeat = ExitRecord {
            reason: ExitReason::Exited,
            exit_code: 0,
            exited_at_unix_ms: now_ms + 20,
            ..killed
        };
        assert_eq!(
            leader
                .append_exit_with_result(repeat, Some(bad_result))
                .unwrap_or_else(|e| panic!("raft repeat with {label} must deduplicate: {e:?}")),
            ExitOutcome::Deduplicated {
                record: killed,
                exit_count: 1,
            },
            "raft repeat with {label}"
        );
    }

    let target_idx = leader.commit_index();
    cluster.wait_all_applied(&[1, 2, 3], target_idx, Duration::from_secs(5));
    for id in [1u64, 2, 3] {
        let sm = cluster.nodes[&id].snapshot_state().expect("node snapshot");
        assert_eq!(
            sm.log_index(),
            log_index_before,
            "node {id}: deduplicated repeats must not advance shard log_index"
        );
        let entry = sm.job(job_id).expect("job replicated");
        assert_eq!(entry.state, JobState::Exited);
        assert_eq!(entry.last_exit, Some(killed));
        assert_eq!(entry.result, None);
    }
}
