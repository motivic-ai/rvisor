//! Unified log interface abstracting embedded colocated [`SharedShardLog`] and
//! standalone remote `rvisor-infra-log` TCP [`LogClient`] connections.
//!
//! Both modes drive the exact same scheduler placement, refusal-retry, readiness,
//! cancellation, and exit loops.

use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Mutex;
use std::time::Duration;

use rvisor_infra_log::rpc::{RpcError, WorkerSummary};
use rvisor_infra_log::{
    ExitOutcome, LogClient, LogError, PendingCreatesBatch, PlacementOutcome, ReadyReport,
    SharedShardLog,
};
use rvisor_protocol::{ExitRecord, JobId, LeaderTerm, PlacementRecord, ShardId, WorkerId};

const REMOTE_RPC_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Log rejected due to stale `PlacementEpoch`.
    StaleEpoch(String),
    /// Other rejection or transport error.
    Error(String),
}

/// Internal remote log handle keeping long-poll operations isolated from fast
/// mutations (`append_placement`, `append_exit`, `report_ready`, `register_worker`)
/// so a blocking `poll_pending_creates` never stalls worker events or exits.
pub struct RemoteLogHandle {
    addr: SocketAddr,
    poll_client: Mutex<Option<LogClient>>,
    ops_client: Mutex<Option<LogClient>>,
}

