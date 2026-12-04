//! Multi-shard deterministic routing and batched leader submission (`rvisor-infra-api` — Package C2).
//!
//! Routing invariants:
//! - **Small tenant (`TenantQuotaMode::HomeShard`)**: all creates are pinned to one
//!   deterministic home shard derived from `tenant_id` via [`home_shard`], making
//!   concurrent-job and memory quotas exact at zero cross-shard coordination cost.
//! - **Large tenant (`TenantQuotaMode::SplitAcrossShards`)**: creates are hashed
//!   deterministically by `(tenant_id, request_id)` across all configured shards so
//!   idempotent retries always land on the exact same shard (zero cross-shard duplicates),
//!   while each shard enforces its equal share of the tenant's quota.
//! - **Resume (`CreateMode::Resume`)**: [`route_resume`] ALWAYS routes to `job_id.shard`
//!   so concurrent resumes of one job serialize on its owning shard.
//!
//! Submission path:
//! - [`MultiShardBackend`] maintains per-shard pooled [`LogClient`] connections plus a
//!   lightweight per-shard batching submitter that coalesces concurrent `AppendCreate`
//!   calls within a configurable batch window into a single pipelined `"RVSC"` wire write,
//!   retrying and redirecting automatically on transient `NotLeader` / `StaleLeaderTerm`
//!   errors.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::{
    ControlMessage, JobSummary, RpcError, WorkerSummary, read_control_frame,
};
use rvisor_infra_log::{
    CreateOutcome, DEFAULT_LOG_TLS_SERVER_NAME, ExitOutcome, JobQueryStatus, JobReadyStatus,
    JobState, LogClient, LogMtlsConnector, MAX_LONG_POLL_WAIT_MS, SharedShardLog,
};
use rvisor_infra_svid::MtlsClientStream;
use rvisor_protocol::{
    BlobId, CreateMode, Digest, ExitRecord, JobCreateRequest, JobId, LeaderTerm, RequestId,
    ShardId, TenantId, WorkerId,
};

use crate::backend::{
    BackendError, JobAndWorkers, check_shard, embedded_job_and_workers, read_job_and_workers,
    read_workers_for_shard,
};

/// Default maximum pooled idle [`LogClient`] connections per shard replica.
pub const MAX_POOLED_SHARD_CLIENTS: usize = 32;

/// Default coalescing window for batched `AppendCreate` submission to a shard leader.
pub const DEFAULT_BATCH_WINDOW: Duration = Duration::from_micros(500);

/// Default maximum number of `AppendCreate` requests coalesced into one pipelined batch.
pub const DEFAULT_MAX_BATCH_SIZE: usize = 64;

/// Default maximum retry attempts on transient `NotLeader` / `StaleLeaderTerm` / transport errors.
pub const DEFAULT_MAX_LEADER_RETRIES: usize = 4;

/// Default base backoff between leader failover retries.
pub const DEFAULT_LEADER_RETRY_BACKOFF: Duration = Duration::from_millis(10);

const WAIT_READY_SLICE_MS: u64 = 500;
const MAX_DYNAMIC_REDIRECT_POOLS: usize = 32;

/// How a tenant's creates are routed across shards and how its quotas are enforced.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum TenantQuotaMode {
    /// Small tenant: pinned to one deterministic home shard derived from `tenant_id`
    /// so concurrent-job and memory quotas are exact at zero cross-shard coordination cost.
    #[default]
    HomeShard,
    /// Large tenant: creates are deterministically hashed by `(tenant_id, request_id)` across
    /// all configured shards so retries always reach the same shard, with quota split evenly
    /// across shards (bounded overshoot).
    SplitAcrossShards,
}

impl TenantQuotaMode {
    /// Lowercase wire / JSON string label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HomeShard => "home_shard",
            Self::SplitAcrossShards => "split_across_shards",
        }
    }

    /// Parse from a case-insensitive API string (`home_shard` | `split_across_shards`).
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "home_shard" | "home-shard" | "small" => Ok(Self::HomeShard),
            "split_across_shards" | "split-across-shards" | "split" | "large" => {
                Ok(Self::SplitAcrossShards)
            }
            other => Err(format!(
                "invalid quota_mode `{other}`: expected `home_shard` or `split_across_shards`"
            )),
        }
    }
}

/// Deterministic, cross-process stable 64-bit hash (FNV-1a + SplitMix64 finalizer)
/// over `tenant_id` alone, used to assign a small tenant's home shard.
pub fn stable_tenant_hash(tenant_id: TenantId) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in tenant_id.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    splitmix64_finalize(h)
}

/// Deterministic, cross-process stable 64-bit hash (FNV-1a + SplitMix64 finalizer)
/// over `(tenant_id, request_id)` — matches `rvisor_infra_log::route_shard` bit-for-bit.
pub fn stable_request_hash(tenant_id: TenantId, request_id: &RequestId) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in tenant_id.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    for &b in request_id {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    splitmix64_finalize(h)
}

#[inline]
const fn splitmix64_finalize(mut h: u64) -> u64 {
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Deterministic home shard index in `0..shard_count` derived solely from `tenant_id`.
///
/// # Panics
/// Panics if `shard_count == 0`.
pub fn home_shard(tenant_id: TenantId, shard_count: u16) -> ShardId {
    assert!(shard_count > 0, "shard_count must be > 0");
    (stable_tenant_hash(tenant_id) % u64::from(shard_count)) as ShardId
}

/// Pure deterministic create-routing function mapping `(tenant_id, request_id)` to a
/// shard slot in `0..shard_count`:
///
/// - [`TenantQuotaMode::HomeShard`]: always returns [`home_shard(tenant_id, shard_count)`].
/// - [`TenantQuotaMode::SplitAcrossShards`]: hashes `(tenant_id, request_id)` deterministically
///   across `0..shard_count` so retries always hit the exact same shard.
///
/// # Panics
/// Panics if `shard_count == 0`.
pub fn route_create(
    tenant_id: TenantId,
    request_id: &RequestId,
    shard_count: u16,
    tenant_quota_mode: TenantQuotaMode,
) -> ShardId {
    assert!(shard_count > 0, "shard_count must be > 0");
    match tenant_quota_mode {
        TenantQuotaMode::HomeShard => home_shard(tenant_id, shard_count),
        TenantQuotaMode::SplitAcrossShards => {
            (stable_request_hash(tenant_id, request_id) % u64::from(shard_count)) as ShardId
        }
    }
}

/// Pure resume-routing function: ALWAYS routes to `job_id.shard` so concurrent
/// resumes of one job serialize on its owning shard.
pub const fn route_resume(job_id: JobId) -> ShardId {
    job_id.shard
}

/// Route a [`JobCreateRequest`] (either `Create` or `Resume`) deterministically.
pub fn route_request(
    request: &JobCreateRequest,
    shard_count: u16,
    tenant_quota_mode: TenantQuotaMode,
) -> ShardId {
    match request.flags.mode() {
        CreateMode::Resume => route_resume(request.job_id),
        CreateMode::Create => route_create(
            request.tenant_id,
            &request.request_id,
            shard_count,
            tenant_quota_mode,
        ),
    }
}

/// Remote endpoint descriptor for one request-log shard (one leader or a replica peer list).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShardEndpoint {
    pub shard_id: ShardId,
    /// Candidate replica addresses for this shard (first entry is the initial leader hint).
    pub addrs: Vec<SocketAddr>,
}

impl ShardEndpoint {
    /// Construct a single-endpoint shard descriptor.
    pub fn single(shard_id: ShardId, addr: SocketAddr) -> Self {
        Self {
            shard_id,
            addrs: vec![addr],
        }
    }

    /// Construct a multi-replica shard descriptor (e.g., 3 Raft peers for leader failover).
    pub fn replicated(shard_id: ShardId, addrs: Vec<SocketAddr>) -> Self {
        Self { shard_id, addrs }
    }
}

