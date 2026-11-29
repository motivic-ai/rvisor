#![forbid(unsafe_code)]

//! 3-node OpenRaft cluster wrapper, leader-kill failover test, and dynamic
//! membership change test for Arm B (`openraft` v0.10.1).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use openraft::async_runtime::WatchReceiver;
use openraft::{BasicNode, Config, SnapshotPolicy};
use rvisor_protocol::{JobId, RequestId, ShardId};
use spike_common::{
    DurabilityMode, FailoverResult, MembershipResult, TempDirGuard, make_create_batch_with_ids,
    now_unix_ms,
};
use tokio::sync::Mutex;

use crate::network::{TcpNetworkFactory, TcpRpcServer};
use crate::storage::{SpikeLogStore, SpikeStateMachine};
use crate::{BatchRequest, BatchResponse, OpenRaft};

pub struct OpenRaftNode {
    pub id: u64,
    pub addr: SocketAddr,
    pub raft: OpenRaft,
    pub sm: SpikeStateMachine,
    pub server: TcpRpcServer,
    pub killed: AtomicBool,
}

impl OpenRaftNode {
    pub async fn kill(&self) {
        if self.killed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.server.kill().await;
        let _ = self.raft.shutdown().await;
    }

    pub fn is_leader(&self) -> bool {
        if self.killed.load(Ordering::Acquire) {
            return false;
        }
        let m = self.raft.metrics().borrow_watched().clone();
        m.current_leader == Some(self.id)
    }
}

pub struct OpenRaftCluster {
    pub shard_id: ShardId,
    pub durability: DurabilityMode,
    pub nodes: HashMap<u64, Arc<OpenRaftNode>>,
    pub _temp_dir: TempDirGuard,
}

fn make_openraft_config(shard_id: ShardId) -> Arc<Config> {
    Arc::new(
        Config {
            cluster_name: format!("rvisor-shard-{shard_id}"),
            heartbeat_interval: 30,
            election_timeout_min: 120,
            election_timeout_max: 240,
            max_payload_entries: 64,
            snapshot_policy: SnapshotPolicy::LogsSinceLast(2048),
            max_in_snapshot_log_to_keep: 64,
            enable_pre_vote: Some(false),
            ..Default::default()
        }
        .validate()
        .expect("valid openraft config"),
    )
}

