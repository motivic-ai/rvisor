//! Three-column GPU scoreboard (`native` | `runsc --nvproxy` | `rvisor-warden`).
//!
//! Per `docs/roadmap/gpu.md` (Step 10) and `AGENTS.md` ("gVisor is the comparison point"),
//! measures unmodified NVIDIA workloads (`nvidia-smi`, `cuda_plain`, `cuda_uvm`, and
//! optionally `torch_work`) in the same run on the same host across:
//! 1. **Native Linux** (host kernel directly)
//! 2. **`runsc --nvproxy`** (gVisor comparator, recording exact `runsc --version` and `--platform`)
//! 3. **`rvisor-warden`** (per-sandbox `rvisor-warden-gpuio` broker + `NvidiaProxy` + optional
//!    `--nvidia-driver-layer`, verifying virtual GPU UUID identity and host UUID non-leakage)
//!
//! Any column or workload that cannot run on the host stays empty with an explicit reason
//! rather than fabricating or extrapolating numbers. `--self-test` runs a deterministic
//! offline verification suite exercising all parsers, stats, table/JSON rendering, and
//! baseline comparison without requiring a GPU, `runsc`, or root privileges.

mod exec;
mod guest_image;
mod report;
mod runner;
mod verify;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::time::Duration;

pub use report::compare_gpu_reports;
pub use runner::run_gpu_scoreboard;
pub use verify::{
    parse_device_ioctl_ms, verify_ckpt_cycle_output, verify_cuda_probe_output,
    verify_nvidia_smi_output, verify_torch_output,
};

pub(crate) use exec::write_gpu_oci_bundle;
pub(crate) use guest_image::{
    AssembledGuestImage, DiscoveredGpu, RunscContainerGuard, RunscRootGuard,
    assemble_ckpt_guest_image, build_ckpt_probe, build_ckpt_ptx, discover_host_gpu0,
    discover_host_gpus, is_effective_root, privileged_cmd, resolve_probe_src_dir,
    resolve_sibling_bin, runsc_root_arg, set_dir_mode_0755, sudo_noninteractive_ok,
    validate_confined_dir,
};
pub(crate) use report::{
    json_as_f64, json_as_object, json_opt_f64, json_opt_str, json_opt_string, json_req_array,
    json_req_bool, json_req_f64, json_req_string, json_req_u64, json_req_usize, json_req_value,
    parse_json_root,
};
pub(crate) use runner::{OciCharDevice, discover_nvidia_oci_devices, runsc_supports_driver};

/// Default virtual GPU UUID presented to the guest (disable with `--guest-uuid none`).
pub const DEFAULT_GUEST_UUID: &str = "GPU-11111111-2222-3333-4444-555555555555";

/// Default virtual PCI bus address presented to the guest (disable with `--guest-pci none`).
pub const DEFAULT_GUEST_PCI: &str = "0000:00:00.0";

pub(super) const WORKLOAD_TIMEOUT: Duration = Duration::from_secs(120);
pub(super) const BROKER_READY_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const ABORT_REAP_GRACE: Duration = Duration::from_secs(5);
pub(super) const STANDARD_GUEST_PATH: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
pub(super) const STANDARD_GUEST_ENV: &[(&str, &str)] =
    &[("PATH", STANDARD_GUEST_PATH), ("CUDA_CACHE_DISABLE", "1")];

/// Supported GPU scoreboard workloads.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum GpuWorkload {
    NvidiaSmi,
    CudaPlain,
    CudaUvm,
    Torch,
    CkptCycle,
}

impl GpuWorkload {
    /// Canonical identifier used in CLI flags, tables, and JSON reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NvidiaSmi => "nvidia-smi",
            Self::CudaPlain => "cuda_plain",
            Self::CudaUvm => "cuda_uvm",
            Self::Torch => "torch_work",
            Self::CkptCycle => "ckpt_cycle",
        }
    }

    /// Parse a workload name from CLI or JSON.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "nvidia-smi" | "nvidia_smi" | "smi" => Ok(Self::NvidiaSmi),
            "cuda_plain" | "cuda-plain" => Ok(Self::CudaPlain),
            "cuda_uvm" | "cuda-uvm" => Ok(Self::CudaUvm),
            "torch" | "torch_work" | "torch-work" => Ok(Self::Torch),
            "ckpt_cycle" | "ckpt-cycle" => Ok(Self::CkptCycle),
            other => Err(format!(
                "unknown GPU workload `{other}` (expected: nvidia-smi, cuda_plain, cuda_uvm, torch, ckpt_cycle)"
            )),
        }
    }
}

