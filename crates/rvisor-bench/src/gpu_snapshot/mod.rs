//! Step 13 GPU snapshot, UUID-remap clone, UVM pre-lock refusal, and zero-checkpoint
//! warden handover scoreboard (`rvisor-bench gpu-snapshot`).
//!
//! Per `docs/roadmap/gpu.md` (Step 13):
//! > on a native NVIDIA host `cargo xtask bench gpu-snapshot` exits `0`: a running CUDA
//! > model is snapshotted and keeps running, a clone starts and serves, a UVM sandbox is
//! > refused before any lock, and a warden is replaced under a running CUDA + UVM program
//! > with no checkpoint; pause and clone-start times against VRAM in use are in
//! > `BENCHMARKS.md`.
//!
//! Truthful reporting: whenever a host prerequisite is absent (no NVIDIA GPU, driver
//! older than R550 / missing `cuda-checkpoint` and `libcuda.so.1`, fewer than 2 identical
//! GPUs for cross-GPU UUID-remap clone, or missing warden/broker/probe binaries), the
//! affected scenario records an explicit `unavailable_reason` instead of fabricating or
//! extrapolating numbers.

mod control_rows;
mod native_rows;
mod probe;
mod report;
mod session;

#[cfg(test)]
mod tests;

use crate::drain::percentile;
use crate::snapshot::parse_byte_size;
use std::path::PathBuf;
use std::time::Duration;

pub use probe::{
    build_warden_gpu_run_args, format_nvidia_gpu_spec, normalize_pci_bus_id, parse_driver_major,
    parse_nvidia_smi_csv, parse_pci_rm_id, probe_host_gpu_prerequisites,
    run_gpu_snapshot_scoreboard,
};
pub use report::compare_gpu_snapshot_reports;

pub(crate) use probe::{
    find_in_path, read_kernel_release, read_nvidia_driver_version, resolve_sibling_bin,
    select_host_gpu,
};
pub(crate) use session::{
    ControlWardenSession, StampedLog, TempDirGuard, parse_blob_id_hex, realtime_ns,
    run_command_with_timeout, spawn_gpuio_broker, verify_committed_gpu_manifest,
};

/// Default VRAM sizes measured for `live_snapshot_resume` and `uuid_remap_clone`.
pub const DEFAULT_VRAM_SIZES_BYTES: &[u64] =
    &[64 * 1024 * 1024, 256 * 1024 * 1024, 1024 * 1024 * 1024];

/// Default measured iterations per scenario/size.
pub const DEFAULT_RUNS: usize = 3;

/// Default regression threshold (percentage) for `--compare`.
pub const DEFAULT_MAX_REGRESSION_PCT: f64 = 15.0;

/// Minimum NVIDIA driver major version supporting `cuda-checkpoint` (R550+).
pub(super) const MIN_CHECKPOINT_DRIVER_MAJOR: u32 = 550;

pub(super) const BROKER_READY_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const SCENARIO_TIMEOUT: Duration = Duration::from_secs(180);
pub(crate) const REAP_TIMEOUT: Duration = Duration::from_secs(10);

/// Configuration for `rvisor-bench gpu-snapshot`.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuSnapshotConfig {
    /// VRAM working-set sizes in bytes (each a positive multiple of 4 KiB).
    pub vram_sizes: Vec<u64>,
    /// Measured runs per scenario / VRAM size (must be `>= 1`).
    pub runs: usize,
    /// Optional explicit path to `rvisor-warden`.
    pub warden: Option<PathBuf>,
    /// Optional explicit path to `rvisor-warden-gpuio`.
    pub gpuio_broker: Option<PathBuf>,
    /// Optional path to a CUDA probe binary for live snapshot & clone runs.
    pub cuda_probe: Option<PathBuf>,
    /// Optional path to a CUDA+UVM probe binary for pre-lock refusal & handover runs.
    pub uvm_probe: Option<PathBuf>,
    /// Optional explicit GPU UUIDs (`[source, target]`) overriding `nvidia-smi` selection.
    pub gpu_uuids: Vec<String>,
    /// When `false` (default in native mode), missing prerequisites cause a non-zero exit
    /// with a diagnostic summary. When `true`, write the truthful report with N/A cells
    /// and exit `0` provided all measured invariants pass.
    pub allow_unavailable: bool,
    /// Deterministic offline verification mode (no GPU, `runsc`, or root required).
    pub self_test: bool,
    /// Maximum allowed latency regression percentage when `--compare` is used.
    pub max_regression_pct: f64,
}

