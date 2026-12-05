//! Request-log backend abstraction for `rvisor-infra-api`.
//!
//! Per the control-plane architectural boundary (Issue #20 §5), `rvisor-infra-api`
//! communicates with the control plane exclusively through `rvisor-infra-log`:
//! - Single shard: remote `"RVSC"` `LogServer` via pooled [`LogClient`] connections or an
//!   embedded [`SharedShardLog`] (G1 N2 mode).
//! - Multi-shard: [`MultiShardBackend`] with deterministic routing, per-shard pooled
//!   connections, batched pipelined leader submission, and transient leader-error
//!   retry/redirect (M5 C2 mode).

use std::fmt;
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::{JobSummary, RpcError, WorkerSummary};
use rvisor_infra_log::{
    CreateOutcome, DEFAULT_LOG_TLS_SERVER_NAME, ExitOutcome, JobLocation, JobQueryStatus,
    JobReadyStatus, JobState, LogClient, LogMtlsConnector, MAX_LONG_POLL_WAIT_MS, SharedShardLog,
    SlowWriteTimer, VividSnapshotView, WorkerNetworks,
};
use rvisor_protocol::{
    BlobId, Digest, ExitRecord, JobCreateRequest, JobId, LeaderTerm, ProjectId, ShardId,
};

use crate::router::{
    BatchMetrics, DEFAULT_BATCH_WINDOW, MultiShardBackend, MultiShardConfig, TenantQuotaMode,
};

const MAX_POOLED_LOG_CLIENTS: usize = 32;
const WAIT_READY_SLICE_MS: u64 = 500;
const SLOW_LOG_WRITE_BOUND: Duration = Duration::from_millis(250);
const SLOW_LOG_PREFIX: &str = "rvisor-infra-api";

/// Backend target configured for [`crate::ApiServer`].
#[derive(Clone)]
pub enum ApiBackend {
    /// Connect to a single remote `LogServer` (standalone or scheduler-multiplexed) over `"RVSC"` TCP.
    RemoteLog(SocketAddr),
    /// Connect to a single remote `LogServer` over SPIFFE X.509-SVID mTLS 1.3 (`"RVSC"`).
    RemoteLogMtls {
        addr: SocketAddr,
        connector: Arc<LogMtlsConnector>,
    },
    /// Serve directly against a single in-process [`SharedShardLog`].
    EmbeddedLog(SharedShardLog),
    /// Connect to multiple remote request-log shards with deterministic routing and batched
    /// leader submission (`M5 C2`).
    MultiShard(MultiShardConfig),
    /// Serve directly against multiple in-process [`SharedShardLog`] shards (`M5 C2`).
    EmbeddedMultiShard(Vec<(ShardId, SharedShardLog)>),
}

impl fmt::Debug for ApiBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RemoteLog(addr) => f.debug_tuple("RemoteLog").field(addr).finish(),
            Self::RemoteLogMtls { addr, connector } => f
                .debug_struct("RemoteLogMtls")
                .field("addr", addr)
                .field("connector", connector)
                .finish(),
            Self::EmbeddedLog(_) => f.write_str("EmbeddedLog(SharedShardLog)"),
            Self::MultiShard(cfg) => f.debug_tuple("MultiShard").field(cfg).finish(),
            Self::EmbeddedMultiShard(shards) => {
                let ids: Vec<ShardId> = shards.iter().map(|(id, _)| *id).collect();
                f.debug_tuple("EmbeddedMultiShard").field(&ids).finish()
            }
        }
    }
}

/// Transport-level failure talking to the backing request log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackendError {
    pub message: String,
}

impl BackendError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BackendError {}

/// Probe whether a live `"RVSC"` `LogServer` (standalone or scheduler-embedded)
/// is listening at `addr` and answers `Ping` with `Pong` within `timeout`.
pub fn probe_remote_log(addr: SocketAddr, timeout: Duration) -> bool {
    let Ok(mut client) = LogClient::connect(addr, timeout) else {
        return false;
    };
    client.ping().is_ok()
}

/// Probe whether a live mTLS `"RVSC"` `LogServer` is listening at `addr` and answers
/// `Ping` with `Pong` within `timeout` using `connector`.
pub fn probe_remote_log_with_mtls(
    addr: SocketAddr,
    timeout: Duration,
    connector: &LogMtlsConnector,
) -> bool {
    let Ok(mut client) =
        LogClient::connect_with_mtls(addr, timeout, connector, DEFAULT_LOG_TLS_SERVER_NAME)
    else {
        return false;
    };
    client.ping().is_ok()
}

