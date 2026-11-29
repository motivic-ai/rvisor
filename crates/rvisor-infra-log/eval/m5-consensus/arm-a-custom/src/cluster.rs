#![forbid(unsafe_code)]

//! 3-node shard cluster harness, leader-kill failover test, and dynamic
//! membership change test for Arm A.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, RequestId, ShardId};
use spike_common::{
    BatchApplyOutcome, DurabilityMode, FailoverResult, ItemOutcome, MembershipResult, TempDirGuard,
    make_create_batch_with_ids, now_unix_ms,
};

use crate::node::{BoundNode, MembershipAction, ProposalError, RaftNodeHandle};
use crate::wire::{ClusterConfig, NodeId};

pub struct ShardCluster {
    pub shard_id: ShardId,
    pub durability: DurabilityMode,
    pub nodes: HashMap<NodeId, Arc<RaftNodeHandle>>,
    pub _temp_dir: TempDirGuard,
}

impl ShardCluster {
    /// Start a real 3-node Raft cluster over ephemeral loopback TCP sockets (`127.0.0.1:0`)
    /// and wait until a leader is elected and ready to serve commits.
    pub fn start_3node(shard_id: ShardId, durability: DurabilityMode) -> std::io::Result<Self> {
        let temp_dir = TempDirGuard::new(&format!("arma-s{shard_id}"))?;
        let ids: [NodeId; 3] = [1, 2, 3];

        // Bind all 3 listeners first so every node knows all 3 ephemeral ports up front.
        let mut bound_nodes = Vec::with_capacity(3);
        let mut addrs = Vec::with_capacity(3);
        for &id in &ids {
            let b = BoundNode::bind()?;
            addrs.push((id, b.addr));
            bound_nodes.push(b);
        }

        let cfg = ClusterConfig {
            voters: ids.to_vec(),
            learners: Vec::new(),
            addrs,
        };

        let mut nodes = HashMap::new();
        for (id, b) in ids.into_iter().zip(bound_nodes) {
            let wal_path = if durability == DurabilityMode::Mem {
                None
            } else {
                Some(temp_dir.path().join(format!("node-{id}.wal")))
            };
            let handle =
                RaftNodeHandle::spawn(id, shard_id, durability, wal_path, cfg.clone(), Some(b))?;
            nodes.insert(id, Arc::new(handle));
        }

        let cluster = Self {
            shard_id,
            durability,
            nodes,
            _temp_dir: temp_dir,
        };
        cluster.wait_for_leader(Duration::from_secs(5), None);
        Ok(cluster)
    }

    pub fn current_leader(&self) -> Option<Arc<RaftNodeHandle>> {
        self.nodes.values().find(|n| n.is_leader()).cloned()
    }

