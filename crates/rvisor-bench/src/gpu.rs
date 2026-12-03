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

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_warden_gpu::driver_layer::{
    DriverLayerArch, DriverLayerConfig, DriverLayerEntry, DriverLayerManifest, MaterializeMode,
};
use rvisor_warden_gpu::passthrough::CapabilityMask;

use crate::drain::{ChildGuard, escape_json, write_atomic};
use crate::runtime::{probe_runsc_version, resolve_runsc_bin};

/// Default virtual GPU UUID presented to the guest (disable with `--guest-uuid none`).
pub const DEFAULT_GUEST_UUID: &str = "GPU-11111111-2222-3333-4444-555555555555";

/// Default virtual PCI bus address presented to the guest (disable with `--guest-pci none`).
pub const DEFAULT_GUEST_PCI: &str = "0000:00:00.0";

const WORKLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const BROKER_READY_TIMEOUT: Duration = Duration::from_secs(10);
const ABORT_REAP_GRACE: Duration = Duration::from_secs(5);
const MAX_JSON_DEPTH: usize = 64;
const STANDARD_GUEST_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const STANDARD_GUEST_ENV: &[(&str, &str)] =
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

impl GpuScoreboardReport {
    /// Recompute `all_measured_passed` from `self.rows`.
    pub fn compute_all_measured_passed(rows: &[WorkloadRow]) -> bool {
        rows.iter().all(|row| {
            [&row.native, &row.runsc, &row.rvisor]
                .into_iter()
                .all(|col| col.is_measured_pass().unwrap_or(true))
        })
    }

    /// Render a GitHub-style Markdown 3-column scoreboard table.
    pub fn render_table(&self) -> String {
        let driver = self.driver_version.as_deref().unwrap_or("none");
        let runsc_hdr = format_runsc_header(
            self.runsc_version.as_deref(),
            &self.runsc_platform,
            &self.rows,
        );
        let mut out = String::new();
        out.push_str(
            "=== rvisor 3-column GPU scoreboard (native | runsc --nvproxy | rvisor-warden) ===\n",
        );
        out.push_str(&format!(
            "host: {}/{} (kernel {}) | binary_version: {} | nvidia driver: {} | iters={} warmup={} order={}\n",
            self.host_os,
            self.host_arch,
            self.kernel,
            self.binary_version,
            driver,
            self.iters,
            self.warmup,
            self.column_order.as_str()
        ));
        out.push_str(&format!(
            "runsc: {runsc_hdr} | rvisor-warden: --platform={}\n",
            self.rvisor_platform
        ));
        if let Some(ref src) = self.image_source {
            out.push_str(&format!("guest image: {src}\n"));
        }
        if let Some(ref env_desc) = self.guest_env {
            out.push_str(&format!("guest env: {env_desc}\n"));
        }
        if let Some(ref intervals) = self.timed_intervals {
            out.push_str(&format!("timed intervals: {intervals}\n"));
        }
        if let Some(w) = self.runsc_wrapper_ms {
            out.push_str(&format!(
                "runsc wrapper (sudo -n -- timeout -k 5 {} true): {:.2} ms [{:.2}–{:.2}] (not subtracted)\n",
                WORKLOAD_TIMEOUT.as_secs(),
                w.median,
                w.min,
                w.max
            ));
        }
        out.push('\n');
        out.push_str(&format!(
            "| Workload | Native Linux | runsc --nvproxy ({}) | rvisor-warden ({}) |\n",
            self.runsc_platform, self.rvisor_platform
        ));
        out.push_str("|---|---|---|---|\n");
        for row in &self.rows {
            out.push_str(&format!(
                "| `{}` | {} | {} | {} |\n",
                row.workload.as_str(),
                row.native.render_cell(),
                row.runsc.render_cell(),
                row.rvisor.render_cell(),
            ));
        }
        out.push_str(&format!(
            "\nall_measured_passed: {}\n",
            self.all_measured_passed
        ));
        out
    }

    /// Alias for [`Self::render_table`] matching sibling `rvisor-bench` modules.
    pub fn format_table(&self) -> String {
        self.render_table()
    }

    /// Serialize the report to compact JSON without external dependencies.
    pub fn to_json(&self) -> String {
        let driver = json_opt_str(self.driver_version.as_deref());
        let runsc_ver = json_opt_str(self.runsc_version.as_deref());
        let image_src = json_opt_str(self.image_source.as_deref());
        let guest_env = json_opt_str(self.guest_env.as_deref());
        let timed_intervals = json_opt_str(self.timed_intervals.as_deref());
        let runsc_wrapper = match &self.runsc_wrapper_ms {
            Some(l) => latency_summary_to_json(l),
            None => "null".to_owned(),
        };
        let rows: Vec<String> = self
            .rows
            .iter()
            .map(|r| {
                format!(
                    "{{\"workload\":\"{}\",\"native\":{},\"runsc\":{},\"rvisor\":{}}}",
                    escape_json(r.workload.as_str()),
                    column_status_to_json(&r.native),
                    column_status_to_json(&r.runsc),
                    column_status_to_json(&r.rvisor),
                )
            })
            .collect();
        format!(
            "{{\"scoreboard\":\"gpu\",\"binary_version\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"kernel\":\"{}\",\"driver_version\":{driver},\"runsc_version\":{runsc_ver},\"runsc_platform\":\"{}\",\"rvisor_platform\":\"{}\",\"image_source\":{image_src},\"guest_env\":{guest_env},\"timed_intervals\":{timed_intervals},\"runsc_wrapper_ms\":{runsc_wrapper},\"iters\":{},\"warmup\":{},\"column_order\":\"{}\",\"all_measured_passed\":{},\"rows\":[{}]}}",
            escape_json(&self.binary_version),
            escape_json(&self.host_os),
            escape_json(&self.host_arch),
            escape_json(&self.kernel),
            escape_json(&self.runsc_platform),
            escape_json(&self.rvisor_platform),
            self.iters,
            self.warmup,
            self.column_order.as_str(),
            self.all_measured_passed,
            rows.join(",")
        )
    }

    /// Alias for [`Self::to_json`] matching sibling `rvisor-bench` modules.
    pub fn format_json(&self) -> String {
        self.to_json()
    }

    /// Parse a report from JSON produced by [`Self::to_json`].
    pub fn from_json(s: &str) -> Result<Self, String> {
        let val = JsonParser::new(s).parse_root()?;
        let obj = val.as_object("report")?;
        let binary_version = obj.opt_string("binary_version")?.unwrap_or_default();
        let host_os = obj.req_string("host_os")?;
        let host_arch = obj.req_string("host_arch")?;
        let kernel = obj.req_string("kernel")?;
        let driver_version = obj.opt_string("driver_version")?;
        let runsc_version = obj.opt_string("runsc_version")?;
        let runsc_platform = obj.req_string("runsc_platform")?;
        let rvisor_platform = obj.req_string("rvisor_platform")?;
        let image_source = obj.opt_string("image_source")?;
        let guest_env = obj.opt_string("guest_env")?;
        let timed_intervals = obj.opt_string("timed_intervals")?;
        let runsc_wrapper_ms = match obj.0.get("runsc_wrapper_ms") {
            None | Some(JsonVal::Null) => None,
            Some(v) => Some(latency_summary_from_json(v)?),
        };
        let iters = obj.req_usize("iters")?;
        let warmup = obj.req_usize("warmup")?;
        let column_order = match obj.opt_string("column_order")? {
            Some(s) => ColumnOrder::parse(&s)?,
            None => ColumnOrder::Fixed,
        };
        let all_measured_passed = obj.req_bool("all_measured_passed")?;
        let rows_arr = obj.req_array("rows")?;
        let mut rows = Vec::with_capacity(rows_arr.len());
        for item in rows_arr {
            let row_obj = item.as_object("row")?;
            let workload = GpuWorkload::parse(&row_obj.req_string("workload")?)?;
            let native = column_status_from_json(row_obj.req_value("native")?)?;
            let runsc = column_status_from_json(row_obj.req_value("runsc")?)?;
            let rvisor = column_status_from_json(row_obj.req_value("rvisor")?)?;
            rows.push(WorkloadRow {
                workload,
                native,
                runsc,
                rvisor,
            });
        }
        Ok(Self {
            binary_version,
            host_os,
            host_arch,
            kernel,
            driver_version,
            runsc_version,
            runsc_platform,
            rvisor_platform,
            image_source,
            guest_env,
            timed_intervals,
            runsc_wrapper_ms,
            iters,
            warmup,
            column_order,
            rows,
            all_measured_passed,
        })
    }

    /// Atomically save this report as JSON to `path`.
    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.to_json() + "\n"))
    }
}

/// Produce a human-readable delta summary comparing `current` against `baseline`.
pub fn compare_gpu_reports(
    current: &GpuScoreboardReport,
    baseline: &GpuScoreboardReport,
) -> String {
    let mut out = String::from("--- GPU Scoreboard Comparison vs Baseline ---\n");
    if current.column_order != baseline.column_order {
        out.push_str(&format!(
            "  column order differs: current {}, baseline {}\n",
            current.column_order.as_str(),
            baseline.column_order.as_str()
        ));
    }
    let mut compared = 0usize;
    for cur_row in &current.rows {
        let Some(base_row) = baseline
            .rows
            .iter()
            .find(|r| r.workload == cur_row.workload)
        else {
            continue;
        };
        for (col_name, cur_col, base_col) in [
            ("native", &cur_row.native, &base_row.native),
            ("runsc", &cur_row.runsc, &base_row.runsc),
            ("rvisor", &cur_row.rvisor, &base_row.rvisor),
        ] {
            if let (ColumnStatus::Measured(c), ColumnStatus::Measured(b)) = (cur_col, base_col) {
                compared += 1;
                let wall_part = match (c.wall_ms, b.wall_ms) {
                    (Some(cw), Some(bw)) => {
                        let delta = cw.median - bw.median;
                        let pct = if bw.median > 0.0 {
                            (delta / bw.median) * 100.0
                        } else {
                            0.0
                        };
                        format!(
                            "wall {:.2} vs {:.2} ms ({:+.2} ms / {:+.1}%)",
                            cw.median, bw.median, delta, pct
                        )
                    }
                    (Some(cw), None) => format!("wall {:.2} ms vs n/a", cw.median),
                    (None, Some(bw)) => format!("wall n/a vs {:.2} ms", bw.median),
                    (None, None) => "wall n/a vs n/a".to_owned(),
                };
                let ioctl_part = match (c.device_ioctl_ms, b.device_ioctl_ms) {
                    (Some(ci), Some(bi)) => {
                        let di = ci.median - bi.median;
                        format!(
                            " | ioctl {:.2} vs {:.2} ms ({:+.2} ms)",
                            ci.median, bi.median, di
                        )
                    }
                    _ => String::new(),
                };
                let verdict_part = if c.verdict != b.verdict {
                    format!(" | verdict {} -> {}", b.verdict, c.verdict)
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    "  {:11} {:6} : {wall_part}{ioctl_part}{verdict_part}\n",
                    cur_row.workload.as_str(),
                    col_name,
                ));
            }
        }
    }
    if compared == 0 {
        out.push_str("  (no overlapping measured cells between current report and baseline)\n");
    }
    out
}

// ---------------------------------------------------------------------------
// Workload correctness & telemetry parsers (pure, unit-tested)
// ---------------------------------------------------------------------------

/// Verify `nvidia-smi` output for correctness and (in sandbox mode) virtual GPU isolation.
///
/// Accepts either CSV output (`nvidia-smi --query-gpu=uuid,pci.bus_id --format=csv,noheader`
/// or `--query-gpu=index,name,uuid,pci.bus_id --format=csv,noheader`) or `nvidia-smi -L`
/// output (`GPU 0: ... (UUID: GPU-...)`).
///
/// Fail-closed: if `forbidden_host_uuid` is supplied and appears anywhere in `stdout`
/// (case-insensitive), returns `Err`.
pub fn verify_nvidia_smi_output(
    stdout: &str,
    expected_guest_uuid: Option<&str>,
    forbidden_host_uuid: Option<&str>,
    expect_single_gpu: bool,
) -> Result<(), String> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return Err("nvidia-smi produced empty output".to_owned());
    }

    let lower_all = stdout.to_ascii_lowercase();
    if let Some(host_uuid) = forbidden_host_uuid {
        let host_uuid = host_uuid.trim();
        if !host_uuid.is_empty() && lower_all.contains(&host_uuid.to_ascii_lowercase()) {
            return Err(format!(
                "host GPU UUID leaked into nvidia-smi output: {host_uuid}"
            ));
        }
    }

    let gpu_lines: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| line.to_ascii_uppercase().contains("GPU-"))
        .collect();

    if gpu_lines.is_empty() {
        return Err(format!(
            "nvidia-smi output contained no GPU UUID line (got {} line(s))",
            lines.len()
        ));
    }

    if expect_single_gpu && gpu_lines.len() != 1 {
        return Err(format!(
            "expected exactly 1 GPU line in nvidia-smi output, got {}",
            gpu_lines.len()
        ));
    }

    if let Some(expected) = expected_guest_uuid {
        let expected = expected.trim();
        if !expected.is_empty() {
            let expected_lower = expected.to_ascii_lowercase();
            let found = gpu_lines
                .iter()
                .any(|l| l.to_ascii_lowercase().contains(&expected_lower));
            if !found {
                return Err(format!(
                    "expected virtual GPU UUID `{expected}` not found in nvidia-smi output"
                ));
            }
        }
    }

    Ok(())
}

/// Verify `cuda_plain` or `cuda_uvm` probe output.
///
/// Accepts lines reporting `mismatches=0` (and rejects any non-zero `mismatches=<n>` or
/// any `FAIL` line). Also accepts explicit `PASS` lines when no `mismatches=` token is present.
pub fn verify_cuda_probe_output(stdout: &str) -> Result<(), String> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return Err("CUDA probe produced empty output".to_owned());
    }

    for line in &lines {
        if has_token(line, "FAIL") {
            return Err(format!("CUDA probe failed: {line}"));
        }
    }

    let mut saw_mismatches = false;
    for line in &lines {
        if let Some(val) = extract_kv_u64(line, "mismatches=") {
            saw_mismatches = true;
            if val != 0 {
                return Err(format!("CUDA probe reported mismatches={val}: {line}"));
            }
        }
    }
    if saw_mismatches {
        return Ok(());
    }

    if lines
        .iter()
        .any(|l| has_token(l, "PASS") || l.contains(": OK"))
    {
        return Ok(());
    }

    Err(format!(
        "CUDA probe output missing `mismatches=0` or `PASS` marker: {}",
        lines.last().copied().unwrap_or("")
    ))
}

/// Verify `torch_work.py` output.
///
/// Matches `crates/rvisor-warden-gpu/tools/native_gpu_probe/torch_work.py` (`torch_work: OK ...`
/// or `torch_work: FAIL ...`) as well as generic `mismatches=0` / `PASS` / `ok=1` markers.
pub fn verify_torch_output(stdout: &str) -> Result<(), String> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return Err("torch workload produced empty output".to_owned());
    }

    for line in &lines {
        if has_token(line, "FAIL") {
            return Err(format!("torch workload failed: {line}"));
        }
    }

    let mut saw_mismatches = false;
    for line in &lines {
        if let Some(val) = extract_kv_u64(line, "mismatches=") {
            saw_mismatches = true;
            if val != 0 {
                return Err(format!("torch workload reported mismatches={val}: {line}"));
            }
        }
    }
    if saw_mismatches {
        return Ok(());
    }

    for line in &lines {
        if line.starts_with("torch_work: OK")
            || has_token(line, "PASS")
            || extract_kv_u64(line, "ok=") == Some(1)
        {
            return Ok(());
        }
    }

    Err(format!(
        "torch workload output missing `torch_work: OK`, `PASS`, `ok=1`, or `mismatches=0`: {}",
        lines.last().copied().unwrap_or("")
    ))
}

pub fn verify_ckpt_cycle_output(stdout: &str) -> Result<(), String> {
    let mut last_line: Option<&str> = None;
    let mut explicit_fail: Option<&str> = None;
    let mut first_err: Option<String> = None;
    let mut ok_line: Option<&str> = None;

    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        last_line = Some(line);
        if line.starts_with("ckpt_cycle: FAIL") {
            explicit_fail = Some(line);
        } else if first_err.is_none() && has_token(line, "FAIL") {
            first_err = Some(format!("ckpt_cycle failed: {line}"));
        } else if first_err.is_none()
            && let Some(val) = extract_kv_u64(line, "mismatches=")
            && val != 0
        {
            first_err = Some(format!("ckpt_cycle reported mismatches={val}: {line}"));
        }
        if line.starts_with("ckpt_cycle: OK ") {
            ok_line = Some(line);
        }
    }

    let Some(last_line) = last_line else {
        return Err("ckpt_cycle produced empty output".to_owned());
    };
    if let Some(fail_line) = explicit_fail {
        return Err(fail_line.to_owned());
    }
    if let Some(err) = first_err {
        return Err(err);
    }

    let Some(ok_line) = ok_line else {
        return Err(format!(
            "ckpt_cycle output missing `ckpt_cycle: OK` line: {last_line}"
        ));
    };

    let Some(quiesce_ms) = extract_kv_f64(ok_line, "quiesce_ms=") else {
        return Err(format!("ckpt_cycle OK line missing quiesce_ms: {ok_line}"));
    };
    let Some(resume_ms) = extract_kv_f64(ok_line, "resume_ms=") else {
        return Err(format!("ckpt_cycle OK line missing resume_ms: {ok_line}"));
    };
    if quiesce_ms < 0.0 || resume_ms < 0.0 {
        return Err(format!("ckpt_cycle OK line has negative timing: {ok_line}"));
    }
    match extract_unique_kv_u64(ok_line, "mismatches=") {
        Ok(Some(0)) => Ok(()),
        Ok(Some(n)) => Err(format!("ckpt_cycle reported mismatches={n}: {ok_line}")),
        Ok(None) => Err(format!(
            "ckpt_cycle OK line missing mismatches=0: {ok_line}"
        )),
        Err(e) => Err(format!("ckpt_cycle OK line invalid: {e}")),
    }
}

fn extract_ckpt_cycle_fail_line(stdout: &str) -> Option<&str> {
    stdout
        .lines()
        .map(str::trim)
        .rev()
        .find(|l| l.starts_with("ckpt_cycle: FAIL"))
}

/// Parse total device-ioctl time in milliseconds from `NVTRACE_STATS` / `RVISOR_NV_STATS`
/// summary lines or inline telemetry.
///
/// Matches `nvtrace.c` and `native_gpu_scoreboard.sh`:
/// `nvstat 1 pid=1234 mode=native ioctls=413 ioctl_ns=100500000 samples=413 dropped=0`
/// Sums `ioctl_ns=` across all `nvstat` lines (in case multiple processes wrote stats),
/// or falls back to standalone `device_ioctl_ms=`, `ioctl_ms=`, `ioctl_us=`, or `ioctl_ns=`.
pub fn parse_device_ioctl_ms(stderr_and_stdout: &str) -> Option<f64> {
    let mut nvstat_ns: u64 = 0;
    let mut saw_nvstat = false;

    for line in stderr_and_stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("nvstat ")
            && let Some(ns) = extract_kv_u64(trimmed, "ioctl_ns=")
        {
            nvstat_ns = nvstat_ns.saturating_add(ns);
            saw_nvstat = true;
        }
    }
    if saw_nvstat {
        return Some(nvstat_ns as f64 / 1_000_000.0);
    }

    // Fallback for single-line summary formats (e.g. `device_ioctl_ms=12.34`, `ioctl_us=12340`).
    for line in stderr_and_stdout.lines() {
        let trimmed = line.trim();
        if let Some(ms) = extract_kv_f64(trimmed, "device_ioctl_ms=") {
            return Some(ms);
        }
        if let Some(ms) = extract_kv_f64(trimmed, "ioctl_ms=") {
            return Some(ms);
        }
        if let Some(us) = extract_kv_f64(trimmed, "ioctl_us=") {
            return Some(us / 1_000.0);
        }
        if let Some(ns) = extract_kv_u64(trimmed, "ioctl_ns=") {
            return Some(ns as f64 / 1_000_000.0);
        }
    }

    None
}