/// Configuration for [`MultiShardBackend`].
#[derive(Clone, Debug)]
pub struct MultiShardConfig {
    /// Configured shards and their replica addresses.
    pub shards: Vec<ShardEndpoint>,
    /// Per-RPC connect/read/write timeout.
    pub rpc_timeout: Duration,
    /// Coalescing window for batched `AppendCreate` leader submission (`Duration::ZERO` disables delay).
    pub batch_window: Duration,
    /// Maximum items coalesced into a single pipelined `"RVSC"` batch.
    pub max_batch_size: usize,
    /// Maximum retry attempts on transient `NotLeader` / `StaleLeaderTerm` / transport errors.
    pub max_leader_retries: usize,
    /// Base backoff between retries when rotating or re-probing a shard leader.
    pub retry_backoff: Duration,
    /// Optional base mTLS 1.3 connector for remote log shards. When `Some`, each shard `id`
    /// derives a per-shard [`LogMtlsConnector`] sharing the same rotating leaf and trust-bundle
    /// stores while enforcing `expected_shard = Some(format!("shard-{id}"))`.
    pub log_mtls: Option<Arc<LogMtlsConnector>>,
}

impl MultiShardConfig {
    /// Create a multi-shard configuration with sensible defaults.
    pub fn new(shards: Vec<ShardEndpoint>) -> Self {
        Self {
            shards,
            rpc_timeout: Duration::from_secs(5),
            batch_window: DEFAULT_BATCH_WINDOW,
            max_batch_size: DEFAULT_MAX_BATCH_SIZE,
            max_leader_retries: DEFAULT_MAX_LEADER_RETRIES,
            retry_backoff: DEFAULT_LEADER_RETRY_BACKOFF,
            log_mtls: None,
        }
    }

    /// Enable SPIFFE X.509-SVID mTLS 1.3 on all remote shard connections using `connector`'s
    /// trust domain, region, rotating leaf store, and trust bundle store.
    pub fn with_log_mtls(mut self, connector: Arc<LogMtlsConnector>) -> Self {
        self.log_mtls = Some(connector);
        self
    }

    /// Override the per-RPC timeout.
    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    /// Override the coalescing batch window.
    pub fn with_batch_window(mut self, window: Duration) -> Self {
        self.batch_window = window;
        self
    }

    /// Override the maximum batch size.
    pub fn with_max_batch_size(mut self, max_batch_size: usize) -> Self {
        self.max_batch_size = max_batch_size.max(1);
        self
    }

    /// Override the maximum leader-failover retry count.
    pub fn with_max_leader_retries(mut self, retries: usize) -> Self {
        self.max_leader_retries = retries;
        self
    }

    /// Override the base retry backoff.
    pub fn with_retry_backoff(mut self, backoff: Duration) -> Self {
        self.retry_backoff = backoff;
        self
    }
}

/// Observable per-shard batching and leader-retry counters.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct BatchMetrics {
    pub batches_submitted: u64,
    pub items_submitted: u64,
    pub max_batch_size_observed: usize,
    pub leader_retries: u64,
}

/// Returns `true` if a shard log error message represents a transient leader change
/// (`NotLeader`, `StaleLeaderTerm`, `FutureLeaderTerm`) that is safe to redirect/retry.
pub fn is_transient_leader_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.starts_with("stale leader term:")
        || lower.starts_with("future leader term:")
        || lower.contains("not leader")
        || lower.contains("not_leader")
        || lower.contains("notleader")
        || lower.contains("no leader")
        || lower.contains("leader unavailable")
        || lower.contains("leader changed")
}

/// Parse an optional redirect leader `SocketAddr` from a `NotLeader` error string
/// (supports `leader=<host:port>` or `redirect=<host:port>`).
pub fn extract_redirect_addr(msg: &str) -> Option<SocketAddr> {
    let lower = msg.to_ascii_lowercase();
    for needle in ["redirect=", "leader="] {
        if let Some(pos) = lower.find(needle) {
            let start = pos + needle.len();
            let tail = &msg[start..];
            let token = tail
                .split(|c: char| c.is_ascii_whitespace() || matches!(c, ',' | ';' | ')' | '}'))
                .next()
                .unwrap_or("")
                .trim();
            if let Ok(addr) = token.parse::<SocketAddr>() {
                return Some(addr);
            }
        }
    }
    None
}

/// Connection-pooled remote [`LogClient`] wrapper for a single replica address.
struct ReplicaPool {
    addr: SocketAddr,
    timeout: Duration,
    mtls: Option<Arc<LogMtlsConnector>>,
    idle: Mutex<Vec<LogClient>>,
}

impl ReplicaPool {
    fn new(addr: SocketAddr, timeout: Duration, mtls: Option<Arc<LogMtlsConnector>>) -> Self {
        Self {
            addr,
            timeout,
            mtls,
            idle: Mutex::new(Vec::new()),
        }
    }

    fn take_idle(&self) -> Option<LogClient> {
        let mut guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        guard.pop()
    }

    fn return_idle(&self, client: LogClient) {
        let mut guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < MAX_POOLED_SHARD_CLIENTS {
            guard.push(client);
        }
    }

    fn execute<T, F>(&self, mut op: F) -> Result<T, BackendError>
    where
        F: FnMut(&mut LogClient) -> Result<T, RpcError>,
    {
        if let Some(mut client) = self.take_idle() {
            match op(&mut client) {
                Ok(val) => {
                    self.return_idle(client);
                    return Ok(val);
                }
                Err(err) if is_retryable_stale_rpc(&err) => {
                    // Idle connection closed by peer; fall through to reconnect once.
                }
                Err(err) => {
                    return Err(BackendError::new(format!(
                        "log RPC failed ({}): {err}",
                        self.addr
                    )));
                }
            }
        }

        let mut fresh = match &self.mtls {
            Some(connector) => LogClient::connect_with_mtls(
                self.addr,
                self.timeout,
                connector,
                DEFAULT_LOG_TLS_SERVER_NAME,
            ),
            None => LogClient::connect(self.addr, self.timeout),
        }
        .map_err(|err| {
            BackendError::new(format!("failed to connect to log at {}: {err}", self.addr))
        })?;
        match op(&mut fresh) {
            Ok(val) => {
                self.return_idle(fresh);
                Ok(val)
            }
            Err(err) => Err(BackendError::new(format!(
                "log RPC failed ({}): {err}",
                self.addr
            ))),
        }
    }
}

fn is_retryable_stale_rpc(err: &RpcError) -> bool {
    matches!(
        err,
        RpcError::Io(io_err)
            if matches!(
                io_err.kind(),
                ErrorKind::UnexpectedEof
                    | ErrorKind::BrokenPipe
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
            )
    )
}

/// Replica set for one remote shard with active-leader tracking and automatic failover/redirect.
struct ShardReplicas {
    shard_id: ShardId,
    static_len: usize,
    pools: Mutex<Vec<Arc<ReplicaPool>>>,
    active_leader: AtomicUsize,
    rpc_timeout: Duration,
    max_retries: usize,
    mtls: Option<Arc<LogMtlsConnector>>,
}

impl ShardReplicas {
    fn new(
        shard_id: ShardId,
        addrs: Vec<SocketAddr>,
        rpc_timeout: Duration,
        max_retries: usize,
        mtls: Option<Arc<LogMtlsConnector>>,
    ) -> Self {
        let static_len = addrs.len();
        let pools = addrs
            .into_iter()
            .map(|a| Arc::new(ReplicaPool::new(a, rpc_timeout, mtls.clone())))
            .collect();
        Self {
            shard_id,
            static_len,
            pools: Mutex::new(pools),
            active_leader: AtomicUsize::new(0),
            rpc_timeout,
            max_retries,
            mtls,
        }
    }

    fn current_pool(&self) -> (usize, Arc<ReplicaPool>) {
        let guard = self.pools.lock().unwrap_or_else(|e| e.into_inner());
        let len = guard.len();
        let idx = self.active_leader.load(Ordering::Acquire) % len;
        (idx, Arc::clone(&guard[idx]))
    }