impl RemoteLogHandle {
    /// Resolve `addr` and verify initial connectivity via `ping()`.
    pub fn connect(addr: &str) -> io::Result<(Self, (ShardId, LeaderTerm, u64))> {
        let mut last_err = None;
        for sa in addr.to_socket_addrs()? {
            match LogClient::connect(sa, REMOTE_RPC_TIMEOUT) {
                Ok(mut client) => match client.ping() {
                    Ok(pong) => {
                        let handle = Self {
                            addr: sa,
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

    fn with_client<T, F>(&self, slot: &Mutex<Option<LogClient>>, mut f: F) -> Result<T, RpcError>
    where
        F: FnMut(&mut LogClient) -> Result<T, RpcError>,
    {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(LogClient::connect(self.addr, REMOTE_RPC_TIMEOUT)?);
            }
            let client = guard.as_mut().expect("client populated above");
            match f(client) {
                Ok(val) => return Ok(val),
                Err(err) => {
                    // Drop potentially broken stream and retry once on transient I/O errors.
                    *guard = None;
                    if attempt == 1 || !matches!(err, RpcError::Io(_)) {
                        return Err(err);
                    }
                }
            }
        }
        unreachable!("loop returns on second attempt")
    }
}

/// Shared handle to either an embedded colocated [`SharedShardLog`] or a standalone
/// remote `rvisor-infra-log` TCP server.
pub enum LogHandle {
    Embedded(SharedShardLog),
    Remote(RemoteLogHandle),
}

impl LogHandle {
    /// Return the embedded [`SharedShardLog`] if running in colocated mode.
    pub fn embedded(&self) -> Option<&SharedShardLog> {
        match self {
            Self::Embedded(log) => Some(log),
            Self::Remote(_) => None,
        }
    }

    /// Returns `true` when backed by a colocated [`SharedShardLog`].
    pub fn is_embedded(&self) -> bool {
        matches!(self, Self::Embedded(_))
    }

    /// Signal shutdown to wake blocked embedded long-pollers and RPC handlers.
    pub fn signal_shutdown(&self) {
        if let Self::Embedded(log) = self {
            log.signal_shutdown();
        }
    }

    /// Query `(shard_id, leader_term, log_index)` from the backing log.
    pub fn ping(&self) -> Result<(ShardId, LeaderTerm, u64), String> {
        match self {
            Self::Embedded(log) => Ok(log.ping()),
            Self::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.ping())
                .map_err(|e| e.to_string()),
        }
    }

    /// Long-poll for pending creates committed after `after_log_index`.
    pub fn poll_pending_creates(
        &self,
        after_log_index: u64,
        wait_ms: u64,
    ) -> Result<PendingCreatesBatch, String> {
        match self {
            Self::Embedded(log) => Ok(log.poll_pending_creates(after_log_index, wait_ms)),
            Self::Remote(remote) => remote
                .with_client(&remote.poll_client, |c| {
                    c.poll_pending_creates(after_log_index, wait_ms)
                })
                .map_err(|e| e.to_string()),
        }
    }

    /// Commit a [`PlacementRecord`] under strict `leader_term` fencing.
    pub fn append_placement(
        &self,
        leader_term: LeaderTerm,
        record: PlacementRecord,
    ) -> PlacementAppendResult {
        match self {
            Self::Embedded(log) => match log.append_placement(leader_term, record) {
                Ok(outcome) => PlacementAppendResult::Committed(outcome),
                Err(err @ (LogError::JobNotLive(_) | LogError::JobNotFound(_))) => {
                    PlacementAppendResult::JobNotLive(err.to_string())
                }
                Err(
                    err @ (LogError::StaleLeaderTerm { .. } | LogError::FutureLeaderTerm { .. }),
                ) => PlacementAppendResult::LeaderTermMismatch(err.to_string()),
                Err(err @ LogError::StalePlacementEpoch { .. }) => {
                    PlacementAppendResult::StaleEpoch(err.to_string())
                }
                Err(err) => PlacementAppendResult::Error(err.to_string()),
            },
            Self::Remote(remote) => {
                match remote.with_client(&remote.ops_client, |c| {
                    c.append_placement(leader_term, record)
                }) {
                    Ok(Ok(outcome)) => PlacementAppendResult::Committed(outcome),
                    Ok(Err(msg)) => classify_remote_placement_error(msg),
                    Err(err) => PlacementAppendResult::Error(err.to_string()),
                }
            }
        }
    }

    /// Commit an [`ExitRecord`] under strict `leader_term` fencing.
    pub fn append_exit(&self, leader_term: LeaderTerm, record: ExitRecord) -> ExitAppendResult {
        match self {
            Self::Embedded(log) => match log.append_exit(leader_term, record) {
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
            },
            Self::Remote(remote) => {
                match remote.with_client(&remote.ops_client, |c| c.append_exit(leader_term, record))
                {
                    Ok(Ok(ExitOutcome::Recorded {
                        record,
                        exit_count,
                        log_index,
                    })) => ExitAppendResult::Recorded {
                        record,
                        exit_count,
                        log_index,
                    },
                    Ok(Ok(ExitOutcome::Deduplicated { record, exit_count })) => {
                        ExitAppendResult::Deduplicated { record, exit_count }
                    }
                    Ok(Ok(ExitOutcome::NonTerminalMoved { record })) => {
                        ExitAppendResult::NonTerminalMoved { record }
                    }
                    Ok(Err(msg)) => classify_remote_exit_error(msg),
                    Err(err) => ExitAppendResult::Error(err.to_string()),
                }
            }
        }
    }

    /// Report ephemeral readiness or startup failure for a job placement.
    pub fn report_ready(&self, report: ReadyReport) -> Result<(), String> {
        match self {
            Self::Embedded(log) => {
                log.report_ready(report);
                Ok(())
            }
            Self::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.report_ready(report.clone()))
                .map_err(|e| e.to_string()),
        }
    }

    /// Register or update a worker entry in the log's ephemeral worker directory.
    pub fn register_worker(&self, worker: WorkerSummary) -> Result<(), String> {
        match self {
            Self::Embedded(log) => {
                log.register_worker(worker);
                Ok(())
            }
            Self::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.register_worker(worker.clone()))
                .map_err(|e| e.to_string()),
        }
    }

    /// Remove a worker entry from the log's ephemeral worker directory.
    pub fn unregister_worker(&self, worker_id: WorkerId) -> Result<(), String> {
        match self {
            Self::Embedded(log) => {
                log.unregister_worker(worker_id);
                Ok(())
            }
            Self::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.unregister_worker(worker_id))
                .map_err(|e| e.to_string()),
        }
    }

    /// Look up the current live [`PlacementRecord`] for `job_id`.
    pub fn placement(&self, job_id: JobId) -> Result<Option<PlacementRecord>, String> {
        match self {
            Self::Embedded(log) => Ok(log.placement(job_id)),
            Self::Remote(remote) => remote
                .with_client(&remote.ops_client, |c| c.query_job(job_id))
                .map(|status| status.placement)
                .map_err(|e| e.to_string()),
        }
    }
}

fn classify_remote_placement_error(msg: String) -> PlacementAppendResult {
    if msg.contains("is not live") || msg.contains("not found") {
        PlacementAppendResult::JobNotLive(msg)
    } else if msg.starts_with("stale leader term") || msg.starts_with("future leader term") {
        PlacementAppendResult::LeaderTermMismatch(msg)
    } else if msg.starts_with("stale placement epoch") {
        PlacementAppendResult::StaleEpoch(msg)
    } else {
        PlacementAppendResult::Error(msg)
    }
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