fn has_token(line: &str, token: &str) -> bool {
    line.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .any(|t| t == token)
}

fn extract_kv_u64(line: &str, key: &str) -> Option<u64> {
    for tok in line.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(key) {
            let digits = rest.trim_end_matches(|c: char| !c.is_ascii_digit());
            if !digits.is_empty()
                && let Ok(v) = digits.parse::<u64>()
            {
                return Some(v);
            }
        }
    }
    None
}

fn extract_unique_kv_u64(line: &str, key: &str) -> Result<Option<u64>, String> {
    let mut found = None;
    for tok in line.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(key) {
            if found.is_some() {
                return Err(format!("duplicate `{key}` token in `{line}`"));
            }
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid `{key}` token `{tok}` in `{line}`"));
            }
            let v = rest
                .parse::<u64>()
                .map_err(|e| format!("invalid `{key}` token `{tok}` in `{line}`: {e}"))?;
            found = Some(v);
        }
    }
    Ok(found)
}

fn extract_kv_f64(line: &str, key: &str) -> Option<f64> {
    for tok in line.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(key) {
            let num = rest
                .trim_end_matches(|c: char| !matches!(c, '0'..='9' | '.' | '-' | '+' | 'e' | 'E'));
            if !num.is_empty()
                && let Ok(v) = num.parse::<f64>()
                && v.is_finite()
            {
                return Some(v);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Runner: self-test & live host
// ---------------------------------------------------------------------------

/// Run the 3-column GPU scoreboard (or deterministic offline `--self-test`).
pub fn run_gpu_scoreboard(config: &GpuBenchConfig) -> Result<GpuScoreboardReport, String> {
    config.validate()?;
    if config.self_test {
        return run_self_test(config);
    }
    run_live_gpu_scoreboard(config)
}

fn run_self_test(config: &GpuBenchConfig) -> Result<GpuScoreboardReport, String> {
    let host_uuid = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let guest_uuid = config.guest_uuid.as_deref().unwrap_or(DEFAULT_GUEST_UUID);
    let guest_pci = config.guest_pci.as_deref().unwrap_or(DEFAULT_GUEST_PCI);

    // 1. Verify nvidia-smi positive + leak-detection negative tests.
    let good_smi = format!("{guest_uuid}, {guest_pci}\n");
    verify_nvidia_smi_output(&good_smi, Some(guest_uuid), Some(host_uuid), true)
        .map_err(|e| format!("self-test nvidia-smi pass check failed: {e}"))?;

    let leaked_smi = format!("{host_uuid}, 0000:01:00.0\n");
    if verify_nvidia_smi_output(&leaked_smi, Some(guest_uuid), Some(host_uuid), true).is_ok() {
        return Err("self-test nvidia-smi leak detector failed to reject host UUID".to_owned());
    }

    let multi_smi = format!(
        "{guest_uuid}, {guest_pci}\nGPU-99999999-8888-7777-6666-555555555555, 0000:00:01.0\n"
    );
    if verify_nvidia_smi_output(&multi_smi, Some(guest_uuid), Some(host_uuid), true).is_ok() {
        return Err("self-test nvidia-smi failed to reject multi-GPU output".to_owned());
    }

    // 2. Verify CUDA and PyTorch output parsers.
    verify_cuda_probe_output("cuda_plain: OK n=4194304 mismatches=0\n")
        .map_err(|e| format!("self-test cuda_plain check failed: {e}"))?;
    verify_cuda_probe_output(
        "cuda_uvm: OK n=4194304 mismatches=0 device=\"Synthetic GPU\" sm_120\n",
    )
    .map_err(|e| format!("self-test cuda_uvm check failed: {e}"))?;
    if verify_cuda_probe_output("cuda_plain: FAIL n=4194304 mismatches=3\n").is_ok() {
        return Err("self-test cuda_plain failed to reject non-zero mismatches".to_owned());
    }
    verify_torch_output(
        "torch_work: OK matmuls=300 threads=4 matmul_maxrel=1.20e-05 conv_maxrel=2.10e-05 threads_maxrel=1.30e-05 torch=2.11.0+cu128\n",
    )
    .map_err(|e| format!("self-test torch_work check failed: {e}"))?;

    verify_ckpt_cycle_output(
        "step=spawn_target ok pid=2 mib=64 ms=12.34\n\
         step=verify exit=0 sig=0 timeout=0 mismatches=0 ms=9.50 out=\"VERIFY ok mismatches=0\"\n\
         ckpt_cycle: OK quiesce_ms=41.20 resume_ms=33.10 mismatches=0\n",
    )
    .map_err(|e| format!("self-test ckpt_cycle pass check failed: {e}"))?;
    if verify_ckpt_cycle_output("ckpt_cycle: FAIL step=quiesce exit=1 out=\"failed\"\n").is_ok() {
        return Err("self-test ckpt_cycle failed to reject FAIL line".to_owned());
    }
    if verify_ckpt_cycle_output("ckpt_cycle: OK quiesce_ms=41.20 resume_ms=33.10 mismatches=2\n")
        .is_ok()
    {
        return Err("self-test ckpt_cycle failed to reject non-zero mismatches".to_owned());
    }
    if verify_ckpt_cycle_output(
        "ckpt_cycle: OK quiesce_ms=41.20 resume_ms=33.10 mismatches=0 mismatches=5\n",
    )
    .is_ok()
    {
        return Err("self-test ckpt_cycle failed to reject duplicate mismatches token".to_owned());
    }
    if verify_ckpt_cycle_output("step=spawn_target ok pid=2 mib=64 ms=12.34\n").is_ok() {
        return Err("self-test ckpt_cycle failed to reject missing OK line".to_owned());
    }
    if verify_ckpt_cycle_output("ckpt_cycle: OKx quiesce_ms=41.20 resume_ms=33.10 mismatches=0\n")
        .is_ok()
    {
        return Err("self-test ckpt_cycle failed to reject malformed OK prefix".to_owned());
    }

    use ScoreboardColumn::{Native, Runsc, Rvisor};
    let three = [Native, Runsc, Rvisor];
    for (round, want) in [
        three,
        [Runsc, Rvisor, Native],
        [Rvisor, Native, Runsc],
        three,
    ]
    .into_iter()
    .enumerate()
    {
        if rotated_columns(&three, round) != want {
            return Err("self-test 3-column rotation mismatch".to_owned());
        }
    }
    let two = [Native, Rvisor];
    for (round, want) in [two, [Rvisor, Native]].into_iter().enumerate() {
        if rotated_columns(&two, round) != want {
            return Err("self-test 2-column rotation mismatch".to_owned());
        }
    }
    if rotated_columns(&[Native], 5) != [Native] || !rotated_columns(&[], 0).is_empty() {
        return Err("self-test edge-case rotation mismatch".to_owned());
    }

    // 3. Verify NVTRACE_STATS / RVISOR_NV_STATS parser.
    let sample_stats =
        "nvstat 1 pid=42 mode=native ioctls=413 ioctl_ns=100500000 samples=413 dropped=0\n";
    let parsed_ms = parse_device_ioctl_ms(sample_stats)
        .ok_or_else(|| "self-test parse_device_ioctl_ms returned None".to_owned())?;
    if (parsed_ms - 100.5).abs() > 1e-6 {
        return Err(format!(
            "self-test parse_device_ioctl_ms expected 100.5, got {parsed_ms}"
        ));
    }

    // 4. Build deterministic synthetic 3-column report covering all 4 workloads.
    let mk = |wall: &[f64], ioctl: Option<&[f64]>, iso: Option<bool>| -> ColumnStatus {
        ColumnStatus::Measured(ColumnMetrics {
            runs: wall.len(),
            passed: wall.len(),
            wall_ms: LatencySummary::from_samples(wall),
            device_ioctl_ms: ioctl.and_then(LatencySummary::from_samples),
            isolation_ok: iso,
            verdict: "PASS".to_owned(),
        })
    };

    let rows = vec![
        WorkloadRow {
            workload: GpuWorkload::NvidiaSmi,
            native: mk(&[12.1, 12.4, 12.9], Some(&[6.0, 6.2, 6.5]), None),
            runsc: mk(&[36.2, 36.8, 37.5], Some(&[14.1, 14.5, 15.0]), None),
            rvisor: mk(&[31.0, 31.5, 32.2], Some(&[11.0, 11.4, 11.8]), Some(true)),
        },
        WorkloadRow {
            workload: GpuWorkload::CudaPlain,
            native: mk(&[178.0, 180.0, 182.0], Some(&[100.2, 100.5, 101.1]), None),
            runsc: mk(&[226.0, 229.0, 231.0], Some(&[121.0, 122.5, 124.0]), None),
            rvisor: mk(&[215.0, 218.0, 221.0], Some(&[113.0, 114.0, 115.2]), None),
        },
        WorkloadRow {
            workload: GpuWorkload::CudaUvm,
            native: mk(&[179.0, 180.5, 182.0], Some(&[98.0, 99.1, 100.4]), None),
            runsc: mk(&[223.0, 225.0, 228.0], Some(&[118.0, 119.5, 121.0]), None),
            rvisor: mk(&[212.0, 214.5, 217.0], Some(&[110.5, 111.8, 113.0]), None),
        },
        WorkloadRow {
            workload: GpuWorkload::Torch,
            native: mk(&[999.0, 1004.0, 1009.0], Some(&[210.0, 212.0, 215.0]), None),
            runsc: mk(
                &[1539.0, 1563.0, 1585.0],
                Some(&[310.0, 315.0, 321.0]),
                None,
            ),
            rvisor: mk(
                &[1120.0, 1135.0, 1150.0],
                Some(&[235.0, 240.0, 244.0]),
                None,
            ),
        },
    ];
    let all_measured_passed = GpuScoreboardReport::compute_all_measured_passed(&rows);
    let report = GpuScoreboardReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: env::consts::OS.to_owned(),
        host_arch: env::consts::ARCH.to_owned(),
        kernel: read_kernel_release(),
        driver_version: Some("self-test-580.95.05".to_owned()),
        runsc_version: Some("self-test-runsc".to_owned()),
        runsc_platform: config.runsc_platform.clone(),
        rvisor_platform: config.rvisor_platform.clone(),
        image_source: Some("self-test synthetic".to_owned()),
        guest_env: Some(
            "empty (runsc & rvisor-warden); native: host env + CUDA_CACHE_DISABLE=1".to_owned(),
        ),
        timed_intervals: Some(
            "native = spawn..exit; runsc = sudo -n + timeout + runsc run (excl. runsc delete); rvisor-warden = broker spawn + socket ready + warden start..exit (excl. broker teardown)".to_owned(),
        ),
        runsc_wrapper_ms: LatencySummary::from_samples(&[4.1, 4.3, 4.6]),
        iters: config.iters,
        warmup: config.warmup,
        column_order: ColumnOrder::Rotated,
        rows,
        all_measured_passed,
    };

    // 5. Verify table rendering, JSON round-trip, and baseline comparison.
    let table = report.render_table();
    if !table.contains(&format!(
        "| Workload | Native Linux | runsc --nvproxy ({}) | rvisor-warden ({}) |",
        config.runsc_platform, config.rvisor_platform
    )) || !table.contains("nvidia-smi")
        || !table.contains("iso=ok")
        || !table.contains("runsc wrapper")
        || !table.contains("timed intervals:")
        || !table.contains("guest env:")
        || !table.contains(" order=rotated\n")
    {
        return Err("self-test render_table missing expected content".to_owned());
    }
    let json = report.to_json();
    let parsed = GpuScoreboardReport::from_json(&json)
        .map_err(|e| format!("self-test JSON round-trip parse failed: {e}"))?;
    if parsed.rows.len() != report.rows.len()
        || parsed.all_measured_passed != report.all_measured_passed
        || parsed.runsc_wrapper_ms != report.runsc_wrapper_ms
        || parsed.guest_env != report.guest_env
        || parsed.timed_intervals != report.timed_intervals
        || parsed.column_order != report.column_order
    {
        return Err("self-test JSON round-trip mismatch".to_owned());
    }
    let diff = compare_gpu_reports(&report, &parsed);
    if !diff.contains("nvidia-smi") {
        return Err("self-test compare_gpu_reports missing expected rows".to_owned());
    }

    Ok(report)
}

// ---------------------------------------------------------------------------
// Live host discovery & execution
// ---------------------------------------------------------------------------

struct SignalStopGuard {
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    ids: Vec<signal_hook::SigId>,
}

impl SignalStopGuard {
    fn install() -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let mut ids = Vec::with_capacity(2);
        #[cfg(unix)]
        {
            for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
                let id = signal_hook::flag::register(sig, Arc::clone(&stop))
                    .map_err(|e| format!("failed to register signal handler for {sig}: {e}"))?;
                ids.push(id);
            }
        }
        Ok(Self {
            stop,
            #[cfg(unix)]
            ids,
        })
    }

    fn flag(&self) -> &AtomicBool {
        &self.stop
    }
}

impl Drop for SignalStopGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let base = env::temp_dir();
        for _ in 0..64 {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("{prefix}-{}-{id}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    let meta = fs::symlink_metadata(&dir).map_err(|e| {
                        format!("failed to stat created temp dir `{}`: {e}", dir.display())
                    })?;
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return Err(format!("`{}` is not a real directory", dir.display()));
                    }
                    set_dir_mode_0755(&dir)?;
                    return Ok(Self(dir));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "failed to create temp dir `{}`: {e}",
                        dir.display()
                    ));
                }
            }
        }
        Err(format!(
            "failed to exclusively create temp dir under `{}` after 64 attempts",
            base.display()
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

pub(crate) fn validate_confined_dir(
    base_temp: &Path,
    dir: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    if !base_temp.is_absolute() {
        return Err(format!(
            "temp dir `{}` is not absolute",
            base_temp.display()
        ));
    }
    let canon_base = fs::canonicalize(base_temp).map_err(|e| {
        format!(
            "failed to canonicalize temp dir `{}`: {e}",
            base_temp.display()
        )
    })?;
    if !canon_base.is_absolute() || canon_base == Path::new("/") {
        return Err(format!(
            "canonical temp dir `{}` must not be `/`",
            canon_base.display()
        ));
    }
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("failed to stat `{}`: {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!("`{}` is not a real directory", dir.display()));
    }
    let canon_dir = fs::canonicalize(dir)
        .map_err(|e| format!("failed to canonicalize `{}`: {e}", dir.display()))?;
    if !canon_dir.starts_with(&canon_base) || canon_dir == canon_base || canon_dir == Path::new("/")
    {
        return Err(format!(
            "`{}` resolves to `{}` outside canonical temp dir `{}`",
            dir.display(),
            canon_dir.display(),
            canon_base.display()
        ));
    }
    Ok((canon_base, canon_dir))
}

fn unescape_mountinfo_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && matches!(bytes[i + 1], b'0'..=b'3')
            && matches!(bytes[i + 2], b'0'..=b'7')
            && matches!(bytes[i + 3], b'0'..=b'7')
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mountinfo_has_mount_under(mountinfo: &str, path: &Path) -> bool {
    mountinfo.lines().any(|line| {
        line.split(' ')
            .nth(4)
            .is_some_and(|mp| Path::new(&unescape_mountinfo_field(mp)).starts_with(path))
    })
}

pub(crate) fn set_dir_mode_0755(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("failed to set 0755 permissions on `{}`: {e}", dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "rvisor-bench gpu cleanup: failed to remove `{}`: {e}",
                self.0.display()
            );
        }
    }
}

fn parse_ldd_output(stdout: &str, require_resolved: bool) -> Result<Vec<PathBuf>, String> {
    fn strip_addr(s: &str) -> &str {
        match s.rsplit_once(" (0x") {
            Some((path, rest)) if rest.ends_with(')') => path.trim(),
            _ => s.trim(),
        }
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line == "statically linked"
            || line.starts_with("not a dynamic executable")
        {
            continue;
        }
        let candidate = if let Some((_, rhs)) = line.split_once("=>") {
            let rhs = rhs.trim();
            if rhs.starts_with("not found") {
                if require_resolved {
                    return Err(format!("unresolved shared library: {line}"));
                }
                continue;
            }
            strip_addr(rhs)
        } else {
            strip_addr(line)
        };
        if candidate.starts_with('/') {
            let p = PathBuf::from(candidate);
            if seen.insert(p.clone()) {
                out.push(p);
            }
        }
    }
    Ok(out)
}

const GUEST_CKPT_HELPER_PATH: &str = "/bench/rvisor-gpu-checkpoint";
const CKPT_CYCLE_DEFAULT_MIB: &str = "64";

fn guest_workload_path(workload: GpuWorkload) -> Option<&'static str> {
    match workload {
        GpuWorkload::NvidiaSmi => Some("/bench/nvidia-smi"),
        GpuWorkload::CudaPlain => Some("/bench/cuda_plain"),
        GpuWorkload::CudaUvm => Some("/bench/cuda_uvm"),
        GpuWorkload::Torch => None,
        GpuWorkload::CkptCycle => Some("/bench/ckpt"),
    }
}

fn map_host_argv_to_guest(workload: GpuWorkload, host_argv: &[String]) -> Option<Vec<String>> {
    let exe = guest_workload_path(workload)?;
    if host_argv.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(host_argv.len());
    out.push(exe.to_owned());
    out.extend_from_slice(&host_argv[1..]);
    if workload == GpuWorkload::CkptCycle && out.len() >= 3 {
        out[2] = GUEST_CKPT_HELPER_PATH.to_owned();
    }
    Some(out)
}

fn guest_lib_dest_path(host_lib: &Path, guest_lib_dir: &Path) -> Result<PathBuf, String> {
    let lib_multiarch = guest_lib_dir
        .strip_prefix("/usr")
        .ok()
        .map(|rel| Path::new("/").join(rel));
    let is_default_dir = host_lib.parent().is_some_and(|parent| {
        matches!(
            parent.to_str(),
            Some("/lib" | "/lib64" | "/usr/lib" | "/usr/lib64")
        ) || parent == guest_lib_dir
            || lib_multiarch.as_deref() == Some(parent)
    });
    if is_default_dir {
        Ok(host_lib.to_path_buf())
    } else if let Some(name) = host_lib.file_name() {
        Ok(guest_lib_dir.join(name))
    } else {
        Err(format!(
            "cannot determine guest destination for library `{}`",
            host_lib.display()
        ))
    }
}

fn record_lib_dest(
    placed: &mut BTreeMap<PathBuf, PathBuf>,
    dest: &Path,
    src: &Path,
) -> Result<bool, String> {
    let src_canon = fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    if let Some(existing) = placed.get(dest) {
        let existing_canon = fs::canonicalize(existing).unwrap_or_else(|_| existing.clone());
        if existing_canon == src_canon {
            return Ok(false);
        }
        return Err(format!(
            "shared library basename collision at `{}`: `{}` vs `{}`",
            dest.display(),
            existing.display(),
            src.display()
        ));
    }
    placed.insert(dest.to_path_buf(), src.to_path_buf());
    Ok(true)
}

fn parse_rvisor_image_id(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        if let Some(val) = line.trim().strip_prefix("image_id=") {
            let hex = val.trim();
            if hex.len() == 66 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(hex.to_owned());
            }
        }
    }
    None
}

fn parse_ldconfig_lib_dir(stdout: &str, soname: &str) -> Option<PathBuf> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        let Some((lhs, rhs)) = trimmed.split_once("=>") else {
            continue;
        };
        if lhs.split_whitespace().next() == Some(soname) {
            let path = Path::new(rhs.trim());
            if path.is_absolute()
                && let Some(parent) = path.parent()
            {
                return Some(parent.to_path_buf());
            }
        }
    }
    None
}

pub(crate) fn privileged_cmd(use_sudo: bool, program: impl AsRef<OsStr>) -> Command {
    if use_sudo {
        let mut cmd = Command::new("sudo");
        cmd.arg("-n").arg("--").arg(program);
        cmd
    } else {
        Command::new(program)
    }
}

pub(crate) fn runsc_root_arg(root: &Path) -> OsString {
    let mut arg = OsString::from("--root=");
    arg.push(root.as_os_str());
    arg
}