    fn replica_count(&self) -> usize {
        self.pools.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// A read from the first endpoint, refused unless it is still the only one afterwards: every
    /// endpoint answers from its own state, so with several, configured or learned from a
    /// redirect during the read, the answer can be older than one given before.
    fn read_sole_endpoint<T>(
        &self,
        read: impl FnMut(&mut LogClient) -> Result<T, RpcError>,
    ) -> Result<T, BackendError> {
        let first = Arc::clone(&self.pools.lock().unwrap_or_else(|e| e.into_inner())[0]);
        let out = first.execute(read)?;
        if self.replica_count() > 1 {
            return Err(BackendError::new(format!(
                "shard {} has several log endpoints and none serves a linearizable read",
                self.shard_id
            )));
        }
        Ok(out)
    }

    fn rotate_leader(&self, failed_idx: usize) -> SocketAddr {
        let guard = self.pools.lock().unwrap_or_else(|e| e.into_inner());
        let len = guard.len();
        let next = if len > 1 { (failed_idx + 1) % len } else { 0 };
        self.active_leader.store(next, Ordering::Release);
        guard[next].addr
    }

    fn redirect_to(&self, addr: SocketAddr) -> usize {
        let mut guard = self.pools.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.iter().position(|p| p.addr == addr) {
            self.active_leader.store(pos, Ordering::Release);
            return pos;
        }
        let max_total = self.static_len.saturating_add(MAX_DYNAMIC_REDIRECT_POOLS);
        if guard.len() >= max_total && self.static_len < guard.len() {
            // Evict the oldest dynamically discovered redirect target to keep pools bounded.
            guard.remove(self.static_len);
        }
        let pos = guard.len();
        guard.push(Arc::new(ReplicaPool::new(
            addr,
            self.rpc_timeout,
            self.mtls.clone(),
        )));
        self.active_leader.store(pos, Ordering::Release);
        pos
    }

    fn execute_with_failover<T, F>(&self, mut op: F) -> Result<T, BackendError>
    where
        F: FnMut(&mut LogClient) -> Result<T, RpcError>,
    {
        let attempts = self.replica_count().max(1).min(self.max_retries + 1);
        let mut last_err = None;
        for attempt in 0..attempts {
            let (idx, pool) = self.current_pool();
            match pool.execute(&mut op) {
                Ok(val) => return Ok(val),
                Err(err) => {
                    last_err = Some(err);
                    if attempt + 1 < attempts {
                        self.rotate_leader(idx);
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            BackendError::new(format!("shard {} has no reachable replicas", self.shard_id))
        }))
    }
}

type CreateReply = Result<Result<CreateOutcome, String>, BackendError>;

struct PendingSubmit {
    request: JobCreateRequest,
    now_unix_ms: u64,
    slot: Arc<(Mutex<Option<CreateReply>>, Condvar)>,
}

struct BatchQueue {
    items: Vec<PendingSubmit>,
    stop: bool,
}

struct BatchMetricsAtomic {
    batches_submitted: AtomicU64,
    items_submitted: AtomicU64,
    max_batch_size_observed: AtomicUsize,
    leader_retries: AtomicU64,
}

impl BatchMetricsAtomic {
    fn new() -> Self {
        Self {
            batches_submitted: AtomicU64::new(0),
            items_submitted: AtomicU64::new(0),
            max_batch_size_observed: AtomicUsize::new(0),
            leader_retries: AtomicU64::new(0),
        }
    }

    fn record_batch(&self, len: usize) {
        self.batches_submitted.fetch_add(1, Ordering::Relaxed);
        self.items_submitted
            .fetch_add(len as u64, Ordering::Relaxed);
        let mut prev = self.max_batch_size_observed.load(Ordering::Relaxed);
        while len > prev {
            match self.max_batch_size_observed.compare_exchange_weak(
                prev,
                len,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
    }

    fn snapshot(&self) -> BatchMetrics {
        BatchMetrics {
            batches_submitted: self.batches_submitted.load(Ordering::Relaxed),
            items_submitted: self.items_submitted.load(Ordering::Relaxed),
            max_batch_size_observed: self.max_batch_size_observed.load(Ordering::Relaxed),
            leader_retries: self.leader_retries.load(Ordering::Relaxed),
        }
    }
}

enum PipelinedStream {
    Plain(TcpStream),
    Mtls(Box<MtlsClientStream>),
}

impl Read for PipelinedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Mtls(s) => s.read(buf),
        }
    }
}

impl Write for PipelinedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Mtls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Mtls(s) => s.flush(),
        }
    }
}

/// Persistent pipelined TCP/mTLS connection used exclusively by one shard's flusher thread.
struct PipelinedLeaderConn {
    addr: SocketAddr,
    stream: PipelinedStream,
    next_corr_id: u64,
}

impl PipelinedLeaderConn {
    fn connect(
        addr: SocketAddr,
        timeout: Duration,
        mtls: Option<&LogMtlsConnector>,
    ) -> io::Result<Self> {
        let stream = match mtls {
            Some(connector) => {
                let (tls, _peer) = connector
                    .clone()
                    .with_connect_timeout(timeout)
                    .with_handshake_timeout(timeout)
                    .connect_with_server_name(addr, DEFAULT_LOG_TLS_SERVER_NAME)
                    .map_err(|e| io::Error::other(e.to_string()))?;
                let _ = tls.get_ref().set_nodelay(true);
                tls.get_ref().set_read_timeout(Some(timeout))?;
                tls.get_ref().set_write_timeout(Some(timeout))?;
                PipelinedStream::Mtls(Box::new(tls))
            }
            None => {
                let tcp = TcpStream::connect_timeout(&addr, timeout)?;
                let _ = tcp.set_nodelay(true);
                tcp.set_read_timeout(Some(timeout))?;
                tcp.set_write_timeout(Some(timeout))?;
                PipelinedStream::Plain(tcp)
            }
        };
        Ok(Self {
            addr,
            stream,
            next_corr_id: 1,
        })
    }

    fn next_corr(&mut self) -> u64 {
        let id = self.next_corr_id;
        self.next_corr_id = self.next_corr_id.wrapping_add(1).max(1);
        id
    }
}

enum ShardBatchTarget {
    Remote(Arc<ShardReplicas>),
    Embedded(SharedShardLog),
}

/// Per-shard batching submitter with coalescing window and pipelined leader submission.
struct ShardBatcher {
    queue: Arc<(Mutex<BatchQueue>, Condvar)>,
    metrics: Arc<BatchMetricsAtomic>,
    flusher: Mutex<Option<JoinHandle<()>>>,
}

impl ShardBatcher {
    fn start(
        shard_id: ShardId,
        target: ShardBatchTarget,
        batch_window: Duration,
        max_batch_size: usize,
        max_leader_retries: usize,
        retry_backoff: Duration,
    ) -> Result<Self, BackendError> {
        let queue = Arc::new((
            Mutex::new(BatchQueue {
                items: Vec::new(),
                stop: false,
            }),
            Condvar::new(),
        ));
        let metrics = Arc::new(BatchMetricsAtomic::new());

        let q_clone = Arc::clone(&queue);
        let m_clone = Arc::clone(&metrics);
        let max_batch = max_batch_size.max(1);

        let handle = thread::Builder::new()
            .name(format!("rvisor-api-batch-s{shard_id}"))
            .spawn(move || {
                flusher_loop(
                    q_clone,
                    m_clone,
                    target,
                    batch_window,
                    max_batch,
                    max_leader_retries,
                    retry_backoff,
                );
            })
            .map_err(|e| {
                BackendError::new(format!(
                    "failed to spawn batcher thread for shard {shard_id}: {e}"
                ))
            })?;

        Ok(Self {
            queue,
            metrics,
            flusher: Mutex::new(Some(handle)),
        })
    }

    fn submit(&self, request: JobCreateRequest, now_unix_ms: u64) -> CreateReply {
        let slot = Arc::new((Mutex::new(None), Condvar::new()));
        {
            let (lock, cv) = &*self.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.stop {
                return Err(BackendError::new("shard batcher is shutting down"));
            }
            q.items.push(PendingSubmit {
                request,
                now_unix_ms,
                slot: Arc::clone(&slot),
            });
            cv.notify_one();
        }

        let (res_lock, res_cv) = &*slot;
        let mut guard = res_lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = res_cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard
            .take()
            .unwrap_or_else(|| Err(BackendError::new("missing batcher reply")))
    }

    fn metrics(&self) -> BatchMetrics {
        self.metrics.snapshot()
    }

