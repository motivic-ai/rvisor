#![forbid(unsafe_code)]

//! Benchmark harness, null worker, load generator, and join/drain/runtime scoreboards.

pub mod create;
pub mod drain;
pub mod join;
pub mod loadgen;
pub mod null_worker;
pub mod runtime;
pub mod snapshot;
pub mod workloads;

pub use create::{CreateBenchConfig, run_create_scoreboard};
pub use drain::{DrainConfig, DrainReport, DrainWorkerKind, run_drain_scoreboard};
pub use join::{JoinPhase, JoinReport, JoinTarget, PhaseStatus};
pub use loadgen::{LoadgenConfig, LoadgenReport, LoadgenTier, run_loadgen};
pub use null_worker::{NullWorkerConfig, NullWorkerState, OutboundFrame, run_null_worker};
pub use runtime::{
    MetricCell, RuntimeBenchConfig, RuntimeBenchReport, RuntimeColumn, run_runtime_scoreboard,
};
pub use snapshot::{
    SnapshotBenchConfig, SnapshotBenchReport, parse_byte_size, run_snapshot_scoreboard,
};