impl Default for GpuSnapshotConfig {
    fn default() -> Self {
        Self {
            vram_sizes: DEFAULT_VRAM_SIZES_BYTES.to_vec(),
            runs: DEFAULT_RUNS,
            warden: None,
            gpuio_broker: None,
            cuda_probe: None,
            uvm_probe: None,
            gpu_uuids: Vec::new(),
            allow_unavailable: false,
            self_test: false,
            max_regression_pct: DEFAULT_MAX_REGRESSION_PCT,
        }
    }
}

impl GpuSnapshotConfig {
    /// Validate configuration invariants before execution.
    pub fn validate(&self) -> Result<(), String> {
        if self.runs == 0 {
            return Err("--runs must be >= 1".to_owned());
        }
        if self.vram_sizes.is_empty() {
            return Err("--vram-sizes must include at least one size".to_owned());
        }
        for &sz in &self.vram_sizes {
            if sz == 0 || !sz.is_multiple_of(4096) {
                return Err(format!(
                    "invalid VRAM size {sz}: must be a positive multiple of 4096 bytes"
                ));
            }
        }
        if !self.max_regression_pct.is_finite() || self.max_regression_pct < 0.0 {
            return Err("--max-regression-pct must be a finite number >= 0".to_owned());
        }
        for uuid in &self.gpu_uuids {
            if uuid.trim().is_empty() {
                return Err("--gpu-uuids must not contain empty entries".to_owned());
            }
        }
        Ok(())
    }

    /// Parse a comma-separated list of byte sizes (e.g. `64MiB,256MiB,1GiB`).
    pub fn parse_vram_sizes(raw: &str) -> Result<Vec<u64>, String> {
        let mut out = Vec::new();
        for tok in raw.split(',') {
            let tok = tok.trim();
            if tok.is_empty() {
                return Err(format!("invalid --vram-sizes `{raw}`: empty element"));
            }
            out.push(parse_byte_size(tok)?);
        }
        if out.is_empty() {
            return Err("--vram-sizes requires at least one size".to_owned());
        }
        Ok(out)
    }
}

/// Summary percentiles and raw samples (in milliseconds).
#[derive(Clone, Debug, PartialEq)]
pub struct PercentileSummary {
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
    pub samples: Vec<f64>,
}

