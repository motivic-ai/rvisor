//! Unified log interface abstracting embedded colocated [`SharedShardLog`] and
//! standalone remote `rvisor-infra-log` TCP [`LogClient`] connections.
//!
//! Both modes drive the exact same scheduler placement, refusal-retry, readiness,
//! cancellation, and exit loops.

use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::diagnostics::Diagnostics;
use rvisor_infra_log::rpc::{RpcError, WorkerSummary};
use rvisor_infra_log::{
    DEFAULT_LOG_TLS_SERVER_NAME, ExitOutcome, JobQueryStatus, JobState, LogClient, LogError,
    LogMtlsConnector, PendingCreatesBatch, PlacementOutcome, ReadyReport, SharedShardLog,
    SlowWriteTimer,
};
use rvisor_protocol::{
    BlobId, ExitRecord, JobCreateRequest, JobId, LeaderTerm, PlacementEpoch, PlacementRecord,
    ShardId, WorkerId,
};

const REMOTE_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const SLOW_LOG_WRITE_BOUND: Duration = Duration::from_millis(250);
const SLOW_LOG_PREFIX: &str = "rvisor-infra-scheduler";

/// Result of attempting to commit an [`ExitRecord`] to the request log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExitAppendResult {
    /// Freshly recorded terminal exit (`exit_count == 1`).
    Recorded {
        record: ExitRecord,
        exit_count: u64,
        log_index: u64,
    },
    /// Idempotent duplicate of an already-recorded terminal exit (`exit_count == 1`).
    Deduplicated { record: ExitRecord, exit_count: u64 },
    /// Non-terminal [`rvisor_protocol::ExitReason::Moved`] accepted without terminating job.
    NonTerminalMoved { record: ExitRecord },
    /// Exit named an older/superseded `(worker_id, attempt, epoch)` or already-exited
    /// different incarnation; scheduler should still reply `ExitAck` so the worker
    /// retires its obsolete outbox entry without disturbing any newer live placement.
    StalePlacement,
    /// Log rejected the write because the scheduler's `LeaderTerm` is stale/mismatched.
    StaleLeaderTerm,
    /// Unexpected log rejection or I/O failure; do not ack so the worker retries.
    Error(String),
}

/// Result of attempting to commit a [`PlacementRecord`] to the request log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlacementAppendResult {
    /// Placement committed cleanly.
    Committed(PlacementOutcome),
    /// Job is no longer live (already exited or not found).
    JobNotLive(String),
    /// Log rejected due to stale or future `LeaderTerm`.
    LeaderTermMismatch(String),
    /// Log rejected due to stale `PlacementEpoch` (carrying the minimum valid epoch if known).
    StaleEpoch {
        expected_min: Option<PlacementEpoch>,
        message: String,
    },
    /// Other rejection or transport error.
    Error(String),
}

/// Internal remote log handle keeping long-poll operations isolated from fast
/// mutations (`append_placement`, `append_exit`, `report_ready`, `register_worker`)
/// so a blocking `poll_pending_creates` never stalls worker events or exits.
pub struct RemoteLogHandle {
    addr: SocketAddr,
    mtls: Option<Box<LogMtlsConnector>>,
    stop: Arc<AtomicBool>,
    poll_client: Mutex<Option<LogClient>>,
    ops_client: Mutex<Option<LogClient>>,
}

impl RemoteLogHandle {
    /// Resolve `addr` and verify initial connectivity via `ping()`.
    pub fn connect(addr: &str) -> io::Result<(Self, (ShardId, LeaderTerm, u64))> {
        Self::connect_inner(addr, None)
    }

    /// Resolve `addr` and verify initial mTLS 1.3 connectivity via `ping()` using `connector`.
    ///
    /// Reconnects automatically pick up rotated leaves and trust bundles from `connector`'s
    /// shared rotating stores.
    pub fn connect_with_mtls(
        addr: &str,
        connector: LogMtlsConnector,
    ) -> io::Result<(Self, (ShardId, LeaderTerm, u64))> {
        Self::connect_inner(addr, Some(Box::new(connector)))
    }

