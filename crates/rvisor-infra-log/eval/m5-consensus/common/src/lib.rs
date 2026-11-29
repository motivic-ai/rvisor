#![forbid(unsafe_code)]

//! Shared workload, WAL, state machine, and measurement utilities for the
//! M5 consensus benchmark spike.
//!
//! Every benchmark arm uses this exact crate so payload encoding/decoding,
//! state-machine idempotency deduplication, WAL serialization/fsync, and
//! latency/throughput accounting are 100% identical across arms.

pub mod state_machine;
pub mod wal;
pub mod workload;

pub use state_machine::{BatchApplyOutcome, ItemOutcome, ShardStateMachine};
pub use wal::{DurabilityMode, HardStateRecord, WalEntryRecord, WalFile, crc32_ieee};
pub use workload::{
    BenchResult, FailoverResult, LatencyTracker, MembershipResult, TempDirGuard, make_create_batch,
    make_create_batch_with_ids, now_unix_ms,
};
