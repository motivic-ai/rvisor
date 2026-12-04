#![forbid(unsafe_code)]

//! Reproducible release-mode benchmarks for the production M5 Package C1
//! replicated Multi-Raft `ReplicatedShardLog` engine.
//!
//! In-process (all 3 replicas of every shard in this process, loopback TCP):
//! ```sh
//! cargo run --release -p rvisor-infra-log --example bench_raft
//! ```
//!
//! Multi-host (one replica of every shard per process, one process per machine):
//! ```sh
//! RVISOR_NODE_ID=<1|2|3> RVISOR_LISTEN=<ip:port> RVISOR_DATA_DIR=<dir> \
//!   [RVISOR_RAFT_PEERS=1=<ip:port>,2=<ip:port>,3=<ip:port>] \
//!   cargo run --release -p rvisor-infra-log --example bench_raft
//! ```
//! `RVISOR_NODE_ID` serves one node: it binds `RVISOR_LISTEN` for the driver and
//! its Raft listeners on the same IP with port 0, and keeps WALs under
//! `RVISOR_DATA_DIR`. `RVISOR_RAFT_PEERS` (the nodes' `RVISOR_LISTEN` addresses)
//! makes the process the driver, with or without `RVISOR_NODE_ID`: it sets up
//! every trial's clusters over the wire, runs the load against the leaders and
//! asks the leader to kill its replica for failover. A node-only process exits 0
//! when the driver finishes, 1 if the driver's session ends early or no driver
//! connects within 30 minutes.
//! `examples/bench_raft/loopback.sh` runs the same commands on 127.0.0.1.

mod remote;

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, CreateBatchItem, NodeId, NoopStateMachine, RaftConfig, RaftError,
    RaftNode, ReplicatedLog, ReplicatedShardLog, ShardStateMachine, WalDurability,
};
use rvisor_protocol::{
    AffinityHint, BlobTag, CreateFlags, CreateMode, JobCreateRequest, JobId, JobKind, JobTier,
    LeaderTerm, PreemptionOutcome, RECORD_VERSION, RequestId, ShardId,
};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-bench-raft-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create bench temp dir");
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

fn make_packed_create_batch(
    shard_id: ShardId,
    batch_seq: u64,
    batch_size: usize,
    deadline_unix_ms: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(batch_size * JobCreateRequest::WIRE_LEN);
    for idx in 0..batch_size {
        let mut req_id = [0u8; 16];
        req_id[0..2].copy_from_slice(&shard_id.to_le_bytes());
        req_id[2..10].copy_from_slice(&batch_seq.to_le_bytes());
        req_id[10..14].copy_from_slice(&(idx as u32).to_le_bytes());
        let req = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag(0),
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 1,
            request_id: req_id,
            manifest_digest: [0u8; 32],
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
        };
        out.extend_from_slice(&req.encode().expect("encode create"));
    }
    out
}

fn stamp_packed_batch(buf: &mut [u8], batch_seq: u64, deadline_unix_ms: u64) {
    let seq_bytes = batch_seq.to_le_bytes();
    let dl_bytes = deadline_unix_ms.to_le_bytes();
    let (chunks, _) = buf.as_chunks_mut::<{ JobCreateRequest::WIRE_LEN }>();
    for chunk in chunks {
        chunk[18..26].copy_from_slice(&seq_bytes);
        chunk[104..112].copy_from_slice(&dl_bytes);
    }
}

#[derive(Default)]
struct LatencyTracker {
    samples_ns: Vec<u64>,
}

impl LatencyTracker {
    fn with_capacity(cap: usize) -> Self {
        Self {
            samples_ns: Vec::with_capacity(cap),
        }
    }

    fn record(&mut self, d: Duration) {
        self.samples_ns.push(d.as_nanos() as u64);
    }

    fn extend_from(&mut self, other: &Self) {
        self.samples_ns.extend_from_slice(&other.samples_ns);
    }

    fn summary_us(&mut self) -> (f64, f64, f64, f64) {
        if self.samples_ns.is_empty() {
            return (0.0, 0.0, 0.0, 0.0);
        }
        self.samples_ns.sort_unstable();
        let n = self.samples_ns.len();
        let pct = |p: f64| -> f64 {
            let idx = ((n as f64 - 1.0) * p).round() as usize;
            self.samples_ns[idx.min(n - 1)] as f64 / 1_000.0
        };
        (
            pct(0.50),
            pct(0.95),
            pct(0.99),
            *self.samples_ns.last().unwrap() as f64 / 1_000.0,
        )
    }
}

