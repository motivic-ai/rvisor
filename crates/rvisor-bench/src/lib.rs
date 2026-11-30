#![forbid(unsafe_code)]

//! Benchmark harness, null worker, load generator, and join/drain/runtime scoreboards.

pub mod create;
pub mod cutover;
pub mod drain;
pub mod gpu;
pub mod gpu_snapshot;
pub mod join;
pub mod loadgen;
pub mod null_worker;
pub mod runtime;
pub mod snapshot;
pub mod workloads;

pub use create::{CreateBenchConfig, run_create_scoreboard};
pub use cutover::{
    CutoverBenchConfig, CutoverReport, CutoverRow, LatencyStats, SingleCutoverSample,
    run_cutover_benchmark, run_exec_blue_helper, run_exec_green_helper, run_scm_green_helper,
    run_single_exec_cutover, run_single_scm_cutover, verify_scm_rollback_on_green_crash,
};
pub use drain::{DrainConfig, DrainReport, DrainWorkerKind, GpuDrainSummary, run_drain_scoreboard};
pub use gpu::{
    GpuBenchConfig, GpuScoreboardReport, GpuWorkload, compare_gpu_reports, run_gpu_scoreboard,
};
pub use gpu_snapshot::{
    GpuSnapshotComparison, GpuSnapshotConfig, GpuSnapshotReport, HostGpuProbe,
    LiveSnapshotResumeRow, PercentileSummary, ProbedNvidiaGpu, UuidRemapCloneRow,
    UvmPreLockRefusalResult, ZeroCheckpointHandoverResult, compare_gpu_snapshot_reports,
    probe_host_gpu_prerequisites, run_gpu_snapshot_scoreboard,
};
pub use join::{JoinPhase, JoinReport, JoinTarget, PhaseStatus};
pub use loadgen::{LoadgenConfig, LoadgenReport, LoadgenTier, run_loadgen};
pub use null_worker::{NullWorkerConfig, NullWorkerState, OutboundFrame, run_null_worker};
pub use runtime::{
    MetricCell, RuntimeBenchConfig, RuntimeBenchReport, RuntimeColumn, run_runtime_scoreboard,
};
pub use snapshot::{
    SnapshotBenchConfig, SnapshotBenchReport, parse_byte_size, run_snapshot_scoreboard,
};