    fn signal_stop(&self) {
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.stop = true;
        for item in q.items.drain(..) {
            complete_submit(item, Err(BackendError::new("shard batcher stopped")));
        }
        cv.notify_all();
    }

    fn join(&self) {
        if let Some(handle) = self
            .flusher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }

    fn shutdown(&self) {
        self.signal_stop();
        self.join();
    }
}

impl Drop for ShardBatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn complete_submit(item: PendingSubmit, reply: CreateReply) {
    let (lock, cv) = &*item.slot;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(reply);
    cv.notify_one();
}

fn is_queue_stopped(queue: &(Mutex<BatchQueue>, Condvar)) -> bool {
    let (lock, _) = queue;
    lock.lock().unwrap_or_else(|e| e.into_inner()).stop
}

fn wait_backoff_or_stop(
    queue: &(Mutex<BatchQueue>, Condvar),
    base: Duration,
    attempt: usize,
) -> bool {
    if base.is_zero() {
        return is_queue_stopped(queue);
    }
    let factor = 1u32
        .checked_shl((attempt.saturating_sub(1)).min(4) as u32)
        .unwrap_or(16);
    let delay = base.saturating_mul(factor).min(Duration::from_millis(250));
    let deadline = Instant::now() + delay;
    let (lock, cv) = queue;
    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !q.stop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let (next_q, res) = cv
            .wait_timeout(q, deadline.saturating_duration_since(now))
            .unwrap_or_else(|e| e.into_inner());
        q = next_q;
        if res.timed_out() {
            break;
        }
    }
    q.stop
}

fn is_stale_io_kind(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::UnexpectedEof
            | ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
    )
}

fn flusher_loop(
    queue: Arc<(Mutex<BatchQueue>, Condvar)>,
    metrics: Arc<BatchMetricsAtomic>,
    target: ShardBatchTarget,
    batch_window: Duration,
    max_batch_size: usize,
    max_leader_retries: usize,
    retry_backoff: Duration,
) {
    let mut conn: Option<PipelinedLeaderConn> = None;

    loop {
        let batch = {
            let (lock, cv) = &*queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            while q.items.is_empty() && !q.stop {
                q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            if q.items.is_empty() && q.stop {
                break;
            }
            if !batch_window.is_zero() && q.items.len() < max_batch_size && !q.stop {
                let deadline = Instant::now() + batch_window;
                while q.items.len() < max_batch_size && !q.stop {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (next_q, wait_res) = cv
                        .wait_timeout(q, deadline.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    q = next_q;
                    if wait_res.timed_out() {
                        break;
                    }
                }
            }
            let take = q.items.len().min(max_batch_size);
            q.items.drain(..take).collect::<Vec<_>>()
        };

        if batch.is_empty() {
            continue;
        }
        metrics.record_batch(batch.len());

        match &target {
            ShardBatchTarget::Embedded(shared) => {
                for item in batch {
                    let res = Ok(shared
                        .append_create(None, item.request, item.now_unix_ms)
                        .map_err(|e| e.to_string()));
                    complete_submit(item, res);
                }
            }
            ShardBatchTarget::Remote(replicas) => {
                flush_remote_batch(
                    batch,
                    &queue,
                    replicas,
                    &mut conn,
                    &metrics,
                    max_leader_retries,
                    retry_backoff,
                );
            }
        }
    }
}

fn flush_remote_batch(
    mut pending: Vec<PendingSubmit>,
    queue: &(Mutex<BatchQueue>, Condvar),
    replicas: &ShardReplicas,
    conn_slot: &mut Option<PipelinedLeaderConn>,
    metrics: &BatchMetricsAtomic,
    max_leader_retries: usize,
    retry_backoff: Duration,
) {
    let mut attempt = 0usize;
    let mut stale_reconnected = false;
    while !pending.is_empty() {
        if is_queue_stopped(queue) {
            for item in pending.drain(..) {
                complete_submit(item, Err(BackendError::new("shard batcher stopped")));
            }
            return;
        }

        let (leader_idx, pool) = replicas.current_pool();
        let target_addr = pool.addr;

        // Ensure persistent pipelined TCP stream matches the current leader address.
        let need_reconnect = conn_slot.as_ref().is_none_or(|c| c.addr != target_addr);
        let reused_conn = !need_reconnect;
        if need_reconnect {
            *conn_slot = None;
            match PipelinedLeaderConn::connect(
                target_addr,
                replicas.rpc_timeout,
                replicas.mtls.as_deref(),
            ) {
                Ok(c) => *conn_slot = Some(c),
                Err(io_err) => {
                    if attempt < max_leader_retries && !is_queue_stopped(queue) {
                        attempt += 1;
                        metrics.leader_retries.fetch_add(1, Ordering::Relaxed);
                        replicas.rotate_leader(leader_idx);
                        if wait_backoff_or_stop(queue, retry_backoff, attempt) {
                            for item in pending.drain(..) {
                                complete_submit(
                                    item,
                                    Err(BackendError::new("shard batcher stopped")),
                                );
                            }
                            return;
                        }
                        continue;
                    }
                    let err_msg = format!(
                        "failed to connect to shard {} leader at {}: {io_err}",
                        replicas.shard_id, target_addr
                    );
                    for item in pending.drain(..) {
                        complete_submit(item, Err(BackendError::new(err_msg.clone())));
                    }
                    return;
                }
            }
        }

        let conn = conn_slot.as_mut().expect("connected above");
        let mut wire_buf = Vec::with_capacity(pending.len() * 240);
        let mut corr_ids = Vec::with_capacity(pending.len());
        let mut encode_err: Option<String> = None;

        for item in &pending {
            let corr = conn.next_corr();
            corr_ids.push(corr);
            let msg = ControlMessage::AppendCreate {
                leader_term: None,
                request: item.request,
                now_unix_ms: item.now_unix_ms,
            };
            match msg.encode_frame(corr) {
                Ok(frame) => wire_buf.extend_from_slice(&frame),
                Err(e) => {
                    encode_err = Some(format!("failed to encode AppendCreate frame: {e}"));
                    break;
                }
            }
        }

        if let Some(msg) = encode_err {
            for item in pending.drain(..) {
                complete_submit(item, Err(BackendError::new(msg.clone())));
            }
            return;
        }

        if let Err(io_err) = write_all_retry(&mut conn.stream, &wire_buf) {
            *conn_slot = None;
            // Reconnect once immediately to the same leader if a reused idle connection was closed.
            if reused_conn && !stale_reconnected && is_stale_io_kind(io_err.kind()) {
                stale_reconnected = true;
                continue;
            }
            if attempt < max_leader_retries && !is_queue_stopped(queue) {
                attempt += 1;
                metrics.leader_retries.fetch_add(1, Ordering::Relaxed);
                replicas.rotate_leader(leader_idx);
                if wait_backoff_or_stop(queue, retry_backoff, attempt) {
                    for item in pending.drain(..) {
                        complete_submit(item, Err(BackendError::new("shard batcher stopped")));
                    }
                    return;
                }
                continue;
            }
            let err_msg = format!("log batch write failed ({target_addr}): {io_err}");
            for item in pending.drain(..) {
                complete_submit(item, Err(BackendError::new(err_msg.clone())));
            }
            return;
        }

        // Read correlated replies in FIFO order; any mid-batch I/O error or transient
        // leader rejection collects unfinished items for idempotent retry.
        let mut retry_next: Vec<PendingSubmit> = Vec::new();
        let mut redirect_hint: Option<SocketAddr> = None;
        let mut saw_transport_err: Option<String> = None;
        let mut saw_stale_first_read = false;
        let mut read_index = 0usize;

        let mut iter = pending.into_iter().zip(corr_ids);
        while let Some((item, expected_corr)) = iter.next() {
            match read_control_frame(&mut conn.stream) {
                Ok((hdr, reply_msg)) => {
                    read_index += 1;
                    if hdr.correlation_id != expected_corr {
                        saw_transport_err = Some(format!(
                            "correlation_id mismatch from {target_addr}: expected {expected_corr}, got {}",
                            hdr.correlation_id
                        ));
                        retry_next.push(item);
                        for (rem, _) in iter {
                            retry_next.push(rem);
                        }
                        break;
                    }
                    match reply_msg {
                        ControlMessage::AppendCreateReply {
                            outcome: Some(out),
                            error: None,
                        } => {
                            complete_submit(item, Ok(Ok(out)));
                        }
                        ControlMessage::AppendCreateReply {
                            outcome: None,
                            error: Some(err_str),
                        } => {
                            if is_transient_leader_error(&err_str) && attempt < max_leader_retries {
                                if redirect_hint.is_none() {
                                    redirect_hint = extract_redirect_addr(&err_str);
                                }
                                retry_next.push(item);
                            } else {
                                complete_submit(item, Ok(Err(err_str)));
                            }
                        }
                        other => {
                            saw_transport_err = Some(format!(
                                "unexpected reply to AppendCreate from {target_addr}: {other:?}"
                            ));
                            retry_next.push(item);
                            for (rem, _) in iter {
                                retry_next.push(rem);
                            }
                            break;
                        }
                    }
                }
                Err(rpc_err) => {
                    if read_index == 0
                        && reused_conn
                        && !stale_reconnected
                        && is_retryable_stale_rpc(&rpc_err)
                    {
                        saw_stale_first_read = true;
                    }
                    saw_transport_err =
                        Some(format!("log batch read failed ({target_addr}): {rpc_err}"));
                    retry_next.push(item);
                    for (rem, _) in iter {
                        retry_next.push(rem);
                    }
                    break;
                }
            }
        }

        if saw_transport_err.is_some() {
            *conn_slot = None;
        }

        if retry_next.is_empty() {
            return;
        }

        // Reconnect once immediately to the same leader if a reused idle connection yielded
        // EOF/reset on the very first reply read, even when max_leader_retries == 0.
        if saw_stale_first_read {
            stale_reconnected = true;
            pending = retry_next;
            continue;
        }

        if attempt < max_leader_retries && !is_queue_stopped(queue) {
            attempt += 1;
            metrics.leader_retries.fetch_add(1, Ordering::Relaxed);
            if let Some(hint) = redirect_hint {
                replicas.redirect_to(hint);
                *conn_slot = None;
            } else {
                replicas.rotate_leader(leader_idx);
                if replicas.replica_count() > 1 {
                    *conn_slot = None;
                }
            }
            if wait_backoff_or_stop(queue, retry_backoff, attempt) {
                for item in retry_next {
                    complete_submit(item, Err(BackendError::new("shard batcher stopped")));
                }
                return;
            }
            pending = retry_next;
        } else {
            let final_err = saw_transport_err.unwrap_or_else(|| {
                format!(
                    "shard {} leader unavailable after {} retries",
                    replicas.shard_id, max_leader_retries
                )
            });
            for item in retry_next {
                complete_submit(item, Err(BackendError::new(final_err.clone())));
            }
            return;
        }
    }
}

fn write_all_retry<W: Write>(writer: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write pipelined batch frame",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    loop {
        match writer.flush() {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

enum ShardClientKind {
    Remote(Arc<ShardReplicas>),
    Embedded(SharedShardLog),
}

struct ShardHandle {
    client: ShardClientKind,
    batcher: ShardBatcher,
}

impl ShardHandle {
    fn ping(&self) -> Result<(ShardId, LeaderTerm, u64), BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => r.execute_with_failover(LogClient::ping),
            ShardClientKind::Embedded(s) => Ok(s.ping()),
        }
    }

    fn query_job(&self, job_id: JobId) -> Result<JobQueryStatus, BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => r.execute_with_failover(|c| c.query_job(job_id)),
            ShardClientKind::Embedded(s) => Ok(s.query_job(job_id)),
        }
    }

    fn append_exit_with_result(
        &self,
        term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<Result<ExitOutcome, String>, BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => {
                r.execute_with_failover(|c| c.append_exit_with_result(term, record, result))
            }
            ShardClientKind::Embedded(s) => Ok(s
                .append_exit_with_result(term, record, result)
                .map_err(|e| e.to_string())),
        }
    }

    fn record_manifest_owner(
        &self,
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    ) -> Result<Result<(), String>, BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => r.execute_with_failover(|c| {
                c.record_manifest_owner(job_id, manifest, capture_incarnation)
            }),
            ShardClientKind::Embedded(s) => Ok(s
                .record_manifest_owner(job_id, manifest, capture_incarnation)
                .map_err(|e| e.to_string())),
        }
    }

    fn manifest_owned(&self, tenant_id: TenantId, manifest: Digest) -> Result<bool, BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => {
                r.execute_with_failover(|c| c.manifest_owned(tenant_id, manifest))
            }
            ShardClientKind::Embedded(s) => Ok(s.manifest_owned(tenant_id, &manifest)),
        }
    }

    fn remove_manifest_owner(
        &self,
        tenant_id: TenantId,
        manifest: Digest,
    ) -> Result<Result<bool, String>, BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => {
                r.execute_with_failover(|c| c.remove_manifest_owner(tenant_id, manifest))
            }
            ShardClientKind::Embedded(s) => Ok(s
                .remove_manifest_owner(tenant_id, manifest)
                .map_err(|e| e.to_string())),
        }
    }

    fn shard_capabilities(&self) -> Result<rvisor_infra_log::ShardCapabilities, BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => {
                r.execute_with_failover(LogClient::get_shard_capabilities)
            }
            ShardClientKind::Embedded(s) => Ok(s.capabilities()),
        }
    }

    fn wait_ready_once(&self, job_id: JobId, wait_ms: u64) -> Result<JobReadyStatus, BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => {
                r.execute_with_failover(|c| c.wait_ready(job_id, wait_ms))
            }
            ShardClientKind::Embedded(s) => Ok(s.wait_ready(job_id, wait_ms)),
        }
    }

    fn list_jobs(&self) -> Result<Vec<JobSummary>, BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => r.execute_with_failover(LogClient::list_jobs),
            ShardClientKind::Embedded(s) => Ok(s.list_jobs()),
        }
    }

    fn list_workers(&self, shard_id: ShardId) -> Result<Vec<WorkerSummary>, BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => {
                r.execute_with_failover(|c| read_workers_for_shard(c, shard_id))
            }
            ShardClientKind::Embedded(s) => {
                check_shard(s.ping().0, shard_id).map_err(|e| BackendError::new(e.to_string()))?;
                Ok(s.list_workers())
            }
        }
    }

    fn all_workers(&self) -> Result<Vec<WorkerSummary>, BackendError> {
        match &self.client {
            ShardClientKind::Remote(r) => r.execute_with_failover(LogClient::list_workers),
            ShardClientKind::Embedded(s) => Ok(s.list_workers()),
        }
    }
}