    fn dial_client(
        addr: SocketAddr,
        mtls: Option<&LogMtlsConnector>,
    ) -> Result<LogClient, RpcError> {
        match mtls {
            Some(connector) => LogClient::connect_with_mtls(
                addr,
                REMOTE_RPC_TIMEOUT,
                connector,
                DEFAULT_LOG_TLS_SERVER_NAME,
            ),
            None => LogClient::connect(addr, REMOTE_RPC_TIMEOUT),
        }
    }

    fn connect_inner(
        addr: &str,
        mtls: Option<Box<LogMtlsConnector>>,
    ) -> io::Result<(Self, (ShardId, LeaderTerm, u64))> {
        let mut last_err = None;
        for sa in addr.to_socket_addrs()? {
            match Self::dial_client(sa, mtls.as_deref()) {
                Ok(mut client) => match client.ping() {
                    Ok(pong) => {
                        let handle = Self {
                            addr: sa,
                            mtls,
                            stop: Arc::new(AtomicBool::new(false)),
                            poll_client: Mutex::new(None),
                            ops_client: Mutex::new(Some(client)),
                        };
                        return Ok((handle, pong));
                    }
                    Err(err) => {
                        last_err = Some(io::Error::other(err.to_string()));
                    }
                },
                Err(err) => {
                    last_err = Some(io::Error::other(err.to_string()));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("failed to resolve remote log address '{addr}'"),
            )
        }))
    }

    fn signal_shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        // Drop any idle cached clients without blocking if an RPC is currently in flight;
        // in-flight calls observe `stop` on return and will not reconnect or retry.
        if let Ok(mut guard) = self.ops_client.try_lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.poll_client.try_lock() {
            *guard = None;
        }
    }

    fn with_client<T, F>(&self, slot: &Mutex<Option<LogClient>>, mut f: F) -> Result<T, RpcError>
    where
        F: FnMut(&mut LogClient) -> Result<T, RpcError>,
    {
        if self.stop.load(Ordering::Acquire) {
            return Err(RpcError::Io(io::Error::new(
                io::ErrorKind::Interrupted,
                "remote log handle shutting down",
            )));
        }
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        for attempt in 0..2 {
            if self.stop.load(Ordering::Acquire) {
                *guard = None;
                return Err(RpcError::Io(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "remote log handle shutting down",
                )));
            }
            if guard.is_none() {
                *guard = Some(Self::dial_client(self.addr, self.mtls.as_deref())?);
            }
            let client = guard.as_mut().expect("client populated above");
            match f(client) {
                Ok(val) => {
                    if self.stop.load(Ordering::Acquire) {
                        *guard = None;
                    }
                    return Ok(val);
                }
                Err(err) => {
                    // Drop potentially broken stream and retry at most once on transient I/O
                    // errors, unless shutdown has been signaled.
                    *guard = None;
                    if attempt == 1
                        || self.stop.load(Ordering::Acquire)
                        || !matches!(err, RpcError::Io(_))
                    {
                        return Err(err);
                    }
                }
            }
        }
        unreachable!("loop returns on second attempt")
    }
}

/// Snapshot of a currently `Placed` (or `Running`) job reloaded from the request log at startup.
#[derive(Clone, Debug)]
pub struct PlacedJobSnapshot {
    pub job_id: JobId,
    pub request: JobCreateRequest,
    pub placement: PlacementRecord,
    pub ready: bool,
    pub control_endpoint: String,
}

/// Shared handle to either an embedded colocated [`SharedShardLog`] or a standalone
/// remote `rvisor-infra-log` TCP server.
pub struct LogHandle {
    inner: LogHandleInner,
    slow: SlowWriteTimer,
}

pub enum ExitWrite<'a> {
    Embedded {
        pending: rvisor_infra_log::server::PendingExit<'a>,
        timer: &'a SlowWriteTimer,
        submit_time: Duration,
    },
    Answer(ExitAppendResult),
}

