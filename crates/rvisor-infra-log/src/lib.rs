#![forbid(unsafe_code)]

//! Single-node shard request log library, O(1) placement lookup, WAL/snapshot
//! persistence, and internal control-plane RPC framing (`rvisor-infra-log` v0).

mod error;
mod log;
pub mod rpc;
mod util;
mod wal;

pub use error::LogError;
pub use log::{
    CompactionStats, CreateOutcome, DedupEntry, ExitOutcome, JobEntry, JobState, LiveJobRoot,
    PlacementOutcome, ShardLog, ShardLogConfig, route_shard,
};
pub use util::{FastBuildHasher, FastHasher};
pub use wal::SyncMode;
