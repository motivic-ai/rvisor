#![forbid(unsafe_code)]

//! Single-node shard request log library, O(1) placement lookup, WAL/snapshot
//! persistence, and log client/server RPC (`rvisor-infra-log` v0).

mod error;
mod log;
pub mod rpc;
pub mod server;
mod util;
mod wal;

pub use error::LogError;
pub use log::{
    CompactionStats, CreateOutcome, DedupEntry, ExitOutcome, JobEntry, JobState, LiveJobRoot,
    PlacementOutcome, ShardLog, ShardLogConfig, route_shard,
};
pub use server::{
    JobQueryStatus, JobReadyStatus, LogClient, LogServer, PendingCreatesBatch, ReadyReport,
    SharedShardLog, handle_control_stream,
};
pub use util::{FastBuildHasher, FastHasher};
pub use wal::SyncMode;