impl ExitWrite<'_> {
    pub fn wait(self) -> ExitAppendResult {
        match self {
            Self::Embedded {
                pending,
                timer,
                submit_time,
            } => {
                let start = Instant::now();
                let answer = LogHandle::map_embedded_exit_result(pending.wait());
                let now = Instant::now();
                timer.record("append_exit", submit_time + (now - start), now);
                answer
            }
            Self::Answer(answer) => answer,
        }
    }

    /// Each take times its embedded waits together, excluding scheduler work between them.
    pub fn waiter(count: usize) -> impl FnMut(Self) -> ExitAppendResult {
        let mut remaining = count;
        let mut elapsed = Duration::ZERO;
        move |write| match write {
            Self::Embedded { pending, timer, .. } if count > 1 => {
                let start = Instant::now();
                let answer = LogHandle::map_embedded_exit_result(pending.wait());
                let now = Instant::now();
                elapsed += now - start;
                remaining -= 1;
                if remaining == 0 {
                    timer.record("append_exits", elapsed, now);
                }
                answer
            }
            write => write.wait(),
        }
    }
}

enum LogHandleInner {
    Embedded(SharedShardLog),
    Remote(RemoteLogHandle),
    #[cfg(test)]
    ShortPlacementBatch {
        inner: SharedShardLog,
        max_results: usize,
    },
}

impl LogHandle {
    /// Wrap a colocated [`SharedShardLog`].
    pub fn embedded_log(log: SharedShardLog) -> Self {
        Self::from_inner(LogHandleInner::Embedded(log))
    }

    /// Wrap a standalone remote [`RemoteLogHandle`].
    pub fn remote(remote: RemoteLogHandle) -> Self {
        Self::from_inner(LogHandleInner::Remote(remote))
    }

    #[cfg(test)]
    pub fn short_placement_batch(inner: SharedShardLog, max_results: usize) -> Self {
        Self::from_inner(LogHandleInner::ShortPlacementBatch { inner, max_results })
    }

    fn from_inner(inner: LogHandleInner) -> Self {
        Self {
            inner,
            slow: SlowWriteTimer::new(SLOW_LOG_PREFIX, SLOW_LOG_WRITE_BOUND),
        }
    }

    pub(crate) fn with_diagnostics(mut self, diagnostics: Diagnostics) -> Self {
        let sink: rvisor_infra_log::SlowWriteSink =
            Arc::new(move |line| diagnostics.send(line.to_owned()));
        self.slow = self.slow.with_sink(Arc::clone(&sink));
        if let Some(embedded) = self.embedded() {
            embedded.set_diagnostic_sink(Some(sink));
        }
        self
    }

    /// The timer this handle was built with, made to report every call to `sink`.
    #[cfg(test)]
    fn reporting_every_write_to(mut self, sink: rvisor_infra_log::SlowWriteSink) -> Self {
        assert_eq!(self.slow.bound(), Duration::from_millis(250));
        self.slow = self
            .slow
            .with_gate(rvisor_infra_log::SlowWriteGate::with_interval(
                Duration::ZERO,
                Duration::ZERO,
            ))
            .with_sink(sink);
        self
    }

    /// Return the embedded [`SharedShardLog`] if running in colocated mode.
    pub fn embedded(&self) -> Option<&SharedShardLog> {
        match &self.inner {
            LogHandleInner::Embedded(log) => Some(log),
            LogHandleInner::Remote(_) => None,
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => Some(inner),
        }
    }

    /// Returns `true` when backed by a colocated [`SharedShardLog`].
    pub fn is_embedded(&self) -> bool {
        #[cfg(test)]
        if matches!(self.inner, LogHandleInner::ShortPlacementBatch { .. }) {
            return true;
        }
        matches!(self.inner, LogHandleInner::Embedded(_))
    }

    /// Signal shutdown to wake blocked embedded long-pollers/RPC handlers and stop
    /// remote log retries cleanly.
    pub fn signal_shutdown(&self) {
        match &self.inner {
            LogHandleInner::Embedded(log) => log.signal_shutdown(),
            LogHandleInner::Remote(remote) => remote.signal_shutdown(),
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => inner.signal_shutdown(),
        }
    }

