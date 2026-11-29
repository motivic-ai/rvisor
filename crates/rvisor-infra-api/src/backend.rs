//! Request-log backend abstraction for `rvisor-infra-api`.
//!
//! Per the control-plane architectural boundary (Issue #20 §5), `rvisor-infra-api`
//! communicates with the control plane exclusively through `rvisor-infra-log`:
//! either over TCP (`RVSC` frames via pooled [`LogClient`] connections) or directly
//! against an embedded [`SharedShardLog`].

use std::fmt;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::{JobSummary, RpcError, WorkerSummary};
use rvisor_infra_log::{
    CreateOutcome, JobQueryStatus, JobReadyStatus, JobState, LogClient, MAX_LONG_POLL_WAIT_MS,
    SharedShardLog,
};
use rvisor_protocol::{JobCreateRequest, JobId, LeaderTerm, ShardId};

const MAX_POOLED_LOG_CLIENTS: usize = 32;
const WAIT_READY_SLICE_MS: u64 = 500;

/// Backend target configured for [`crate::ApiServer`].
#[derive(Clone)]
pub enum ApiBackend {
    /// Connect to a remote `LogServer` (standalone or scheduler-multiplexed) over `"RVSC"` TCP.
    RemoteLog(SocketAddr),
    /// Serve directly against an in-process [`SharedShardLog`].
    EmbeddedLog(SharedShardLog),
}

impl fmt::Debug for ApiBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RemoteLog(addr) => f.debug_tuple("RemoteLog").field(addr).finish(),
            Self::EmbeddedLog(_) => f.write_str("EmbeddedLog(SharedShardLog)"),
        }
    }
}

/// Transport-level failure talking to the backing request log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackendError {
    pub message: String,
}

impl BackendError {
    fn new(message: impl Into<String>) -> Self {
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

/// Connection-pooled remote [`LogClient`] wrapper so concurrent HTTP handlers and
/// `wait_ready` long-polls never serialize behind a single TCP connection.
struct RemoteLogPool {
    addr: SocketAddr,
    timeout: Duration,
    idle: Mutex<Vec<LogClient>>,
}

impl RemoteLogPool {
    fn new(addr: SocketAddr, timeout: Duration) -> Self {
        Self {
            addr,
            timeout,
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

        let mut fresh = LogClient::connect(self.addr, self.timeout).map_err(|err| {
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

/// Internal unified interface over remote and embedded shard logs.
pub(crate) struct LogBackend {
    inner: LogBackendInner,
}

enum LogBackendInner {
    Remote(RemoteLogPool),
    Embedded(SharedShardLog),
}

impl LogBackend {
    pub(crate) fn from_config(backend: ApiBackend, rpc_timeout: Duration) -> Self {
        let inner = match backend {
            ApiBackend::RemoteLog(addr) => {
                LogBackendInner::Remote(RemoteLogPool::new(addr, rpc_timeout))
            }
            ApiBackend::EmbeddedLog(shared) => LogBackendInner::Embedded(shared),
        };
        Self { inner }
    }

    pub(crate) fn ping(&self) -> Result<(ShardId, LeaderTerm, u64), BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(LogClient::ping),
            LogBackendInner::Embedded(shared) => Ok(shared.ping()),
        }
    }

    pub(crate) fn append_create(
        &self,
        request: JobCreateRequest,
        now_unix_ms: u64,
    ) -> Result<Result<CreateOutcome, String>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => {
                pool.execute(|c| c.append_create(None, request, now_unix_ms))
            }
            LogBackendInner::Embedded(shared) => Ok(shared
                .append_create(None, request, now_unix_ms)
                .map_err(|e| e.to_string())),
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
        }
    }

    pub(crate) fn list_jobs(&self) -> Result<Vec<JobSummary>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(LogClient::list_jobs),
            LogBackendInner::Embedded(shared) => Ok(shared.list_jobs()),
        }
    }

    pub(crate) fn list_workers(&self) -> Result<Vec<WorkerSummary>, BackendError> {
        match &self.inner {
            LogBackendInner::Remote(pool) => pool.execute(LogClient::list_workers),
            LogBackendInner::Embedded(shared) => Ok(shared.list_workers()),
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