/// Multi-shard request-log backend with deterministic routing, per-shard pooled
/// `LogClient`s, batched leader submission, and transient leader-error retry/redirect.
pub struct MultiShardBackend {
    ordered_ids: Vec<ShardId>,
    shards: BTreeMap<ShardId, ShardHandle>,
}

impl MultiShardBackend {
    /// Construct a remote multi-shard backend from [`MultiShardConfig`].
    pub fn from_remote(config: MultiShardConfig) -> Result<Self, BackendError> {
        if config.shards.is_empty() {
            return Err(BackendError::new(
                "multi-shard configuration must specify at least one shard",
            ));
        }

        let mut shards = BTreeMap::new();
        for ep in config.shards {
            if ep.addrs.is_empty() {
                return Err(BackendError::new(format!(
                    "shard {} has no replica addresses",
                    ep.shard_id
                )));
            }
            if shards.contains_key(&ep.shard_id) {
                return Err(BackendError::new(format!(
                    "duplicate shard id {}",
                    ep.shard_id
                )));
            }
            let shard_mtls = match &config.log_mtls {
                Some(base) => {
                    let expected_shard = format!("shard-{}", ep.shard_id);
                    let conn = LogMtlsConnector::from_rotating_stores(
                        base.trust_domain(),
                        base.region(),
                        Some(expected_shard),
                        Arc::clone(base.resolver()),
                        base.trust_bundle().clone(),
                    )
                    .map_err(|e| {
                        BackendError::new(format!(
                            "failed to configure mTLS for shard {}: {e}",
                            ep.shard_id
                        ))
                    })?;
                    Some(Arc::new(conn))
                }
                None => None,
            };
            let replicas = Arc::new(ShardReplicas::new(
                ep.shard_id,
                ep.addrs,
                config.rpc_timeout,
                config.max_leader_retries,
                shard_mtls,
            ));
            let batcher = ShardBatcher::start(
                ep.shard_id,
                ShardBatchTarget::Remote(Arc::clone(&replicas)),
                config.batch_window,
                config.max_batch_size,
                config.max_leader_retries,
                config.retry_backoff,
            )?;
            shards.insert(
                ep.shard_id,
                ShardHandle {
                    client: ShardClientKind::Remote(replicas),
                    batcher,
                },
            );
        }

        let ordered_ids: Vec<ShardId> = shards.keys().copied().collect();
        Ok(Self {
            ordered_ids,
            shards,
        })
    }