/// Configuration for `rvisor-bench gpu`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuBenchConfig {
    /// Measured iterations per workload and column (default `3`, must be `>= 1`).
    pub iters: usize,
    /// Unmeasured warm-up iterations per workload and column (default `1`).
    pub warmup: usize,
    /// Workloads to execute (default `[NvidiaSmi, CudaPlain, CudaUvm]`).
    /// When `torch_python` is set and `Torch` is not already listed, `effective_workloads()`
    /// appends `Torch` automatically unless `workloads_explicit` is true.
    pub workloads: Vec<GpuWorkload>,
    /// Optional explicit path to `runsc` (auto-detected from `PATH` if `None`).
    pub runsc_bin: Option<PathBuf>,
    /// `runsc --platform` value (default `"systrap"`).
    pub runsc_platform: String,
    /// Skip the `runsc --nvproxy` column.
    pub skip_runsc: bool,
    /// Optional explicit path to `rvisor-warden` (defaults to sibling of current exe).
    pub warden_bin: Option<PathBuf>,
    /// Optional explicit path to `rvisor-warden-gpuio` (defaults to sibling of current exe).
    pub broker_bin: Option<PathBuf>,
    /// `rvisor-warden --platform` value (default `"systrap"` on `x86_64`, `"ptrace"` on `aarch64`).
    pub rvisor_platform: String,
    /// RVIM image blob ID hex for `rvisor-warden --image <id> --blob-dir <dir>`.
    pub image: Option<String>,
    /// Blob directory for `rvisor-warden --image`.
    pub blob_dir: Option<PathBuf>,
    /// Rootfs directory for `rvisor-warden --rootfs <dir> --run <path>`.
    pub rootfs: Option<PathBuf>,
    /// Host NVIDIA userspace driver layer for `rvisor-warden --nvidia-driver-layer <dir>`
    /// (only valid with explicit `--image` or `--rootfs`).
    pub driver_layer: Option<PathBuf>,
    /// Virtual GPU UUID presented to the guest via `guest-uuid=`
    /// (default `Some(DEFAULT_GUEST_UUID)`; pass `--guest-uuid none` to disable).
    pub guest_uuid: Option<String>,
    /// Virtual PCI address `dddd:bb:ss.f` via `guest-pci=`
    /// (default `Some(DEFAULT_GUEST_PCI)`; pass `--guest-pci none` to disable).
    pub guest_pci: Option<String>,
    /// Path to a Python interpreter with CUDA-enabled PyTorch (or `TORCH_PYTHON` env).
    pub torch_python: Option<PathBuf>,
    /// When `false` (default), hold `/dev/nvidia<minor>` open during the run to avoid
    /// first-open adapter initialization jitter.
    pub cold: bool,
    /// When `true`, return an error if no NVIDIA device/driver is present on the host.
    pub require_gpu: bool,
    /// Deterministic offline verification mode requiring no GPU, `runsc`, or root.
    pub self_test: bool,
}

impl Default for GpuBenchConfig {
    fn default() -> Self {
        Self {
            iters: 3,
            warmup: 1,
            workloads: vec![
                GpuWorkload::NvidiaSmi,
                GpuWorkload::CudaPlain,
                GpuWorkload::CudaUvm,
            ],
            runsc_bin: None,
            runsc_platform: "systrap".to_owned(),
            skip_runsc: false,
            warden_bin: None,
            broker_bin: None,
            rvisor_platform: default_rvisor_platform().to_owned(),
            image: None,
            blob_dir: None,
            rootfs: None,
            driver_layer: None,
            guest_uuid: Some(DEFAULT_GUEST_UUID.to_owned()),
            guest_pci: Some(DEFAULT_GUEST_PCI.to_owned()),
            torch_python: None,
            cold: false,
            require_gpu: false,
            self_test: false,
        }
    }
}

impl GpuBenchConfig {
    /// Validate configuration invariants before running.
    pub fn validate(&self) -> Result<(), String> {
        if self.iters == 0 {
            return Err("--iters must be >= 1".to_owned());
        }
        if self.workloads.is_empty() {
            return Err("--workloads must include at least one workload".to_owned());
        }
        if self.image.is_some() && self.blob_dir.is_none() {
            return Err("--image requires --blob-dir <dir>".to_owned());
        }
        if self.image.is_some() && self.rootfs.is_some() {
            return Err("cannot combine --image and --rootfs".to_owned());
        }
        if self.driver_layer.is_some() && self.image.is_none() && self.rootfs.is_none() {
            return Err(
                "--driver-layer requires --image/--blob-dir or --rootfs (auto-assembled guest images already include the host NVIDIA driver layer)"
                    .to_owned(),
            );
        }
        if let Some(ref uuid) = self.guest_uuid
            && uuid.trim().is_empty()
        {
            return Err("--guest-uuid must not be empty".to_owned());
        }
        Ok(())
    }