impl PercentileSummary {
    /// Compute `p50`, `p95`, and `max` from finite samples, preserving the original sample order.
    pub fn from_samples(samples: &[f64]) -> Option<Self> {
        if samples.is_empty() || samples.iter().any(|v| !v.is_finite()) {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        Some(Self {
            p50: percentile(&sorted, 50.0),
            p95: percentile(&sorted, 95.0),
            max: sorted.last().copied().unwrap_or(0.0),
            samples: samples.to_vec(),
        })
    }
}

/// Default virtual guest PCI bus address exposed inside a GPU sandbox.
pub const DEFAULT_GUEST_PCI: &str = "0000:00:00.0";

/// Scenario 1: Live GPU snapshot & resume (`source_kept_running == true`).
#[derive(Clone, Debug, PartialEq)]
pub struct LiveSnapshotResumeRow {
    pub vram_bytes: u64,
    pub snapshot_pause_ms: Option<PercentileSummary>,
    pub source_kept_running: bool,
    pub checkpoint_count: u64,
    pub unavailable_reason: Option<String>,
    pub error: Option<String>,
}

/// Scenario 2a: `Stop` GPU snapshot + restore into a new warden with a new broker on the same card.
#[derive(Clone, Debug, PartialEq)]
pub struct StopRestoreRow {
    pub vram_bytes: u64,
    pub stop_snapshot_ms: Option<PercentileSummary>,
    pub restore_ms: Option<PercentileSummary>,
    pub helper_resume_ms: Option<PercentileSummary>,
    pub verified_mismatches_zero: bool,
    pub ptx_kernel_verified: bool,
    pub unavailable_reason: Option<String>,
    pub error: Option<String>,
}

/// Scenario 2: Cross-GPU UUID-remapped clone start & serve (`uuid_remapped == true`).
#[derive(Clone, Debug, PartialEq)]
pub struct UuidRemapCloneRow {
    pub vram_bytes: u64,
    pub clone_start_and_serve_ms: Option<PercentileSummary>,
    pub source_gpu_uuid: Option<String>,
    pub target_gpu_uuid: Option<String>,
    pub uuid_remapped: bool,
    pub unavailable_reason: Option<String>,
    pub error: Option<String>,
}

/// Scenario 3: UVM sandbox refused by the warden before any `cuCheckpointProcessLock`.
#[derive(Clone, Debug, PartialEq)]
pub struct UvmPreLockRefusalResult {
    pub refused: bool,
    pub refusal_latency_ms: Option<f64>,
    pub sandbox_unaffected: bool,
    pub refusal_reason: String,
    pub unavailable_reason: Option<String>,
    pub error: Option<String>,
}

/// Scenario 4: Zero-checkpoint blue-green warden handover under a running CUDA + UVM program.
#[derive(Clone, Debug, PartialEq)]
pub struct ZeroCheckpointHandoverResult {
    pub handover_pause_ms: Option<PercentileSummary>,
    pub checkpoint_count: u64,
    pub broker_epoch_before: u64,
    pub broker_epoch_after: u64,
    pub uvm_active: bool,
    pub guest_kept_running: bool,
    pub unavailable_reason: Option<String>,
    pub error: Option<String>,
}

/// Single NVIDIA GPU parsed from `nvidia-smi`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbedNvidiaGpu {
    pub index: u32,
    pub name: String,
    pub uuid: String,
    pub pci_bus_id: String,
    pub memory_total_mib: u64,
    pub driver_version: String,
}

/// Host readiness probe for native Step 13 execution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostGpuProbe {
    pub gpus: Vec<ProbedNvidiaGpu>,
    pub driver_version: Option<String>,
    pub driver_major: Option<u32>,
    pub cuda_checkpoint_bin: Option<PathBuf>,
    pub libcuda_present: bool,
    pub warden_bin: Option<PathBuf>,
    pub gpuio_broker_bin: Option<PathBuf>,
    pub missing_prerequisites: Vec<String>,
}

/// Complete Step 13 GPU snapshot & handover scoreboard report.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuSnapshotReport {
    pub mode: String,
    pub host_os: String,
    pub host_arch: String,
    pub kernel: String,
    pub driver_version: Option<String>,
    pub gpu_count: usize,
    pub runs: usize,
    pub live_snapshot_resume: Vec<LiveSnapshotResumeRow>,
    pub stop_and_restore: Vec<StopRestoreRow>,
    pub uuid_remap_clone: Vec<UuidRemapCloneRow>,
    pub uvm_pre_lock_refusal: UvmPreLockRefusalResult,
    pub zero_checkpoint_handover: ZeroCheckpointHandoverResult,
    pub missing_prerequisites: Vec<String>,
    pub invariants_passed: bool,
}

/// Result of comparing a [`GpuSnapshotReport`] against a saved baseline.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuSnapshotComparison {
    pub compared_metrics: usize,
    pub regressions: Vec<String>,
    pub summary: String,
}