struct Committed {
    term: LeaderTerm,
    created: u32,
    job_ids: Vec<Option<JobId>>,
}

struct NodeStatus {
    is_leader: bool,
    term: LeaderTerm,
    commit_index: u64,
    applied_index: u64,
    wal_syncs: u64,
}

#[derive(PartialEq)]
struct StateSummary {
    next_sequence: u64,
    job_count: u64,
    dedup_len: u64,
}

trait Appender: Send {
    fn append(
        &mut self,
        now_unix_ms: u64,
        packed: &[u8],
        timeout: Duration,
        want_job_ids: bool,
    ) -> Result<Committed, RaftError>;
}

/// One shard's 3 replicas, in this process or spread over remote nodes.
trait ShardCluster: Send + Sync {
    fn node_ids(&self) -> Vec<NodeId>;
    fn status(&self, node: NodeId) -> NodeStatus;
    fn appender(&self, node: NodeId) -> Box<dyn Appender>;
    fn kill(&self, node: NodeId);
    fn losses(&self, node: NodeId, acked: &HashMap<RequestId, JobId>) -> usize;
    fn summary(&self, node: NodeId) -> StateSummary;
}

trait Backend {
    fn start(&self, shards: usize, durability: WalDurability) -> Vec<Arc<dyn ShardCluster>>;
}

fn current_leader(c: &dyn ShardCluster, exclude: Option<NodeId>) -> Option<(NodeId, LeaderTerm)> {
    c.node_ids()
        .into_iter()
        .filter(|&id| Some(id) != exclude)
        .filter_map(|id| {
            let s = c.status(id);
            s.is_leader.then_some((id, s.term))
        })
        .max_by_key(|&(_, term)| term)
}

fn wait_for_leader(
    c: &dyn ShardCluster,
    timeout: Duration,
    exclude: Option<NodeId>,
) -> Option<(NodeId, LeaderTerm)> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(l) = current_leader(c, exclude) {
            return Some(l);
        }
        thread::sleep(Duration::from_millis(2));
    }
    None
}

fn start_clusters(
    backend: &dyn Backend,
    shards: usize,
    durability: WalDurability,
) -> Vec<Arc<dyn ShardCluster>> {
    let clusters = backend.start(shards, durability);
    for c in &clusters {
        wait_for_leader(&**c, Duration::from_secs(5), None).expect("leader elected");
    }
    clusters
}

struct InProcessCluster {
    nodes: HashMap<NodeId, Arc<ReplicatedShardLog>>,
    _temp_dir: TempDirGuard,
}

impl InProcessCluster {
    fn start_3node(shard_id: ShardId, durability: WalDurability) -> Self {
        let temp_dir = TempDirGuard::new(&format!("s{shard_id}-{}", durability.as_str()));
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<BoundRaftNode<ShardStateMachine>> = Vec::with_capacity(3);
        let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = ReplicatedShardLog::bind_ephemeral().expect("bind");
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
            let node = ReplicatedShardLog::spawn(shard_id, raft_cfg, Some(b)).expect("spawn");
            nodes.insert(id, Arc::new(node));
        }
        Self {
            nodes,
            _temp_dir: temp_dir,
        }
    }
}

impl Drop for InProcessCluster {
    fn drop(&mut self) {
        for n in self.nodes.values() {
            n.shutdown();
        }
    }
}

struct LocalAppender(Arc<ReplicatedShardLog>);

impl Appender for LocalAppender {
    fn append(
        &mut self,
        now_unix_ms: u64,
        packed: &[u8],
        timeout: Duration,
        want_job_ids: bool,
    ) -> Result<Committed, RaftError> {
        let out = self
            .0
            .append_packed_creates_timeout(now_unix_ms, packed, timeout)?;
        let job_ids = if want_job_ids {
            out.items.iter().map(item_job_id).collect()
        } else {
            Vec::new()
        };
        Ok(Committed {
            term: out.leader_term,
            created: out.created_count,
            job_ids,
        })
    }
}

fn item_job_id(item: &CreateBatchItem) -> Option<JobId> {
    match *item {
        CreateBatchItem::Created(id) | CreateBatchItem::Deduplicated(id) => Some(id),
        CreateBatchItem::Error(_) => None,
    }
}