    /// Construct an in-process embedded multi-shard backend (useful for fast deterministic tests).
    pub fn from_embedded(
        entries: Vec<(ShardId, SharedShardLog)>,
        batch_window: Duration,
    ) -> Result<Self, BackendError> {
        if entries.is_empty() {
            return Err(BackendError::new(
                "embedded multi-shard backend requires at least one shard",
            ));
        }

        let mut shards = BTreeMap::new();
        for (shard_id, shared) in entries {
            if shards.contains_key(&shard_id) {
                return Err(BackendError::new(format!("duplicate shard id {shard_id}")));
            }
            let batcher = ShardBatcher::start(
                shard_id,
                ShardBatchTarget::Embedded(shared.clone()),
                batch_window,
                DEFAULT_MAX_BATCH_SIZE,
                0,
                Duration::ZERO,
            )?;
            shards.insert(
                shard_id,
                ShardHandle {
                    client: ShardClientKind::Embedded(shared),
                    batcher,
                },
            );
        }

        let ordered_ids: Vec<ShardId> = shards.keys().copied().collect();
        Ok(Self {
            ordered_ids,
            shards,
        })
    }

    /// Sorted list of configured shard IDs.
    pub fn shard_ids(&self) -> &[ShardId] {
        &self.ordered_ids
    }

    /// Number of configured shards.
    pub fn shard_count(&self) -> u16 {
        u16::try_from(self.ordered_ids.len()).unwrap_or(u16::MAX)
    }

    /// Map a logical create route slot to a configured [`ShardId`].
    ///
    /// When shards are standard `0..N`, this returns the exact slot index as `ShardId`.
    pub fn resolve_create_shard(
        &self,
        tenant_id: TenantId,
        request_id: &RequestId,
        quota_mode: TenantQuotaMode,
    ) -> ShardId {
        let count = self.shard_count();
        let slot = route_create(tenant_id, request_id, count, quota_mode) as usize;
        self.ordered_ids[slot]
    }

    /// Resolve the owning shard for a create or resume request.
    pub fn resolve_request_shard(
        &self,
        request: &JobCreateRequest,
        quota_mode: TenantQuotaMode,
    ) -> ShardId {
        match request.flags.mode() {
            CreateMode::Resume => route_resume(request.job_id),
            CreateMode::Create => {
                self.resolve_create_shard(request.tenant_id, &request.request_id, quota_mode)
            }
        }
    }

    /// Submit a create or resume request to a specific shard through its batching leader submitter.
    pub fn append_create_to_shard(
        &self,
        shard_id: ShardId,
        request: JobCreateRequest,
        now_unix_ms: u64,
    ) -> CreateReply {
        let Some(handle) = self.shards.get(&shard_id) else {
            return Ok(Err(format!(
                "job {} not found",
                JobId::new(shard_id, request.job_id.sequence)
            )));
        };
        handle.batcher.submit(request, now_unix_ms)
    }

    /// Route and submit a create or resume request automatically according to `quota_mode`.
    pub fn append_create_routed(
        &self,
        request: JobCreateRequest,
        now_unix_ms: u64,
        quota_mode: TenantQuotaMode,
    ) -> CreateReply {
        let target_shard = self.resolve_request_shard(&request, quota_mode);
        self.append_create_to_shard(target_shard, request, now_unix_ms)
    }

    /// Ping a specific shard to retrieve its `(shard_id, leader_term, log_index)`.
    pub fn ping_shard(
        &self,
        shard_id: ShardId,
    ) -> Result<(ShardId, LeaderTerm, u64), BackendError> {
        let handle = self
            .shards
            .get(&shard_id)
            .ok_or_else(|| BackendError::new(format!("unknown shard {shard_id}")))?;
        handle.ping()
    }

    /// Query full status of `job_id` directly on `job_id.shard`.
    ///
    /// Returns `found: false` if `job_id.shard` is not configured.
    pub fn query_job(&self, job_id: JobId) -> Result<JobQueryStatus, BackendError> {
        let Some(handle) = self.shards.get(&job_id.shard) else {
            return Ok(not_found_query_status(job_id));
        };
        handle.query_job(job_id)
    }

    /// The job and its shard's workers for the locations route, from the shard's one log.
    /// Refused for a shard with several log endpoints until the log serves linearizable reads,
    /// and for a shard that is not configured.
    pub(crate) fn job_and_workers(&self, job_id: JobId) -> Result<JobAndWorkers, BackendError> {
        let shard = job_id.shard;
        let handle = self
            .shards
            .get(&shard)
            .ok_or_else(|| BackendError::new(format!("unknown shard {shard}")))?;
        match &handle.client {
            ShardClientKind::Embedded(log) => embedded_job_and_workers(log, job_id),
            ShardClientKind::Remote(replicas) => {
                replicas.read_sole_endpoint(|c| read_job_and_workers(c, job_id))
            }
        }
    }

    /// Commit an exit on `record.job_id.shard` under `term`.
    pub fn append_exit(
        &self,
        term: LeaderTerm,
        record: ExitRecord,
    ) -> Result<Result<ExitOutcome, String>, BackendError> {
        self.append_exit_with_result(term, record, None)
    }

    /// Commit an exit together with an optional result blob on `record.job_id.shard` under `term`.
    pub fn append_exit_with_result(
        &self,
        term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<Result<ExitOutcome, String>, BackendError> {
        let handle = self
            .shards
            .get(&record.job_id.shard)
            .ok_or_else(|| BackendError::new(format!("unknown shard {}", record.job_id.shard)))?;
        handle.append_exit_with_result(term, record, result)
    }

    /// Record `manifest` as a snapshot of `job_id` on the job's shard.
    pub fn record_manifest_owner(
        &self,
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    ) -> Result<Result<(), String>, BackendError> {
        let handle = self
            .shards
            .get(&job_id.shard)
            .ok_or_else(|| BackendError::new(format!("unknown shard {}", job_id.shard)))?;
        handle.record_manifest_owner(job_id, manifest, capture_incarnation)
    }

    /// Whether any shard records `manifest` as a snapshot of one of `tenant_id`'s jobs.
    /// A miss is only reported when every shard answered.
    pub fn manifest_owned(
        &self,
        tenant_id: TenantId,
        manifest: Digest,
    ) -> Result<bool, BackendError> {
        let mut failed = None;
        for handle in self.shards.values() {
            match handle.manifest_owned(tenant_id, manifest) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(err) => failed = Some(err),
            }
        }
        failed.map_or(Ok(false), Err)
    }

    /// Remove `(tenant_id, manifest)` ownership across all shards and clear `last_snapshot` on
    /// matching jobs belonging to `tenant_id`. Returns `Ok(Ok(true))` if any shard removed an
    /// owner record; a miss (`Ok(Ok(false))`) is only reported when every shard answered cleanly.
    pub fn remove_manifest_owner(
        &self,
        tenant_id: TenantId,
        manifest: Digest,
    ) -> Result<Result<bool, String>, BackendError> {
        let mut removed_any = false;
        let mut first_backend_err = None;
        let mut first_log_err = None;
        for handle in self.shards.values() {
            match handle.remove_manifest_owner(tenant_id, manifest) {
                Ok(Ok(true)) => removed_any = true,
                Ok(Ok(false)) => {}
                Ok(Err(msg)) => {
                    if first_log_err.is_none() {
                        first_log_err = Some(msg);
                    }
                }
                Err(err) => {
                    if first_backend_err.is_none() {
                        first_backend_err = Some(err);
                    }
                }
            }
        }
        if removed_any {
            Ok(Ok(true))
        } else if let Some(err) = first_backend_err {
            Err(err)
        } else if let Some(msg) = first_log_err {
            Ok(Err(msg))
        } else {
            Ok(Ok(false))
        }
    }