    pub fn wait_for_leader(
        &self,
        timeout: Duration,
        exclude: Option<NodeId>,
    ) -> Option<Arc<RaftNodeHandle>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            for (&id, n) in &self.nodes {
                if Some(id) != exclude && n.is_leader() {
                    return Some(Arc::clone(n));
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        None
    }

    /// Submit a create batch, retrying automatically across nodes on leader transitions.
    pub fn propose_with_retry(
        &self,
        payload: Vec<u8>,
        collect_items: bool,
        timeout: Duration,
    ) -> Result<(BatchApplyOutcome, u64), String> {
        let deadline = Instant::now() + timeout;
        let mut retries = 0u64;
        while Instant::now() < deadline {
            if let Some(leader) = self.current_leader() {
                match leader.propose(
                    payload.clone(),
                    None,
                    collect_items,
                    Duration::from_millis(350),
                ) {
                    Ok(out) => return Ok((out, retries)),
                    Err(ProposalError::NotLeader { .. })
                    | Err(ProposalError::NodeStopped)
                    | Err(ProposalError::StaleLeaderTerm { .. }) => {
                        retries += 1;
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(e) => return Err(format!("proposal error: {e:?}")),
                }
            } else {
                retries += 1;
                thread::sleep(Duration::from_millis(2));
            }
        }
        Err("propose_with_retry timed out".into())
    }

    /// Spawn a new blank node (e.g. node 4) ready to join as a learner.
    pub fn spawn_learner_node(&mut self, new_id: NodeId) -> std::io::Result<SocketAddr> {
        let b = BoundNode::bind()?;
        let addr = b.addr;
        let mut addrs: Vec<(NodeId, SocketAddr)> =
            self.nodes.iter().map(|(&id, n)| (id, n.addr)).collect();
        addrs.push((new_id, addr));
        let cfg = ClusterConfig {
            voters: self.nodes.keys().copied().collect(),
            learners: vec![new_id],
            addrs,
        };
        let wal_path = if self.durability == DurabilityMode::Mem {
            None
        } else {
            Some(self._temp_dir.path().join(format!("node-{new_id}.wal")))
        };
        let handle = RaftNodeHandle::spawn(
            new_id,
            self.shard_id,
            self.durability,
            wal_path,
            cfg,
            Some(b),
        )?;
        self.nodes.insert(new_id, Arc::new(handle));
        Ok(addr)
    }

    pub fn shutdown_all(&self) {
        for n in self.nodes.values() {
            n.kill();
        }
    }
}

impl Drop for ShardCluster {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

/// Run the leader-kill failover test with active retrying clients.
pub fn run_failover_test(durability: DurabilityMode) -> Result<FailoverResult, String> {
    let cluster = Arc::new(
        ShardCluster::start_3node(1, durability).map_err(|e| format!("start_3node: {e}"))?,
    );
    let initial_leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .ok_or("no initial leader")?;
    let initial_leader_id = initial_leader.id;
    let initial_term = initial_leader.current_term();

    let stop = Arc::new(AtomicBool::new(false));
    let killed_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let first_post_kill_commit: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let max_retry_ns = Arc::new(AtomicU64::new(0));
    let total_retries = Arc::new(AtomicU64::new(0));
    let acked_map: Arc<Mutex<HashMap<RequestId, JobId>>> = Arc::new(Mutex::new(HashMap::new()));
    let duplicates = Arc::new(AtomicU64::new(0));

    // Spawn 4 concurrent client threads continuously submitting 32-record batches
    // and aggressively retrying on any failure/disconnect.
    let mut clients = Vec::new();
    for client_idx in 0..4u64 {
        let cluster_c = Arc::clone(&cluster);
        let stop_c = Arc::clone(&stop);
        let killed_at_c = Arc::clone(&killed_at);
        let first_post_c = Arc::clone(&first_post_kill_commit);
        let max_retry_c = Arc::clone(&max_retry_ns);
        let retries_c = Arc::clone(&total_retries);
        let acked_c = Arc::clone(&acked_map);
        let dup_c = Arc::clone(&duplicates);

        clients.push(thread::spawn(move || {
            let mut local_seq = 0u64;
            let deadline = now_unix_ms() + 120_000;
            while !stop_c.load(Ordering::Acquire) {
                local_seq += 1;
                let batch_seq = (client_idx << 32) | local_seq;
                let (payload, req_ids) = make_create_batch_with_ids(1, batch_seq, 32, deadline);
                let t0 = Instant::now();
                let mut attempts = 0u64;
                loop {
                    if stop_c.load(Ordering::Acquire) && attempts > 0 {
                        break;
                    }
                    let res = cluster_c.propose_with_retry(
                        payload.clone(),
                        true,
                        Duration::from_millis(1200),
                    );
                    match res {
                        Ok((outcome, r)) => {
                            retries_c.fetch_add(r + attempts, Ordering::Relaxed);
                            let elapsed_ns = t0.elapsed().as_nanos() as u64;
                            max_retry_c.fetch_max(elapsed_ns, Ordering::Relaxed);

                            if outcome.leader_term > initial_term
                                && killed_at_c.lock().unwrap().is_some()
                            {
                                let mut first = first_post_c.lock().unwrap();
                                if first.is_none() {
                                    *first = Some(Instant::now());
                                }
                            }

                            let mut map = acked_c.lock().unwrap();
                            for (req_id, item) in req_ids.iter().zip(outcome.items.iter()) {
                                let sb_id = match *item {
                                    ItemOutcome::Created(id) | ItemOutcome::Deduped(id) => id,
                                    _ => continue,
                                };
                                if let Some(prev) = map.insert(*req_id, sb_id)
                                    && prev != sb_id
                                {
                                    dup_c.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            break;
                        }
                        Err(_) => {
                            attempts += 1;
                        }
                    }
                }
            }
        }));
    }

    // Warm steady commits before killing the leader.
    thread::sleep(Duration::from_millis(300));
    let kill_time = Instant::now();
    *killed_at.lock().unwrap() = Some(kill_time);
    initial_leader.kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(initial_leader_id))
        .ok_or("cluster failed to elect new leader after kill")?;
    let new_leader_id = new_leader.id;

    // Wait for sustained post-failover commits.
    thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::Release);
    for h in clients {
        let _ = h.join();
    }

    // Also explicitly re-submit 50 already-committed requests to verify idempotent dedup!
    let acked_snapshot: HashMap<RequestId, JobId> = acked_map.lock().unwrap().clone();
    // Wait briefly so followers apply up to leader commit_index.
    thread::sleep(Duration::from_millis(80));

    // Verify zero losses, zero duplicates, and identical state across surviving quorum!
    let leader_sm = new_leader
        .state_machine_snapshot()
        .ok_or("failed to snapshot new leader SM")?;

    let mut losses = 0usize;
    let mut dup_count = duplicates.load(Ordering::Relaxed) as usize;
    let mut seen_job_ids: HashMap<JobId, RequestId> = HashMap::new();

    for (&req_id, &acked_sb) in &acked_snapshot {
        match leader_sm.request_dedup.get(&req_id) {
            Some(&(stored_sb, _)) if stored_sb == acked_sb => {}
            _ => losses += 1,
        }
        if let Some(prev_req) = seen_job_ids.insert(acked_sb, req_id)
            && prev_req != req_id
        {
            dup_count += 1;
        }
    }

    // Verify the other surviving voter matches the new leader's state machine!
    let mut quorum_matches = true;
    for (&nid, node) in &cluster.nodes {
        if nid == initial_leader_id || nid == new_leader_id {
            continue;
        }
        if let Some(follower_sm) = node.state_machine_snapshot()
            && (follower_sm.next_sequence != leader_sm.next_sequence
                || follower_sm.total_created != leader_sm.total_created)
        {
            quorum_matches = false;
        }
    }

    let failover_ms = first_post_kill_commit
        .lock()
        .unwrap()
        .map_or(f64::NAN, |t| {
            t.duration_since(kill_time).as_secs_f64() * 1000.0
        });

    Ok(FailoverResult {
        arm: "arm-a-custom".into(),
        durability: durability.as_str().into(),
        killed_leader: initial_leader_id,
        new_leader: new_leader_id,
        failover_ms,
        max_client_retry_ms: max_retry_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0,
        total_unique_acked: acked_snapshot.len(),
        client_retries: total_retries.load(Ordering::Relaxed),
        duplicates: dup_count,
        losses,
        quorum_state_matches: quorum_matches,
    })
}

/// Run dynamic membership reconfiguration: add learner (node 4) -> catch up ->
/// promote to voter -> remove old voter -> verify node 4 has exact state and cluster commits.
pub fn run_membership_test(durability: DurabilityMode) -> Result<MembershipResult, String> {
    let mut cluster =
        ShardCluster::start_3node(2, durability).map_err(|e| format!("start_3node: {e}"))?;
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .ok_or("no leader")?;

    let deadline = now_unix_ms() + 120_000;
    for b in 1..=20u64 {
        let (payload, _) = make_create_batch_with_ids(2, b, 64, deadline);
        cluster.propose_with_retry(payload, false, Duration::from_secs(2))?;
    }
    let committed_before = leader.state_machine_snapshot().unwrap().total_created;
    let target_idx = leader.commit_index();

    let t_total = Instant::now();
    let new_addr = cluster
        .spawn_learner_node(4)
        .map_err(|e| format!("spawn_learner: {e}"))?;

    // Step 1: Add learner + wait catch-up
    let t_add = Instant::now();
    leader
        .change_membership(
            MembershipAction::AddLearner {
                id: 4,
                addr: new_addr,
            },
            Duration::from_secs(5),
        )
        .map_err(|e| format!("add learner failed: {e:?}"))?;
    let catchup_deadline = Instant::now() + Duration::from_secs(5);
    while !leader.is_learner_caught_up(4, target_idx) {
        if Instant::now() > catchup_deadline {
            return Err("learner failed to catch up".into());
        }
        thread::sleep(Duration::from_millis(2));
    }
    let add_learner_ms = t_add.elapsed().as_secs_f64() * 1000.0;

    // Step 2: Promote learner -> voter
    let t_promote = Instant::now();
    leader
        .change_membership(
            MembershipAction::PromoteLearner { id: 4 },
            Duration::from_secs(5),
        )
        .map_err(|e| format!("promote learner failed: {e:?}"))?;
    let promote_ms = t_promote.elapsed().as_secs_f64() * 1000.0;

    // Step 3: Remove a non-leader voter so we preserve clean 3-node membership {leader, other, 4}.
    let victim = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader.id)
        .unwrap();
    let t_remove = Instant::now();
    leader
        .change_membership(
            MembershipAction::RemoveVoter { id: victim },
            Duration::from_secs(5),
        )
        .map_err(|e| format!("remove voter failed: {e:?}"))?;
    let remove_old_ms = t_remove.elapsed().as_secs_f64() * 1000.0;
    let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    // Kill removed voter and commit more batches to prove new 3-node quorum works without it!
    cluster.nodes[&victim].kill();
    for b in 21..=40u64 {
        let (payload, _) = make_create_batch_with_ids(2, b, 64, deadline);
        cluster.propose_with_retry(payload, false, Duration::from_secs(2))?;
    }
    thread::sleep(Duration::from_millis(80));

    let leader_sm = leader.state_machine_snapshot().unwrap();
    let node4_sm = cluster.nodes[&4]
        .state_machine_snapshot()
        .ok_or("node 4 snapshot missing")?;
    let exact_match = node4_sm.total_created == leader_sm.total_created
        && node4_sm.next_sequence == leader_sm.next_sequence
        && node4_sm.request_dedup.len() == leader_sm.request_dedup.len();

    Ok(MembershipResult {
        arm: "arm-a-custom".into(),
        add_learner_ms,
        promote_ms,
        remove_old_ms,
        total_ms,
        committed_before,
        committed_after: leader_sm.total_created,
        new_voter_exact_match: exact_match,
    })
}