fn count_losses(sm: &rvisor_infra_log::ShardLog, acked: &HashMap<RequestId, JobId>) -> usize {
    acked
        .iter()
        .filter(|&(req_id, &job_id)| {
            !matches!(sm.lookup_request(req_id), Some(entry) if entry.job_id == job_id)
        })
        .count()
}

impl ShardCluster for InProcessCluster {
    fn node_ids(&self) -> Vec<NodeId> {
        let mut ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    fn status(&self, node: NodeId) -> NodeStatus {
        let n = &self.nodes[&node];
        NodeStatus {
            is_leader: n.is_leader(),
            term: n.leader_term(),
            commit_index: n.commit_index(),
            applied_index: n.applied_index(),
            wal_syncs: n.node().wal_sync_count(),
        }
    }

    fn appender(&self, node: NodeId) -> Box<dyn Appender> {
        Box::new(LocalAppender(Arc::clone(&self.nodes[&node])))
    }

    fn kill(&self, node: NodeId) {
        self.nodes[&node].kill();
    }

    fn losses(&self, node: NodeId, acked: &HashMap<RequestId, JobId>) -> usize {
        count_losses(&self.nodes[&node].snapshot_state().expect("sm"), acked)
    }

    fn summary(&self, node: NodeId) -> StateSummary {
        let sm = self.nodes[&node].snapshot_state().expect("sm");
        StateSummary {
            next_sequence: sm.next_sequence(),
            job_count: sm.job_count() as u64,
            dedup_len: sm.dedup_len() as u64,
        }
    }
}

struct InProcess;

impl Backend for InProcess {
    fn start(&self, shards: usize, durability: WalDurability) -> Vec<Arc<dyn ShardCluster>> {
        (0..shards)
            .map(|s| {
                Arc::new(InProcessCluster::start_3node(
                    (s + 1) as ShardId,
                    durability,
                )) as Arc<dyn ShardCluster>
            })
            .collect()
    }
}

fn run_throughput_trial(
    backend: &dyn Backend,
    trial: usize,
    shards: usize,
    durability: WalDurability,
    batch_size: usize,
    concurrency: usize,
    duration_secs: f64,
) {
    let clusters = start_clusters(backend, shards, durability);

    let stop = Arc::new(AtomicBool::new(false));
    let total_batches = Arc::new(AtomicU64::new(0));
    let total_creates = Arc::new(AtomicU64::new(0));
    let total_errors = Arc::new(AtomicU64::new(0));
    let total_workers = shards * concurrency;
    let start_barrier = Arc::new(Barrier::new(total_workers + 1));

    let mut handles = Vec::with_capacity(total_workers);
    let mut leaders = Vec::with_capacity(shards);
    for (shard_idx, cluster) in clusters.iter().enumerate() {
        let shard_id = (shard_idx + 1) as ShardId;
        let (leader, term) =
            wait_for_leader(&**cluster, Duration::from_secs(5), None).expect("shard leader");
        leaders.push((Arc::clone(cluster), leader, term));

        for worker_idx in 0..concurrency {
            let mut appender = cluster.appender(leader);
            let stop_w = Arc::clone(&stop);
            let batches_w = Arc::clone(&total_batches);
            let creates_w = Arc::clone(&total_creates);
            let errors_w = Arc::clone(&total_errors);
            let barrier_w = Arc::clone(&start_barrier);

            handles.push(thread::spawn(move || {
                let mut template =
                    make_packed_create_batch(shard_id, 0, batch_size, now_unix_ms() + 60_000);
                let mut tracker = LatencyTracker::with_capacity(4096);
                let mut seq = ((worker_idx as u64) << 40) + 1;

                // Warmup 3 batches before synchronized measurement window.
                for _ in 0..3 {
                    let now = now_unix_ms();
                    stamp_packed_batch(&mut template, seq, now + 60_000);
                    seq += 1;
                    let _ = appender.append(now, &template, Duration::from_secs(5), false);
                }

                barrier_w.wait();
                while !stop_w.load(Ordering::Relaxed) {
                    let now = now_unix_ms();
                    stamp_packed_batch(&mut template, seq, now + 60_000);
                    seq += 1;
                    let t0 = Instant::now();
                    match appender.append(now, &template, Duration::from_secs(5), false) {
                        Ok(out) => {
                            tracker.record(t0.elapsed());
                            batches_w.fetch_add(1, Ordering::Relaxed);
                            creates_w.fetch_add(u64::from(out.created), Ordering::Relaxed);
                        }
                        Err(_) => {
                            errors_w.fetch_add(1, Ordering::Relaxed);
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
                tracker
            }));
        }
    }

    let wal_syncs = || -> u64 { leaders.iter().map(|(c, l, _)| c.status(*l).wal_syncs).sum() };
    let syncs_before = wal_syncs();
    start_barrier.wait();
    let t_start = Instant::now();
    thread::sleep(Duration::from_secs_f64(duration_secs));
    stop.store(true, Ordering::Release);

    let mut merged = LatencyTracker::default();
    for h in handles {
        merged.extend_from(&h.join().expect("worker clean"));
    }
    let elapsed = t_start.elapsed().as_secs_f64();
    let leader_syncs = wal_syncs().saturating_sub(syncs_before);
    let leader_changes: u64 = leaders
        .iter()
        .map(|(c, _, term)| {
            let now = c.node_ids().into_iter().map(|id| c.status(id).term.0).max();
            now.unwrap_or(term.0).saturating_sub(term.0)
        })
        .sum();
    let errors = total_errors.load(Ordering::Relaxed);

    let batches = total_batches.load(Ordering::Relaxed);
    let creates = total_creates.load(Ordering::Relaxed);
    let creates_per_s = creates as f64 / elapsed;
    let batches_per_s = batches as f64 / elapsed;
    let mb_per_s = (creates as f64 * JobCreateRequest::WIRE_LEN as f64) / (elapsed * 1_000_000.0);
    let (p50_us, p95_us, p99_us, max_us) = merged.summary_us();

    println!(
        "[trial={trial}] BENCH shards={shards} dur={} batch={batch_size} conc={concurrency} secs={elapsed:.3} batches={batches} creates={creates} creates_per_s={creates_per_s:.0} batches_per_s={batches_per_s:.1} mb_per_s={mb_per_s:.1} p50_us={p50_us:.1} p95_us={p95_us:.1} p99_us={p99_us:.1} max_us={max_us:.1} leader_syncs={leader_syncs} leader_changes={leader_changes} errors={errors}",
        durability.as_str()
    );
}

fn run_failover_trial(backend: &dyn Backend, trial: usize, durability: WalDurability) {
    let cluster = start_clusters(backend, 1, durability).remove(0);
    let (initial_leader_id, initial_term) =
        wait_for_leader(&*cluster, Duration::from_secs(5), None).expect("initial leader");

    let stop = Arc::new(AtomicBool::new(false));
    let killed_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let first_post_kill_commit: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let max_retry_ns = Arc::new(AtomicU64::new(0));
    let total_retries = Arc::new(AtomicU64::new(0));
    let acked_map: Arc<Mutex<HashMap<RequestId, JobId>>> = Arc::new(Mutex::new(HashMap::new()));
    let duplicates = Arc::new(AtomicU64::new(0));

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
            let mut appenders: HashMap<NodeId, Box<dyn Appender>> = HashMap::new();
            let mut local_seq = 0u64;
            let now_ms = now_unix_ms();
            let deadline = now_ms + 120_000;
            while !stop_c.load(Ordering::Acquire) {
                local_seq += 1;
                let batch_seq = (client_idx << 32) | local_seq;
                let packed = make_packed_create_batch(1, batch_seq, 32, deadline);
                let req_ids: Vec<RequestId> = packed
                    .as_chunks::<{ JobCreateRequest::WIRE_LEN }>()
                    .0
                    .iter()
                    .map(|c| c[16..32].try_into().unwrap())
                    .collect();

                let t0 = Instant::now();
                let mut retries = 0u64;
                loop {
                    if let Some((leader, _)) = current_leader(&*cluster_c, None) {
                        let appender = appenders
                            .entry(leader)
                            .or_insert_with(|| cluster_c.appender(leader));
                        match appender.append(now_ms, &packed, Duration::from_millis(350), true) {
                            Ok(outcome) => {
                                retries_c.fetch_add(retries, Ordering::Relaxed);
                                let elapsed_ns = t0.elapsed().as_nanos() as u64;
                                max_retry_c.fetch_max(elapsed_ns, Ordering::Relaxed);

                                if outcome.term > initial_term
                                    && killed_at_c.lock().unwrap().is_some()
                                {
                                    let mut first = first_post_c.lock().unwrap();
                                    if first.is_none() {
                                        *first = Some(Instant::now());
                                    }
                                }

                                let mut map = acked_c.lock().unwrap();
                                for (req_id, job_id) in req_ids.iter().zip(outcome.job_ids.iter()) {
                                    let Some(job_id) = *job_id else { continue };
                                    if let Some(prev) = map.insert(*req_id, job_id)
                                        && prev != job_id
                                    {
                                        dup_c.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                break;
                            }
                            // A create is deduplicated by its RequestId, so resending after an
                            // unknown outcome is safe; `duplicates=0` below checks exactly that.
                            Err(RaftError::NotLeader { .. })
                            | Err(RaftError::OutcomeUnknown { .. })
                            | Err(RaftError::NodeStopped)
                            | Err(RaftError::Timeout) => {
                                retries += 1;
                                thread::sleep(Duration::from_millis(2));
                            }
                            Err(e) => panic!("unexpected failover error: {e}"),
                        }
                    } else {
                        retries += 1;
                        thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        }));
    }

    thread::sleep(Duration::from_millis(300));
    let kill_time = Instant::now();
    *killed_at.lock().unwrap() = Some(kill_time);
    cluster.kill(initial_leader_id);

    let (new_leader_id, new_term) =
        wait_for_leader(&*cluster, Duration::from_secs(5), Some(initial_leader_id))
            .expect("new leader elected");
    assert!(new_term > initial_term);

    thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::Release);
    for h in clients {
        h.join().expect("client clean");
    }

    let new_status = cluster.status(new_leader_id);
    let target_idx = new_status.commit_index;
    let survivors: Vec<NodeId> = cluster
        .node_ids()
        .into_iter()
        .filter(|&id| id != initial_leader_id)
        .collect();
    let sync_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < sync_deadline {
        if survivors
            .iter()
            .all(|&id| cluster.status(id).applied_index >= target_idx)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let acked_snapshot = acked_map.lock().unwrap().clone();
    let losses = cluster.losses(new_leader_id, &acked_snapshot);
    let mut dup_count = duplicates.load(Ordering::Relaxed) as usize;
    let mut seen_jobs: HashMap<JobId, RequestId> = HashMap::new();
    for (&req_id, &job_id) in &acked_snapshot {
        if let Some(prev_req) = seen_jobs.insert(job_id, req_id)
            && prev_req != req_id
        {
            dup_count += 1;
        }
    }

    let leader_sm = cluster.summary(new_leader_id);
    let quorum_match = survivors
        .iter()
        .filter(|&&id| id != new_leader_id)
        .all(|&id| cluster.summary(id) == leader_sm);

    let failover_ms = first_post_kill_commit
        .lock()
        .unwrap()
        .map_or(f64::NAN, |t| {
            t.duration_since(kill_time).as_secs_f64() * 1000.0
        });
    let max_retry_ms = max_retry_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0;
    let retries = total_retries.load(Ordering::Relaxed);

    println!(
        "[trial={trial}] FAILOVER dur={} killed={initial_leader_id} new_leader={new_leader_id} old_term={} new_term={} failover_ms={failover_ms:.2} max_retry_ms={max_retry_ms:.2} acked={} retries={retries} duplicates={dup_count} losses={losses} quorum_match={quorum_match}",
        durability.as_str(),
        initial_term.0,
        new_status.term.0,
        acked_snapshot.len()
    );
    assert_eq!(dup_count, 0, "duplicates must be zero");
    assert_eq!(losses, 0, "losses must be zero");
    assert!(quorum_match, "surviving quorum state must match");
}

/// Linearizable reads on the leader of one in-memory 3-node cluster: a ReadIndex round per
/// read against a lease check per read (falling back to ReadIndex without a lease), in the
/// same trial. `applied_index` stands in for the local state-machine read.
fn run_read_trial(trial: usize, clients: usize, secs: f64) {
    let bounds: Vec<BoundRaftNode<NoopStateMachine>> = (0..3)
        .map(|_| BoundRaftNode::bind_ephemeral().expect("bind"))
        .collect();
    let cfg = ClusterConfig::voters_only((1..=3u64).zip(bounds.iter().map(|b| b.addr)).collect());
    let nodes: Vec<Arc<RaftNode<NoopStateMachine>>> = (1..=3u64)
        .zip(bounds)
        .map(|(id, b)| {
            let mut rcfg = RaftConfig::new(id, cfg.clone(), WalDurability::InMemory, None);
            rcfg.lease_reads = true;
            Arc::new(RaftNode::spawn(rcfg, NoopStateMachine, Some(b)).expect("spawn"))
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    let leader = loop {
        if let Some(n) = nodes.iter().find(|n| n.is_leader() && n.has_lease()) {
            break Arc::clone(n);
        }
        assert!(Instant::now() < deadline, "no leader with a lease");
        thread::sleep(Duration::from_millis(2));
    };

    for lease in [false, true] {
        let stop = Arc::new(AtomicBool::new(false));
        let fallbacks = Arc::new(AtomicU64::new(0));
        let errors = Arc::new(AtomicU64::new(0));
        let handles: Vec<_> = (0..clients)
            .map(|_| {
                let (node, stop) = (Arc::clone(&leader), Arc::clone(&stop));
                let (fallbacks, errors) = (Arc::clone(&fallbacks), Arc::clone(&errors));
                thread::spawn(move || {
                    let mut tracker = LatencyTracker::with_capacity(1 << 16);
                    let mut sink = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let t0 = Instant::now();
                        let ok = if lease && node.has_lease() {
                            true
                        } else {
                            if lease {
                                fallbacks.fetch_add(1, Ordering::Relaxed);
                            }
                            node.read_index().is_ok()
                        };
                        if ok {
                            sink = sink.wrapping_add(node.applied_index());
                            tracker.record(t0.elapsed());
                        } else {
                            errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    std::hint::black_box(sink);
                    tracker
                })
            })
            .collect();
        thread::sleep(Duration::from_secs_f64(secs));
        stop.store(true, Ordering::Relaxed);
        let mut merged = LatencyTracker::default();
        for h in handles {
            merged.extend_from(&h.join().expect("reader"));
        }
        let reads = merged.samples_ns.len();
        let (p50_us, _, p99_us, max_us) = merged.summary_us();
        println!(
            "[trial={trial}] READ mode={} clients={clients} secs={secs:.1} reads={reads} reads_per_s={:.0} p50_us={p50_us:.2} p99_us={p99_us:.2} max_us={max_us:.1} fallbacks={} errors={}",
            if lease { "lease" } else { "read_index" },
            reads as f64 / secs,
            fallbacks.load(Ordering::Relaxed),
            errors.load(Ordering::Relaxed),
        );
    }
    for n in &nodes {
        n.shutdown();
    }
}

fn run_reads() {
    println!(
        "--- 1-shard (3 nodes) mem leader reads: read_index vs lease, conc=16 (3 trials x 2s) ---"
    );
    for trial in 1..=3 {
        run_read_trial(trial, 16, 2.0);
    }
}

fn run_all(backend: &dyn Backend) {
    println!("--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---");
    for trial in 1..=3 {
        run_throughput_trial(backend, trial, 1, WalDurability::Fdatasync, 1024, 8, 1.5);
    }

    println!("--- 1-shard (3 nodes) wal-fdatasync batch=1 conc=16 (3 trials x 5s) ---");
    for trial in 1..=3 {
        run_throughput_trial(backend, trial, 1, WalDurability::Fdatasync, 1, 16, 5.0);
    }

    println!("--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---");
    for trial in 1..=3 {
        run_throughput_trial(backend, trial, 16, WalDurability::InMemory, 1024, 8, 1.5);
    }

    println!("--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---");
    for trial in 1..=3 {
        run_throughput_trial(backend, trial, 16, WalDurability::WriteOnly, 1024, 8, 1.5);
    }

    println!("--- 3-node leader-kill failover wal-fdatasync (3 trials) ---");
    for trial in 1..=3 {
        run_failover_trial(backend, trial, WalDurability::Fdatasync);
    }
}

fn main() {
    let serving = remote::serve_from_env();
    let title = "=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===";
    if let Some(backend) = remote::RemoteBackend::from_env() {
        println!("{title}");
        backend.print_rtt();
        run_all(&backend);
        backend.finish();
    } else if serving {
        loop {
            thread::park();
        }
    } else {
        println!("{title}");
        run_all(&InProcess);
        run_reads();
    }
}