impl OpenRaftCluster {
    pub async fn start_3node(
        shard_id: ShardId,
        durability: DurabilityMode,
    ) -> Result<Self, String> {
        let temp_dir =
            TempDirGuard::new(&format!("armb-s{shard_id}")).map_err(|e| e.to_string())?;
        let ids = [1u64, 2, 3];
        let mut listeners = Vec::with_capacity(3);
        let mut members = BTreeMap::new();

        for id in ids {
            let (l, addr) = TcpRpcServer::bind_pre().await.map_err(|e| e.to_string())?;
            members.insert(
                id,
                BasicNode {
                    addr: addr.to_string(),
                },
            );
            listeners.push((id, l, addr));
        }

        let cfg = make_openraft_config(shard_id);
        let mut nodes = HashMap::new();
        for (id, listener, addr) in listeners {
            let wal_path = if durability == DurabilityMode::Mem {
                None
            } else {
                Some(temp_dir.path().join(format!("node-{id}.wal")))
            };
            let log_store = SpikeLogStore::open(durability, wal_path).map_err(|e| e.to_string())?;
            let sm = SpikeStateMachine::new(shard_id);
            let raft = OpenRaft::new(
                id,
                Arc::clone(&cfg),
                TcpNetworkFactory,
                log_store,
                sm.clone(),
            )
            .await
            .map_err(|e| format!("OpenRaft::new: {e}"))?;
            let server = TcpRpcServer::serve(listener, addr, raft.clone());
            nodes.insert(
                id,
                Arc::new(OpenRaftNode {
                    id,
                    addr,
                    raft,
                    sm,
                    server,
                    killed: AtomicBool::new(false),
                }),
            );
        }

        // Bootstrap cluster membership via node 1, then wait for real election.
        nodes[&1]
            .raft
            .initialize(members)
            .await
            .map_err(|e| format!("initialize: {e}"))?;

        let cluster = Self {
            shard_id,
            durability,
            nodes,
            _temp_dir: temp_dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .await
            .ok_or_else(|| "openraft failed to elect initial leader".to_string())?;
        Ok(cluster)
    }

    pub fn current_leader(&self) -> Option<Arc<OpenRaftNode>> {
        self.nodes.values().find(|n| n.is_leader()).cloned()
    }

    pub async fn wait_for_leader(
        &self,
        timeout: Duration,
        exclude: Option<u64>,
    ) -> Option<Arc<OpenRaftNode>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            for (&id, n) in &self.nodes {
                if Some(id) != exclude && n.is_leader() {
                    return Some(Arc::clone(n));
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        None
    }

    pub async fn propose_with_retry(
        &self,
        payload: Vec<u8>,
        collect_items: bool,
        timeout: Duration,
    ) -> Result<(BatchResponse, u64), String> {
        let deadline = Instant::now() + timeout;
        let mut retries = 0u64;
        while Instant::now() < deadline {
            if let Some(leader) = self.current_leader() {
                let req = BatchRequest {
                    payload: payload.clone(),
                    collect_items,
                };
                match tokio::time::timeout(
                    Duration::from_millis(400),
                    leader.raft.client_write(req),
                )
                .await
                {
                    Ok(Ok(resp)) => return Ok((resp.data, retries)),
                    Ok(Err(_)) | Err(_) => {
                        retries += 1;
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            } else {
                retries += 1;
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        Err("openraft propose_with_retry timed out".into())
    }

    pub async fn spawn_blank_node(&mut self, id: u64) -> Result<BasicNode, String> {
        let (listener, addr) = TcpRpcServer::bind_pre().await.map_err(|e| e.to_string())?;
        let wal_path = if self.durability == DurabilityMode::Mem {
            None
        } else {
            Some(self._temp_dir.path().join(format!("node-{id}.wal")))
        };
        let log_store =
            SpikeLogStore::open(self.durability, wal_path).map_err(|e| e.to_string())?;
        let sm = SpikeStateMachine::new(self.shard_id);
        let cfg = make_openraft_config(self.shard_id);
        let raft = OpenRaft::new(id, cfg, TcpNetworkFactory, log_store, sm.clone())
            .await
            .map_err(|e| format!("OpenRaft::new learner: {e}"))?;
        let server = TcpRpcServer::serve(listener, addr, raft.clone());
        self.nodes.insert(
            id,
            Arc::new(OpenRaftNode {
                id,
                addr,
                raft,
                sm,
                server,
                killed: AtomicBool::new(false),
            }),
        );
        Ok(BasicNode {
            addr: addr.to_string(),
        })
    }

    pub async fn shutdown_all(&self) {
        for n in self.nodes.values() {
            n.kill().await;
        }
    }
}

pub async fn run_failover_test(durability: DurabilityMode) -> Result<FailoverResult, String> {
    let cluster = Arc::new(OpenRaftCluster::start_3node(1, durability).await?);
    let initial_leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .await
        .ok_or("no initial leader")?;
    let initial_leader_id = initial_leader.id;
    let initial_term = initial_leader.raft.metrics().borrow_watched().current_term;

    let stop = Arc::new(AtomicBool::new(false));
    let killed_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let first_post_kill: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let max_retry_ns = Arc::new(AtomicU64::new(0));
    let total_retries = Arc::new(AtomicU64::new(0));
    let acked_map: Arc<Mutex<HashMap<RequestId, JobId>>> = Arc::new(Mutex::new(HashMap::new()));
    let duplicates = Arc::new(AtomicU64::new(0));

    let mut tasks = Vec::new();
    for client_idx in 0..4u64 {
        let cluster_c = Arc::clone(&cluster);
        let stop_c = Arc::clone(&stop);
        let killed_at_c = Arc::clone(&killed_at);
        let first_post_c = Arc::clone(&first_post_kill);
        let max_retry_c = Arc::clone(&max_retry_ns);
        let retries_c = Arc::clone(&total_retries);
        let acked_c = Arc::clone(&acked_map);
        let dup_c = Arc::clone(&duplicates);

        tasks.push(tokio::spawn(async move {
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
                    match cluster_c
                        .propose_with_retry(payload.clone(), true, Duration::from_millis(1200))
                        .await
                    {
                        Ok((resp, r)) => {
                            retries_c.fetch_add(r + attempts, Ordering::Relaxed);
                            max_retry_c
                                .fetch_max(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                            if resp.leader_term > initial_term && killed_at_c.lock().await.is_some()
                            {
                                let mut f = first_post_c.lock().await;
                                if f.is_none() {
                                    *f = Some(Instant::now());
                                }
                            }
                            let mut map = acked_c.lock().await;
                            for (req_id, &(kind, shard, seq)) in
                                req_ids.iter().zip(resp.items.iter())
                            {
                                if kind == 0 || kind == 1 {
                                    let sb_id = JobId::new(shard, seq);
                                    if let Some(prev) = map.insert(*req_id, sb_id)
                                        && prev != sb_id
                                    {
                                        dup_c.fetch_add(1, Ordering::Relaxed);
                                    }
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

    tokio::time::sleep(Duration::from_millis(300)).await;
    let kill_time = Instant::now();
    *killed_at.lock().await = Some(kill_time);
    initial_leader.kill().await;

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(initial_leader_id))
        .await
        .ok_or("openraft failed to elect new leader after kill")?;
    let new_leader_id = new_leader.id;

    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.store(true, Ordering::Release);
    for t in tasks {
        let _ = t.await;
    }

    tokio::time::sleep(Duration::from_millis(100)).await;

    let acked_snapshot = acked_map.lock().await.clone();
    let leader_sm = new_leader.sm.snapshot_sm();

    let mut losses = 0usize;
    let mut dup_count = duplicates.load(Ordering::Relaxed) as usize;
    let mut seen_sb: HashMap<JobId, RequestId> = HashMap::new();
    for (&req_id, &acked_sb) in &acked_snapshot {
        match leader_sm.request_dedup.get(&req_id) {
            Some(&(stored_sb, _)) if stored_sb == acked_sb => {}
            _ => losses += 1,
        }
        if let Some(prev_req) = seen_sb.insert(acked_sb, req_id)
            && prev_req != req_id
        {
            dup_count += 1;
        }
    }

    let mut quorum_matches = true;
    for (&nid, node) in &cluster.nodes {
        if nid == initial_leader_id || nid == new_leader_id {
            continue;
        }
        let fsm = node.sm.snapshot_sm();
        if fsm.next_sequence != leader_sm.next_sequence
            || fsm.total_created != leader_sm.total_created
        {
            quorum_matches = false;
        }
    }

    let failover_ms = first_post_kill.lock().await.map_or(f64::NAN, |t| {
        t.duration_since(kill_time).as_secs_f64() * 1000.0
    });

    cluster.shutdown_all().await;

    Ok(FailoverResult {
        arm: "arm-b-openraft".into(),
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

pub async fn run_membership_test(durability: DurabilityMode) -> Result<MembershipResult, String> {
    let mut cluster = OpenRaftCluster::start_3node(2, durability).await?;
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .await
        .ok_or("no leader")?;

    let deadline = now_unix_ms() + 120_000;
    for b in 1..=20u64 {
        let (payload, _) = make_create_batch_with_ids(2, b, 64, deadline);
        cluster
            .propose_with_retry(payload, false, Duration::from_secs(2))
            .await?;
    }
    let committed_before = leader.sm.snapshot_sm().total_created;

    let t_total = Instant::now();
    let new_node = cluster.spawn_blank_node(4).await?;

    // Step 1: Add learner (blocking=true waits until caught up!)
    let t_add = Instant::now();
    leader
        .raft
        .add_learner(4, new_node, true)
        .await
        .map_err(|e| format!("add_learner: {e}"))?;
    let add_learner_ms = t_add.elapsed().as_secs_f64() * 1000.0;

    // Step 2: Promote learner to voter {1, 2, 3, 4}
    let t_promote = Instant::now();
    let four_voters: BTreeSet<u64> = [1, 2, 3, 4].into_iter().collect();
    leader
        .raft
        .change_membership(four_voters, true)
        .await
        .map_err(|e| format!("promote voter: {e}"))?;
    let promote_ms = t_promote.elapsed().as_secs_f64() * 1000.0;

    // Step 3: Remove a non-leader voter -> {leader, other, 4}
    let victim = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader.id)
        .unwrap();
    let final_voters: BTreeSet<u64> = [1u64, 2, 3, 4]
        .into_iter()
        .filter(|&id| id != victim)
        .collect();
    let t_remove = Instant::now();
    leader
        .raft
        .change_membership(final_voters, false)
        .await
        .map_err(|e| format!("remove voter: {e}"))?;
    let remove_old_ms = t_remove.elapsed().as_secs_f64() * 1000.0;
    let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    // Kill old voter and keep committing!
    cluster.nodes[&victim].kill().await;
    for b in 21..=40u64 {
        let (payload, _) = make_create_batch_with_ids(2, b, 64, deadline);
        cluster
            .propose_with_retry(payload, false, Duration::from_secs(2))
            .await?;
    }
    tokio::time::sleep(Duration::from_millis(80)).await;

    let leader_sm = leader.sm.snapshot_sm();
    let node4_sm = cluster.nodes[&4].sm.snapshot_sm();
    let exact_match = node4_sm.total_created == leader_sm.total_created
        && node4_sm.next_sequence == leader_sm.next_sequence
        && node4_sm.request_dedup.len() == leader_sm.request_dedup.len();

    cluster.shutdown_all().await;

    Ok(MembershipResult {
        arm: "arm-b-openraft".into(),
        add_learner_ms,
        promote_ms,
        remove_old_ms,
        total_ms,
        committed_before,
        committed_after: leader_sm.total_created,
        new_voter_exact_match: exact_match,
    })
}