    /// Query `(shard_id, leader_term, log_index)` from the backing log.
    pub fn ping(&self) -> Result<(ShardId, LeaderTerm, u64), String> {
        match &self.inner {
            LogHandleInner::Embedded(log) => Ok(log.ping()),
            LogHandleInner::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.ping())
                .map_err(|e| e.to_string()),
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => Ok(inner.ping()),
        }
    }

    /// Long-poll for pending creates committed after `after_log_index`.
    pub fn poll_pending_creates(
        &self,
        after_log_index: u64,
        wait_ms: u64,
    ) -> Result<PendingCreatesBatch, String> {
        match &self.inner {
            LogHandleInner::Embedded(log) => Ok(log.poll_pending_creates(after_log_index, wait_ms)),
            LogHandleInner::Remote(remote) => remote
                .with_client(&remote.poll_client, |c| {
                    c.poll_pending_creates(after_log_index, wait_ms)
                })
                .map_err(|e| e.to_string()),
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => {
                Ok(inner.poll_pending_creates(after_log_index, wait_ms))
            }
        }
    }

    fn map_embedded_placement_result(
        res: Result<PlacementOutcome, LogError>,
    ) -> PlacementAppendResult {
        match res {
            Ok(outcome) => PlacementAppendResult::Committed(outcome),
            Err(err @ (LogError::JobNotLive(_) | LogError::JobNotFound(_))) => {
                PlacementAppendResult::JobNotLive(err.to_string())
            }
            Err(err @ (LogError::StaleLeaderTerm { .. } | LogError::FutureLeaderTerm { .. })) => {
                PlacementAppendResult::LeaderTermMismatch(err.to_string())
            }
            Err(err @ LogError::StalePlacementEpoch { expected_min, .. }) => {
                PlacementAppendResult::StaleEpoch {
                    expected_min: Some(expected_min),
                    message: err.to_string(),
                }
            }
            Err(err) => PlacementAppendResult::Error(err.to_string()),
        }
    }

    /// Commit a batch of [`PlacementRecord`]s. Embedded logs group-commit the entire
    /// batch in a single WAL sync; remote logs fall back to per-record RPCs.
    pub fn append_placements(
        &self,
        items: Vec<(LeaderTerm, PlacementRecord)>,
    ) -> Vec<PlacementAppendResult> {
        if items.is_empty() {
            return Vec::new();
        }
        match &self.inner {
            LogHandleInner::Embedded(log) => self.slow.time("append_placements", || {
                log.append_placements(items)
                    .into_iter()
                    .map(Self::map_embedded_placement_result)
                    .collect()
            }),
            // One RPC per record, so each is timed by itself: a long batch of writes at their
            // normal latency is not a slow write.
            LogHandleInner::Remote(remote) => items
                .into_iter()
                .map(|(leader_term, record)| {
                    let sent = self.slow.time("append_placement", || {
                        remote.with_client(&remote.ops_client, |c| {
                            c.append_placement(leader_term, record)
                        })
                    });
                    match sent {
                        Ok(Ok(outcome)) => PlacementAppendResult::Committed(outcome),
                        Ok(Err(msg)) => classify_remote_placement_error(msg),
                        Err(err) => PlacementAppendResult::Error(err.to_string()),
                    }
                })
                .collect(),
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, max_results } => inner
                .append_placements(items.into_iter().take(*max_results).collect())
                .into_iter()
                .map(Self::map_embedded_placement_result)
                .collect(),
        }
    }

    pub fn submit_exit(
        &self,
        leader_term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> ExitWrite<'_> {
        match &self.inner {
            LogHandleInner::Embedded(log) => {
                let start = Instant::now();
                let pending = log.submit_exit(leader_term, record, result);
                ExitWrite::Embedded {
                    pending,
                    timer: &self.slow,
                    submit_time: start.elapsed(),
                }
            }
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => {
                ExitWrite::Answer(self.slow.time("append_exit", || {
                    Self::map_embedded_exit_result(inner.append_exit_with_result(
                        leader_term,
                        record,
                        result,
                    ))
                }))
            }
            LogHandleInner::Remote(remote) => {
                ExitWrite::Answer(self.slow.time("append_exit", || {
                    match remote.with_client(&remote.ops_client, |c| {
                        c.append_exit_with_result(leader_term, record, result)
                    }) {
                        Ok(Ok(outcome)) => Self::map_embedded_exit_result(Ok(outcome)),
                        Ok(Err(msg)) => classify_remote_exit_error(msg),
                        Err(err) => ExitAppendResult::Error(err.to_string()),
                    }
                }))
            }
        }
    }

    fn map_embedded_exit_result(res: Result<ExitOutcome, LogError>) -> ExitAppendResult {
        match res {
            Ok(ExitOutcome::Recorded {
                record,
                exit_count,
                log_index,
            }) => ExitAppendResult::Recorded {
                record,
                exit_count,
                log_index,
            },
            Ok(ExitOutcome::Deduplicated { record, exit_count }) => {
                ExitAppendResult::Deduplicated { record, exit_count }
            }
            Ok(ExitOutcome::NonTerminalMoved { record }) => {
                ExitAppendResult::NonTerminalMoved { record }
            }
            Err(LogError::StaleExit { .. }) => ExitAppendResult::StalePlacement,
            Err(LogError::StaleLeaderTerm { .. } | LogError::FutureLeaderTerm { .. }) => {
                ExitAppendResult::StaleLeaderTerm
            }
            Err(err) => ExitAppendResult::Error(err.to_string()),
        }
    }

    /// Report ephemeral readiness or startup failure for a job placement.
    pub fn report_ready(&self, report: ReadyReport) -> Result<(), String> {
        self.slow.time("report_ready", || match &self.inner {
            LogHandleInner::Embedded(log) => {
                log.report_ready(report);
                Ok(())
            }
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => {
                inner.report_ready(report);
                Ok(())
            }
            LogHandleInner::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.report_ready(report.clone()))
                .map_err(|e| e.to_string()),
        })
    }

    /// Register or update a worker entry in the log's ephemeral worker directory.
    pub fn register_worker(&self, worker: WorkerSummary) -> Result<(), String> {
        self.slow.time("register_worker", || match &self.inner {
            LogHandleInner::Embedded(log) => {
                log.register_worker(worker);
                Ok(())
            }
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => {
                inner.register_worker(worker);
                Ok(())
            }
            LogHandleInner::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.register_worker(worker.clone()))
                .map_err(|e| e.to_string()),
        })
    }

    /// Remove a worker entry from the log's ephemeral worker directory.
    pub fn unregister_worker(&self, worker_id: WorkerId) -> Result<(), String> {
        self.slow.time("unregister_worker", || match &self.inner {
            LogHandleInner::Embedded(log) => {
                log.unregister_worker(worker_id);
                Ok(())
            }
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => {
                inner.unregister_worker(worker_id);
                Ok(())
            }
            LogHandleInner::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.unregister_worker(worker_id))
                .map_err(|e| e.to_string()),
        })
    }

    /// Look up the current live [`PlacementRecord`] for `job_id`.
    pub fn placement(&self, job_id: JobId) -> Result<Option<PlacementRecord>, String> {
        match &self.inner {
            LogHandleInner::Embedded(log) => Ok(log.placement(job_id)),
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => Ok(inner.placement(job_id)),
            LogHandleInner::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.query_job(job_id))
                .map(|status| status.placement)
                .map_err(|e| e.to_string()),
        }
    }

    /// List all workers currently registered in the log's ephemeral worker directory.
    pub fn list_workers(&self) -> Result<Vec<WorkerSummary>, String> {
        match &self.inner {
            LogHandleInner::Embedded(log) => Ok(log.list_workers()),
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => Ok(inner.list_workers()),
            LogHandleInner::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.list_workers())
                .map_err(|e| e.to_string()),
        }
    }

    pub(crate) fn query_job(&self, job_id: JobId) -> Result<JobQueryStatus, String> {
        match &self.inner {
            LogHandleInner::Embedded(log) => Ok(log.query_job(job_id)),
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => Ok(inner.query_job(job_id)),
            LogHandleInner::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.query_job(job_id))
                .map_err(|e| e.to_string()),
        }
    }

    /// Snapshot all currently `Placed` or `Running` jobs in the backing log so a restarted
    /// scheduler reloads active placements instead of stranding them.
    pub fn list_placed_jobs(&self) -> Result<Vec<PlacedJobSnapshot>, String> {
        let summaries = match &self.inner {
            LogHandleInner::Embedded(log) => log.list_jobs(),
            #[cfg(test)]
            LogHandleInner::ShortPlacementBatch { inner, .. } => inner.list_jobs(),
            LogHandleInner::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.list_jobs())
                .map_err(|e| e.to_string())?,
        };
        let mut out = Vec::new();
        for summary in summaries {
            if !matches!(summary.state, JobState::Placed | JobState::Running) {
                continue;
            }
            let status = self.query_job(summary.job_id)?;
            if status.found
                && matches!(status.state, JobState::Placed | JobState::Running)
                && let (Some(request), Some(placement)) = (status.create_request, status.placement)
            {
                out.push(PlacedJobSnapshot {
                    job_id: status.job_id,
                    request,
                    placement,
                    ready: status.ready,
                    control_endpoint: status.control_endpoint,
                });
            }
        }
        Ok(out)
    }
}

