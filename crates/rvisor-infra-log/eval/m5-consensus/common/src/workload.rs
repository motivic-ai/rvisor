#![forbid(unsafe_code)]

//! Workload generators, latency histograms, and shared-machine test isolation helpers.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobCreateRequest,
    JobId, JobKind, JobTier, PreemptionOutcome, RECORD_VERSION, RequestId, ShardId,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Current wall-clock timestamp in milliseconds since Unix epoch.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

/// Unique temporary directory (PID + atomic counter) removed automatically on drop.
pub struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    pub fn new(prefix: &str) -> std::io::Result<Self> {
        let pid = std::process::id();
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-spike-{prefix}-{pid}-{seq}"));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Build a packed batch of `batch_size` valid 256-byte `JobCreateRequest` records.
pub fn make_create_batch(
    shard_id: ShardId,
    batch_seq: u64,
    batch_size: usize,
    deadline_unix_ms: u64,
) -> Vec<u8> {
    let (bytes, _) = make_create_batch_with_ids(shard_id, batch_seq, batch_size, deadline_unix_ms);
    bytes
}

/// Build a packed batch of `batch_size` valid 256-byte `JobCreateRequest` records
/// and also return the `RequestId` list for exact end-to-end verification.
pub fn make_create_batch_with_ids(
    shard_id: ShardId,
    batch_seq: u64,
    batch_size: usize,
    deadline_unix_ms: u64,
) -> (Vec<u8>, Vec<RequestId>) {
    let mut buf = Vec::with_capacity(batch_size * JobCreateRequest::WIRE_LEN);
    let mut ids = Vec::with_capacity(batch_size);
    let blob_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let flags = CreateFlags::new(
        CreateMode::Create,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        false,
    );
    let mut manifest = [0u8; 32];
    manifest[0..8].copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes());

    for i in 0..batch_size {
        let mut req_id = [0u8; 16];
        req_id[0..2].copy_from_slice(&shard_id.to_le_bytes());
        req_id[2..10].copy_from_slice(&batch_seq.to_le_bytes());
        req_id[10..14].copy_from_slice(&(i as u32).to_le_bytes());
        req_id[14..16].copy_from_slice(&0xA55Au16.to_le_bytes());

        let req = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag,
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 42 + (i as u64 % 16),
            request_id: req_id,
            manifest_digest: manifest,
            spec_digest: [0u8; 32],
            cpu_millis: 1000,
            memory_mib: 512,
            deadline_unix_ms,
            flags,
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
        let encoded = req.encode().expect("valid JobCreateRequest");
        buf.extend_from_slice(&encoded);
        ids.push(req_id);
    }
    (buf, ids)
}

/// Exact sample-based latency tracker (nanoseconds).
#[derive(Clone, Debug, Default)]
pub struct LatencyTracker {
    samples_ns: Vec<u64>,
}

impl LatencyTracker {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            samples_ns: Vec::with_capacity(cap),
        }
    }

    pub fn record(&mut self, d: Duration) {
        self.samples_ns.push(d.as_nanos() as u64);
    }

    pub fn extend_from(&mut self, other: &LatencyTracker) {
        self.samples_ns.extend_from_slice(&other.samples_ns);
    }

    pub fn len(&self) -> usize {
        self.samples_ns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples_ns.is_empty()
    }

    pub fn summary_us(&mut self) -> (f64, f64, f64, f64) {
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
            self.samples_ns[n - 1] as f64 / 1_000.0,
        )
    }
}

/// Structured result for a single-shard or multi-shard throughput/latency benchmark.
#[derive(Clone, Debug)]
pub struct BenchResult {
    pub arm: String,
    pub shards: usize,
    pub durability: String,
    pub batch_size: usize,
    pub concurrency: usize,
    pub elapsed_secs: f64,
    pub committed_batches: u64,
    pub committed_creates: u64,
    pub creates_per_sec: f64,
    pub batches_per_sec: f64,
    pub payload_mb_per_sec: f64,
    pub p50_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
}

impl BenchResult {
    pub fn print_line(&self) {
        println!(
            "BENCH arm={} shards={} dur={} batch={} conc={} secs={:.3} batches={} creates={} creates_per_s={:.0} batches_per_s={:.1} mb_per_s={:.1} p50_us={:.1} p95_us={:.1} p99_us={:.1} max_us={:.1}",
            self.arm,
            self.shards,
            self.durability,
            self.batch_size,
            self.concurrency,
            self.elapsed_secs,
            self.committed_batches,
            self.committed_creates,
            self.creates_per_sec,
            self.batches_per_sec,
            self.payload_mb_per_sec,
            self.p50_us,
            self.p95_us,
            self.p99_us,
            self.max_us,
        );
    }
}

/// Structured result for the leader-kill failover benchmark.
#[derive(Clone, Debug)]
pub struct FailoverResult {
    pub arm: String,
    pub durability: String,
    pub killed_leader: u64,
    pub new_leader: u64,
    pub failover_ms: f64,
    pub max_client_retry_ms: f64,
    pub total_unique_acked: usize,
    pub client_retries: u64,
    pub duplicates: usize,
    pub losses: usize,
    pub quorum_state_matches: bool,
}

impl FailoverResult {
    pub fn print_line(&self) {
        println!(
            "FAILOVER arm={} dur={} killed={} new_leader={} failover_ms={:.2} max_retry_ms={:.2} acked={} retries={} duplicates={} losses={} quorum_match={}",
            self.arm,
            self.durability,
            self.killed_leader,
            self.new_leader,
            self.failover_ms,
            self.max_client_retry_ms,
            self.total_unique_acked,
            self.client_retries,
            self.duplicates,
            self.losses,
            self.quorum_state_matches,
        );
    }
}

/// Structured result for dynamic membership change (add learner -> promote -> remove voter).
#[derive(Clone, Debug)]
pub struct MembershipResult {
    pub arm: String,
    pub add_learner_ms: f64,
    pub promote_ms: f64,
    pub remove_old_ms: f64,
    pub total_ms: f64,
    pub committed_before: u64,
    pub committed_after: u64,
    pub new_voter_exact_match: bool,
}

impl MembershipResult {
    pub fn print_line(&self) {
        println!(
            "MEMBERSHIP arm={} add_learner_ms={:.2} promote_ms={:.2} remove_old_ms={:.2} total_ms={:.2} before={} after={} match={}",
            self.arm,
            self.add_learner_ms,
            self.promote_ms,
            self.remove_old_ms,
            self.total_ms,
            self.committed_before,
            self.committed_after,
            self.new_voter_exact_match,
        );
    }
}