    /// Returns the workloads to run, automatically appending `GpuWorkload::Torch` when
    /// `torch_python` is configured and `Torch` is not already present.
    pub fn effective_workloads(&self) -> Vec<GpuWorkload> {
        let mut list = self.workloads.clone();
        if self.torch_python.is_some() && !list.contains(&GpuWorkload::Torch) {
            list.push(GpuWorkload::Torch);
        }
        list
    }
}

fn default_rvisor_platform() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        "systrap"
    }
    #[cfg(target_arch = "aarch64")]
    {
        "ptrace"
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        "auto"
    }
}

/// Summary statistics over one or more latency samples (in milliseconds).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LatencySummary {
    pub median: f64,
    pub min: f64,
    pub max: f64,
}

impl LatencySummary {
    /// Compute median, min, and max from a slice of finite samples.
    pub fn from_samples(samples: &[f64]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        let median = if n % 2 == 1 {
            sorted[n / 2]
        } else {
            (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
        };
        Some(Self {
            median,
            min: sorted[0],
            max: sorted[n - 1],
        })
    }
}

/// Measured results for a single `(workload, column)` cell.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnMetrics {
    pub runs: usize,
    pub passed: usize,
    /// Summary over successful runs only; `None` when `passed == 0`.
    pub wall_ms: Option<LatencySummary>,
    pub device_ioctl_ms: Option<LatencySummary>,
    pub isolation_ok: Option<bool>,
    pub verdict: String,
}

/// Status of one column cell in a [`WorkloadRow`].
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnStatus {
    Measured(ColumnMetrics),
    Empty { reason: String },
}

impl ColumnStatus {
    pub fn empty(reason: impl Into<String>) -> Self {
        Self::Empty {
            reason: reason.into(),
        }
    }

    pub fn is_measured_pass(&self) -> Option<bool> {
        match self {
            Self::Measured(m) => {
                let iso_ok = m.isolation_ok.unwrap_or(true);
                Some(m.runs > 0 && m.passed == m.runs && m.verdict == "PASS" && iso_ok)
            }
            Self::Empty { .. } => None,
        }
    }

    fn render_cell(&self) -> String {
        match self {
            Self::Empty { reason } => format!("— ({reason})"),
            Self::Measured(m) => {
                let wall_part = match m.wall_ms {
                    Some(w) => format!("{:.2} ms [{:.2}–{:.2}]", w.median, w.min, w.max),
                    None => "n/a".to_owned(),
                };
                let mut parts = vec![wall_part];
                if let Some(ioctl) = m.device_ioctl_ms {
                    parts.push(format!("ioctl {:.2} ms", ioctl.median));
                }
                if let Some(iso) = m.isolation_ok {
                    parts.push(if iso {
                        "iso=ok".to_owned()
                    } else {
                        "iso=FAIL".to_owned()
                    });
                }
                parts.push(format!("{}/{} {}", m.passed, m.runs, m.verdict));
                parts.join("; ")
            }
        }
    }
}

/// One row of the 3-column GPU scoreboard.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkloadRow {
    pub workload: GpuWorkload,
    pub native: ColumnStatus,
    pub runsc: ColumnStatus,
    pub rvisor: ColumnStatus,
}

/// The order in which each measured round ran its columns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColumnOrder {
    Fixed,
    Rotated,
}

impl ColumnOrder {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Rotated => "rotated",
        }
    }

    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "fixed" => Ok(Self::Fixed),
            "rotated" => Ok(Self::Rotated),
            other => Err(format!("unknown column_order `{other}`")),
        }
    }
}

/// Complete 3-column GPU scoreboard report.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuScoreboardReport {
    pub binary_version: String,
    pub host_os: String,
    pub host_arch: String,
    pub kernel: String,
    pub driver_version: Option<String>,
    pub runsc_version: Option<String>,
    pub runsc_platform: String,
    pub rvisor_platform: String,
    pub image_source: Option<String>,
    pub guest_env: Option<String>,
    pub timed_intervals: Option<String>,
    pub runsc_wrapper_ms: Option<LatencySummary>,
    pub iters: usize,
    pub warmup: usize,
    pub column_order: ColumnOrder,
    pub rows: Vec<WorkloadRow>,
    pub all_measured_passed: bool,
}
