#![forbid(unsafe_code)]

//! Reproducible release-mode benchmarks for the production M5 Package C1
//! replicated Multi-Raft `ReplicatedShardLog` engine.
//!
//! Run with:
//! ```sh
//! cargo run --release -p rvisor-infra-log --example bench_raft
//! ```

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, CreateBatchItem, NodeId, RaftConfig, RaftError,
    ReplicatedShardLog, ShardStateMachine, WalDurability,
};
use rvisor_protocol::{
    AffinityHint, BlobTag, CreateFlags, CreateMode, JobCreateRequest, JobId, JobKind, JobTier,
    PreemptionOutcome, RECORD_VERSION, RequestId, ShardId,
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

struct BenchCluster {
    nodes: HashMap<NodeId, Arc<ReplicatedShardLog>>,
    _temp_dir: TempDirGuard,
}

impl BenchCluster {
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
        let cluster = Self {
            nodes,
            _temp_dir: temp_dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .expect("leader elected");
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
            if let Some(l) = self
                .nodes
                .iter()
                .filter(|&(&id, n)| Some(id) != exclude && n.is_leader())
                .map(|(_, n)| n)
                .max_by_key(|n| n.leader_term())
                .cloned()
            {
                return Some(l);
            }
            thread::sleep(Duration::from_millis(2));
        }
        None
    }

    fn shutdown_all(&self) {
        for n in self.nodes.values() {
            n.shutdown();
        }
    }
}

impl Drop for BenchCluster {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn run_throughput_trial(
    trial: usize,
    shards: usize,
    durability: WalDurability,
    batch_size: usize,
    concurrency: usize,
    duration_secs: f64,
) {
    let mut clusters = Vec::with_capacity(shards);
    for s in 0..shards {
        clusters.push(Arc::new(BenchCluster::start_3node(
            (s + 1) as ShardId,
            durability,
        )));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let total_batches = Arc::new(AtomicU64::new(0));
    let total_creates = Arc::new(AtomicU64::new(0));
    let total_workers = shards * concurrency;
    let start_barrier = Arc::new(Barrier::new(total_workers + 1));

    let mut handles = Vec::with_capacity(total_workers);
    let mut leaders = Vec::with_capacity(shards);
    for (shard_idx, cluster) in clusters.iter().enumerate() {
        let shard_id = (shard_idx + 1) as ShardId;
        let leader = cluster.current_leader().expect("shard leader");
        leaders.push(Arc::clone(&leader));

        for worker_idx in 0..concurrency {
            let leader_w = Arc::clone(&leader);
            let stop_w = Arc::clone(&stop);
            let batches_w = Arc::clone(&total_batches);
            let creates_w = Arc::clone(&total_creates);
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
                    let _ = leader_w.append_packed_creates_timeout(
                        now,
                        &template,
                        Duration::from_secs(5),
                    );
                }

                barrier_w.wait();
                while !stop_w.load(Ordering::Relaxed) {
                    let now = now_unix_ms();
                    stamp_packed_batch(&mut template, seq, now + 60_000);
                    seq += 1;
                    let t0 = Instant::now();
                    if let Ok(out) = leader_w.append_packed_creates_timeout(
                        now,
                        &template,
                        Duration::from_secs(5),
                    ) {
                        tracker.record(t0.elapsed());
                        batches_w.fetch_add(1, Ordering::Relaxed);
                        creates_w.fetch_add(u64::from(out.created_count), Ordering::Relaxed);
                    }
                }
                tracker
            }));
        }
    }

    let syncs_before: u64 = leaders.iter().map(|l| l.node().wal_sync_count()).sum();
    start_barrier.wait();
    let t_start = Instant::now();
    thread::sleep(Duration::from_secs_f64(duration_secs));
    stop.store(true, Ordering::Release);

    let mut merged = LatencyTracker::default();
    for h in handles {
        merged.extend_from(&h.join().expect("worker clean"));
    }
    let elapsed = t_start.elapsed().as_secs_f64();
    let syncs_after: u64 = leaders.iter().map(|l| l.node().wal_sync_count()).sum();
    let leader_syncs = syncs_after.saturating_sub(syncs_before);

    let batches = total_batches.load(Ordering::Relaxed);
    let creates = total_creates.load(Ordering::Relaxed);
    let creates_per_s = creates as f64 / elapsed;
    let batches_per_s = batches as f64 / elapsed;
    let mb_per_s = (creates as f64 * JobCreateRequest::WIRE_LEN as f64) / (elapsed * 1_000_000.0);
    let (p50_us, p95_us, p99_us, max_us) = merged.summary_us();

    println!(
        "[trial={trial}] BENCH shards={shards} dur={} batch={batch_size} conc={concurrency} secs={elapsed:.3} batches={batches} creates={creates} creates_per_s={creates_per_s:.0} batches_per_s={batches_per_s:.1} mb_per_s={mb_per_s:.1} p50_us={p50_us:.1} p95_us={p95_us:.1} p99_us={p99_us:.1} max_us={max_us:.1} leader_syncs={leader_syncs}",
        durability.as_str()
    );

    for c in &clusters {
        c.shutdown_all();
    }
}