    /// Query `shard_id`'s supported and effective state-machine versions.
    pub fn shard_capabilities(
        &self,
        shard_id: ShardId,
    ) -> Result<rvisor_infra_log::ShardCapabilities, BackendError> {
        let handle = self
            .shards
            .get(&shard_id)
            .ok_or_else(|| BackendError::new(format!("unknown shard {shard_id}")))?;
        handle.shard_capabilities()
    }

    /// Perform one bounded `WaitReady` RPC on `job_id.shard`.
    pub fn wait_ready_once(
        &self,
        job_id: JobId,
        wait_ms: u64,
    ) -> Result<JobReadyStatus, BackendError> {
        let Some(handle) = self.shards.get(&job_id.shard) else {
            return Ok(not_found_ready_status(job_id));
        };
        handle.wait_ready_once(job_id, wait_ms)
    }

    /// Wait up to `wait_ms` (clamped to [`MAX_LONG_POLL_WAIT_MS`]) on `job_id.shard`.
    pub fn wait_ready(
        &self,
        job_id: JobId,
        wait_ms: u64,
        stop: &AtomicBool,
    ) -> Result<JobReadyStatus, BackendError> {
        let clamped_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        if clamped_ms == 0 {
            return self.wait_ready_once(job_id, 0);
        }

        let deadline = Instant::now() + Duration::from_millis(clamped_ms);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            let slice_ms = remaining_ms.clamp(1, WAIT_READY_SLICE_MS);
            let st = self.wait_ready_once(job_id, slice_ms)?;
            if is_ready_wait_terminal(&st)
                || stop.load(Ordering::Acquire)
                || Instant::now() >= deadline
            {
                return Ok(st);
            }
        }
    }

    /// List all jobs tracked by a single shard.
    pub fn list_jobs_for_shard(&self, shard_id: ShardId) -> Result<Vec<JobSummary>, BackendError> {
        let handle = self
            .shards
            .get(&shard_id)
            .ok_or_else(|| BackendError::new(format!("unknown shard {shard_id}")))?;
        handle.list_jobs()
    }

    /// Aggregate job summaries across all configured shards, sorted by [`JobId`].
    pub fn list_jobs(&self) -> Result<Vec<JobSummary>, BackendError> {
        let mut all = Vec::new();
        for handle in self.shards.values() {
            let mut shard_jobs = handle.list_jobs()?;
            all.append(&mut shard_jobs);
        }
        all.sort_unstable_by_key(|j| j.job_id);
        Ok(all)
    }

    /// List workers known to a specific shard.
    pub fn list_workers_for_shard(
        &self,
        shard_id: ShardId,
    ) -> Result<Vec<WorkerSummary>, BackendError> {
        let handle = self
            .shards
            .get(&shard_id)
            .ok_or_else(|| BackendError::new(format!("unknown shard {shard_id}")))?;
        handle.list_workers(shard_id)
    }

    /// Aggregate and deduplicate workers across all configured shards, preferring the
    /// highest `lease_term` entry per [`WorkerId`].
    pub fn list_workers(&self) -> Result<Vec<WorkerSummary>, BackendError> {
        let mut by_id: BTreeMap<WorkerId, WorkerSummary> = BTreeMap::new();
        for handle in self.shards.values() {
            for w in handle.all_workers()? {
                match by_id.get(&w.worker_id) {
                    Some(existing) if existing.lease_term > w.lease_term => {}
                    _ => {
                        by_id.insert(w.worker_id, w);
                    }
                }
            }
        }
        Ok(by_id.into_values().collect())
    }

    /// Inspect batching and retry metrics for `shard_id`.
    pub fn batch_metrics(&self, shard_id: ShardId) -> Option<BatchMetrics> {
        self.shards.get(&shard_id).map(|h| h.batcher.metrics())
    }

    /// Explicitly shut down all per-shard batcher threads (signals stop across all
    /// shards first so every flusher wakes concurrently before joining).
    pub fn shutdown(&self) {
        for handle in self.shards.values() {
            handle.batcher.signal_stop();
        }
        for handle in self.shards.values() {
            handle.batcher.join();
        }
    }
}

impl Drop for MultiShardBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn is_ready_wait_terminal(st: &JobReadyStatus) -> bool {
    !st.found
        || st.ready
        || st.state == JobState::Exited
        || st.failed_code != 0
        || !st.failed_message.is_empty()
}

fn not_found_query_status(job_id: JobId) -> JobQueryStatus {
    JobQueryStatus {
        found: false,
        job_id,
        state: JobState::Pending,
        create_request: None,
        placement: None,
        ready: false,
        control_endpoint: String::new(),
        failed_code: 0,
        failed_message: String::new(),
        exit: None,
        exit_count: 0,
        last_snapshot: None,
        last_snapshot_incarnation: 0,
        incarnation: 0,
        result: None,
    }
}