fn classify_remote_placement_error(msg: String) -> PlacementAppendResult {
    if msg.starts_with("job ") && (msg.ends_with(" is not live") || msg.ends_with(" not found")) {
        PlacementAppendResult::JobNotLive(msg)
    } else if msg.starts_with("stale leader term") || msg.starts_with("future leader term") {
        PlacementAppendResult::LeaderTermMismatch(msg)
    } else if msg.starts_with("stale placement epoch") {
        let expected_min = parse_expected_min_epoch(&msg);
        PlacementAppendResult::StaleEpoch {
            expected_min,
            message: msg,
        }
    } else {
        PlacementAppendResult::Error(msg)
    }
}

fn parse_expected_min_epoch(msg: &str) -> Option<PlacementEpoch> {
    // Matches `LogError::StalePlacementEpoch` display format:
    // "stale placement epoch for <job id>: expected >= <min>, got <got>"
    let (_, after) = msg.split_once("expected >= ")?;
    let num_str = after.split([',', ' ']).next()?;
    num_str.parse::<u64>().ok().map(PlacementEpoch)
}

fn classify_remote_exit_error(msg: String) -> ExitAppendResult {
    if msg.starts_with("stale exit for ") {
        ExitAppendResult::StalePlacement
    } else if msg.starts_with("stale leader term") || msg.starts_with("future leader term") {
        ExitAppendResult::StaleLeaderTerm
    } else {
        ExitAppendResult::Error(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_error_classification_is_strictly_anchored() {
        assert!(matches!(
            classify_remote_placement_error("job job-0000000000000005 is not live".into()),
            PlacementAppendResult::JobNotLive(_)
        ));
        assert!(matches!(
            classify_remote_placement_error("job job-0000000000000005 not found".into()),
            PlacementAppendResult::JobNotLive(_)
        ));
        // Unanchored error mentioning "not found" must NOT be misclassified as JobNotLive.
        assert!(matches!(
            classify_remote_placement_error("io error: file not found".into()),
            PlacementAppendResult::Error(_)
        ));
        assert!(matches!(
            classify_remote_placement_error(
                "stale placement epoch for job-0000000000000001: expected >= 7, got 3".into()
            ),
            PlacementAppendResult::StaleEpoch {
                expected_min: Some(PlacementEpoch(7)),
                ..
            }
        ));
    }

    /// Each write the handle wraps reaches the timer under its own name. The timer here reports
    /// every call that takes any time at all, and a call is repeated until its line shows.
    #[test]
    fn every_wrapped_write_is_timed_under_its_name() {
        use rvisor_infra_log::ShardLog;
        use rvisor_protocol::{Attempt, ExitReason, HostArch, LeaseTerm, RECORD_VERSION};

        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink_lines = Arc::clone(&lines);
        let handle =
            LogHandle::embedded_log(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1))))
                .reporting_every_write_to(Arc::new(move |line: &str| {
                    sink_lines.lock().unwrap().push(line.to_owned())
                }));
        let job_id = JobId::new(0, 1);
        let exit = |job_id| ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Exited,
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 1,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let calls: [(&str, &dyn Fn()); 6] = [
            ("append_placements", &|| {
                let record =
                    PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 0, 0, 1);
                let _ = handle.append_placements(vec![(LeaderTerm(1), record)]);
            }),
            ("append_exit", &|| {
                let _ = handle.submit_exit(LeaderTerm(1), exit(job_id), None).wait();
            }),
            ("append_exits", &|| {
                let exits = [(); 2].map(|()| handle.submit_exit(LeaderTerm(1), exit(job_id), None));
                let _ = exits.map(ExitWrite::waiter(2));
            }),
            ("report_ready", &|| {
                let report = ReadyReport {
                    job_id,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    ready: true,
                    control_endpoint: String::new(),
                    error_code: 0,
                    error_message: String::new(),
                };
                handle.report_ready(report).unwrap();
            }),
            ("register_worker", &|| {
                let worker = WorkerSummary {
                    worker_id: 7,
                    identity: String::new(),
                    listen_addr: String::new(),
                    tunnel_addr: String::new(),
                    arch: HostArch::Arm64,
                    lease_term: LeaseTerm(1),
                    total_cpu_millis: 0,
                    free_cpu_millis: 0,
                    total_memory_mib: 0,
                    free_memory_mib: 0,
                    reclaimable: false,
                    draining: false,
                    active_jobs: 0,
                };
                handle.register_worker(worker).unwrap();
            }),
            ("unregister_worker", &|| {
                handle.unregister_worker(7).unwrap()
            }),
        ];
        for (name, call) in calls {
            let expected = format!("rvisor-infra-scheduler: slow log write {name}: ");
            let seen = (0..1_000).any(|_| {
                call();
                let lines = lines.lock().unwrap();
                lines.iter().any(|line| line.starts_with(&expected))
            });
            assert!(seen, "no line for {name}: {:?}", lines.lock().unwrap());
        }
    }

    /// A remote log takes placements one RPC at a time, and each RPC is timed by itself: three
    /// records give three lines, none for the batch.
    #[test]
    fn remote_placements_are_timed_one_rpc_at_a_time() {
        use rvisor_infra_log::{LogServer, ShardLog};
        use rvisor_protocol::Attempt;

        let server = LogServer::bind(
            "127.0.0.1:0",
            SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1))),
        )
        .unwrap();
        let (remote, _) = RemoteLogHandle::connect(&server.local_addr().to_string()).unwrap();
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink_lines = Arc::clone(&lines);
        let handle =
            LogHandle::remote(remote).reporting_every_write_to(Arc::new(move |line: &str| {
                sink_lines.lock().unwrap().push(line.to_owned())
            }));
        let items = (1..=3)
            .map(|seq| {
                let record = PlacementRecord::assigned(
                    JobId::new(0, seq),
                    7,
                    Attempt(1),
                    PlacementEpoch(1),
                    0,
                    0,
                    1,
                );
                (LeaderTerm(1), record)
            })
            .collect();
        assert_eq!(handle.append_placements(items).len(), 3);
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 3, "{lines:?}");
        for line in lines.iter() {
            assert!(
                line.starts_with("rvisor-infra-scheduler: slow log write append_placement: "),
                "{line}"
            );
        }
    }

    #[test]
    fn with_diagnostics_installs_sink_on_embedded_shard_log() {
        use rvisor_infra_log::ShardLog;

        let shared = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        assert!(!shared.has_diagnostic_sink());
        let (diagnostics, _rx) = Diagnostics::channel();
        let handle = LogHandle::embedded_log(shared.clone()).with_diagnostics(diagnostics);
        assert!(shared.has_diagnostic_sink());
        assert!(handle.embedded().unwrap().has_diagnostic_sink());
    }
}