/// Connection-pooled remote [`LogClient`] wrapper so concurrent HTTP handlers and
/// `wait_ready` long-polls never serialize behind a single TCP connection.
struct RemoteLogPool {
    addr: SocketAddr,
    timeout: Duration,
    mtls: Option<Arc<LogMtlsConnector>>,
    idle: Mutex<Vec<LogClient>>,
}

impl RemoteLogPool {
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
        if guard.len() < MAX_POOLED_LOG_CLIENTS {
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
                    // Idle connection was closed by the peer; fall through to reconnect once.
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

pub(crate) fn check_shard(serving: ShardId, expected: ShardId) -> io::Result<()> {
    if serving == expected {
        return Ok(());
    }
    Err(io::Error::new(
        ErrorKind::InvalidData,
        format!("log serves shard {serving}, not shard {expected}"),
    ))
}

pub(crate) fn read_workers_for_shard(
    c: &mut LogClient,
    shard_id: ShardId,
) -> Result<Vec<WorkerSummary>, RpcError> {
    check_shard(c.ping()?.0, shard_id)?;
    c.list_workers()
}

/// Single-round-trip read of a job's create request, current placement, and hosting worker
/// registration, verifying that the log serves `job_id.shard` (Issue #2247).
pub(crate) fn read_job_location(c: &mut LogClient, job_id: JobId) -> Result<JobLocation, RpcError> {
    let loc = c.query_job_location(job_id)?;
    check_shard(loc.shard_id, job_id.shard)?;
    Ok(loc)
}

pub(crate) fn embedded_job_location(
    log: &SharedShardLog,
    job_id: JobId,
) -> Result<JobLocation, BackendError> {
    let loc = log.query_job_location(job_id);
    check_shard(loc.shard_id, job_id.shard).map_err(|e| BackendError::new(e.to_string()))?;
    Ok(loc)
}

/// Internal unified interface over single-shard and multi-shard request logs.
pub(crate) struct LogBackend {
    inner: LogBackendInner,
    slow: SlowWriteTimer,
}

enum LogBackendInner {
    Remote(RemoteLogPool),
    Embedded(SharedShardLog),
    Multi(MultiShardBackend),
}

impl LogBackend {
    pub(crate) fn from_config(backend: ApiBackend, rpc_timeout: Duration) -> io::Result<Self> {
        let inner = match backend {
            ApiBackend::RemoteLog(addr) => {
                LogBackendInner::Remote(RemoteLogPool::new(addr, rpc_timeout, None))
            }
            ApiBackend::RemoteLogMtls { addr, connector } => {
                LogBackendInner::Remote(RemoteLogPool::new(addr, rpc_timeout, Some(connector)))
            }
            ApiBackend::EmbeddedLog(shared) => LogBackendInner::Embedded(shared),
            ApiBackend::MultiShard(mut cfg) => {
                if cfg.rpc_timeout.is_zero() {
                    cfg.rpc_timeout = rpc_timeout;
                }
                let ms = MultiShardBackend::from_remote(cfg)
                    .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e.message))?;
                LogBackendInner::Multi(ms)
            }
            ApiBackend::EmbeddedMultiShard(shards) => {
                let ms = MultiShardBackend::from_embedded(shards, DEFAULT_BATCH_WINDOW)
                    .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e.message))?;
                LogBackendInner::Multi(ms)
            }
        };
        Ok(Self {
            inner,
            slow: SlowWriteTimer::new(SLOW_LOG_PREFIX, SLOW_LOG_WRITE_BOUND),
        })
    }

    pub(crate) fn shard_count(&self) -> u16 {
        match &self.inner {
            LogBackendInner::Remote(_) | LogBackendInner::Embedded(_) => 1,
            LogBackendInner::Multi(ms) => ms.shard_count(),
        }
    }

    pub(crate) fn shard_ids(&self) -> Vec<ShardId> {
        match &self.inner {
            LogBackendInner::Remote(_) => vec![0],
            LogBackendInner::Embedded(shared) => vec![shared.ping().0],
            LogBackendInner::Multi(ms) => ms.shard_ids().to_vec(),
        }
    }

    pub(crate) fn resolve_request_shard(
        &self,
        request: &JobCreateRequest,
        quota_mode: TenantQuotaMode,
    ) -> ShardId {
        match &self.inner {
            LogBackendInner::Remote(_) => 0,
            LogBackendInner::Embedded(shared) => shared.ping().0,
            LogBackendInner::Multi(ms) => ms.resolve_request_shard(request, quota_mode),
        }
    }

    pub(crate) fn ping_shard(
        &self,
        shard_id: ShardId,
    ) -> Result<(ShardId, LeaderTerm, u64), BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(LogClient::ping),
            LogBackendInner::Embedded(shared) => Ok(shared.ping()),
            LogBackendInner::Multi(ms) => ms.ping_shard(shard_id),
        }
    }

    pub(crate) fn append_create_to_shard(
        &self,
        shard_id: ShardId,
        request: JobCreateRequest,
        now_unix_ms: u64,
    ) -> Result<Result<CreateOutcome, String>, BackendError> {
        self.slow.time("append_create", || match &self.inner {
            LogBackendInner::Remote(pool) => {
                pool.execute(|c| c.append_create(None, request, now_unix_ms))
            }
            LogBackendInner::Embedded(shared) => Ok(shared
                .append_create(None, request, now_unix_ms)
                .map_err(|e| e.to_string())),
            LogBackendInner::Multi(ms) => ms.append_create_to_shard(shard_id, request, now_unix_ms),
        })
    }

    /// Commit an exit for `record.job_id` on its shard under the shard's current leader term,
    /// re-reading the term once if it moved between the ping and the append.
    pub(crate) fn append_exit(
        &self,
        record: ExitRecord,
    ) -> Result<Result<ExitOutcome, String>, BackendError> {
        self.append_exit_with_result(record, None)
    }

    /// Commit an exit together with an optional result blob for `record.job_id` on its shard
    /// under the shard's current leader term, re-reading the term once if it moved between the
    /// ping and the append.
    pub(crate) fn append_exit_with_result(
        &self,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<Result<ExitOutcome, String>, BackendError> {
        self.slow.time("append_exit", || {
            let mut last = None;
            for _ in 0..2 {
                let (_, term, _) = self.ping_shard(record.job_id.shard)?;
                let res = match &self.inner {
                    LogBackendInner::Remote(pool) => {
                        pool.execute(|c| c.append_exit_with_result(term, record, result))?
                    }
                    LogBackendInner::Embedded(shared) => shared
                        .append_exit_with_result(term, record, result)
                        .map_err(|e| e.to_string()),
                    LogBackendInner::Multi(ms) => {
                        ms.append_exit_with_result(term, record, result)?
                    }
                };
                match res {
                    Err(msg) if crate::router::is_transient_leader_error(&msg) => last = Some(msg),
                    other => return Ok(other),
                }
            }
            Ok(Err(last.unwrap_or_default()))
        })
    }

    /// Record in the log that `manifest` is a snapshot of `job_id`; the log reads the owning
    /// tenant from the job.
    pub(crate) fn record_manifest_owner(
        &self,
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    ) -> Result<Result<(), String>, BackendError> {
        self.slow
            .time("record_manifest_owner", || match &self.inner {
                LogBackendInner::Remote(pool) => {
                    pool.execute(|c| c.record_manifest_owner(job_id, manifest, capture_incarnation))
                }
                LogBackendInner::Embedded(shared) => Ok(shared
                    .record_manifest_owner(job_id, manifest, capture_incarnation)
                    .map_err(|e| e.to_string())),
                LogBackendInner::Multi(ms) => {
                    ms.record_manifest_owner(job_id, manifest, capture_incarnation)
                }
            })
    }

    /// Whether the log records `manifest` as a snapshot of one of `tenant_id`'s jobs.
    pub(crate) fn manifest_owned(
        &self,
        tenant_id: ProjectId,
        manifest: Digest,
    ) -> Result<bool, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => {
                pool.execute(|c| c.manifest_owned(tenant_id, manifest))
            }
            LogBackendInner::Embedded(shared) => Ok(shared.manifest_owned(tenant_id, &manifest)),
            LogBackendInner::Multi(ms) => ms.manifest_owned(tenant_id, manifest),
        }
    }

    /// Record the baked Vivid CPU generation tag and fail-closed `machine_view_digest`
    /// captured for a Vivid snapshot manifest (`#2156`).
    pub(crate) fn record_snapshot_vivid_view(
        &self,
        shard_id: ShardId,
        manifest: Digest,
        view: VividSnapshotView,
    ) -> Result<(), BackendError> {
        self.slow
            .time("record_snapshot_vivid_view", || match &self.inner {
                LogBackendInner::Remote(pool) => {
                    pool.execute(|c| c.record_snapshot_vivid_view(manifest, view.clone()))
                }
                LogBackendInner::Embedded(shared) => shared
                    .record_snapshot_vivid_view(manifest, view)
                    .map_err(|err| BackendError::new(err.to_string())),
                LogBackendInner::Multi(ms) => {
                    ms.record_snapshot_vivid_view(shard_id, manifest, view)
                }
            })
    }

    /// Query the baked Vivid compatibility metadata recorded for a Vivid snapshot manifest (`#2156`).
    pub(crate) fn query_snapshot_vivid_view(
        &self,
        shard_id: ShardId,
        manifest: Digest,
    ) -> Result<Option<VividSnapshotView>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => {
                pool.execute(|c| c.query_snapshot_vivid_view(manifest))
            }
            LogBackendInner::Embedded(shared) => Ok(shared.query_snapshot_vivid_view(&manifest)),
            LogBackendInner::Multi(ms) => ms.query_snapshot_vivid_view(shard_id, manifest),
        }
    }

    /// Remove `(tenant_id, manifest_digest)` ownership from the log and clear `last_snapshot` on
    /// matching jobs belonging to `tenant_id`.
    pub(crate) fn remove_manifest_owner(
        &self,
        tenant_id: ProjectId,
        manifest_digest: Digest,
    ) -> Result<Result<bool, String>, BackendError> {
        self.slow
            .time("remove_manifest_owner", || match &self.inner {
                LogBackendInner::Remote(pool) => {
                    pool.execute(|c| c.remove_manifest_owner(tenant_id, manifest_digest))
                }
                LogBackendInner::Embedded(shared) => Ok(shared
                    .remove_manifest_owner(tenant_id, manifest_digest)
                    .map_err(|e| e.to_string())),
                LogBackendInner::Multi(ms) => ms.remove_manifest_owner(tenant_id, manifest_digest),
            })
    }

    /// Query `shard_id`'s supported and effective state-machine versions.
    pub(crate) fn shard_capabilities(
        &self,
        shard_id: ShardId,
    ) -> Result<rvisor_infra_log::ShardCapabilities, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(LogClient::get_shard_capabilities),
            LogBackendInner::Embedded(shared) => Ok(shared.capabilities()),
            LogBackendInner::Multi(ms) => ms.shard_capabilities(shard_id),
        }
    }

    pub(crate) fn wait_ready_once(
        &self,
        job_id: JobId,
        wait_ms: u64,
    ) -> Result<JobReadyStatus, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(|c| c.wait_ready(job_id, wait_ms)),
            LogBackendInner::Embedded(shared) => Ok(shared.wait_ready(job_id, wait_ms)),
            LogBackendInner::Multi(ms) => ms.wait_ready_once(job_id, wait_ms),
        }
    }

    /// Wait up to `wait_ms` (clamped to [`MAX_LONG_POLL_WAIT_MS`]) until `job_id`
    /// becomes ready, reports spawn failure, exits, or `stop` is signaled.
    pub(crate) fn wait_ready(
        &self,
        job_id: JobId,
        wait_ms: u64,
        stop: &AtomicBool,
    ) -> Result<JobReadyStatus, BackendError> {
        if let LogBackendInner::Multi(ms) = &self.inner {
            return ms.wait_ready(job_id, wait_ms, stop);
        }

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

    pub(crate) fn query_job(&self, job_id: JobId) -> Result<JobQueryStatus, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(|c| c.query_job(job_id)),
            LogBackendInner::Embedded(shared) => Ok(shared.query_job(job_id)),
            LogBackendInner::Multi(ms) => ms.query_job(job_id),
        }
    }

    /// The job and its hosting worker for the locations route, read in one round trip from a log
    /// that serves `job_id.shard` (Issue #2247).
    pub(crate) fn job_location(&self, job_id: JobId) -> Result<JobLocation, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(|c| read_job_location(c, job_id)),
            LogBackendInner::Embedded(shared) => embedded_job_location(shared, job_id),
            LogBackendInner::Multi(ms) => ms.job_location(job_id),
        }
    }

    pub(crate) fn list_jobs_for_shard(
        &self,
        shard_id: ShardId,
    ) -> Result<Vec<JobSummary>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(LogClient::list_jobs),
            LogBackendInner::Embedded(shared) => Ok(shared.list_jobs()),
            LogBackendInner::Multi(ms) => ms.list_jobs_for_shard(shard_id),
        }
    }

    pub(crate) fn list_jobs(&self) -> Result<Vec<JobSummary>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(LogClient::list_jobs),
            LogBackendInner::Embedded(shared) => Ok(shared.list_jobs()),
            LogBackendInner::Multi(ms) => ms.list_jobs(),
        }
    }

    pub(crate) fn list_workers_for_shard(
        &self,
        shard_id: ShardId,
    ) -> Result<Vec<WorkerSummary>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(|c| read_workers_for_shard(c, shard_id)),
            LogBackendInner::Embedded(shared) => {
                check_shard(shared.ping().0, shard_id)
                    .map_err(|e| BackendError::new(e.to_string()))?;
                Ok(shared.list_workers())
            }
            LogBackendInner::Multi(ms) => ms.list_workers_for_shard(shard_id),
        }
    }

    /// All home networks and mesh memberships currently hosted by live placements on
    /// `worker_identity` across all configured shards (#2352).
    pub(crate) fn worker_networks(
        &self,
        worker_identity: &str,
    ) -> Result<WorkerNetworks, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => {
                pool.execute(|c| c.query_worker_networks(worker_identity))
            }
            LogBackendInner::Embedded(shared) => Ok(shared.query_worker_networks(worker_identity)),
            LogBackendInner::Multi(ms) => ms.worker_networks(worker_identity),
        }
    }

    pub(crate) fn list_workers(&self) -> Result<Vec<WorkerSummary>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(LogClient::list_workers),
            LogBackendInner::Embedded(shared) => Ok(shared.list_workers()),
            LogBackendInner::Multi(ms) => ms.list_workers(),
        }
    }

    pub(crate) fn register_group_on_shard(
        &self,
        shard_id: ShardId,
        spec: rvisor_protocol::JobGroupSpec,
        member_job_ids: Vec<JobId>,
        created_unix_ms: u64,
    ) -> Result<Result<(), String>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(|c| {
                c.register_group(spec.clone(), member_job_ids.clone(), created_unix_ms)
            }),
            LogBackendInner::Embedded(shared) => Ok(shared
                .register_group_at(spec, member_job_ids, created_unix_ms)
                .map_err(|e| e.to_string())),
            LogBackendInner::Multi(ms) => {
                ms.register_group_on_shard(shard_id, spec, member_job_ids, created_unix_ms)
            }
        }
    }

    pub(crate) fn get_group(
        &self,
        group_id: u64,
    ) -> Result<Option<rvisor_infra_log::JobGroupState>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(|c| c.get_group(group_id)),
            LogBackendInner::Embedded(shared) => Ok(shared.group_members(group_id)),
            LogBackendInner::Multi(ms) => ms.get_group(group_id),
        }
    }

    pub(crate) fn list_groups(
        &self,
        tenant_id: Option<ProjectId>,
    ) -> Result<Vec<rvisor_infra_log::JobGroupState>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(|c| c.list_groups(tenant_id)),
            LogBackendInner::Embedded(shared) => Ok(shared.list_groups(tenant_id)),
            LogBackendInner::Multi(ms) => ms.list_groups(tenant_id),
        }
    }

    pub(crate) fn remove_group(&self, group_id: u64) -> Result<Result<bool, String>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(|c| c.remove_group(group_id)),
            LogBackendInner::Embedded(shared) => {
                Ok(shared.remove_group(group_id).map_err(|e| e.to_string()))
            }
            LogBackendInner::Multi(ms) => ms.remove_group(group_id),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn batch_metrics(&self, shard_id: ShardId) -> Option<BatchMetrics> {
        match &self.inner {
            LogBackendInner::Multi(ms) => ms.batch_metrics(shard_id),
            _ => None,
        }
    }

    pub(crate) fn shutdown(&self) {
        if let LogBackendInner::Multi(ms) = &self.inner {
            ms.shutdown();
        }
    }
}

fn is_ready_wait_terminal(st: &JobReadyStatus) -> bool {
    !st.found
        || st.ready
        || st.state == JobState::Exited
        || st.failed_code != 0
        || !st.failed_message.is_empty()
}

#[cfg(test)]
#[path = "backend_test.rs"]
mod tests;
