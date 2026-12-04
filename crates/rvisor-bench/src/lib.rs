#![forbid(unsafe_code)]

//! Benchmark harness, null worker, load generator, and join/drain/runtime scoreboards.

pub mod chatter;
pub mod create;
pub mod cutover;
pub mod drain;
pub mod gpu;
pub mod gpu_parity;
pub mod gpu_snapshot;
pub mod join;
pub mod loadgen;
pub mod null_worker;
pub mod runtime;
pub mod snapshot;
pub mod workloads;

/// Monotonic binary version tag for `rvisor-bench` (single source of truth from `rvisor-protocol`).
pub const BINARY_VERSION_TAG: &str = rvisor_protocol::BINARY_VERSION_TAG;

/// Canonical `-V` / `--version` line printed by `rvisor-bench`.
pub fn version_string() -> String {
    format!("rvisor-bench {BINARY_VERSION_TAG}")
}

pub use chatter::{ChatterBody, ChatterConfig, ChatterSummary, run_chatter};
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
pub use gpu_parity::{GpuParityConfig, GpuParityReport, run_gpu_parity_scoreboard};
pub use gpu_snapshot::{
    GpuSnapshotComparison, GpuSnapshotConfig, GpuSnapshotReport, HostGpuProbe,
    LiveSnapshotResumeRow, PercentileSummary, ProbedNvidiaGpu, StopRestoreRow, UuidRemapCloneRow,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_string_matches_protocol_tag() {
        assert_eq!(BINARY_VERSION_TAG, rvisor_protocol::BINARY_VERSION_TAG);
        assert_eq!(
            version_string(),
            format!("rvisor-bench {}", rvisor_protocol::BINARY_VERSION_TAG)
        );
    }

    #[test]
    fn reports_emit_binary_version_in_json_and_headers() {
        let expected_json = format!("\"binary_version\":\"{BINARY_VERSION_TAG}\"");
        let expected_hdr = format!("binary_version: {BINARY_VERSION_TAG}");

        let join = JoinReport::unimplemented_skeleton(JoinTarget::Local);
        assert_eq!(join.binary_version, BINARY_VERSION_TAG);
        assert!(join.format_json().contains(&expected_json));
        assert!(join.format_table().contains(&expected_hdr));

        let drain = DrainReport::unimplemented_skeleton(30_000);
        assert_eq!(drain.binary_version, BINARY_VERSION_TAG);
        assert!(drain.format_json().contains(&expected_json));
        assert!(drain.format_table().contains(&expected_hdr));

        let runtime = RuntimeBenchReport {
            binary_version: BINARY_VERSION_TAG.to_owned(),
            host_os: "linux",
            host_arch: "x86_64",
            host_cpus: 4,
            workload_kind: "probe".to_owned(),
            startup_iters: 1,
            syscall_iters: 1,
            pagefault_pages: 1,
            native: RuntimeColumn::unavailable("native", None, None, "test"),
            runsc: RuntimeColumn::unavailable("runsc", None, None, "test"),
            rvisor: vec![RuntimeColumn::unavailable("rvisor", None, None, "test")],
        };
        assert!(runtime.format_json().contains(&expected_json));
        assert!(runtime.format_table().contains(&expected_hdr));

        let workloads = workloads::WorkloadReport {
            binary_version: BINARY_VERSION_TAG.to_owned(),
            host_arch: "x86_64",
            host_cpus: 4,
            loadavg_start: "0.00".to_owned(),
            loadavg_end: "0.00".to_owned(),
            iters: 1,
            runsc: "skipped".to_owned(),
            rows: vec![],
        };
        assert!(workloads.format_json().contains(&expected_json));
        assert!(workloads.format_table().contains(&expected_hdr));

        let snapshot = SnapshotBenchReport {
            binary_version: BINARY_VERSION_TAG.to_owned(),
            host_os: "linux",
            host_arch: "x86_64",
            host_cpus: 4,
            workload_kind: "probe".to_owned(),
            runsc_release: None,
            runsc_platform: "systrap".to_owned(),
            rvisor_platform: "systrap".to_owned(),
            verify_scan: false,
            work_dir_fs: "ext4 (/)".to_owned(),
            density_size_bytes: 4096,
            scaling: vec![],
            density: vec![],
        };
        assert!(snapshot.format_json().contains(&expected_json));
        assert!(snapshot.format_table().contains(&expected_hdr));

        let cutover = CutoverReport {
            binary_version: BINARY_VERSION_TAG.to_owned(),
            host: "linux/x86_64".to_owned(),
            iters: 1,
            warmup: 0,
            max_fds_per_scm_msg: 253,
            rows: vec![],
        };
        assert!(cutover.format_json().contains(&expected_json));
        assert!(cutover.format_table().contains(&expected_hdr));

        let loadgen = LoadgenReport {
            binary_version: BINARY_VERSION_TAG.to_owned(),
            target: "http://127.0.0.1:8080".to_owned(),
            tier: LoadgenTier::OnDemand,
            requests: 0,
            concurrency: 1,
            retries_sent: 0,
            retries_matched: 0,
            terminates_sent: 0,
            terminates_ok: 0,
            terminate_errors: 0,
            elapsed_ms: 0.0,
            creates_per_sec: 0.0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
            duplicates: 0,
            losses: 0,
        };
        assert!(loadgen.format_json().contains(&expected_json));
        assert!(
            loadgen
                .format_human()
                .contains(&format!("binary_version   : {BINARY_VERSION_TAG}"))
        );

        let gpu = GpuScoreboardReport {
            binary_version: BINARY_VERSION_TAG.to_owned(),
            host_os: "linux".to_owned(),
            host_arch: "x86_64".to_owned(),
            kernel: "6.8.0".to_owned(),
            driver_version: None,
            runsc_version: None,
            runsc_platform: "systrap".to_owned(),
            rvisor_platform: "systrap".to_owned(),
            image_source: None,
            guest_env: None,
            timed_intervals: None,
            runsc_wrapper_ms: None,
            iters: 1,
            warmup: 0,
            column_order: gpu::ColumnOrder::Rotated,
            rows: vec![],
            all_measured_passed: true,
        };
        let gpu_json = gpu.to_json();
        assert!(gpu_json.contains(&expected_json));
        assert!(gpu.render_table().contains(&expected_hdr));
        let roundtrip = GpuScoreboardReport::from_json(&gpu_json).expect("roundtrip gpu json");
        assert_eq!(roundtrip.binary_version, BINARY_VERSION_TAG);

        // Legacy GPU JSON baseline without `binary_version` must still deserialize cleanly.
        let legacy_gpu_json = gpu_json.replace(&format!("{expected_json},"), "");
        assert!(!legacy_gpu_json.contains("binary_version"));
        let legacy = GpuScoreboardReport::from_json(&legacy_gpu_json)
            .expect("legacy gpu json without binary_version should parse");
        assert!(legacy.binary_version.is_empty());
    }
}