fn run_failover_trial(trial: usize, durability: WalDurability) {
    let cluster = Arc::new(BenchCluster::start_3node(1, durability));
    let initial_leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("initial leader");
    let initial_leader_id = initial_leader.node_id();
    let initial_term = initial_leader.leader_term();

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
                    if let Some(leader) = cluster_c.current_leader() {
                        match leader.append_packed_creates_timeout(
                            now_ms,
                            &packed,
                            Duration::from_millis(350),
                        ) {
                            Ok(outcome) => {
                                retries_c.fetch_add(retries, Ordering::Relaxed);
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
                                    let job_id = match *item {
                                        CreateBatchItem::Created(id)
                                        | CreateBatchItem::Deduplicated(id) => id,
                                        CreateBatchItem::Error(_) => continue,
                                    };
                                    if let Some(prev) = map.insert(*req_id, job_id)
                                        && prev != job_id
                                    {
                                        dup_c.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                break;
                            }
                            Err(RaftError::NotLeader { .. })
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
    initial_leader.kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(initial_leader_id))
        .expect("new leader elected");
    let new_leader_id = new_leader.node_id();
    assert!(new_leader.leader_term() > initial_term);

    thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::Release);
    for h in clients {
        h.join().expect("client clean");
    }

    let target_idx = new_leader.commit_index();
    let sync_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < sync_deadline {
        let all_caught = cluster
            .nodes
            .iter()
            .filter(|&(&id, _)| id != initial_leader_id)
            .all(|(_, n)| n.applied_index() >= target_idx);
        if all_caught {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let acked_snapshot = acked_map.lock().unwrap().clone();
    let leader_sm = new_leader.snapshot_state().expect("leader sm");
    let mut losses = 0usize;
    let mut dup_count = duplicates.load(Ordering::Relaxed) as usize;
    let mut seen_jobs: HashMap<JobId, RequestId> = HashMap::new();
    for (&req_id, &job_id) in &acked_snapshot {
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

    let mut quorum_match = true;
    for (&nid, node) in &cluster.nodes {
        if nid == initial_leader_id || nid == new_leader_id {
            continue;
        }
        let fsm = node.snapshot_state().expect("follower sm");
        if fsm.next_sequence() != leader_sm.next_sequence()
            || fsm.job_count() != leader_sm.job_count()
            || fsm.dedup_len() != leader_sm.dedup_len()
        {
            quorum_match = false;
        }
    }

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
        new_leader.leader_term().0,
        acked_snapshot.len()
    );
    assert_eq!(dup_count, 0, "duplicates must be zero");
    assert_eq!(losses, 0, "losses must be zero");
    assert!(quorum_match, "surviving quorum state must match");
}

fn main() {
    println!("=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===");
    println!("--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---");
    for trial in 1..=3 {
        run_throughput_trial(trial, 1, WalDurability::Fdatasync, 1024, 8, 1.5);
    }

    println!("--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---");
    for trial in 1..=3 {
        run_throughput_trial(trial, 16, WalDurability::InMemory, 1024, 8, 1.5);
    }

    println!("--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---");
    for trial in 1..=3 {
        run_throughput_trial(trial, 16, WalDurability::WriteOnly, 1024, 8, 1.5);
    }

    println!("--- 3-node leader-kill failover wal-fdatasync (3 trials) ---");
    for trial in 1..=3 {
        run_failover_trial(trial, WalDurability::Fdatasync);
    }
}
