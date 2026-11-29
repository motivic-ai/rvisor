#![forbid(unsafe_code)]

//! Benchmark harness, null worker, load generator, and join/drain scoreboards.

pub mod join;
pub mod loadgen;
pub mod null_worker;

pub use join::{JoinPhase, JoinReport, JoinTarget, PhaseStatus};
pub use loadgen::{LoadgenConfig, LoadgenReport, LoadgenTier, run_loadgen};
pub use null_worker::{NullWorkerConfig, NullWorkerState, OutboundFrame, run_null_worker};
