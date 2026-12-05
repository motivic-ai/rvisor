//! Thread-safe shared log state, TCP [`LogServer`], [`LogClient`], and
//! [`handle_control_stream`] multiplexer helper for `rvisor-infra-log`.
//!
//! Per the control-plane boundary, the request log is the interface between
//! `rvisor-infra-api`, `rvisor-infra-scheduler`, and `rvisor-infra-registry`:
//! - API appends creates/resumes, waits for readiness, queries placements and
//!   worker directory entries, and talks directly to workers for `terminate`.
//! - Scheduler follows pending creates via long-poll, commits placements and
//!   exits, updates ephemeral readiness, and maintains worker directory entries.
//! - Registry queries live job blob roots at GC mark time.

mod client;
mod handler;
mod listener;
mod raft_server;
mod shared;
mod shared_queries;

#[cfg(test)]
mod tests;

use std::time::Duration;

use rvisor_protocol::{
    Attempt, BlobId, Digest, ExitRecord, JobCreateRequest, JobId, LeaderTerm, PlacementEpoch,
    PlacementRecord, ShardId,
};

use crate::log::JobState;
use crate::rpc::{PendingCreate, WorkerSummary};

pub use client::{LogClient, probe_shard_capabilities};
pub use listener::{LogServer, handle_control_stream, handle_control_stream_mtls};
pub use shared::{PendingExit, SharedShardLog};

/// WAL write/sync duration above which [`SharedShardLog`] prints a slow-write line.
pub const SLOW_WAL_WRITE_BOUND: Duration = Duration::from_millis(100);

const MAX_CONCURRENT_CLIENTS: usize = 128;
const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(5);
const IDLE_READ_POLL: Duration = Duration::from_millis(50);
const ACTIVE_IO_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of pending creates returned in a single [`PendingCreatesBatch`].
///
/// Each encoded [`PendingCreate`] is 218 bytes, so 4,096 items serialize to
/// ~893 KiB — safely below `MAX_CONTROL_FRAME_PAYLOAD` (16 MiB). When more
/// pending items exist, `PendingCreatesBatch::log_index` is set to the last
/// returned item's `log_index` so callers paginate through the backlog without
/// skipping entries.
pub const MAX_POLL_PENDING_BATCH: usize = 4096;

/// Server-side upper bound on client-supplied `wait_ms` for long-poll RPCs
/// (`PollPendingCreates` and `WaitReady`). Prevents dead peers from pinning
/// handler threads indefinitely and prevents `u64::MAX` from overflowing
/// `Instant::checked_add` into an unintended 0 ms poll.
pub const MAX_LONG_POLL_WAIT_MS: u64 = 30_000;

/// Ephemeral readiness or spawn failure report passed to [`SharedShardLog::report_ready`]
/// and [`LogClient::report_ready`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadyReport {
    pub job_id: JobId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub ready: bool,
    pub control_endpoint: String,
    pub error_code: i32,
    pub error_message: String,
}

/// Result of [`LogClient::poll_pending_creates`] / [`SharedShardLog::poll_pending_creates`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingCreatesBatch {
    pub log_index: u64,
    pub leader_term: LeaderTerm,
    pub items: Vec<PendingCreate>,
}

/// Result of [`LogClient::wait_ready`] / [`SharedShardLog::wait_ready`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobReadyStatus {
    pub found: bool,
    pub job_id: JobId,
    pub state: JobState,
    pub placement: Option<PlacementRecord>,
    pub ready: bool,
    pub control_endpoint: String,
    pub failed_code: i32,
    pub failed_message: String,
    pub exit: Option<ExitRecord>,
    pub exit_count: u64,
}

/// Result of [`LogClient::query_job`] / [`SharedShardLog::query_job`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobQueryStatus {
    pub found: bool,
    pub job_id: JobId,
    pub state: JobState,
    pub create_request: Option<JobCreateRequest>,
    pub placement: Option<PlacementRecord>,
    pub ready: bool,
    pub control_endpoint: String,
    pub failed_code: i32,
    pub failed_message: String,
    pub exit: Option<ExitRecord>,
    pub exit_count: u64,
    pub last_snapshot: Option<Digest>,
    pub last_snapshot_incarnation: u64,
    pub incarnation: u64,
    pub result: Option<BlobId>,
}

impl JobQueryStatus {
    /// The snapshot taken in the job's current incarnation. A resume starts a new incarnation,
    /// and the snapshot it started from is not a snapshot of that one.
    pub fn current_snapshot(&self) -> Option<Digest> {
        self.last_snapshot
            .filter(|_| self.last_snapshot_incarnation == self.incarnation)
    }
}

/// Result of [`LogClient::query_job_location`] / [`SharedShardLog::query_job_location`] (Issue #2247):
/// the shard serving the read, the job's create request and current placement (when found), and
/// the hosting worker's registration (when placed and registered on that shard).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobLocation {
    pub shard_id: ShardId,
    pub found: bool,
    pub job_id: JobId,
    pub incarnation: u64,
    pub create_request: Option<JobCreateRequest>,
    pub placement: Option<PlacementRecord>,
    pub worker: Option<WorkerSummary>,
}

/// Home networks and mesh memberships currently hosted by live placements on a worker (#2352).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkerNetworks {
    pub network_ids: Vec<u64>,
    pub mesh_ids: Vec<u64>,
}

/// Captured Vivid snapshot compatibility metadata (`#2156`): re-exported from the durable shard
/// log state machine so callers share one type across WAL, Raft, and RPC layers.
pub use crate::log::VividSnapshotView;
