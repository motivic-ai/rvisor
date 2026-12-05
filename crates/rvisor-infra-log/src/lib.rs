#![forbid(unsafe_code)]

//! Single-node shard request log library, O(1) placement lookup, WAL/snapshot
//! persistence, and log client/server RPC (`rvisor-infra-log` v0).

mod error;
mod log;
pub mod mtls;
pub mod raft;
pub mod rpc;
pub mod server;
pub mod stage_trace;
mod util;
mod wal;

pub use error::{ExitResultError, LogError};
pub use log::{
    CURRENT_SHARD_SM_VERSION, CompactionStats, CreateOutcome, DedupEntry, ExitOutcome, JobEntry,
    JobGroupMemberStatus, JobGroupRegistry, JobGroupState, JobState, LiveJobRoot, PlacementOutcome,
    SHARD_SM_VERSION_V2, ShardCapabilities, ShardLog, ShardLogConfig, ShardStateMachineVersion,
    route_shard, validate_exit_result_for,
};
pub use mtls::{
    DEFAULT_HANDSHAKE_TIMEOUT, DEFAULT_LOG_TLS_SERVER_NAME, LogMtlsConfig, LogMtlsConnector,
    LogMtlsError, LogMtlsListener, LogPeerRole, VerifiedLogPeer, verify_log_peer,
};
pub use server::{
    JobLocation, JobQueryStatus, JobReadyStatus, LogClient, LogServer, MAX_LONG_POLL_WAIT_MS,
    MAX_POLL_PENDING_BATCH, PendingCreatesBatch, ReadyReport, SLOW_WAL_WRITE_BOUND, SharedShardLog,
    VividSnapshotView, WorkerNetworks, handle_control_stream, handle_control_stream_mtls,
    probe_shard_capabilities,
};
pub use util::{
    FastBuildHasher, FastHasher, SLOW_WRITE_LOG_INTERVAL, SlowWriteEmit, SlowWriteGate,
    SlowWriteSink, SlowWriteTimer, format_slow_log_call_line,
};
pub use wal::SyncMode;

/// Shortest `within_ms` the API accepts for a `JobTier::Batch` create (60 s, interim).
pub const MIN_BATCH_WITHIN_MS: u64 = 60_000;

/// Longest `within_ms` the API accepts for a `JobTier::Batch` create (7 days).
pub const MAX_BATCH_WITHIN_MS: u64 = 7 * 24 * 60 * 60 * 1000;