fn not_found_ready_status(job_id: JobId) -> JobReadyStatus {
    JobReadyStatus {
        found: false,
        job_id,
        state: JobState::Pending,
        placement: None,
        ready: false,
        control_endpoint: String::new(),
        failed_code: 0,
        failed_message: String::new(),
        exit: None,
        exit_count: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_infra_log::{LogServer, ShardLog};
    use rvisor_protocol::{
        AffinityHint, BlobClass, BlobTag, CreateFlags, HashAlgorithm, JobKind, JobTier,
        PreemptionOutcome, RECORD_VERSION,
    };
    use std::collections::HashSet;

    fn dummy_create(tenant_id: TenantId, req_byte: u8) -> JobCreateRequest {
        let mut req_id = [0u8; 16];
        req_id[0] = req_byte;
        req_id[15] = req_byte.wrapping_mul(17);
        JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 0,
            tenant_id,
            request_id: req_id,
            manifest_digest: [0u8; 32],
            spec_digest: [0xaa; 32],
            cpu_millis: 1000,
            memory_mib: 512,
            deadline_unix_ms: u64::MAX,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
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

    #[test]
    fn small_tenant_pinned_to_home_shard_and_large_tenant_splits_deterministically() {
        let shard_count = 8;
        let expected_home = home_shard(42, shard_count);

        // Small tenant: every distinct request_id lands on exact same home shard.
        for i in 0..=255u8 {
            let req = dummy_create(42, i);
            assert_eq!(
                route_create(42, &req.request_id, shard_count, TenantQuotaMode::HomeShard),
                expected_home
            );
        }

        // Large tenant: distributes across multiple shards and matches rvisor_infra_log::route_shard.
        let mut seen_shards = HashSet::new();
        for i in 0..=255u8 {
            let req = dummy_create(99, i);
            let s1 = route_create(
                99,
                &req.request_id,
                shard_count,
                TenantQuotaMode::SplitAcrossShards,
            );
            let s2 = route_create(
                99,
                &req.request_id,
                shard_count,
                TenantQuotaMode::SplitAcrossShards,
            );
            assert_eq!(s1, s2, "retry must land on exact same shard");
            assert_eq!(s1, rvisor_infra_log::route_shard(&req, shard_count));
            seen_shards.insert(s1);
        }
        assert!(
            seen_shards.len() >= 6,
            "expected SplitAcrossShards to spread across shards, got {:?}",
            seen_shards
        );

        // Resume always pins to job_id.shard regardless of tenant or request_id.
        let job_id = JobId::new(5, 12345);
        assert_eq!(route_resume(job_id), 5);
        let mut resume_req = dummy_create(42, 7);
        resume_req.flags = CreateFlags::new(
            CreateMode::Resume,
            JobTier::Spot,
            PreemptionOutcome::Stop,
            false,
        );
        resume_req.job_id = job_id;
        assert_eq!(
            route_request(&resume_req, shard_count, TenantQuotaMode::HomeShard),
            5
        );
        assert_eq!(
            route_request(&resume_req, shard_count, TenantQuotaMode::SplitAcrossShards),
            5
        );
    }

    #[test]
    fn transient_leader_error_classification_and_redirect_parsing() {
        assert!(is_transient_leader_error(
            "stale leader term: current=5, got=4"
        ));
        assert!(is_transient_leader_error(
            "future leader term: current=5, got=6"
        ));
        assert!(is_transient_leader_error(
            "NotLeader: redirect=127.0.0.1:41234"
        ));
        assert!(!is_transient_leader_error(
            "job job-0000000000000001 not found"
        ));
        assert!(!is_transient_leader_error(
            "request expired: now=2 > deadline=1"
        ));

        assert_eq!(
            extract_redirect_addr("NotLeader: redirect=127.0.0.1:41234"),
            Some("127.0.0.1:41234".parse().unwrap())
        );
        assert_eq!(
            extract_redirect_addr("not leader (leader=127.0.0.1:5002, term=9)"),
            Some("127.0.0.1:5002".parse().unwrap())
        );
        assert_eq!(extract_redirect_addr("not leader"), None);
    }

    #[test]
    fn batched_submission_coalesces_concurrent_creates_and_redirects_on_not_leader() {
        // Real leader LogServer on shard 0.
        let leader_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(2)));
        let leader_srv = LogServer::bind("127.0.0.1:0", leader_log.clone()).expect("bind leader");
        let leader_addr = leader_srv.local_addr();

        // Mock follower TCP server that replies with NotLeader + redirect=<leader_addr>.
        let follower_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind follower");
        let follower_addr = follower_listener.local_addr().unwrap();
        let stop_follower = Arc::new(AtomicBool::new(false));
        let stop_f = Arc::clone(&stop_follower);
        let follower_thread = thread::spawn(move || {
            let _ = follower_listener.set_nonblocking(true);
            while !stop_f.load(Ordering::Acquire) {
                match follower_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        while let Ok((hdr, _msg)) = read_control_frame(&mut stream) {
                            let reply = ControlMessage::AppendCreateReply {
                                outcome: None,
                                error: Some(format!("NotLeader: redirect={leader_addr}")),
                            };
                            let _ = rvisor_infra_log::rpc::write_control_frame(
                                &mut stream,
                                hdr.correlation_id,
                                &reply,
                            );
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        // Start pointing at follower first; backend must redirect to leader_addr cleanly!
        let backend = Arc::new(
            MultiShardBackend::from_remote(
                MultiShardConfig::new(vec![ShardEndpoint::replicated(
                    0,
                    vec![follower_addr, leader_addr],
                )])
                .with_batch_window(Duration::from_millis(10))
                .with_retry_backoff(Duration::from_millis(2)),
            )
            .expect("build multi-shard backend"),
        );

        let mut handles = Vec::new();
        for i in 1..=8u8 {
            let b = Arc::clone(&backend);
            handles.push(thread::spawn(move || {
                b.append_create_routed(dummy_create(1, i), 1000, TenantQuotaMode::HomeShard)
            }));
        }
        let mut job_ids = HashSet::new();
        for h in handles {
            let out = h.join().unwrap().expect("rpc ok").expect("create ok");
            assert_eq!(out.job_id.shard, 0);
            job_ids.insert(out.job_id);
        }
        assert_eq!(job_ids.len(), 8);

        let m = backend.batch_metrics(0).unwrap();
        assert_eq!(m.items_submitted, 8);
        assert!(
            m.leader_retries >= 1,
            "expected leader redirect retry: {m:?}"
        );
        assert!(
            m.batches_submitted < 8,
            "expected concurrent creates to coalesce into batches: {m:?}"
        );

        stop_follower.store(true, Ordering::Release);
        backend.shutdown();
        let _ = follower_thread.join();
    }

    #[test]
    fn stale_idle_connection_reconnects_once_even_with_zero_leader_retries() {
        use rvisor_infra_log::CreateOutcome;
        use std::sync::atomic::AtomicUsize;

        // Mock leader that serves 1 request on connection #1 and then immediately closes
        // connection #1 so the API's pooled idle socket becomes stale (EOF on next use).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock leader");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let conn_count = Arc::new(AtomicUsize::new(0));
        let conn_count_c = Arc::clone(&conn_count);
        let srv = thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let mut next_seq = 1u64;
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let cnum = conn_count_c.fetch_add(1, Ordering::AcqRel) + 1;
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        if let Ok((hdr, _msg)) = read_control_frame(&mut stream) {
                            let seq = next_seq;
                            next_seq += 1;
                            let reply = ControlMessage::AppendCreateReply {
                                outcome: Some(CreateOutcome {
                                    job_id: JobId::new(0, seq),
                                    log_index: seq,
                                    deduplicated: false,
                                }),
                                error: None,
                            };
                            let _ = rvisor_infra_log::rpc::write_control_frame(
                                &mut stream,
                                hdr.correlation_id,
                                &reply,
                            );
                        }
                        if cnum == 1 {
                            // Explicitly drop connection #1 right after replying so the
                            // pooled socket on the client hits stale EOF on request #2!
                            drop(stream);
                        } else {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let backend = MultiShardBackend::from_remote(
            MultiShardConfig::new(vec![ShardEndpoint::single(0, addr)])
                .with_batch_window(Duration::from_micros(100))
                .with_max_leader_retries(0),
        )
        .expect("build backend");

        // Request 1 populates idle connection #1.
        let r1 = backend
            .append_create_to_shard(0, dummy_create(1, 1), 1_000)
            .expect("rpc 1 ok")
            .expect("create 1 ok");
        assert_eq!(r1.job_id, JobId::new(0, 1));

        // Give server a moment to close connection #1 so it is stale in the pool.
        thread::sleep(Duration::from_millis(30));

        // Request 2 hits stale idle connection #1 and MUST transparently reconnect ONCE
        // even though max_leader_retries == 0 (M1)!
        let r2 = backend
            .append_create_to_shard(0, dummy_create(1, 2), 1_000)
            .expect("stale idle connection must reconnect once even at max_leader_retries=0")
            .expect("create 2 ok");
        assert_eq!(r2.job_id, JobId::new(0, 2));
        assert!(conn_count.load(Ordering::Acquire) >= 2);

        stop.store(true, Ordering::Release);
        backend.shutdown();
        let _ = srv.join();
    }

    #[test]
    fn job_and_workers_is_refused_when_a_redirect_adds_an_endpoint_during_the_read() {
        let shard: ShardId = 5;
        let serve = || {
            let log = SharedShardLog::new(ShardLog::in_memory(shard, LeaderTerm(1)));
            LogServer::bind("127.0.0.1:0", log).unwrap()
        };
        let (first, second) = (serve(), serve());
        let backend =
            MultiShardBackend::from_remote(MultiShardConfig::new(vec![ShardEndpoint::single(
                shard,
                first.local_addr(),
            )]))
            .unwrap();
        let job = JobId::new(shard, 1);
        assert!(!backend.job_and_workers(job).unwrap().0.found);

        let ShardClientKind::Remote(replicas) = &backend.shards[&shard].client else {
            panic!("a remote shard");
        };
        let err = replicas
            .read_sole_endpoint(|c| {
                let read = read_job_and_workers(c, job);
                replicas.redirect_to(second.local_addr());
                read
            })
            .unwrap_err();
        assert!(err.message.contains("several log endpoints"), "{err}");
        let err = backend.job_and_workers(job).unwrap_err();
        assert!(err.message.contains("several log endpoints"), "{err}");

        // A redirect back to the first endpoint leaves both known.
        replicas.redirect_to(first.local_addr());
        let err = backend.job_and_workers(job).unwrap_err();
        assert!(err.message.contains("several log endpoints"), "{err}");
    }

    #[test]
    fn dynamic_redirect_pools_are_bounded() {
        let base: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        let replicas = ShardReplicas::new(0, vec![base], Duration::from_secs(1), 1, None);
        for port in 40001u16..40100u16 {
            let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            replicas.redirect_to(addr);
        }
        let guard = replicas.pools.lock().unwrap();
        assert!(
            guard.len() <= 1 + MAX_DYNAMIC_REDIRECT_POOLS,
            "redirect pool table grew unbounded: {}",
            guard.len()
        );
    }
}