pub(crate) fn is_effective_root() -> bool {
    #[cfg(unix)]
    {
        rustix::process::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

pub(crate) fn sudo_noninteractive_ok() -> bool {
    Command::new("sudo")
        .args(["-n", "--", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub(crate) struct RunscContainerGuard {
    runsc_bin: PathBuf,
    runsc_root: PathBuf,
    container_id: String,
    use_sudo: bool,
    active: bool,
}

impl RunscContainerGuard {
    pub(crate) fn new(
        runsc_bin: PathBuf,
        runsc_root: PathBuf,
        container_id: String,
        use_sudo: bool,
    ) -> Self {
        Self {
            runsc_bin,
            runsc_root,
            container_id,
            use_sudo,
            active: true,
        }
    }

    fn delete_container(&self) {
        let out = privileged_cmd(self.use_sudo, &self.runsc_bin)
            .arg(runsc_root_arg(&self.runsc_root))
            .args(["delete", "-force", &self.container_id])
            .stdin(Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let msg = String::from_utf8_lossy(&o.stderr);
                if !msg.to_ascii_lowercase().contains("does not exist") {
                    eprintln!(
                        "rvisor-bench gpu cleanup: runsc delete -force {} under `{}` failed ({}): {}",
                        self.container_id,
                        self.runsc_root.display(),
                        o.status,
                        msg.trim()
                    );
                }
            }
            Err(e) => {
                eprintln!(
                    "rvisor-bench gpu cleanup: failed to spawn runsc delete -force {} under `{}`: {e}",
                    self.container_id,
                    self.runsc_root.display()
                );
            }
        }
    }

    pub(crate) fn cleanup(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.delete_container();
    }
}

impl Drop for RunscContainerGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn run_cleanup_cmd(cmd: &mut Command, label: &str, path: &Path) -> bool {
    match cmd.stdin(Stdio::null()).output() {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            eprintln!(
                "rvisor-bench gpu cleanup: {label} `{}` failed ({}): {}",
                path.display(),
                o.status,
                String::from_utf8_lossy(&o.stderr).trim()
            );
            false
        }
        Err(e) => {
            eprintln!(
                "rvisor-bench gpu cleanup: failed to spawn {label} `{}`: {e}",
                path.display()
            );
            false
        }
    }
}

pub(crate) struct RunscRootGuard {
    pub(crate) canon_base: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) use_sudo: bool,
}

impl Drop for RunscRootGuard {
    fn drop(&mut self) {
        if let Err(e) = validate_confined_dir(&self.canon_base, &self.root) {
            eprintln!(
                "rvisor-bench gpu cleanup: refusing to clean `{}`: {e}",
                self.root.display()
            );
            return;
        }
        let null_netns = self.root.join("null-netns");
        let mut umount = privileged_cmd(self.use_sudo, "umount");
        umount.arg("--").arg(&null_netns);
        match fs::read_to_string("/proc/self/mountinfo") {
            Ok(mi) => {
                if mountinfo_has_mount_under(&mi, &null_netns) {
                    run_cleanup_cmd(&mut umount, "umount", &null_netns);
                }
                match fs::read_to_string("/proc/self/mountinfo") {
                    Ok(mi2) if !mountinfo_has_mount_under(&mi2, &self.root) => {}
                    Ok(_) => {
                        eprintln!(
                            "rvisor-bench gpu cleanup: mount still active under `{}`; skipping rm",
                            self.root.display()
                        );
                        return;
                    }
                    Err(e) => {
                        eprintln!(
                            "rvisor-bench gpu cleanup: cannot verify mounts under `{}` ({e}); skipping rm",
                            self.root.display()
                        );
                        return;
                    }
                }
            }
            Err(_) if null_netns.symlink_metadata().is_ok() => {
                if !run_cleanup_cmd(&mut umount, "umount", &null_netns) {
                    return;
                }
            }
            Err(_) => {}
        }
        let mut rm = privileged_cmd(self.use_sudo, "rm");
        rm.args(["-rf", "--one-file-system", "--"]).arg(&self.root);
        run_cleanup_cmd(&mut rm, "rm", &self.root);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DiscoveredGpu {
    pub(crate) minor: u32,
    pub(crate) host_gpu_id: u32,
    pub(crate) host_uuid: String,
    pub(crate) pci: String,
    pub(crate) pci_vendor_id: Option<u16>,
    pub(crate) pci_device_id: Option<u16>,
    pub(crate) model: String,
}

impl DiscoveredGpu {
    pub(crate) fn to_warden_gpu_spec(&self) -> String {
        let mut spec = format!(
            "minor={},id={:#x},uuid={},pci={}",
            self.minor, self.host_gpu_id, self.host_uuid, self.pci
        );
        if let (Some(v), Some(d)) = (self.pci_vendor_id, self.pci_device_id)
            && d != 0
        {
            spec.push_str(&format!(",pci-id={v:04x}:{d:04x}"));
        }
        if !self.model.is_empty() {
            spec.push_str(&format!(",model={}", self.model.replace(',', " ")));
        }
        spec
    }
}

fn read_kernel_release() -> String {
    if let Ok(s) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "unknown".to_owned()
}

fn read_nvidia_driver_version() -> Option<String> {
    let raw = fs::read_to_string("/sys/module/nvidia/version").ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(crate) fn discover_host_gpus() -> Result<Vec<DiscoveredGpu>, String> {
    let gpus_dir = Path::new("/proc/driver/nvidia/gpus");
    let mut entries: Vec<PathBuf> = fs::read_dir(gpus_dir)
        .map_err(|e| format!("failed to read {}: {e}", gpus_dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();

    let mut found = Vec::new();
    for dir in entries {
        let info_path = dir.join("information");
        let Ok(info) = fs::read_to_string(&info_path) else {
            continue;
        };
        let minor = match proc_field(&info, "Device Minor").and_then(|v| v.parse::<u32>().ok()) {
            Some(m) => m,
            None => continue,
        };
        let pci = proc_field(&info, "Bus Location").unwrap_or_else(|| {
            dir.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        let host_uuid = proc_field(&info, "GPU UUID").unwrap_or_default();
        let model = proc_field(&info, "Model").unwrap_or_default();

        // Derive RM GPU ID from PCI bus/slot (NVIDIA's deterministic formula on PCIe:
        // `(bus << 8) | slot`, or fallback to `0` if unparseable; `nvidia-smi` / broker
        // validation will catch any mismatch).
        let host_gpu_id = parse_pci_rm_id(&pci).unwrap_or(0);
        let pci_dir = Path::new("/sys/bus/pci/devices").join(&pci);
        let pci_vendor_id = read_hex_u16(&pci_dir.join("vendor"));
        let pci_device_id = read_hex_u16(&pci_dir.join("device"));

        found.push(DiscoveredGpu {
            minor,
            host_gpu_id,
            host_uuid,
            pci,
            pci_vendor_id,
            pci_device_id,
            model,
        });
    }

    found.sort_by_key(|g| g.minor);
    if found.is_empty() {
        return Err("no readable GPU under /proc/driver/nvidia/gpus".to_owned());
    }
    Ok(found)
}

pub(crate) fn discover_host_gpu0() -> Result<DiscoveredGpu, String> {
    discover_host_gpus()?
        .into_iter()
        .next()
        .ok_or_else(|| "no readable GPU under /proc/driver/nvidia/gpus".to_owned())
}

fn proc_field(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim() == key {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
    }
    None
}

/// Derive NVIDIA RM `gpu_id` from a PCI bus address `dddd:bb:ss.f`.
///
/// Matches NVIDIA's Linux RM encoding (`((domain & 0xffff) << 16) | ((bus & 0xff) << 8) | (slot & 0xff)`,
/// matching `rvisor-warden-gpuio/src/nv_query.rs` and `crates/rvisor-warden-gpu/BENCHMARKS.md`).
fn parse_pci_rm_id(pci: &str) -> Option<u32> {
    let (domain_s, rest) = pci.trim().split_once(':')?;
    let (bus_s, rest) = rest.split_once(':')?;
    let (slot_s, func_s) = rest.split_once('.')?;
    let domain = u32::from_str_radix(domain_s, 16).ok()?;
    let bus = u32::from_str_radix(bus_s, 16).ok()?;
    let slot = u32::from_str_radix(slot_s, 16).ok()?;
    let func = u32::from_str_radix(func_s, 16).ok()?;
    if domain > 0xffff || bus > 0xff || slot > 0x1f || func > 0x7 {
        return None;
    }
    Some(((domain & 0xffff) << 16) | ((bus & 0xff) << 8) | (slot & 0xff))
}

fn read_hex_u16(path: &Path) -> Option<u16> {
    let raw = fs::read_to_string(path).ok()?;
    let s = raw.trim().strip_prefix("0x").unwrap_or(raw.trim());
    u16::from_str_radix(s, 16).ok()
}

pub(crate) fn resolve_sibling_bin(explicit: Option<&Path>, name: &str) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn find_cuda_root_with(rel: &str) -> Option<PathBuf> {
    let from_path =
        find_in_path("nvcc").and_then(|p| p.parent().and_then(Path::parent).map(Path::to_path_buf));
    [
        env::var_os("CUDA_HOME").map(PathBuf::from),
        from_path,
        Some(PathBuf::from("/usr/local/cuda")),
    ]
    .into_iter()
    .flatten()
    .find(|d| d.join(rel).is_file())
}

fn find_nvcc() -> Option<PathBuf> {
    find_cuda_root_with("bin/nvcc")
        .map(|d| d.join("bin/nvcc"))
        .or_else(|| find_in_path("nvcc"))
}

fn find_cuda_home() -> Option<PathBuf> {
    find_cuda_root_with("include/cuda.h")
}

fn find_cc() -> Option<PathBuf> {
    if let Some(cc_env) = env::var_os("CC") {
        let p = PathBuf::from(&cc_env);
        if p.is_file() {
            return Some(p);
        }
        if let Some(s) = cc_env.to_str()
            && let Some(found) = find_in_path(s)
        {
            return Some(found);
        }
    }
    find_in_path("cc").or_else(|| find_in_path("gcc"))
}

fn find_cuda_stubs_dir(cuda_home: &Path) -> Option<PathBuf> {
    for rel in ["lib64/stubs", "lib/stubs"] {
        let cand = cuda_home.join(rel);
        if cand.join("libcuda.so").is_file() {
            return Some(cand);
        }
    }
    None
}

pub(crate) fn build_ckpt_probe(
    probe_src_dir: &Path,
    out: &Path,
    stop: &AtomicBool,
) -> Result<PathBuf, String> {
    let src = probe_src_dir.join("ckpt.c");
    if !src.is_file() {
        return Err(format!("ckpt probe source not found at {}", src.display()));
    }
    let cc = find_cc().ok_or_else(|| "C compiler (cc/gcc) not found in PATH".to_owned())?;
    let cuda_home = find_cuda_home()
        .ok_or_else(|| "CUDA headers (include/cuda.h) not found in CUDA_HOME or PATH".to_owned())?;
    let stubs = find_cuda_stubs_dir(&cuda_home)
        .ok_or_else(|| format!("libcuda.so stub not found under {}", cuda_home.display()))?;
    let mut cmd = Command::new(&cc);
    cmd.arg("-O2")
        .arg("-DNO_CUSTOM_STORAGE")
        .arg("-I")
        .arg(cuda_home.join("include"))
        .arg("-L")
        .arg(&stubs)
        .arg("-o")
        .arg(out)
        .arg(&src)
        .args(["-lcuda", "-ldl", "-lpthread"]);
    match run_cmd_capture_both(cmd, Duration::from_secs(60), stop, false, || {}) {
        Ok(_) if out.is_file() => Ok(out.to_path_buf()),
        Ok(_) => Err(format!("cc did not produce {}", out.display())),
        Err(e) => Err(format!("cc ckpt.c failed: {e}")),
    }
}

pub(crate) fn build_ckpt_ptx(
    probe_src_dir: &Path,
    out: &Path,
    stop: &AtomicBool,
) -> Result<PathBuf, String> {
    let src = probe_src_dir.join("ckpt_kernel.cu");
    if !src.is_file() {
        return Err(format!("ckpt kernel source not found at {}", src.display()));
    }
    let nvcc = find_nvcc().ok_or_else(|| "nvcc not found in CUDA_HOME or PATH".to_owned())?;
    let mut cmd = Command::new(&nvcc);
    cmd.arg("-ptx").arg("-o").arg(out).arg(&src);
    match run_cmd_capture_both(cmd, Duration::from_secs(60), stop, false, || {}) {
        Ok(_) if out.is_file() => Ok(out.to_path_buf()),
        Ok(_) => Err(format!("nvcc did not produce {}", out.display())),
        Err(e) => Err(format!("nvcc -ptx ckpt_kernel.cu failed: {e}")),
    }
}

fn resolve_ckpt_helper_bin(config: &GpuBenchConfig) -> Result<PathBuf, String> {
    if let Some(p) = resolve_sibling_bin(None, "rvisor-gpu-checkpoint") {
        return Ok(p);
    }
    if let Some(broker) = config.broker_bin.as_deref()
        && let Some(dir) = broker.parent()
    {
        let cand = dir.join("rvisor-gpu-checkpoint");
        if cand.is_file() {
            return Ok(cand);
        }
    }
    Err("rvisor-gpu-checkpoint binary not found beside rvisor-bench".to_owned())
}

pub(crate) fn resolve_probe_src_dir() -> PathBuf {
    const REL: &str = "crates/rvisor-warden-gpu/tools/native_gpu_probe";
    let direct = PathBuf::from(REL);
    if direct.is_dir() {
        return direct;
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(REL)
}

pub(crate) struct AssembledGuestImage {
    pub(crate) rootfs: PathBuf,
    pub(crate) blob_dir: PathBuf,
    pub(crate) image_id: String,
    file_count: usize,
    driver_entries: usize,
}

fn discover_extra_nvidia_lib_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    if let Ok(output) = Command::new("ldconfig")
        .arg("-p")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        && output.status.success()
        && let Some(dir) =
            parse_ldconfig_lib_dir(&String::from_utf8_lossy(&output.stdout), "libcuda.so.1")
        && seen.insert(dir.clone())
    {
        out.push(dir);
    }
    if let Some(ld) = env::var_os("LD_LIBRARY_PATH") {
        for dir in env::split_paths(&ld) {
            if dir.is_absolute()
                && dir.is_dir()
                && !dir
                    .components()
                    .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
                && seen.insert(dir.clone())
            {
                out.push(dir);
            }
        }
    }
    out
}

fn parse_ldd_for_lib(
    path: &Path,
    stdout: &str,
    require_resolved: bool,
) -> Result<Vec<PathBuf>, String> {
    parse_ldd_output(stdout, require_resolved).map_err(|e| format!("`{}`: {e}", path.display()))
}

fn run_ldd(path: &Path, require_resolved: bool) -> Result<Vec<PathBuf>, String> {
    let output = Command::new("ldd")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run ldd on `{}`: {e}", path.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        if stdout.contains("not a dynamic executable")
            || stderr.contains("not a dynamic executable")
        {
            return Ok(Vec::new());
        }
        return Err(format!(
            "ldd `{}` failed ({}): {}",
            path.display(),
            output.status,
            stderr.trim()
        ));
    }
    parse_ldd_for_lib(path, &stdout, require_resolved)
}

fn copy_deref_to_rootfs(
    host_src: &Path,
    rootfs: &Path,
    guest_abs: &Path,
    force_exec: bool,
) -> Result<(), String> {
    let rel = guest_abs.strip_prefix("/").unwrap_or(guest_abs);
    let dst = rootfs.join(rel);
    if dst.symlink_metadata().is_ok() {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir `{}`: {e}", parent.display()))?;
    }
    fs::copy(host_src, &dst).map_err(|e| {
        format!(
            "failed to copy `{}` -> `{}`: {e}",
            host_src.display(),
            dst.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let src_mode = fs::metadata(host_src)
            .map(|m| m.permissions().mode())
            .unwrap_or(0o644);
        let mode = if force_exec || (src_mode & 0o111) != 0 {
            0o755
        } else {
            0o644
        };
        fs::set_permissions(&dst, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("failed to chmod `{}`: {e}", dst.display()))?;
    }
    #[cfg(not(unix))]
    let _ = force_exec;
    Ok(())
}

fn normalize_rootfs_dirs_and_count_files(rootfs: &Path) -> Result<usize, String> {
    let mut stack = vec![rootfs.to_path_buf()];
    let mut files = 0usize;
    while let Some(dir) = stack.pop() {
        set_dir_mode_0755(&dir)?;
        let rd =
            fs::read_dir(&dir).map_err(|e| format!("failed to read `{}`: {e}", dir.display()))?;
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if meta.file_type().is_file() {
                files += 1;
            }
        }
    }
    Ok(files)
}

fn register_driver_layer_entries(
    entries: &[DriverLayerEntry],
    placed_libs: &mut BTreeMap<PathBuf, PathBuf>,
    ldd_inputs: &mut Vec<(PathBuf, bool)>,
) -> Result<(), String> {
    for entry in entries {
        record_lib_dest(placed_libs, &entry.guest_path, &entry.host_path)?;
        for link in &entry.symlinks {
            record_lib_dest(placed_libs, &link.guest_path, &entry.host_path)?;
        }
        ldd_inputs.push((entry.host_path.clone(), entry.required));
    }
    Ok(())
}

fn resolve_ldd_closure<F>(
    ldd_inputs: &[(PathBuf, bool)],
    guest_lib_dir: &Path,
    placed_libs: &mut BTreeMap<PathBuf, PathBuf>,
    stop: &AtomicBool,
    mut run_ldd_fn: F,
) -> Result<Vec<(PathBuf, PathBuf)>, String>
where
    F: FnMut(&Path, bool) -> Result<Vec<PathBuf>, String>,
{
    let mut to_copy = Vec::new();
    for (input, require_resolved) in ldd_inputs {
        if stop.load(Ordering::Acquire) {
            return Err("interrupted by signal".to_owned());
        }
        for lib in run_ldd_fn(input, *require_resolved)? {
            let dest = guest_lib_dest_path(&lib, guest_lib_dir)?;
            if record_lib_dest(placed_libs, &dest, &lib)? {
                to_copy.push((lib, dest));
            }
        }
    }
    Ok(to_copy)
}

fn assemble_guest_image(
    tmp_dir: &Path,
    driver: &str,
    workloads: &[GpuWorkload],
    host_argvs: &BTreeMap<GpuWorkload, Result<Vec<String>, String>>,
    stop: &AtomicBool,
) -> Result<AssembledGuestImage, String> {
    assemble_guest_image_with_extras(tmp_dir, driver, workloads, host_argvs, &[], stop)
}

pub(crate) fn assemble_ckpt_guest_image(
    tmp_dir: &Path,
    driver: &str,
    ckpt_bin: &Path,
    helper_bin: &Path,
    ptx_file: Option<&Path>,
    stop: &AtomicBool,
) -> Result<AssembledGuestImage, String> {
    let mut host_argvs = BTreeMap::new();
    host_argvs.insert(
        GpuWorkload::CkptCycle,
        Ok(vec![
            ckpt_bin.display().to_string(),
            "cycle".to_owned(),
            helper_bin.display().to_string(),
        ]),
    );
    let mut extras = Vec::new();
    if let Some(ptx) = ptx_file {
        extras.push((ptx, "/bench/ckpt_kernel.ptx"));
    }
    assemble_guest_image_with_extras(
        tmp_dir,
        driver,
        &[GpuWorkload::CkptCycle],
        &host_argvs,
        &extras,
        stop,
    )
}

fn assemble_guest_image_with_extras(
    tmp_dir: &Path,
    driver: &str,
    workloads: &[GpuWorkload],
    host_argvs: &BTreeMap<GpuWorkload, Result<Vec<String>, String>>,
    extra_data_files: &[(&Path, &str)],
    stop: &AtomicBool,
) -> Result<AssembledGuestImage, String> {
    let image_bin = resolve_sibling_bin(None, "rvisor-image")
        .ok_or_else(|| "rvisor-image binary not found beside rvisor-bench".to_owned())?;
    let arch = DriverLayerArch::host_default()
        .ok_or_else(|| "unsupported host architecture for guest GPU image".to_owned())?;
    let guest_lib_dir = PathBuf::from(arch.default_guest_lib_dir());

    let rootfs = tmp_dir.join("guest-rootfs");
    let blob_dir = tmp_dir.join("blobs");
    fs::create_dir_all(&rootfs)
        .map_err(|e| format!("failed to create `{}`: {e}", rootfs.display()))?;
    fs::create_dir_all(&blob_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", blob_dir.display()))?;
    set_dir_mode_0755(&blob_dir)?;

    for sub in ["bench", "tmp", "proc", "dev", "sys", "etc"] {
        let p = rootfs.join(sub);
        fs::create_dir_all(&p).map_err(|e| format!("failed to create `{}`: {e}", p.display()))?;
    }

    let mut ldd_inputs: Vec<(PathBuf, bool)> = Vec::new();
    let mut first_guest_exe: Option<&'static str> = None;
    for &w in workloads {
        let Some(guest_exe) = guest_workload_path(w) else {
            continue;
        };
        if let Some(Ok(argv)) = host_argvs.get(&w)
            && let Some(host_exe) = argv.first()
        {
            let host_path = Path::new(host_exe);
            copy_deref_to_rootfs(host_path, &rootfs, Path::new(guest_exe), true)?;
            ldd_inputs.push((host_path.to_path_buf(), true));
            if w == GpuWorkload::CkptCycle
                && let Some(host_helper) = argv.get(2)
            {
                let helper_path = Path::new(host_helper);
                copy_deref_to_rootfs(
                    helper_path,
                    &rootfs,
                    Path::new(GUEST_CKPT_HELPER_PATH),
                    true,
                )?;
                ldd_inputs.push((helper_path.to_path_buf(), true));
            }
            if first_guest_exe.is_none() {
                first_guest_exe = Some(guest_exe);
            }
        }
    }
    let first_guest_exe = first_guest_exe
        .ok_or_else(|| "no supported ELF workload available to assemble guest image".to_owned())?;

    for &(host_path, guest_path) in extra_data_files {
        copy_deref_to_rootfs(host_path, &rootfs, Path::new(guest_path), false)?;
    }

    let mut dl_cfg = DriverLayerConfig::new("/", driver, arch, CapabilityMask::DEFAULT_COMPUTE);
    dl_cfg.extra_host_lib_dirs = discover_extra_nvidia_lib_dirs();
    let manifest = DriverLayerManifest::discover(&dl_cfg)
        .map_err(|e| format!("failed to discover host NVIDIA userspace for {driver}: {e}"))?;
    manifest
        .materialize(&rootfs, MaterializeMode::HardlinkOrCopy)
        .map_err(|e| format!("failed to materialize NVIDIA userspace layer: {e}"))?;

    let mut placed_libs: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    register_driver_layer_entries(&manifest.entries, &mut placed_libs, &mut ldd_inputs)?;

    for (lib, dest) in
        resolve_ldd_closure(&ldd_inputs, &guest_lib_dir, &mut placed_libs, stop, run_ldd)?
    {
        copy_deref_to_rootfs(&lib, &rootfs, &dest, false)?;
    }

    let file_count = normalize_rootfs_dirs_and_count_files(&rootfs)?;

    let mut import_cmd = Command::new(&image_bin);
    import_cmd
        .arg("import")
        .arg(&rootfs)
        .args(["--format", "dir", "--blob-dir"])
        .arg(&blob_dir)
        .args(["--", first_guest_exe]);
    let (stdout, stderr, _) =
        run_cmd_capture_both(import_cmd, Duration::from_secs(180), stop, false, || {})
            .map_err(|e| format!("rvisor-image import failed: {e}"))?;
    let image_id = parse_rvisor_image_id(&stdout).ok_or_else(|| {
        format!(
            "rvisor-image import did not print image_id (stdout={:?}, stderr={:?})",
            stdout.trim(),
            stderr.trim()
        )
    })?;

    Ok(AssembledGuestImage {
        rootfs,
        blob_dir,
        image_id,
        file_count,
        driver_entries: manifest.entries.len(),
    })
}

fn run_live_gpu_scoreboard(config: &GpuBenchConfig) -> Result<GpuScoreboardReport, String> {
    let workloads = config.effective_workloads();
    let kernel = read_kernel_release();
    let driver_version = read_nvidia_driver_version();
    let has_nvidiactl = Path::new("/dev/nvidiactl").exists();

    let runsc_bin = if config.skip_runsc {
        None
    } else {
        resolve_runsc_bin(config.runsc_bin.as_deref())
    };
    let runsc_version = runsc_bin.as_deref().and_then(probe_runsc_version);

    if !has_nvidiactl || driver_version.is_none() {
        let reason = "no /dev/nvidiactl or nvidia kernel module on this host";
        if config.require_gpu {
            return Err(format!("{reason} (--require-gpu set)"));
        }
        let rows: Vec<WorkloadRow> = workloads
            .into_iter()
            .map(|workload| WorkloadRow {
                workload,
                native: ColumnStatus::empty(reason),
                runsc: ColumnStatus::empty(reason),
                rvisor: ColumnStatus::empty(reason),
            })
            .collect();
        return Ok(GpuScoreboardReport {
            binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
            host_os: env::consts::OS.to_owned(),
            host_arch: env::consts::ARCH.to_owned(),
            kernel,
            driver_version,
            runsc_version,
            runsc_platform: config.runsc_platform.clone(),
            rvisor_platform: config.rvisor_platform.clone(),
            image_source: None,
            guest_env: None,
            timed_intervals: None,
            runsc_wrapper_ms: None,
            iters: config.iters,
            warmup: config.warmup,
            column_order: ColumnOrder::Rotated,
            rows,
            all_measured_passed: true,
        });
    }

    let sig_guard = SignalStopGuard::install()?;
    let stop = sig_guard.flag();

    let driver = driver_version.clone().expect("checked is_some above");
    let gpu0 = discover_host_gpu0()?;
    let tmp = TempDirGuard::new("rvisor-gpu-bench")?;

    let _gpu_holder: Option<fs::File> = if config.cold {
        None
    } else {
        fs::File::open(format!("/dev/nvidia{}", gpu0.minor)).ok()
    };

    let mut built_probes: BTreeMap<&'static str, Result<PathBuf, String>> = BTreeMap::new();
    let probe_src_dir = resolve_probe_src_dir();
    for w in &workloads {
        if stop.load(Ordering::Acquire) {
            return Err("interrupted by signal".to_owned());
        }
        match w {
            GpuWorkload::CudaPlain | GpuWorkload::CudaUvm => {
                let name = w.as_str();
                let src = probe_src_dir.join(format!("{name}.cu"));
                let out = tmp.path().join(name);
                let res = if !src.is_file() {
                    Err(format!("probe source not found at {}", src.display()))
                } else if let Some(nvcc) = find_nvcc() {
                    let mut cmd = Command::new(nvcc);
                    cmd.args(["-O2", "-o"]).arg(&out).arg(&src);
                    match run_cmd_capture_both(cmd, Duration::from_secs(180), stop, false, || {}) {
                        Ok(_) if out.is_file() => Ok(out),
                        Ok(_) => Err(format!("nvcc did not produce {}", out.display())),
                        Err(e) if stop.load(Ordering::Acquire) => return Err(e),
                        Err(e) => Err(format!("nvcc {name}.cu failed: {e}")),
                    }
                } else {
                    Err("nvcc not found in PATH or CUDA_HOME".to_owned())
                };
                built_probes.insert(name, res);
            }
            GpuWorkload::CkptCycle => {
                let ckpt_res = build_ckpt_probe(&probe_src_dir, &tmp.path().join("ckpt"), stop);
                if stop.load(Ordering::Acquire) {
                    return Err("interrupted by signal".to_owned());
                }
                built_probes.insert("ckpt", ckpt_res);
                built_probes.insert("rvisor-gpu-checkpoint", resolve_ckpt_helper_bin(config));
            }
            GpuWorkload::NvidiaSmi | GpuWorkload::Torch => {}
        }
    }

    let mut host_argvs: BTreeMap<GpuWorkload, Result<Vec<String>, String>> = BTreeMap::new();
    for &w in &workloads {
        host_argvs.insert(w, workload_argv(w, config, &built_probes));
    }

    if stop.load(Ordering::Acquire) {
        return Err("interrupted by signal".to_owned());
    }

    let assembled: Option<Result<AssembledGuestImage, String>> =
        if config.image.is_none() && config.rootfs.is_none() {
            let res = assemble_guest_image(tmp.path(), &driver, &workloads, &host_argvs, stop);
            if stop.load(Ordering::Acquire) {
                return Err("interrupted by signal".to_owned());
            }
            Some(res)
        } else {
            None
        };
    let assembled_ok = assembled.as_ref().and_then(|r| r.as_ref().ok());

    let runsc_ctx: Result<RunscContext, String> = if config.skip_runsc {
        Err("skipped via --skip-runsc".to_owned())
    } else if let Some(bin) = runsc_bin {
        validate_confined_dir(&env::temp_dir(), tmp.path())
            .map_err(|e| format!("unsafe temp dir for privileged runsc cleanup: {e}"))
            .and_then(|(canon_base, canon_tmp)| {
                let (use_sudo, timeout_bin) = if is_effective_root() {
                    (false, None)
                } else if !sudo_noninteractive_ok() {
                    return Err(
                        "runsc requires root or passwordless sudo (sudo -n true failed)".to_owned(),
                    );
                } else if let Some(tb) = find_in_path("timeout") {
                    (true, Some(tb))
                } else {
                    return Err("runsc with sudo requires `timeout` in PATH".to_owned());
                };
                let bin = fs::canonicalize(&bin).unwrap_or(bin);
                let root = canon_tmp.join("runsc-root");
                fs::create_dir(&root).map_err(|e| {
                    format!("failed to create runsc root `{}`: {e}", root.display())
                })?;
                set_dir_mode_0755(&root)?;
                let (_, canon_root) = validate_confined_dir(&canon_base, &root)
                    .map_err(|e| format!("unsafe runsc root: {e}"))?;
                let allow_unsupported = !runsc_supports_driver(&bin, &driver);
                let devices = discover_nvidia_oci_devices(gpu0.minor);
                let root_guard = RunscRootGuard {
                    canon_base,
                    root: canon_root.clone(),
                    use_sudo,
                };
                Ok(RunscContext {
                    bin,
                    root: canon_root,
                    platform: config.runsc_platform.clone(),
                    allow_unsupported,
                    use_sudo,
                    timeout_bin,
                    devices,
                    _root_guard: root_guard,
                })
            })
    } else {
        Err("runsc not found in PATH".to_owned())
    };

    let rvisor_ctx: Result<RvisorContext, String> =
        resolve_rvisor_context(config, &driver, &gpu0, assembled.as_ref());

    let image_source = if let Some(ref res) = assembled {
        match res {
            Ok(img) => Some(format_assembled_image_source(
                img.file_count,
                img.driver_entries,
                runsc_ctx.is_ok(),
                rvisor_ctx.is_ok(),
            )),
            Err(e) => Some(format!("auto-assembly failed: {e}")),
        }
    } else if let Some(ref id) = config.image {
        Some(format!("explicit --image {id}"))
    } else {
        config
            .rootfs
            .as_ref()
            .map(|r| format!("explicit --rootfs {}", r.display()))
    };

    let guest_env = Some(format_guest_env(
        assembled.as_ref().map(|r| r.is_ok()),
        config.rootfs.is_some(),
        runsc_ctx.is_ok(),
        rvisor_ctx.is_ok(),
    ));
    let timed_intervals = Some(format_timed_intervals(
        runsc_ctx
            .as_ref()
            .map(|c| c.use_sudo)
            .map_err(String::as_str),
        rvisor_ctx.as_ref().map(|_| ()).map_err(String::as_str),
    ));

    let mut wrapper_samples: Vec<f64> = Vec::new();
    let mut wrapper_measured = false;
    let mut rows = Vec::with_capacity(workloads.len());
    for &workload in &workloads {
        if stop.load(Ordering::Acquire) {
            return Err("interrupted by signal".to_owned());
        }
        let host_argv = host_argvs
            .get(&workload)
            .cloned()
            .unwrap_or_else(|| Err(format!("missing argv for {}", workload.as_str())));
        let row = run_workload_row(
            workload,
            config,
            &gpu0,
            tmp.path(),
            host_argv,
            assembled_ok,
            &runsc_ctx,
            &rvisor_ctx,
            stop,
            &mut wrapper_samples,
            &mut wrapper_measured,
        )?;
        rows.push(row);
    }

    let runsc_wrapper_ms = LatencySummary::from_samples(&wrapper_samples);
    let all_measured_passed = GpuScoreboardReport::compute_all_measured_passed(&rows);
    Ok(GpuScoreboardReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: env::consts::OS.to_owned(),
        host_arch: env::consts::ARCH.to_owned(),
        kernel,
        driver_version,
        runsc_version,
        runsc_platform: config.runsc_platform.clone(),
        rvisor_platform: config.rvisor_platform.clone(),
        image_source,
        guest_env,
        timed_intervals,
        runsc_wrapper_ms,
        iters: config.iters,
        warmup: config.warmup,
        column_order: ColumnOrder::Rotated,
        rows,
        all_measured_passed,
    })
}

fn format_runsc_header(
    runsc_version: Option<&str>,
    runsc_platform: &str,
    rows: &[WorkloadRow],
) -> String {
    if let [first, rest @ ..] = rows
        && let ColumnStatus::Empty { reason } = &first.runsc
        && rest.iter().all(|r| r.runsc == first.runsc)
    {
        return format!("not run ({reason})");
    }
    format!(
        "{} (--platform={runsc_platform})",
        runsc_version.unwrap_or("not available")
    )
}

fn format_assembled_image_source(
    file_count: usize,
    driver_entries: usize,
    runsc_available: bool,
    rvisor_available: bool,
) -> String {
    let users = match (runsc_available, rvisor_available) {
        (true, true) => "shared by runsc and rvisor-warden",
        (false, true) => "used by rvisor-warden",
        (true, false) => "used by runsc",
        (false, false) => "unused",
    };
    format!(
        "assembled by benchmark ({file_count} files, {driver_entries} driver-layer entries, imported via rvisor-image; {users})"
    )
}

fn format_guest_env(
    assembled_ok: Option<bool>,
    has_rootfs: bool,
    runsc_available: bool,
    rvisor_available: bool,
) -> String {
    let native = "native: host env + CUDA_CACHE_DISABLE=1";
    let std_env = format!("PATH={STANDARD_GUEST_PATH}, CUDA_CACHE_DISABLE=1");
    if runsc_available && rvisor_available {
        if assembled_ok == Some(true) {
            return format!(
                "empty (runsc & rvisor-warden; rvisor-warden --image has no --env flag and rvisor-image import --format dir writes empty ImageConfig.env); {native}"
            );
        }
        if assembled_ok.is_none() && has_rootfs {
            return format!("{std_env} (runsc & rvisor-warden); {native}");
        }
    }
    let rvisor = match assembled_ok {
        Some(false) => "not run (guest image assembly failed)",
        _ if !rvisor_available => "not run",
        Some(true) => "empty (rvisor-image import --format dir writes empty ImageConfig.env)",
        None if has_rootfs => std_env.as_str(),
        None => "from explicit --image config",
    };
    let runsc = match assembled_ok {
        _ if !runsc_available => "not run".to_owned(),
        Some(true) => "empty (assembled guest rootfs)".to_owned(),
        Some(false) => format!("host / fallback with {std_env}"),
        None => std_env.clone(),
    };
    format!("rvisor-warden: {rvisor}; runsc: {runsc}; {native}")
}

fn format_timed_intervals(runsc: Result<bool, &str>, rvisor: Result<(), &str>) -> String {
    let runsc_part = match runsc {
        Ok(true) => "sudo -n + timeout + runsc run (excl. runsc delete)".to_owned(),
        Ok(false) => "runsc run (excl. runsc delete)".to_owned(),
        Err(reason) => format!("not run ({reason})"),
    };
    let rvisor_part = match rvisor {
        Ok(()) => {
            "broker spawn + socket ready + warden start..exit (excl. broker teardown)".to_owned()
        }
        Err(reason) => format!("not run ({reason})"),
    };
    format!("native = spawn..exit; runsc = {runsc_part}; rvisor-warden = {rvisor_part}")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OciCharDevice {
    path: String,
    major: u32,
    minor: u32,
}

pub(crate) fn discover_nvidia_oci_devices(gpu_minor: u32) -> Vec<OciCharDevice> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let candidates = [
            "/dev/nvidiactl".to_owned(),
            format!("/dev/nvidia{gpu_minor}"),
            "/dev/nvidia-uvm".to_owned(),
            "/dev/nvidia-uvm-tools".to_owned(),
        ];
        let mut out = Vec::new();
        for path in candidates {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_char_device() {
                continue;
            }
            let rdev = meta.rdev();
            let major = (((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff)) as u32;
            let minor = ((rdev & 0xff) | ((rdev >> 12) & !0xff)) as u32;
            out.push(OciCharDevice { path, major, minor });
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = gpu_minor;
        Vec::new()
    }
}

struct RunscContext {
    bin: PathBuf,
    root: PathBuf,
    platform: String,
    allow_unsupported: bool,
    use_sudo: bool,
    timeout_bin: Option<PathBuf>,
    devices: Vec<OciCharDevice>,
    _root_guard: RunscRootGuard,
}

enum RvisorRoot {
    Image {
        id: String,
        blob_dir: PathBuf,
        assembled: bool,
    },
    Rootfs(PathBuf),
}

struct RvisorContext {
    warden_bin: PathBuf,
    broker_bin: PathBuf,
    driver: String,
    gpu_spec: String,
    platform: String,
    root: RvisorRoot,
}

impl RvisorContext {
    fn uses_assembled_image(&self) -> bool {
        matches!(
            self.root,
            RvisorRoot::Image {
                assembled: true,
                ..
            }
        )
    }
}

fn resolve_rvisor_context(
    config: &GpuBenchConfig,
    driver: &str,
    gpu0: &DiscoveredGpu,
    assembled: Option<&Result<AssembledGuestImage, String>>,
) -> Result<RvisorContext, String> {
    let warden_bin = resolve_sibling_bin(config.warden_bin.as_deref(), "rvisor-warden")
        .ok_or_else(|| "rvisor-warden binary not found (pass --warden-bin)".to_owned())?;
    let broker_bin = resolve_sibling_bin(config.broker_bin.as_deref(), "rvisor-warden-gpuio")
        .ok_or_else(|| "rvisor-warden-gpuio binary not found (pass --broker-bin)".to_owned())?;

    let root = if let (Some(id), Some(blob_dir)) = (&config.image, &config.blob_dir) {
        RvisorRoot::Image {
            id: id.clone(),
            blob_dir: blob_dir.clone(),
            assembled: false,
        }
    } else if let Some(ref r) = config.rootfs {
        RvisorRoot::Rootfs(r.clone())
    } else {
        let img = assembled
            .expect("assembled image is prepared when --image and --rootfs are unset")
            .as_ref()
            .map_err(|e| format!("guest image assembly failed: {e}"))?;
        RvisorRoot::Image {
            id: img.image_id.clone(),
            blob_dir: img.blob_dir.clone(),
            assembled: true,
        }
    };

    let mut spec = format!(
        "minor={},id={:#x},uuid={},pci={}",
        gpu0.minor, gpu0.host_gpu_id, gpu0.host_uuid, gpu0.pci
    );
    if let (Some(v), Some(d)) = (gpu0.pci_vendor_id, gpu0.pci_device_id)
        && d != 0
    {
        spec.push_str(&format!(",pci-id={v:04x}:{d:04x}"));
    }
    if !gpu0.model.is_empty() {
        spec.push_str(&format!(",model={}", gpu0.model.replace(',', " ")));
    }
    if let Some(ref guuid) = config.guest_uuid {
        spec.push_str(&format!(",guest-uuid={guuid}"));
    }
    if let Some(ref gpci) = config.guest_pci {
        spec.push_str(&format!(",guest-pci={gpci}"));
    }
    Ok(RvisorContext {
        warden_bin,
        broker_bin,
        driver: driver.to_owned(),
        gpu_spec: spec,
        platform: config.rvisor_platform.clone(),
        root,
    })
}

pub(crate) fn runsc_supports_driver(runsc_bin: &Path, driver: &str) -> bool {
    let Ok(out) = Command::new(runsc_bin)
        .args(["nvproxy", "list-supported-drivers"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.trim() == driver)
}

#[derive(Default)]
struct ColumnAccum {
    runs: usize,
    passed: usize,
    wall_ms: Vec<f64>,
    ioctl_ms: Vec<f64>,
    isolation_ok: Option<bool>,
    first_error: Option<String>,
}

impl ColumnAccum {
    fn record(
        &mut self,
        wall_ms: Option<f64>,
        ioctl_ms: Option<f64>,
        verdict: Result<(), String>,
        iso_ok: Option<bool>,
    ) {
        self.runs += 1;
        if let Some(iso) = iso_ok {
            self.isolation_ok = Some(self.isolation_ok.unwrap_or(true) && iso);
        }
        match verdict {
            Ok(()) => {
                self.passed += 1;
                if let Some(w) = wall_ms {
                    self.wall_ms.push(w);
                }
                if let Some(io) = ioctl_ms {
                    self.ioctl_ms.push(io);
                }
            }
            Err(e) => {
                if self.first_error.is_none() {
                    self.first_error = Some(e);
                }
            }
        }
    }

    fn finish(self) -> ColumnStatus {
        if self.runs == 0 {
            return ColumnStatus::empty(
                self.first_error
                    .unwrap_or_else(|| "no measured samples".to_owned()),
            );
        }
        let wall_ms = LatencySummary::from_samples(&self.wall_ms);
        let device_ioctl_ms = LatencySummary::from_samples(&self.ioctl_ms);
        let verdict = if self.passed == self.runs && self.isolation_ok.unwrap_or(true) {
            "PASS".to_owned()
        } else {
            let detail = self
                .first_error
                .unwrap_or_else(|| format!("{}/{} passed", self.passed, self.runs));
            format!("FAIL ({detail})")
        };
        ColumnStatus::Measured(ColumnMetrics {
            runs: self.runs,
            passed: self.passed,
            wall_ms,
            device_ioctl_ms,
            isolation_ok: self.isolation_ok,
            verdict,
        })
    }
}

fn resolve_torch_work_script() -> Result<PathBuf, String> {
    let cand = resolve_probe_src_dir().join("torch_work.py");
    if cand.is_file() {
        return fs::canonicalize(&cand).map_err(|e| {
            format!(
                "failed to canonicalize torch script `{}`: {e}",
                cand.display()
            )
        });
    }
    Err(format!("torch script not found at {}", cand.display()))
}

fn workload_argv(
    workload: GpuWorkload,
    config: &GpuBenchConfig,
    built_probes: &BTreeMap<&'static str, Result<PathBuf, String>>,
) -> Result<Vec<String>, String> {
    match workload {
        GpuWorkload::NvidiaSmi => {
            let smi = find_in_path("nvidia-smi")
                .ok_or_else(|| "nvidia-smi not found in PATH".to_owned())?;
            Ok(vec![
                smi.display().to_string(),
                "--query-gpu=uuid,pci.bus_id".to_owned(),
                "--format=csv,noheader".to_owned(),
            ])
        }
        GpuWorkload::CudaPlain | GpuWorkload::CudaUvm => {
            match built_probes.get(workload.as_str()) {
                Some(Ok(path)) => Ok(vec![path.display().to_string()]),
                Some(Err(reason)) => Err(reason.clone()),
                None => Err(format!("{} probe not prepared", workload.as_str())),
            }
        }
        GpuWorkload::Torch => {
            let py = config
                .torch_python
                .as_ref()
                .ok_or_else(|| "no --torch-python or TORCH_PYTHON supplied".to_owned())?;
            let script = resolve_torch_work_script()?;
            Ok(vec![
                py.display().to_string(),
                "-B".to_owned(),
                "-W".to_owned(),
                "ignore".to_owned(),
                script.display().to_string(),
            ])
        }
        GpuWorkload::CkptCycle => {
            let ckpt = match built_probes.get("ckpt") {
                Some(Ok(path)) => path.display().to_string(),
                Some(Err(reason)) => return Err(reason.clone()),
                None => return Err("ckpt probe not prepared".to_owned()),
            };
            let helper = match built_probes.get("rvisor-gpu-checkpoint") {
                Some(Ok(path)) => path.display().to_string(),
                Some(Err(reason)) => return Err(reason.clone()),
                None => return Err("rvisor-gpu-checkpoint not prepared".to_owned()),
            };
            Ok(vec![
                ckpt,
                "cycle".to_owned(),
                helper,
                CKPT_CYCLE_DEFAULT_MIB.to_owned(),
            ])
        }
    }
}

fn verify_workload_output(
    workload: GpuWorkload,
    stdout: &str,
    expected_guest_uuid: Option<&str>,
    forbidden_host_uuid: Option<&str>,
    expect_single_gpu: bool,
) -> (Result<(), String>, Option<bool>) {
    match workload {
        GpuWorkload::NvidiaSmi => {
            let res = verify_nvidia_smi_output(
                stdout,
                expected_guest_uuid,
                forbidden_host_uuid,
                expect_single_gpu,
            );
            let has_host_uuid = forbidden_host_uuid.is_some_and(|s| !s.trim().is_empty());
            let has_guest_uuid = expected_guest_uuid.is_some_and(|s| !s.trim().is_empty());
            let iso = match (&res, has_host_uuid) {
                (Ok(()), true) => Some(true),
                (Ok(()), false) => None,
                (Err(_), true) => Some(false),
                (Err(_), false) if has_guest_uuid => Some(false),
                (Err(_), false) => None,
            };
            (res, iso)
        }
        GpuWorkload::CudaPlain | GpuWorkload::CudaUvm => (verify_cuda_probe_output(stdout), None),
        GpuWorkload::Torch => (verify_torch_output(stdout), None),
        GpuWorkload::CkptCycle => (verify_ckpt_cycle_output(stdout), None),
    }
}

struct CmdOutcome {
    status: ExitStatus,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

fn format_cmd_failure(
    workload: Option<GpuWorkload>,
    outcome: &CmdOutcome,
    use_sudo: bool,
) -> String {
    if use_sudo && let Some(code @ (124 | 137)) = outcome.status.code() {
        return format!("timed out after {WORKLOAD_TIMEOUT:?} (exit {code})");
    }
    if workload == Some(GpuWorkload::CkptCycle)
        && let Some(fail_line) = extract_ckpt_cycle_fail_line(&outcome.stdout)
    {
        return fail_line.to_owned();
    }
    let why = if outcome.stderr.trim().is_empty() {
        outcome.stdout.trim()
    } else {
        outcome.stderr.trim()
    };
    format!("exited with {}: {why}", outcome.status)
}

fn emit_ckpt_cycle_log(
    column: &str,
    round: usize,
    warmup: usize,
    iters: usize,
    res: &Result<CmdOutcome, String>,
) {
    let phase = if round < warmup {
        format!("warmup {}/{}", round + 1, warmup)
    } else {
        format!("iter {}/{}", round - warmup + 1, iters)
    };
    match res {
        Ok(o) => {
            if round < warmup && o.status.success() {
                return;
            }
            eprintln!(
                "--- ckpt_cycle [{column}] {phase} status={} wall_ms={:.2} ---",
                o.status,
                o.elapsed.as_secs_f64() * 1000.0
            );
            for line in o.stdout.lines() {
                if !line.trim().is_empty() {
                    eprintln!("  {line}");
                }
            }
            if !o.stderr.trim().is_empty() {
                eprintln!("  stderr:");
                for line in o.stderr.lines() {
                    if !line.trim().is_empty() {
                        eprintln!("    {line}");
                    }
                }
            }
        }
        Err(e) => {
            eprintln!("--- ckpt_cycle [{column}] {phase} error: {e} ---");
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn record_column_run(
    workload: GpuWorkload,
    column: &str,
    round: usize,
    config: &GpuBenchConfig,
    measured: bool,
    res: Result<CmdOutcome, String>,
    expected_guest_uuid: Option<&str>,
    forbidden_host_uuid: Option<&str>,
    expect_single_gpu: bool,
    use_sudo: bool,
    acc: &mut ColumnAccum,
) {
    if workload == GpuWorkload::CkptCycle {
        emit_ckpt_cycle_log(column, round, config.warmup, config.iters, &res);
    }
    if !measured {
        return;
    }
    let res = res.and_then(|outcome| {
        if outcome.status.success() {
            Ok(outcome)
        } else {
            Err(format_cmd_failure(Some(workload), &outcome, use_sudo))
        }
    });
    match res {
        Ok(outcome) => {
            let combined = format!("{}\n{}", outcome.stdout, outcome.stderr);
            let ioctl = parse_device_ioctl_ms(&combined);
            let (verdict, iso) = verify_workload_output(
                workload,
                &outcome.stdout,
                expected_guest_uuid,
                forbidden_host_uuid,
                expect_single_gpu,
            );
            acc.record(
                Some(outcome.elapsed.as_secs_f64() * 1000.0),
                ioctl,
                verdict,
                iso,
            );
        }
        Err(err) => {
            let iso = (matches!(workload, GpuWorkload::NvidiaSmi)
                && (forbidden_host_uuid.is_some() || expected_guest_uuid.is_some()))
            .then_some(false);
            acc.record(None, None, Err(err), iso);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScoreboardColumn {
    Native,
    Runsc,
    Rvisor,
}

fn rotated_columns(columns: &[ScoreboardColumn], round: usize) -> Vec<ScoreboardColumn> {
    if columns.is_empty() {
        return Vec::new();
    }
    let start = round % columns.len();
    let mut out = Vec::with_capacity(columns.len());
    out.extend_from_slice(&columns[start..]);
    out.extend_from_slice(&columns[..start]);
    out
}

#[allow(clippy::too_many_arguments)]
fn run_workload_row(
    workload: GpuWorkload,
    config: &GpuBenchConfig,
    gpu0: &DiscoveredGpu,
    tmp_dir: &Path,
    host_argv_res: Result<Vec<String>, String>,
    assembled: Option<&AssembledGuestImage>,
    runsc_ctx: &Result<RunscContext, String>,
    rvisor_ctx: &Result<RvisorContext, String>,
    stop: &AtomicBool,
    wrapper_samples: &mut Vec<f64>,
    wrapper_measured: &mut bool,
) -> Result<WorkloadRow, String> {
    let argv = match host_argv_res {
        Ok(a) => a,
        Err(reason) => {
            return Ok(WorkloadRow {
                workload,
                native: ColumnStatus::empty(reason.clone()),
                runsc: ColumnStatus::empty(
                    runsc_ctx
                        .as_ref()
                        .err()
                        .cloned()
                        .unwrap_or_else(|| reason.clone()),
                ),
                rvisor: ColumnStatus::empty(reason),
            });
        }
    };

    let guest_argv = map_host_argv_to_guest(workload, &argv);
    let (runsc_rootfs, runsc_argv, runsc_env): (&Path, &[String], &[(&str, &str)]) =
        match (assembled, guest_argv.as_deref()) {
            (Some(img), Some(gargv)) => (img.rootfs.as_path(), gargv, &[]),
            _ => (Path::new("/"), argv.as_slice(), STANDARD_GUEST_ENV),
        };
    let rvisor_skip_reason: Option<String> = match rvisor_ctx {
        Ok(vctx) if vctx.uses_assembled_image() && guest_argv.is_none() => Some(format!(
            "{} requires --image/--blob-dir or --rootfs",
            workload.as_str()
        )),
        _ => None,
    };
    let rvisor_argv: &[String] = match (rvisor_ctx, guest_argv.as_deref()) {
        (Ok(vctx), Some(gargv)) if vctx.uses_assembled_image() => gargv,
        _ => argv.as_slice(),
    };

    let measure_wrapper_here = !*wrapper_measured && runsc_ctx.as_ref().is_ok_and(|c| c.use_sudo);

    let mut native_acc = ColumnAccum::default();
    let mut runsc_acc = ColumnAccum::default();
    let mut rvisor_acc = ColumnAccum::default();

    let mut active_columns = vec![ScoreboardColumn::Native];
    if runsc_ctx.is_ok() {
        active_columns.push(ScoreboardColumn::Runsc);
    }
    if rvisor_skip_reason.is_none() && rvisor_ctx.is_ok() {
        active_columns.push(ScoreboardColumn::Rvisor);
    }

    let total_rounds = config.warmup + config.iters;
    for round in 0..total_rounds {
        if stop.load(Ordering::Acquire) {
            return Err("interrupted by signal".to_owned());
        }
        let measured = round >= config.warmup;

        for col in rotated_columns(&active_columns, round) {
            if stop.load(Ordering::Acquire) {
                return Err("interrupted by signal".to_owned());
            }
            match col {
                ScoreboardColumn::Native => {
                    let mut cmd = Command::new(&argv[0]);
                    cmd.args(&argv[1..]).env("CUDA_CACHE_DISABLE", "1");
                    let res = run_cmd_capture_raw(cmd, WORKLOAD_TIMEOUT, stop, false, || {});
                    if stop.load(Ordering::Acquire) {
                        return Err("interrupted by signal".to_owned());
                    }
                    record_column_run(
                        workload,
                        "native",
                        round,
                        config,
                        measured,
                        res,
                        None,
                        None,
                        false,
                        false,
                        &mut native_acc,
                    );
                }
                ScoreboardColumn::Runsc => {
                    let Ok(rctx) = runsc_ctx else {
                        continue;
                    };
                    let res = run_one_runsc(
                        rctx,
                        runsc_rootfs,
                        runsc_argv,
                        runsc_env,
                        tmp_dir,
                        workload.as_str(),
                        round,
                        stop,
                    );
                    if stop.load(Ordering::Acquire) {
                        return Err("interrupted by signal".to_owned());
                    }
                    record_column_run(
                        workload,
                        "runsc",
                        round,
                        config,
                        measured,
                        res,
                        None,
                        None,
                        false,
                        rctx.use_sudo,
                        &mut runsc_acc,
                    );

                    if measure_wrapper_here {
                        let wres = run_one_runsc_wrapper(rctx, stop);
                        if stop.load(Ordering::Acquire) {
                            return Err("interrupted by signal".to_owned());
                        }
                        if measured && let Ok(dur) = wres {
                            wrapper_samples.push(dur.as_secs_f64() * 1000.0);
                        }
                    }
                }
                ScoreboardColumn::Rvisor => {
                    let Ok(vctx) = rvisor_ctx else {
                        continue;
                    };
                    let res = run_one_rvisor(
                        vctx,
                        config,
                        rvisor_argv,
                        tmp_dir,
                        workload.as_str(),
                        round,
                        stop,
                    );
                    if stop.load(Ordering::Acquire) {
                        return Err("interrupted by signal".to_owned());
                    }
                    let forbidden_host = (config.guest_uuid.is_some()
                        && !gpu0.host_uuid.trim().is_empty())
                    .then_some(gpu0.host_uuid.as_str());
                    record_column_run(
                        workload,
                        "rvisor",
                        round,
                        config,
                        measured,
                        res,
                        config.guest_uuid.as_deref(),
                        forbidden_host,
                        true,
                        false,
                        &mut rvisor_acc,
                    );
                }
            }
        }
    }

    if measure_wrapper_here {
        *wrapper_measured = true;
    }

    Ok(WorkloadRow {
        workload,
        native: native_acc.finish(),
        runsc: match runsc_ctx {
            Ok(_) => runsc_acc.finish(),
            Err(reason) => ColumnStatus::empty(reason.clone()),
        },
        rvisor: if let Some(reason) = rvisor_skip_reason {
            ColumnStatus::empty(reason)
        } else {
            match rvisor_ctx {
                Ok(_) => rvisor_acc.finish(),
                Err(reason) => ColumnStatus::empty(reason.clone()),
            }
        },
    })
}

fn run_one_runsc_wrapper(ctx: &RunscContext, stop: &AtomicBool) -> Result<Duration, String> {
    let timeout_bin = ctx
        .timeout_bin
        .as_ref()
        .ok_or_else(|| "timeout binary missing".to_owned())?;
    let mut cmd = privileged_cmd(true, timeout_bin);
    cmd.args(["-k", "5", &WORKLOAD_TIMEOUT.as_secs().to_string(), "true"]);
    let (_, _, dur) = run_cmd_capture_both(
        cmd,
        WORKLOAD_TIMEOUT + Duration::from_secs(10),
        stop,
        true,
        || {},
    )?;
    Ok(dur)
}

#[allow(clippy::too_many_arguments)]
fn run_one_runsc(
    ctx: &RunscContext,
    rootfs: &Path,
    argv: &[String],
    env: &[(&str, &str)],
    tmp_dir: &Path,
    workload_tag: &str,
    round: usize,
    stop: &AtomicBool,
) -> Result<CmdOutcome, String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let bundle = tmp_dir.join(format!("bundle-{workload_tag}-{round}-{seq}"));
    write_gpu_oci_bundle(&bundle, rootfs, argv, env, &ctx.devices)?;
    let cid = format!("rvisor-gpu-{}-{seq}", std::process::id());
    let mut guard =
        RunscContainerGuard::new(ctx.bin.clone(), ctx.root.clone(), cid.clone(), ctx.use_sudo);

    let (mut cmd, outer_timeout) = if ctx.use_sudo {
        let timeout_bin = ctx
            .timeout_bin
            .as_ref()
            .ok_or_else(|| "runsc with sudo requires `timeout` in PATH".to_owned())?;
        let mut c = privileged_cmd(true, timeout_bin);
        c.args(["-k", "5", &WORKLOAD_TIMEOUT.as_secs().to_string()])
            .arg(&ctx.bin);
        (c, WORKLOAD_TIMEOUT + Duration::from_secs(10))
    } else {
        (privileged_cmd(false, &ctx.bin), WORKLOAD_TIMEOUT)
    };
    cmd.arg(runsc_root_arg(&ctx.root))
        .arg(format!("--platform={}", ctx.platform))
        .args(["--network=none", "--ignore-cgroups", "--nvproxy"]);
    if ctx.allow_unsupported {
        cmd.arg("--nvproxy-allow-unsupported-driver");
    }
    cmd.args(["run", "--bundle"]).arg(&bundle).arg(&cid);

    let res = run_cmd_capture_raw(cmd, outer_timeout, stop, ctx.use_sudo, || {
        guard.delete_container();
    });
    guard.cleanup();
    res
}

pub(crate) fn write_gpu_oci_bundle(
    bundle: &Path,
    rootfs: &Path,
    argv: &[String],
    env: &[(&str, &str)],
    devices: &[OciCharDevice],
) -> Result<(), String> {
    let args_json: Vec<String> = argv
        .iter()
        .map(|a| format!("\"{}\"", escape_json(a)))
        .collect();
    let env_json: Vec<String> = env
        .iter()
        .map(|(k, v)| format!("\"{}={}\"", escape_json(k), escape_json(v)))
        .collect();
    let devices_json: Vec<String> = devices
        .iter()
        .map(|d| {
            format!(
                "{{\"path\":\"{}\",\"type\":\"c\",\"major\":{},\"minor\":{},\"fileMode\":438,\"uid\":0,\"gid\":0,\"access\":\"rwm\"}}",
                escape_json(&d.path),
                d.major,
                d.minor
            )
        })
        .collect();
    let tmp_mount = if rootfs == Path::new("/") {
        ""
    } else {
        "{\"destination\":\"/tmp\",\"type\":\"tmpfs\",\"source\":\"tmpfs\"},"
    };
    let config = format!(
        "{{\"ociVersion\":\"1.0.0\",\"process\":{{\"user\":{{\"uid\":0,\"gid\":0}},\"args\":[{}],\"env\":[{}],\"cwd\":\"/\"}},\"root\":{{\"path\":\"{}\",\"readonly\":true}},\"hostname\":\"gpu-scoreboard\",\"mounts\":[{{\"destination\":\"/proc\",\"type\":\"proc\",\"source\":\"proc\"}},{{\"destination\":\"/dev\",\"type\":\"tmpfs\",\"source\":\"tmpfs\"}},{tmp_mount}{{\"destination\":\"/sys\",\"type\":\"sysfs\",\"source\":\"sysfs\",\"options\":[\"nosuid\",\"noexec\",\"nodev\",\"ro\"]}}],\"linux\":{{\"namespaces\":[{{\"type\":\"pid\"}},{{\"type\":\"ipc\"}},{{\"type\":\"uts\"}},{{\"type\":\"mount\"}}],\"devices\":[{}]}}}}
",
        args_json.join(","),
        env_json.join(","),
        escape_json(&rootfs.display().to_string()),
        devices_json.join(",")
    );
    fs::create_dir_all(bundle).map_err(|e| format!("failed to create GPU OCI bundle dir: {e}"))?;
    set_dir_mode_0755(bundle)?;
    fs::write(bundle.join("config.json"), config)
        .map_err(|e| format!("failed to write GPU OCI bundle: {e}"))
}

fn run_one_rvisor(
    ctx: &RvisorContext,
    config: &GpuBenchConfig,
    argv: &[String],
    tmp_dir: &Path,
    workload_tag: &str,
    round: usize,
    stop: &AtomicBool,
) -> Result<CmdOutcome, String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let sock = tmp_dir.join(format!("broker-{workload_tag}-{round}-{seq}.sock"));

    let mut broker_cmd = Command::new(&ctx.broker_bin);
    broker_cmd
        .arg("--socket")
        .arg(&sock)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let start = Instant::now();
    let broker_child = broker_cmd
        .spawn()
        .map_err(|e| format!("spawn rvisor-warden-gpuio failed: {e}"))?;
    let mut broker_guard = ChildGuard::new(broker_child);

    let deadline = start + BROKER_READY_TIMEOUT;
    while !sock.exists() {
        if stop.load(Ordering::Acquire) {
            broker_guard.kill_and_wait();
            return Err("interrupted by signal".to_owned());
        }
        if let Ok(Some(status)) = broker_guard.inner_mut().try_wait() {
            broker_guard.mark_reaped();
            return Err(format!(
                "rvisor-warden-gpuio exited before binding socket: {status}"
            ));
        }
        if Instant::now() >= deadline {
            broker_guard.kill_and_wait();
            return Err(format!(
                "timed out waiting for broker socket {}",
                sock.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    let mut warden = Command::new(&ctx.warden_bin);
    warden
        .arg(format!("--platform={}", ctx.platform))
        .arg("--gpu-broker")
        .arg(&sock)
        .arg("--nvidia-driver")
        .arg(&ctx.driver)
        .arg("--nvidia-gpu")
        .arg(&ctx.gpu_spec);
    if let Some(ref layer) = config.driver_layer {
        warden.arg("--nvidia-driver-layer").arg(layer);
    }
    match &ctx.root {
        RvisorRoot::Image { id, blob_dir, .. } => {
            warden
                .arg("--image")
                .arg(id)
                .arg("--blob-dir")
                .arg(blob_dir)
                .arg("--")
                .args(argv);
        }
        RvisorRoot::Rootfs(rootfs) => {
            warden.env_clear();
            for &(k, v) in STANDARD_GUEST_ENV {
                warden.env(k, v);
            }
            warden
                .arg("--rootfs")
                .arg(rootfs)
                .arg("--run")
                .arg(&argv[0])
                .arg("--")
                .args(&argv[1..]);
        }
    }

    let res = run_cmd_capture_raw(warden, WORKLOAD_TIMEOUT, stop, false, || {});
    let total_elapsed = start.elapsed();
    broker_guard.kill_and_wait();
    res.map(|mut o| {
        o.elapsed = total_elapsed;
        o
    })
}

fn run_cmd_capture_both<F>(
    cmd: Command,
    timeout: Duration,
    stop: &AtomicBool,
    use_sudo: bool,
    on_abort: F,
) -> Result<(String, String, Duration), String>
where
    F: FnMut(),
{
    let outcome = run_cmd_capture_raw(cmd, timeout, stop, use_sudo, on_abort)?;
    if !outcome.status.success() {
        return Err(format_cmd_failure(None, &outcome, use_sudo));
    }
    Ok((outcome.stdout, outcome.stderr, outcome.elapsed))
}

fn run_cmd_capture_raw<F>(
    mut cmd: Command,
    timeout: Duration,
    stop: &AtomicBool,
    use_sudo: bool,
    mut on_abort: F,
) -> Result<CmdOutcome, String>
where
    F: FnMut(),
{
    use std::io::Read;
    if stop.load(Ordering::Acquire) {
        return Err("interrupted by signal".to_owned());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    let mut guard = ChildGuard::new(child);
    let mut stdout_pipe = guard.inner_mut().stdout.take();
    let mut stderr_pipe = guard.inner_mut().stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = start + timeout;
    let status = loop {
        match guard.inner_mut().try_wait() {
            Ok(Some(status)) => {
                guard.mark_reaped();
                break status;
            }
            Ok(None) => {
                let interrupted = stop.load(Ordering::Acquire);
                let timed_out = Instant::now() >= deadline;
                if interrupted || timed_out {
                    on_abort();
                    let reaped = if !use_sudo {
                        guard.kill_and_wait();
                        true
                    } else {
                        let _ = guard.inner_mut().kill();
                        let reap_deadline = Instant::now() + ABORT_REAP_GRACE;
                        loop {
                            match guard.inner_mut().try_wait() {
                                Ok(Some(_)) => {
                                    guard.mark_reaped();
                                    break true;
                                }
                                Ok(None) if Instant::now() < reap_deadline => {
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                                _ => {
                                    guard.mark_reaped();
                                    eprintln!(
                                        "rvisor-bench gpu: privileged child did not exit within {ABORT_REAP_GRACE:?} after abort; detaching"
                                    );
                                    break false;
                                }
                            }
                        }
                    };
                    if reaped {
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                    }
                    return Err(if interrupted {
                        "interrupted by signal".to_owned()
                    } else {
                        format!("timed out after {timeout:?}")
                    });
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => {
                on_abort();
                if !use_sudo {
                    guard.kill_and_wait();
                } else {
                    guard.mark_reaped();
                }
                return Err(format!("try_wait failed: {e}"));
            }
        }
    };
    let elapsed = start.elapsed();
    let stdout = String::from_utf8_lossy(&out_handle.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_handle.join().unwrap_or_default()).into_owned();
    Ok(CmdOutcome {
        status,
        stdout,
        stderr,
        elapsed,
    })
}

// ---------------------------------------------------------------------------
// Zero-dependency JSON serialization & parsing helpers
// ---------------------------------------------------------------------------

pub(crate) fn json_opt_str(s: Option<&str>) -> String {
    match s {
        Some(v) => format!("\"{}\"", escape_json(v)),
        None => "null".to_owned(),
    }
}

fn latency_summary_to_json(l: &LatencySummary) -> String {
    format!(
        "{{\"median\":{:.3},\"min\":{:.3},\"max\":{:.3}}}",
        l.median, l.min, l.max
    )
}

fn column_status_to_json(status: &ColumnStatus) -> String {
    match status {
        ColumnStatus::Empty { reason } => {
            format!(
                "{{\"status\":\"empty\",\"reason\":\"{}\"}}",
                escape_json(reason)
            )
        }
        ColumnStatus::Measured(m) => {
            let wall = match &m.wall_ms {
                Some(l) => latency_summary_to_json(l),
                None => "null".to_owned(),
            };
            let ioctl = match &m.device_ioctl_ms {
                Some(l) => latency_summary_to_json(l),
                None => "null".to_owned(),
            };
            let iso = match m.isolation_ok {
                Some(b) => b.to_string(),
                None => "null".to_owned(),
            };
            format!(
                "{{\"status\":\"measured\",\"runs\":{},\"passed\":{},\"wall_ms\":{wall},\"device_ioctl_ms\":{ioctl},\"isolation_ok\":{iso},\"verdict\":\"{}\"}}",
                m.runs,
                m.passed,
                escape_json(&m.verdict)
            )
        }
    }
}

#[derive(Debug)]
pub(crate) enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(JsonObj),
}

#[derive(Debug)]
pub(crate) struct JsonObj(pub(crate) BTreeMap<String, JsonVal>);

impl JsonVal {
    pub(crate) fn as_object(&self, ctx: &str) -> Result<&JsonObj, String> {
        match self {
            Self::Obj(o) => Ok(o),
            _ => Err(format!("expected JSON object for {ctx}")),
        }
    }

    pub(crate) fn as_f64(&self, ctx: &str) -> Result<f64, String> {
        match self {
            Self::Num(n) => Ok(*n),
            _ => Err(format!("expected JSON number for {ctx}")),
        }
    }
}

impl JsonObj {
    pub(crate) fn req_value(&self, key: &str) -> Result<&JsonVal, String> {
        self.0
            .get(key)
            .ok_or_else(|| format!("missing JSON field `{key}`"))
    }

    pub(crate) fn req_string(&self, key: &str) -> Result<String, String> {
        match self.req_value(key)? {
            JsonVal::Str(s) => Ok(s.clone()),
            _ => Err(format!("expected string for JSON field `{key}`")),
        }
    }

    pub(crate) fn opt_string(&self, key: &str) -> Result<Option<String>, String> {
        match self.0.get(key) {
            None | Some(JsonVal::Null) => Ok(None),
            Some(JsonVal::Str(s)) => Ok(Some(s.clone())),
            _ => Err(format!("expected string or null for JSON field `{key}`")),
        }
    }

    pub(crate) fn req_bool(&self, key: &str) -> Result<bool, String> {
        match self.req_value(key)? {
            JsonVal::Bool(b) => Ok(*b),
            _ => Err(format!("expected boolean for JSON field `{key}`")),
        }
    }

    pub(crate) fn opt_bool(&self, key: &str) -> Result<Option<bool>, String> {
        match self.0.get(key) {
            None | Some(JsonVal::Null) => Ok(None),
            Some(JsonVal::Bool(b)) => Ok(Some(*b)),
            _ => Err(format!("expected boolean or null for JSON field `{key}`")),
        }
    }

    pub(crate) fn req_f64(&self, key: &str) -> Result<f64, String> {
        match self.req_value(key)? {
            JsonVal::Num(n) => Ok(*n),
            _ => Err(format!("expected number for JSON field `{key}`")),
        }
    }

    pub(crate) fn opt_f64(&self, key: &str) -> Result<Option<f64>, String> {
        match self.0.get(key) {
            None | Some(JsonVal::Null) => Ok(None),
            Some(JsonVal::Num(n)) => Ok(Some(*n)),
            _ => Err(format!("expected number or null for JSON field `{key}`")),
        }
    }

    pub(crate) fn req_u64(&self, key: &str) -> Result<u64, String> {
        let n = self.req_f64(key)?;
        if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
            return Err(format!("expected non-negative integer for `{key}`"));
        }
        Ok(n as u64)
    }

    pub(crate) fn req_usize(&self, key: &str) -> Result<usize, String> {
        let n = self.req_f64(key)?;
        if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
            return Err(format!("expected non-negative integer for `{key}`"));
        }
        Ok(n as usize)
    }

    pub(crate) fn req_array(&self, key: &str) -> Result<&[JsonVal], String> {
        match self.req_value(key)? {
            JsonVal::Arr(a) => Ok(a),
            _ => Err(format!("expected array for JSON field `{key}`")),
        }
    }
}

fn latency_summary_from_json(val: &JsonVal) -> Result<LatencySummary, String> {
    let obj = val.as_object("latency summary")?;
    Ok(LatencySummary {
        median: obj.req_f64("median")?,
        min: obj.req_f64("min")?,
        max: obj.req_f64("max")?,
    })
}

fn column_status_from_json(val: &JsonVal) -> Result<ColumnStatus, String> {
    let obj = val.as_object("column status")?;
    match obj.req_string("status")?.as_str() {
        "empty" => Ok(ColumnStatus::Empty {
            reason: obj.req_string("reason")?,
        }),
        "measured" => {
            let wall_ms = match obj.0.get("wall_ms") {
                None | Some(JsonVal::Null) => None,
                Some(v) => Some(latency_summary_from_json(v)?),
            };
            let device_ioctl_ms = match obj.0.get("device_ioctl_ms") {
                None | Some(JsonVal::Null) => None,
                Some(v) => Some(latency_summary_from_json(v)?),
            };
            Ok(ColumnStatus::Measured(ColumnMetrics {
                runs: obj.req_usize("runs")?,
                passed: obj.req_usize("passed")?,
                wall_ms,
                device_ioctl_ms,
                isolation_ok: obj.opt_bool("isolation_ok")?,
                verdict: obj.req_string("verdict")?,
            }))
        }
        other => Err(format!("unknown column status `{other}`")),
    }
}

pub(crate) struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    pub(crate) fn new(s: &'a str) -> Self {
        Self {
            src: s,
            bytes: s.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    pub(crate) fn parse_root(&mut self) -> Result<JsonVal, String> {
        let v = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(format!("trailing JSON bytes at offset {}", self.pos));
        }
        Ok(v)
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonVal, String> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(format!(
                "JSON nesting depth exceeds maximum ({MAX_JSON_DEPTH})"
            ));
        }
        self.depth += 1;
        let res = match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => Ok(JsonVal::Str(self.parse_string()?)),
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(JsonVal::Bool(true))
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(JsonVal::Bool(false))
            }
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(JsonVal::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(c) => Err(format!(
                "unexpected JSON char `{}` at offset {}",
                c as char, self.pos
            )),
            None => Err("unexpected end of JSON input".to_owned()),
        };
        self.depth -= 1;
        res
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("expected literal at offset {}", self.pos))
        }
    }

    fn parse_object(&mut self) -> Result<JsonVal, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(JsonObj(map)));
        }
        loop {
            let key = self.parse_string()?;
            if self.peek() != Some(b':') {
                return Err(format!("expected `:` after key `{key}`"));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(JsonObj(map)));
                }
                _ => return Err(format!("expected `,` or `}}` at offset {}", self.pos)),
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonVal, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_value()?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(items));
                }
                _ => return Err(format!("expected `,` or `]` at offset {}", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected `\"` at offset {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    out.push_str(&self.src[chunk_start..self.pos]);
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    out.push_str(&self.src[chunk_start..self.pos]);
                    self.pos += 1;
                    if self.pos >= self.bytes.len() {
                        return Err("unterminated JSON escape".to_owned());
                    }
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'u' => {
                            if self.pos + 4 > self.bytes.len() {
                                return Err("short \\u escape in JSON".to_owned());
                            }
                            let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                                .map_err(|_| "invalid utf8 in \\u escape".to_owned())?;
                            let code = u32::from_str_radix(hex, 16)
                                .map_err(|_| format!("invalid hex `{hex}` in \\u escape"))?;
                            self.pos += 4;
                            let ch = char::from_u32(code)
                                .ok_or_else(|| format!("invalid unicode scalar {code:#x}"))?;
                            out.push(ch);
                        }
                        other => {
                            return Err(format!("unsupported JSON escape `\\{}`", other as char));
                        }
                    }
                    chunk_start = self.pos;
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_number(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
            )
        {
            self.pos += 1;
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 in JSON number".to_owned())?;
        let n = slice
            .parse::<f64>()
            .map_err(|e| format!("invalid JSON number `{slice}`: {e}"))?;
        if !n.is_finite() {
            return Err(format!("non-finite JSON number `{slice}`"));
        }
        Ok(JsonVal::Num(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_validation() {
        let mut cfg = GpuBenchConfig::default();
        assert_eq!(cfg.iters, 3);
        assert_eq!(cfg.warmup, 1);
        assert_eq!(cfg.guest_uuid.as_deref(), Some(DEFAULT_GUEST_UUID));
        assert_eq!(cfg.guest_pci.as_deref(), Some(DEFAULT_GUEST_PCI));
        assert_eq!(
            cfg.effective_workloads(),
            vec![
                GpuWorkload::NvidiaSmi,
                GpuWorkload::CudaPlain,
                GpuWorkload::CudaUvm,
            ]
        );
        assert!(cfg.validate().is_ok());

        cfg.guest_uuid = Some("   ".to_owned());
        assert!(cfg.validate().is_err());
        cfg.guest_uuid = Some(DEFAULT_GUEST_UUID.to_owned());
        assert!(cfg.validate().is_ok());

        cfg.torch_python = Some(PathBuf::from("/venv/bin/python"));
        assert!(cfg.effective_workloads().contains(&GpuWorkload::Torch));

        cfg.iters = 0;
        assert!(cfg.validate().is_err());

        cfg.iters = 1;
        cfg.driver_layer = Some(PathBuf::from("/layer"));
        assert!(cfg.validate().is_err()); // driver_layer incompatible with auto-assembly
        cfg.image = Some("deadbeef".to_owned());
        assert!(cfg.validate().is_err()); // missing blob_dir
        cfg.blob_dir = Some(PathBuf::from("/blobs"));
        assert!(cfg.validate().is_ok());
        cfg.rootfs = Some(PathBuf::from("/rootfs"));
        assert!(cfg.validate().is_err()); // cannot combine image and rootfs
        cfg.image = None;
        cfg.blob_dir = None;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn workload_parse_variants() {
        assert_eq!(
            GpuWorkload::parse("nvidia-smi").unwrap(),
            GpuWorkload::NvidiaSmi
        );
        assert_eq!(
            GpuWorkload::parse("cuda_plain").unwrap(),
            GpuWorkload::CudaPlain
        );
        assert_eq!(
            GpuWorkload::parse("cuda-uvm").unwrap(),
            GpuWorkload::CudaUvm
        );
        assert_eq!(GpuWorkload::parse("torch").unwrap(), GpuWorkload::Torch);
        assert_eq!(
            GpuWorkload::parse("torch_work").unwrap(),
            GpuWorkload::Torch
        );
        assert_eq!(
            GpuWorkload::parse("ckpt_cycle").unwrap(),
            GpuWorkload::CkptCycle
        );
        assert_eq!(
            GpuWorkload::parse("ckpt-cycle").unwrap(),
            GpuWorkload::CkptCycle
        );
        assert_eq!(GpuWorkload::CkptCycle.as_str(), "ckpt_cycle");
        assert!(
            !GpuBenchConfig::default()
                .workloads
                .contains(&GpuWorkload::CkptCycle)
        );
        assert!(GpuWorkload::parse("bogus").is_err());
    }

    #[test]
    fn verify_nvidia_smi_virtual_uuid_and_leak_detection() {
        let guest = DEFAULT_GUEST_UUID;
        let host = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

        // Valid CSV output with guest UUID
        let csv = format!("{guest}, 0000:00:00.0\n");
        assert!(verify_nvidia_smi_output(&csv, Some(guest), Some(host), true).is_ok());

        // Valid `nvidia-smi -L` output with guest UUID
        let list = format!("GPU 0: NVIDIA GeForce RTX 5090 (UUID: {guest})\n");
        assert!(verify_nvidia_smi_output(&list, Some(guest), Some(host), true).is_ok());

        // Leaked host UUID must fail closed (even in mixed case)
        let leaked = format!("{}, 0000:01:00.0\n", host.to_ascii_uppercase());
        let err = verify_nvidia_smi_output(&leaked, Some(guest), Some(host), true).unwrap_err();
        assert!(err.contains("leaked"), "{err}");

        // Multiple GPUs rejected when expect_single_gpu is true
        let multi = format!(
            "{guest}, 0000:00:00.0\nGPU-22222222-3333-4444-5555-666666666666, 0000:00:01.0\n"
        );
        let err = verify_nvidia_smi_output(&multi, Some(guest), Some(host), true).unwrap_err();
        assert!(err.contains("expected exactly 1 GPU"), "{err}");

        // Missing expected guest UUID rejected
        let wrong_uuid = "GPU-99999999-8888-7777-6666-555555555555, 0000:00:00.0\n";
        let err = verify_nvidia_smi_output(wrong_uuid, Some(guest), Some(host), true).unwrap_err();
        assert!(err.contains("not found"), "{err}");

        // Empty output rejected
        assert!(verify_nvidia_smi_output("   \n\n", None, None, false).is_err());
    }

    #[test]
    fn verify_cuda_and_torch_parsers() {
        assert!(verify_cuda_probe_output("cuda_plain: OK n=4194304 mismatches=0\n").is_ok());
        assert!(
            verify_cuda_probe_output(
                "cuda_uvm: OK n=4194304 mismatches=0 device=\"RTX 5090\" sm_120\n"
            )
            .is_ok()
        );
        assert!(verify_cuda_probe_output("PASS\n").is_ok());
        assert!(
            verify_cuda_probe_output("cuda_plain: FAIL cudaMalloc: 2 out of memory\n").is_err()
        );
        assert!(verify_cuda_probe_output("cuda_plain: OK n=4194304 mismatches=5\n").is_err());
        assert!(verify_cuda_probe_output("").is_err());

        assert!(
            verify_torch_output(
                "torch_work: OK matmuls=300 threads=4 matmul_maxrel=1.00e-05 torch=2.11.0\n"
            )
            .is_ok()
        );
        assert!(verify_torch_output("ok=1\n").is_ok());
        assert!(verify_torch_output("mismatches=0\n").is_ok());
        assert!(verify_torch_output("torch_work: FAIL cuda not available\n").is_err());
        assert!(verify_torch_output("mismatches=2\n").is_err());
        assert!(verify_torch_output("random noise\n").is_err());

        assert!(
            verify_ckpt_cycle_output(
                "step=spawn_target ok pid=2 mib=64 ms=10.50\n\
                 step=quiesce exit=0 sig=0 timeout=0 ms=42.10 out=\"ok: quiesce 1 processes (pids=2)\"\n\
                 step=verify exit=0 sig=0 timeout=0 mismatches=0 ms=8.40 out=\"VERIFY ok mismatches=0\"\n\
                 ckpt_cycle: OK quiesce_ms=42.10 resume_ms=31.25 mismatches=0\n"
            )
            .is_ok()
        );
        let fail_err = verify_ckpt_cycle_output(
            "step=spawn_target ok pid=2 mib=64 ms=10.50\n\
             ckpt_cycle: FAIL step=quiesce exit=1 sig=0 timeout=0 ms=5.00 out=\"failed: pid 2 lock\"\n",
        )
        .unwrap_err();
        assert!(fail_err.contains("step=quiesce"), "{fail_err}");
        assert!(
            verify_ckpt_cycle_output(
                "ckpt_cycle: OK quiesce_ms=42.10 resume_ms=31.25 mismatches=4\n"
            )
            .is_err()
        );
        assert!(
            verify_ckpt_cycle_output(
                "ckpt_cycle: OK quiesce_ms=42.10 resume_ms=31.25 mismatches=0 mismatches=5\n"
            )
            .is_err()
        );
        assert!(
            verify_ckpt_cycle_output(
                "ckpt_cycle: OK quiesce_ms=42.10 resume_ms=31.25 mismatches=0 mismatches=0\n"
            )
            .is_err()
        );
        assert!(
            verify_ckpt_cycle_output(
                "ckpt_cycle: OK quiesce_ms=42.10 resume_ms=31.25 mismatches=0abc\n"
            )
            .is_err()
        );
        assert!(verify_ckpt_cycle_output("step=spawn_target ok pid=2 mib=64 ms=10.50\n").is_err());
        assert!(
            verify_ckpt_cycle_output("ckpt_cycle: OK quiesce_ms=42.10 mismatches=0\n").is_err()
        );
        assert!(
            verify_ckpt_cycle_output(
                "ckpt_cycle: OKx quiesce_ms=42.10 resume_ms=31.25 mismatches=0\n"
            )
            .is_err()
        );
        assert!(verify_ckpt_cycle_output("").is_err());
    }

    #[test]
    fn parse_device_ioctl_ms_formats() {
        let multi_nvstat = "\
nvstat 1 pid=100 mode=native ioctls=200 ioctl_ns=40500000 samples=200 dropped=0
K ctl 0x2a 0x20800101 count=10 total_ns=500000 p50_ns=50000 p99_ns=60000 max_ns=70000
nvstat 1 pid=101 mode=interposed ioctls=213 ioctl_ns=60000000 samples=213 dropped=0
";
        let ms = parse_device_ioctl_ms(multi_nvstat).unwrap();
        assert!((ms - 100.5).abs() < 1e-6, "got {ms}");

        assert!(
            (parse_device_ioctl_ms("C column=native ioctl_us=12500").unwrap() - 12.5).abs() < 1e-6
        );
        assert!((parse_device_ioctl_ms("device_ioctl_ms=42.75").unwrap() - 42.75).abs() < 1e-6);
        assert_eq!(parse_device_ioctl_ms("no telemetry here"), None);
    }

    #[test]
    fn latency_summary_math() {
        assert_eq!(LatencySummary::from_samples(&[]), None);
        let odd = LatencySummary::from_samples(&[30.0, 10.0, 20.0]).unwrap();
        assert_eq!(odd.min, 10.0);
        assert_eq!(odd.median, 20.0);
        assert_eq!(odd.max, 30.0);

        let even = LatencySummary::from_samples(&[40.0, 10.0, 30.0, 20.0]).unwrap();
        assert_eq!(even.min, 10.0);
        assert_eq!(even.median, 25.0);
        assert_eq!(even.max, 40.0);
    }

    #[test]
    fn self_test_table_json_roundtrip_and_compare() {
        let cfg = GpuBenchConfig {
            self_test: true,
            ..GpuBenchConfig::default()
        };
        let report = run_gpu_scoreboard(&cfg).unwrap();
        assert!(report.all_measured_passed);
        assert_eq!(report.rows.len(), 4);

        let table = report.render_table();
        assert!(table.contains("| Workload | Native Linux | runsc --nvproxy (systrap) |"));
        assert!(table.contains("`nvidia-smi`"));
        assert!(table.contains("`cuda_plain`"));
        assert!(table.contains("`cuda_uvm`"));
        assert!(table.contains("`torch_work`"));
        assert!(table.contains("iso=ok"));

        let json = report.to_json();
        let parsed = GpuScoreboardReport::from_json(&json).unwrap();
        assert_eq!(parsed.host_os, report.host_os);
        assert_eq!(parsed.host_arch, report.host_arch);
        assert_eq!(parsed.driver_version, report.driver_version);
        assert_eq!(parsed.rows.len(), report.rows.len());
        assert_eq!(parsed.all_measured_passed, report.all_measured_passed);

        let mut modified = parsed.clone();
        if let ColumnStatus::Measured(ref mut m) = modified.rows[0].rvisor
            && let Some(ref mut w) = m.wall_ms
        {
            w.median += 5.0;
        }
        let diff = compare_gpu_reports(&modified, &report);
        assert!(diff.contains("nvidia-smi"), "{diff}");
        assert!(diff.contains("+5.00 ms"), "{diff}");

        let mut with_ckpt = report.clone();
        with_ckpt.rows.push(WorkloadRow {
            workload: GpuWorkload::CkptCycle,
            native: ColumnStatus::Measured(ColumnMetrics {
                runs: 3,
                passed: 3,
                wall_ms: LatencySummary::from_samples(&[500.0, 510.0, 520.0]),
                device_ioctl_ms: None,
                isolation_ok: None,
                verdict: "PASS".to_owned(),
            }),
            runsc: ColumnStatus::Measured(ColumnMetrics {
                runs: 3,
                passed: 0,
                wall_ms: None,
                device_ioctl_ms: None,
                isolation_ok: None,
                verdict: "FAIL (ckpt_cycle: FAIL step=quiesce exit=1 out=\"failed\")".to_owned(),
            }),
            rvisor: ColumnStatus::empty("skipped"),
        });
        with_ckpt.all_measured_passed =
            GpuScoreboardReport::compute_all_measured_passed(&with_ckpt.rows);
        assert!(!with_ckpt.all_measured_passed);
        let ckpt_table = with_ckpt.render_table();
        assert!(ckpt_table.contains("`ckpt_cycle`"), "{ckpt_table}");
        assert!(ckpt_table.contains("step=quiesce"), "{ckpt_table}");
        let ckpt_parsed = GpuScoreboardReport::from_json(&with_ckpt.to_json()).unwrap();
        assert_eq!(
            ckpt_parsed.rows.last().unwrap().workload,
            GpuWorkload::CkptCycle
        );
        assert!(!ckpt_parsed.all_measured_passed);
    }

    #[test]
    fn write_gpu_oci_bundle_emits_devices_and_permissions() {
        let tmp = TempDirGuard::new("rvisor-gpu-oci-test").unwrap();
        let bundle = tmp.path().join("bundle");
        let argv = vec!["/usr/bin/nvidia-smi".to_owned(), "-L".to_owned()];
        let devices = vec![
            OciCharDevice {
                path: "/dev/nvidiactl".to_owned(),
                major: 195,
                minor: 255,
            },
            OciCharDevice {
                path: "/dev/nvidia0".to_owned(),
                major: 195,
                minor: 0,
            },
            OciCharDevice {
                path: "/dev/nvidia-uvm".to_owned(),
                major: 511,
                minor: 0,
            },
        ];

        let rootfs = tmp.path().join("guest-rootfs");
        write_gpu_oci_bundle(&bundle, &rootfs, &argv, &[], &devices).unwrap();
        let raw = fs::read_to_string(bundle.join("config.json")).unwrap();
        let val = JsonParser::new(&raw).parse_root().unwrap();
        let root = val.as_object("oci config").unwrap();
        let proc_obj = root
            .req_value("process")
            .unwrap()
            .as_object("process")
            .unwrap();
        assert!(proc_obj.req_array("env").unwrap().is_empty());
        let root_obj = root.req_value("root").unwrap().as_object("root").unwrap();
        assert_eq!(
            root_obj.req_string("path").unwrap(),
            rootfs.display().to_string()
        );
        assert!(root_obj.req_bool("readonly").unwrap());
        let linux = root.req_value("linux").unwrap().as_object("linux").unwrap();
        let dev_arr = linux.req_array("devices").unwrap();
        assert_eq!(dev_arr.len(), 3);

        let bundle_env = tmp.path().join("bundle-env");
        write_gpu_oci_bundle(
            &bundle_env,
            Path::new("/"),
            &argv,
            STANDARD_GUEST_ENV,
            &devices,
        )
        .unwrap();
        let raw_env = fs::read_to_string(bundle_env.join("config.json")).unwrap();
        let val_env = JsonParser::new(&raw_env).parse_root().unwrap();
        let proc_env = val_env
            .as_object("oci config")
            .unwrap()
            .req_value("process")
            .unwrap()
            .as_object("process")
            .unwrap()
            .req_array("env")
            .unwrap();
        assert_eq!(proc_env.len(), 2);

        let d0 = dev_arr[0].as_object("dev0").unwrap();
        assert_eq!(d0.req_string("path").unwrap(), "/dev/nvidiactl");
        assert_eq!(d0.req_string("type").unwrap(), "c");
        assert_eq!(d0.req_usize("major").unwrap(), 195);
        assert_eq!(d0.req_usize("minor").unwrap(), 255);
        assert_eq!(d0.req_string("access").unwrap(), "rwm");

        let d2 = dev_arr[2].as_object("dev2").unwrap();
        assert_eq!(d2.req_string("path").unwrap(), "/dev/nvidia-uvm");
        assert_eq!(d2.req_usize("major").unwrap(), 511);
        assert_eq!(d2.req_usize("minor").unwrap(), 0);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tmp_mode = fs::metadata(tmp.path()).unwrap().permissions().mode() & 0o777;
            let bundle_mode = fs::metadata(&bundle).unwrap().permissions().mode() & 0o777;
            assert_eq!(tmp_mode, 0o755);
            assert_eq!(bundle_mode, 0o755);
        }
    }

    #[test]
    fn failed_runs_never_fabricate_zero_wall_ms() {
        let mut acc = ColumnAccum::default();
        acc.record(None, None, Err("timed out after 120s".to_owned()), None);
        acc.record(
            None,
            None,
            Err("exited with status 1: boom".to_owned()),
            None,
        );
        acc.record(
            Some(42.0),
            Some(10.0),
            Err("CUDA probe reported mismatches=3".to_owned()),
            None,
        );
        let status = acc.finish();
        let ColumnStatus::Measured(ref m) = status else {
            panic!("expected Measured failure, got {status:?}");
        };
        assert_eq!(m.runs, 3);
        assert_eq!(m.passed, 0);
        assert_eq!(m.wall_ms, None);
        assert_eq!(m.device_ioctl_ms, None);
        assert!(m.verdict.starts_with("FAIL ("), "{}", m.verdict);
        assert_eq!(status.is_measured_pass(), Some(false));

        let cell = status.render_cell();
        assert!(cell.starts_with("n/a; "), "got: {cell}");
        assert!(!cell.contains("0.00 ms"), "got: {cell}");

        let report = GpuScoreboardReport {
            binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
            host_os: "linux".to_owned(),
            host_arch: "x86_64".to_owned(),
            kernel: "6.8.0".to_owned(),
            driver_version: Some("580.95.05".to_owned()),
            runsc_version: None,
            runsc_platform: "systrap".to_owned(),
            rvisor_platform: "systrap".to_owned(),
            image_source: None,
            guest_env: None,
            timed_intervals: None,
            runsc_wrapper_ms: None,
            iters: 3,
            warmup: 1,
            column_order: ColumnOrder::Rotated,
            rows: vec![WorkloadRow {
                workload: GpuWorkload::CudaPlain,
                native: status.clone(),
                runsc: ColumnStatus::empty("skipped"),
                rvisor: ColumnStatus::empty("no rootfs"),
            }],
            all_measured_passed: false,
        };
        let json = report.to_json();
        assert!(json.contains("\"wall_ms\":null"), "{json}");
        let parsed = GpuScoreboardReport::from_json(&json).unwrap();
        assert_eq!(parsed.rows[0].native, status);

        let diff = compare_gpu_reports(&parsed, &report);
        assert!(diff.contains("wall n/a vs n/a"), "{diff}");
        assert!(!diff.contains("column order"), "{diff}");
    }

    #[test]
    fn report_names_its_column_order_and_compare_flags_a_difference() {
        let rotated = run_self_test(&GpuBenchConfig::default()).unwrap();
        assert_eq!(rotated.column_order, ColumnOrder::Rotated);
        let header = rotated.render_table();
        let host_line = header.lines().find(|l| l.starts_with("host: ")).unwrap();
        assert!(host_line.ends_with(" order=rotated"), "{host_line}");
        let json = rotated.to_json();
        assert!(json.contains("\"column_order\":\"rotated\""), "{json}");
        assert_eq!(GpuScoreboardReport::from_json(&json).unwrap(), rotated);

        let saved_before = json.replace("\"column_order\":\"rotated\",", "");
        let fixed = GpuScoreboardReport::from_json(&saved_before).unwrap();
        assert_eq!(fixed.column_order, ColumnOrder::Fixed);
        assert!(fixed.render_table().contains(" order=fixed\n"));

        let line = "  column order differs: current rotated, baseline fixed\n";
        assert!(compare_gpu_reports(&rotated, &fixed).contains(line));
        assert!(!compare_gpu_reports(&rotated, &rotated).contains("column order"));
        assert!(!compare_gpu_reports(&fixed, &fixed).contains("column order"));

        let unknown = json.replace(
            "\"column_order\":\"rotated\"",
            "\"column_order\":\"random\"",
        );
        let err = GpuScoreboardReport::from_json(&unknown).unwrap_err();
        assert!(err.contains("column_order"), "{err}");
    }

    #[test]
    fn resolve_torch_work_script_is_absolute() {
        let path = resolve_torch_work_script().unwrap();
        assert!(
            path.is_absolute(),
            "expected absolute path, got {}",
            path.display()
        );
        assert!(path.is_file(), "expected file at {}", path.display());
        assert!(path.ends_with("torch_work.py"));
    }

    #[test]
    fn parse_pci_rm_id_multi_domain() {
        assert_eq!(parse_pci_rm_id("0000:00:07.0"), Some(0x0000_0007));
        assert_eq!(parse_pci_rm_id("0000:18:00.0"), Some(0x0000_1800));
        assert_eq!(parse_pci_rm_id("0001:02:03.0"), Some(0x0001_0203));
        assert_eq!(parse_pci_rm_id("0001:3b:0a.2"), Some(0x0001_3b0a));
        assert_eq!(parse_pci_rm_id("not-a-pci"), None);
        assert_eq!(parse_pci_rm_id("0000:100:00.0"), None);
        assert_eq!(parse_pci_rm_id("0000:00:20.0"), None);
        assert_eq!(parse_pci_rm_id("0000:00:00.8"), None);
    }

    #[test]
    fn isolation_ok_requires_non_empty_host_uuid() {
        let guest = DEFAULT_GUEST_UUID;
        let host = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let good_smi = format!("{guest}, 0000:00:00.0\n");
        let leaked_smi = format!("{host}, 0000:01:00.0\n");
        let wrong_guest_smi = "GPU-99999999-8888-7777-6666-555555555555, 0000:00:00.0\n";

        // Non-empty host UUID absent + guest UUID present => Some(true)
        let (res, iso) = verify_workload_output(
            GpuWorkload::NvidiaSmi,
            &good_smi,
            Some(guest),
            Some(host),
            true,
        );
        assert!(res.is_ok());
        assert_eq!(iso, Some(true));

        // Missing or empty host UUID => NEVER claim Some(true)
        let (res, iso) =
            verify_workload_output(GpuWorkload::NvidiaSmi, &good_smi, Some(guest), None, true);
        assert!(res.is_ok());
        assert_eq!(iso, None);

        let (res, iso) = verify_workload_output(
            GpuWorkload::NvidiaSmi,
            &good_smi,
            Some(guest),
            Some(""),
            true,
        );
        assert!(res.is_ok());
        assert_eq!(iso, None);

        let (res, iso) = verify_workload_output(
            GpuWorkload::NvidiaSmi,
            &good_smi,
            Some(guest),
            Some("   "),
            true,
        );
        assert!(res.is_ok());
        assert_eq!(iso, None);

        // Leaked host UUID => Some(false)
        let (res, iso) = verify_workload_output(
            GpuWorkload::NvidiaSmi,
            &leaked_smi,
            Some(guest),
            Some(host),
            true,
        );
        assert!(res.is_err());
        assert_eq!(iso, Some(false));

        // Wrong guest UUID even without host UUID => Some(false)
        let (res, iso) = verify_workload_output(
            GpuWorkload::NvidiaSmi,
            wrong_guest_smi,
            Some(guest),
            None,
            true,
        );
        assert!(res.is_err());
        assert_eq!(iso, Some(false));
    }

    #[test]
    fn json_parser_depth_cap_and_linear_strings() {
        let deep_arr = format!(
            "{}{}",
            "[".repeat(MAX_JSON_DEPTH + 10),
            "]".repeat(MAX_JSON_DEPTH + 10)
        );
        let err = JsonParser::new(&deep_arr).parse_root().unwrap_err();
        assert!(err.contains("depth"), "{err}");

        let deep_obj = format!(
            "{}1{}",
            "{\"a\":".repeat(MAX_JSON_DEPTH + 10),
            "}".repeat(MAX_JSON_DEPTH + 10)
        );
        let err = JsonParser::new(&deep_obj).parse_root().unwrap_err();
        assert!(err.contains("depth"), "{err}");

        let payload = "café—ok\\n".repeat(4096);
        let json = format!("\"{payload}\"");
        let parsed = JsonParser::new(&json).parse_root().unwrap();
        let JsonVal::Str(s) = parsed else {
            panic!("expected string");
        };
        assert_eq!(s, "café—ok\n".repeat(4096));
    }

    #[test]
    fn parse_ldd_output_extracts_paths_and_rejects_missing() {
        let sample = "\
\tlinux-vdso.so.1 (0x00007cf298589000)
\tlibpthread.so.0 => /lib/x86_64-linux-gnu/libpthread.so.0 (0x00007cf298573000)
\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007cf298200000)
\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007cf298200000)
\tlibfoo.so.1 => /opt/my cuda/lib/libfoo.so.1 (0x00007cf298210000)
\t/lib64/ld-linux-x86-64.so.2 (0x00007cf29858b000)
\t/opt/my loader/ld-linux.so.2 (0x00007cf29858c000)
";
        let libs = parse_ldd_output(sample, true).unwrap();
        assert_eq!(
            libs,
            vec![
                PathBuf::from("/lib/x86_64-linux-gnu/libpthread.so.0"),
                PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"),
                PathBuf::from("/opt/my cuda/lib/libfoo.so.1"),
                PathBuf::from("/lib64/ld-linux-x86-64.so.2"),
                PathBuf::from("/opt/my loader/ld-linux.so.2"),
            ]
        );
        assert!(
            parse_ldd_output("\tstatically linked\n", true)
                .unwrap()
                .is_empty()
        );
        let req_err = parse_ldd_for_lib(
            Path::new("/usr/lib/x86_64-linux-gnu/libcuda.so.615.71.09"),
            "\tlibmissing.so.1 => not found\n",
            true,
        )
        .unwrap_err();
        assert!(req_err.contains("libcuda.so.615.71.09"), "{req_err}");
        assert!(req_err.contains("libmissing.so.1"), "{req_err}");
        let lenient = parse_ldd_for_lib(
            Path::new("/usr/lib/x86_64-linux-gnu/libnvidia-pkcs11.so.615.71.09"),
            "\tlibcrypto.so.1.1 => not found\n\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x0)\n",
            false,
        )
        .unwrap();
        assert_eq!(
            lenient,
            vec![PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6")]
        );
    }

    #[test]
    fn guest_argv_mapping_and_lib_destinations() {
        let smi = map_host_argv_to_guest(
            GpuWorkload::NvidiaSmi,
            &[
                "/usr/bin/nvidia-smi".to_owned(),
                "--query-gpu=uuid".to_owned(),
            ],
        )
        .unwrap();
        assert_eq!(smi, vec!["/bench/nvidia-smi", "--query-gpu=uuid"]);
        assert_eq!(
            map_host_argv_to_guest(GpuWorkload::CudaPlain, &["/tmp/x/cuda_plain".to_owned()]),
            Some(vec!["/bench/cuda_plain".to_owned()])
        );
        assert_eq!(
            map_host_argv_to_guest(GpuWorkload::CudaUvm, &["/tmp/x/cuda_uvm".to_owned()]),
            Some(vec!["/bench/cuda_uvm".to_owned()])
        );
        assert_eq!(
            map_host_argv_to_guest(GpuWorkload::Torch, &["/venv/bin/python".to_owned()]),
            None
        );
        assert_eq!(
            map_host_argv_to_guest(
                GpuWorkload::CkptCycle,
                &[
                    "/tmp/x/ckpt".to_owned(),
                    "cycle".to_owned(),
                    "/target/release/rvisor-gpu-checkpoint".to_owned(),
                    "64".to_owned(),
                ]
            ),
            Some(vec![
                "/bench/ckpt".to_owned(),
                "cycle".to_owned(),
                "/bench/rvisor-gpu-checkpoint".to_owned(),
                "64".to_owned(),
            ])
        );

        let gdir = Path::new("/usr/lib/x86_64-linux-gnu");
        assert_eq!(
            guest_lib_dest_path(Path::new("/lib/x86_64-linux-gnu/libc.so.6"), gdir).unwrap(),
            PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6")
        );
        assert_eq!(
            guest_lib_dest_path(Path::new("/lib64/ld-linux-x86-64.so.2"), gdir).unwrap(),
            PathBuf::from("/lib64/ld-linux-x86-64.so.2")
        );
        assert_eq!(
            guest_lib_dest_path(Path::new("/usr/lib/x86_64-linux-gnu/libcuda.so.1"), gdir).unwrap(),
            PathBuf::from("/usr/lib/x86_64-linux-gnu/libcuda.so.1")
        );
        assert_eq!(
            guest_lib_dest_path(
                Path::new("/usr/lib/x86_64-linux-gnu/nvidia/current/libfoo.so.1"),
                gdir
            )
            .unwrap(),
            PathBuf::from("/usr/lib/x86_64-linux-gnu/libfoo.so.1")
        );
        assert_eq!(
            guest_lib_dest_path(Path::new("/usr/lib/cuda/libbar.so"), gdir).unwrap(),
            PathBuf::from("/usr/lib/x86_64-linux-gnu/libbar.so")
        );
        assert_eq!(
            guest_lib_dest_path(Path::new("/opt/cuda/lib/libcudart.so.13"), gdir).unwrap(),
            PathBuf::from("/usr/lib/x86_64-linux-gnu/libcudart.so.13")
        );
    }

    #[test]
    fn record_lib_dest_detects_basename_collision_and_dedups_same_file() {
        let mut placed = BTreeMap::new();
        let dest = Path::new("/usr/lib/x86_64-linux-gnu/libfoo.so.1");
        assert!(record_lib_dest(&mut placed, dest, Path::new("/opt/a/libfoo.so.1")).unwrap());
        assert!(!record_lib_dest(&mut placed, dest, Path::new("/opt/a/libfoo.so.1")).unwrap());
        let err = record_lib_dest(&mut placed, dest, Path::new("/opt/b/libfoo.so.1")).unwrap_err();
        assert!(err.contains("/opt/a/libfoo.so.1"), "{err}");
        assert!(err.contains("/opt/b/libfoo.so.1"), "{err}");
    }

    #[test]
    fn parse_image_id_ldconfig_and_privileged_cmd() {
        let id = "01".repeat(33);
        let out = format!("image_id={id}\nimage_digest={}\n", "ab".repeat(32));
        assert_eq!(parse_rvisor_image_id(&out).as_deref(), Some(id.as_str()));
        assert_eq!(parse_rvisor_image_id("image_id=short\n"), None);

        let ldcfg = "\
\tlibcuda.so.1 (libc6,x86-64) => /usr/lib/x86_64-linux-gnu/libcuda.so.1
\tlibc.so.6 (libc6,x86-64) => /lib/x86_64-linux-gnu/libc.so.6
";
        assert_eq!(
            parse_ldconfig_lib_dir(ldcfg, "libcuda.so.1"),
            Some(PathBuf::from("/usr/lib/x86_64-linux-gnu"))
        );
        assert_eq!(parse_ldconfig_lib_dir(ldcfg, "libnope.so.1"), None);

        let sudo_cmd = privileged_cmd(true, "/opt/runsc");
        assert_eq!(sudo_cmd.get_program(), OsStr::new("sudo"));
        let sudo_args: Vec<&OsStr> = sudo_cmd.get_args().collect();
        assert_eq!(
            sudo_args,
            vec![OsStr::new("-n"), OsStr::new("--"), OsStr::new("/opt/runsc")]
        );
        let direct_cmd = privileged_cmd(false, "/opt/runsc");
        assert_eq!(direct_cmd.get_program(), OsStr::new("/opt/runsc"));
        assert_eq!(direct_cmd.get_args().count(), 0);
    }

    #[test]
    fn validate_confined_dir_rejects_symlinks_root_and_relative() {
        let tmp = TempDirGuard::new("rvisor-gpu-confine-test").unwrap();
        let child = tmp.path().join("sub");
        fs::create_dir(&child).unwrap();
        let (canon_base, canon_child) = validate_confined_dir(tmp.path(), &child).unwrap();
        assert_eq!(canon_child, canon_base.join("sub"));

        assert!(validate_confined_dir(Path::new("relative/tmp"), &child).is_err());
        assert!(validate_confined_dir(Path::new("/"), &child).is_err());
        assert!(validate_confined_dir(tmp.path(), tmp.path()).is_err());

        let outside = TempDirGuard::new("rvisor-gpu-outside-test").unwrap();
        let outside_nested = outside.path().join("nested");
        fs::create_dir(&outside_nested).unwrap();
        assert!(validate_confined_dir(tmp.path(), outside.path()).is_err());
        assert!(validate_confined_dir(tmp.path(), &outside_nested).is_err());

        #[cfg(unix)]
        {
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&child, &link).unwrap();
            assert!(validate_confined_dir(tmp.path(), &link).is_err());

            let link_out = tmp.path().join("link-out");
            std::os::unix::fs::symlink(outside.path(), &link_out).unwrap();
            assert!(validate_confined_dir(tmp.path(), &link_out).is_err());
            assert!(validate_confined_dir(tmp.path(), &link_out.join("nested")).is_err());
        }
    }

    #[test]
    fn driver_layer_required_flag_reaches_ldd_closure() {
        use rvisor_warden_gpu::driver_layer::DriverFileKind;

        let req_host = PathBuf::from("/usr/lib/x86_64-linux-gnu/libcuda.so.615.71.09");
        let opt_host = PathBuf::from("/usr/lib/x86_64-linux-gnu/libnvidia-pkcs11.so.615.71.09");
        let entries = vec![
            DriverLayerEntry {
                name: "libcuda.so".to_owned(),
                kind: DriverFileKind::Library,
                capability: CapabilityMask::COMPUTE,
                required: true,
                host_path: req_host.clone(),
                guest_path: req_host.clone(),
                symlinks: Vec::new(),
                size_bytes: 0,
                executable: false,
            },
            DriverLayerEntry {
                name: "libnvidia-pkcs11.so".to_owned(),
                kind: DriverFileKind::Library,
                capability: CapabilityMask::NONE,
                required: false,
                host_path: opt_host.clone(),
                guest_path: opt_host.clone(),
                symlinks: Vec::new(),
                size_bytes: 0,
                executable: false,
            },
        ];

        let gdir = Path::new("/usr/lib/x86_64-linux-gnu");
        let stop = AtomicBool::new(false);

        let mut placed = BTreeMap::new();
        let mut ldd_inputs = Vec::new();
        register_driver_layer_entries(&entries, &mut placed, &mut ldd_inputs).unwrap();
        let to_copy = resolve_ldd_closure(&ldd_inputs, gdir, &mut placed, &stop, |path, strict| {
            let out = if path == opt_host {
                "\tlibcrypto.so.1.1 => not found\n\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x0)\n"
            } else {
                "\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x0)\n"
            };
            parse_ldd_for_lib(path, out, strict)
        })
        .unwrap();
        assert_eq!(
            to_copy,
            vec![(
                PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"),
                PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"),
            )]
        );

        let mut placed_fail = BTreeMap::new();
        let mut ldd_inputs_fail = Vec::new();
        register_driver_layer_entries(&entries, &mut placed_fail, &mut ldd_inputs_fail).unwrap();
        let err = resolve_ldd_closure(
            &ldd_inputs_fail,
            gdir,
            &mut placed_fail,
            &stop,
            |path, strict| {
                let out = if path == req_host {
                    "\tlibmissing.so.1 => not found\n"
                } else {
                    "\tlibcrypto.so.1.1 => not found\n"
                };
                parse_ldd_for_lib(path, out, strict)
            },
        )
        .unwrap_err();
        assert!(err.contains("libcuda.so.615.71.09"), "{err}");
        assert!(err.contains("libmissing.so.1"), "{err}");
    }

    #[test]
    fn mountinfo_parser_handles_escapes_and_submounts() {
        let mi = "\
22 1 0:21 / /proc rw,nosuid - proc proc rw
99 22 0:45 / /tmp/rvisor-gpu-bench-1-0/runsc-root/null-netns rw - nsfs nsfs rw
100 22 0:46 / /tmp/with\\040space/runsc-root/null-netns rw - nsfs nsfs rw
";
        assert_eq!(
            unescape_mountinfo_field("/tmp/with\\040space/a\\134b"),
            "/tmp/with space/a\\b"
        );
        assert_eq!(unescape_mountinfo_field("\\000\\303\\251"), "\0é");
        assert_eq!(unescape_mountinfo_field("\\377"), "\u{FFFD}");
        assert_eq!(unescape_mountinfo_field("\\400\\777"), "\\400\\777");
        assert_eq!(unescape_mountinfo_field("\\080\\04\\"), "\\080\\04\\");
        assert!(mountinfo_has_mount_under(
            mi,
            Path::new("/tmp/rvisor-gpu-bench-1-0/runsc-root/null-netns")
        ));
        assert!(mountinfo_has_mount_under(
            mi,
            Path::new("/tmp/rvisor-gpu-bench-1-0/runsc-root")
        ));
        assert!(!mountinfo_has_mount_under(
            mi,
            Path::new("/tmp/rvisor-gpu-bench-1-0/runsc")
        ));
        assert!(mountinfo_has_mount_under(
            mi,
            Path::new("/tmp/with space/runsc-root")
        ));
    }

    #[test]
    fn legacy_json_without_image_source_still_loads() {
        let legacy = r#"{"scoreboard":"gpu","binary_version":"v1","host_os":"linux","host_arch":"x86_64","kernel":"6.8.0","driver_version":"580.95.05","runsc_version":"runsc version release-20260101","runsc_platform":"systrap","rvisor_platform":"systrap","iters":3,"warmup":1,"all_measured_passed":true,"rows":[{"workload":"nvidia-smi","native":{"status":"measured","runs":3,"passed":3,"wall_ms":{"median":10.0,"min":9.5,"max":10.5},"device_ioctl_ms":null,"isolation_ok":null,"verdict":"PASS"},"runsc":{"status":"empty","reason":"skipped"},"rvisor":{"status":"empty","reason":"no rootfs"}}]}"#;
        let parsed = GpuScoreboardReport::from_json(legacy).unwrap();
        assert_eq!(parsed.image_source, None);
        assert_eq!(parsed.guest_env, None);
        assert_eq!(parsed.timed_intervals, None);
        assert_eq!(parsed.runsc_wrapper_ms, None);
        assert_eq!(parsed.column_order, ColumnOrder::Fixed);
        assert_eq!(parsed.rows.len(), 1);
        assert!(parsed.all_measured_passed);
    }

    #[test]
    fn run_cmd_capture_both_honors_stop_and_timeout_abort() {
        let stop = AtomicBool::new(true);
        let err = run_cmd_capture_both(
            Command::new("true"),
            Duration::from_secs(5),
            &stop,
            false,
            || {},
        )
        .unwrap_err();
        assert!(err.contains("interrupted"), "{err}");

        let stop_false = AtomicBool::new(false);
        let mut aborted = false;
        let mut cmd = Command::new("sleep");
        cmd.arg("10");
        let err = run_cmd_capture_both(cmd, Duration::from_millis(50), &stop_false, false, || {
            aborted = true;
        })
        .unwrap_err();
        assert!(aborted);
        assert!(err.contains("timed out"), "{err}");

        let tmp = TempDirGuard::new("rvisor-gpu-stop-midrun-test").unwrap();
        let marker = tmp.path().join("started");
        let stop_mid = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_mid);
        let marker_bg = marker.clone();
        let flipper = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(1500);
            while !marker_bg.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            stop_bg.store(true, Ordering::Release);
        });

        let mut cmd_mid = Command::new("sh");
        cmd_mid
            .args(["-c", "touch \"$1\"; exec sleep 10", "_"])
            .arg(&marker);
        let mut aborted_mid = false;
        let err = run_cmd_capture_both(cmd_mid, Duration::from_secs(2), &stop_mid, false, || {
            aborted_mid = true;
        })
        .unwrap_err();
        flipper.join().unwrap();
        assert!(marker.exists(), "child never started before stop was set");
        assert!(aborted_mid, "on_abort did not run on mid-run stop");
        assert!(err.contains("interrupted"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn runsc_container_guard_stays_active_across_early_abort() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDirGuard::new("rvisor-gpu-guard-test").unwrap();
        let log = tmp.path().join("calls.log");
        let stub = tmp.path().join("fake-runsc");
        fs::write(
            &stub,
            format!("#!/bin/sh\necho \"$*\" >> \"{}\"\n", log.display()),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let root = tmp.path().join("runsc-root");
        let mut guard = RunscContainerGuard::new(stub, root, "cid-42".to_owned(), false);
        guard.delete_container();
        assert!(guard.active);
        guard.cleanup();
        assert!(!guard.active);
        drop(guard);

        let lines: Vec<String> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            lines.len(),
            2,
            "expected abort + post-exit delete: {lines:?}"
        );
        assert!(lines[0].contains("delete -force cid-42"), "{}", lines[0]);
        assert!(lines[1].contains("delete -force cid-42"), "{}", lines[1]);
    }

    #[test]
    fn format_cmd_failure_reports_timeout_exit_124_and_137() {
        let stop = AtomicBool::new(false);
        let mut c124 = Command::new("sh");
        c124.args(["-c", "exit 124"]);
        let o124 = run_cmd_capture_raw(c124, Duration::from_secs(5), &stop, false, || {}).unwrap();

        let mut c137 = Command::new("sh");
        c137.args(["-c", "exit 137"]);
        let o137 = run_cmd_capture_raw(c137, Duration::from_secs(5), &stop, false, || {}).unwrap();

        let m124 = format_cmd_failure(Some(GpuWorkload::CudaPlain), &o124, true);
        assert!(m124.contains("timed out") && m124.contains("124"), "{m124}");

        let m137 = format_cmd_failure(Some(GpuWorkload::CudaPlain), &o137, true);
        assert!(m137.contains("timed out") && m137.contains("137"), "{m137}");

        let m137_helper = format_cmd_failure(None, &o137, true);
        assert!(
            m137_helper.contains("timed out") && m137_helper.contains("137"),
            "{m137_helper}"
        );

        let m137_nosudo = format_cmd_failure(Some(GpuWorkload::CudaPlain), &o137, false);
        assert!(
            m137_nosudo.contains("exited with") && !m137_nosudo.contains("timed out"),
            "{m137_nosudo}"
        );
    }

    #[test]
    fn fallback_header_lines_describe_actual_columns() {
        let both_sudo = format_timed_intervals(Ok(true), Ok(()));
        assert!(both_sudo.contains("runsc = sudo -n + timeout + runsc run (excl. runsc delete)"));
        assert!(both_sudo.contains("rvisor-warden = broker spawn"));

        let no_runsc = format_timed_intervals(
            Err("runsc requires root or passwordless sudo (sudo -n true failed)"),
            Ok(()),
        );
        assert!(
            no_runsc.contains("runsc = not run (runsc requires root"),
            "{no_runsc}"
        );
        assert!(!no_runsc.contains("runsc = runsc run"), "{no_runsc}");

        let no_rvisor =
            format_timed_intervals(Ok(false), Err("guest image assembly failed: missing ldd"));
        assert!(no_rvisor.contains("runsc = runsc run (excl. runsc delete)"));
        assert!(
            no_rvisor.contains("rvisor-warden = not run (guest image assembly failed"),
            "{no_rvisor}"
        );

        let env_ok = format_guest_env(Some(true), false, true, true);
        assert!(
            env_ok.starts_with("empty (runsc & rvisor-warden;"),
            "{env_ok}"
        );

        let env_asm_fail = format_guest_env(Some(false), false, true, false);
        assert!(
            env_asm_fail.contains("rvisor-warden: not run (guest image assembly failed)"),
            "{env_asm_fail}"
        );
        assert!(
            env_asm_fail.contains("runsc: host / fallback with PATH="),
            "{env_asm_fail}"
        );
        assert!(!env_asm_fail.contains("empty (runsc"), "{env_asm_fail}");

        let env_asm_fail_no_runsc = format_guest_env(Some(false), false, false, false);
        assert!(
            env_asm_fail_no_runsc.contains("runsc: not run"),
            "{env_asm_fail_no_runsc}"
        );

        assert_eq!(
            format_runsc_header(
                None,
                "systrap",
                &[WorkloadRow {
                    workload: GpuWorkload::NvidiaSmi,
                    native: ColumnStatus::empty("n/a"),
                    runsc: ColumnStatus::empty("skipped via --skip-runsc"),
                    rvisor: ColumnStatus::empty("n/a"),
                }],
            ),
            "not run (skipped via --skip-runsc)"
        );
        assert_eq!(
            format_runsc_header(
                Some("runsc version release-20261123.2"),
                "systrap",
                &[
                    WorkloadRow {
                        workload: GpuWorkload::CudaPlain,
                        native: ColumnStatus::empty("nvcc not found in PATH or CUDA_HOME"),
                        runsc: ColumnStatus::empty("nvcc not found in PATH or CUDA_HOME"),
                        rvisor: ColumnStatus::empty("nvcc not found in PATH or CUDA_HOME"),
                    },
                    WorkloadRow {
                        workload: GpuWorkload::Torch,
                        native: ColumnStatus::empty("no --torch-python or TORCH_PYTHON supplied"),
                        runsc: ColumnStatus::empty("no --torch-python or TORCH_PYTHON supplied"),
                        rvisor: ColumnStatus::empty("no --torch-python or TORCH_PYTHON supplied"),
                    },
                ],
            ),
            "runsc version release-20261123.2 (--platform=systrap)"
        );
        let img_no_runsc = format_assembled_image_source(25, 14, false, true);
        assert!(
            img_no_runsc.ends_with("; used by rvisor-warden)") && !img_no_runsc.contains("runsc"),
            "{img_no_runsc}"
        );
    }
}
