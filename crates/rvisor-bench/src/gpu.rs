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
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_warden_gpu::driver_layer::{
    DriverLayerArch, DriverLayerConfig, DriverLayerManifest, MaterializeMode,
};
use rvisor_warden_gpu::passthrough::CapabilityMask;

use crate::drain::{ChildGuard, escape_json, write_atomic};
use crate::runtime::{probe_runsc_version, resolve_runsc_bin};

/// Default deterministic virtual GPU UUID used by `--self-test` (and available as a
/// convenience constant when explicitly passing `--guest-uuid`).
pub const DEFAULT_GUEST_UUID: &str = "GPU-11111111-2222-3333-4444-555555555555";

/// Default virtual PCI bus address used by `--self-test` (and available as a convenience
/// constant when explicitly passing `--guest-pci`).
pub const DEFAULT_GUEST_PCI: &str = "0000:00:00.0";

const WORKLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const BROKER_READY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_JSON_DEPTH: usize = 64;

/// Supported GPU scoreboard workloads.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum GpuWorkload {
    NvidiaSmi,
    CudaPlain,
    CudaUvm,
    Torch,
}

impl GpuWorkload {
    /// Canonical identifier used in CLI flags, tables, and JSON reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NvidiaSmi => "nvidia-smi",
            Self::CudaPlain => "cuda_plain",
            Self::CudaUvm => "cuda_uvm",
            Self::Torch => "torch_work",
        }
    }

    /// Parse a workload name from CLI or JSON.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "nvidia-smi" | "nvidia_smi" | "smi" => Ok(Self::NvidiaSmi),
            "cuda_plain" | "cuda-plain" => Ok(Self::CudaPlain),
            "cuda_uvm" | "cuda-uvm" => Ok(Self::CudaUvm),
            "torch" | "torch_work" | "torch-work" => Ok(Self::Torch),
            other => Err(format!(
                "unknown GPU workload `{other}` (expected: nvidia-smi, cuda_plain, cuda_uvm, torch)"
            )),
        }
    }
}

/// Configuration for `rvisor-bench gpu`.
///
/// Compatibility notes for `rvisor-warden` flags:
/// - `--nvidia-driver-layer`, `guest-uuid=`, and `guest-pci=` require `#1109`+ `rvisor-warden`;
///   they default to `None` so live runs against `main`'s current `rvisor-warden` do not pass
///   unrecognized flags/keys unless explicitly requested.
/// - Combining `--image` with GPU flags requires the Step 10 `rvisor-warden` image+GPU wiring PR.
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
    /// RVIM image blob ID hex for `rvisor-warden --image <id> --blob-dir <dir>`
    /// (combining `--image` with GPU flags requires the Step 10 `rvisor-warden` wiring PR).
    pub image: Option<String>,
    /// Blob directory for `rvisor-warden --image`.
    pub blob_dir: Option<PathBuf>,
    /// Rootfs directory for `rvisor-warden --rootfs <dir> --run <path>`.
    pub rootfs: Option<PathBuf>,
    /// Host NVIDIA userspace driver layer for `rvisor-warden --nvidia-driver-layer <dir>`
    /// (optional; requires `#1109`+ `rvisor-warden`).
    pub driver_layer: Option<PathBuf>,
    /// Optional virtual GPU UUID presented to the guest via `guest-uuid=`
    /// (default `None`; requires `#1109`+ `rvisor-warden`).
    pub guest_uuid: Option<String>,
    /// Optional virtual PCI address `dddd:bb:ss.f` via `guest-pci=`
    /// (default `None`; requires `#1109`+ `rvisor-warden`).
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
    pub iters: usize,
    pub warmup: usize,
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
        let runsc_ver = self.runsc_version.as_deref().unwrap_or("not available");
        let mut out = String::new();
        out.push_str(
            "=== rvisor 3-column GPU scoreboard (native | runsc --nvproxy | rvisor-warden) ===\n",
        );
        out.push_str(&format!(
            "host: {}/{} (kernel {}) | binary_version: {} | nvidia driver: {} | iters={} warmup={}\n",
            self.host_os,
            self.host_arch,
            self.kernel,
            self.binary_version,
            driver,
            self.iters,
            self.warmup
        ));
        out.push_str(&format!(
            "runsc: {} (--platform={}) | rvisor-warden: --platform={}\n",
            runsc_ver, self.runsc_platform, self.rvisor_platform
        ));
        if let Some(ref src) = self.image_source {
            out.push_str(&format!("guest image: {src}\n"));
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
            "{{\"scoreboard\":\"gpu\",\"binary_version\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"kernel\":\"{}\",\"driver_version\":{driver},\"runsc_version\":{runsc_ver},\"runsc_platform\":\"{}\",\"rvisor_platform\":\"{}\",\"image_source\":{image_src},\"iters\":{},\"warmup\":{},\"all_measured_passed\":{},\"rows\":[{}]}}",
            escape_json(&self.binary_version),
            escape_json(&self.host_os),
            escape_json(&self.host_arch),
            escape_json(&self.kernel),
            escape_json(&self.runsc_platform),
            escape_json(&self.rvisor_platform),
            self.iters,
            self.warmup,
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
        let iters = obj.req_usize("iters")?;
        let warmup = obj.req_usize("warmup")?;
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
            iters,
            warmup,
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
        iters: config.iters,
        warmup: config.warmup,
        rows,
        all_measured_passed,
    };

    // 5. Verify table rendering, JSON round-trip, and baseline comparison.
    let table = report.render_table();
    if !table.contains("nvidia-smi") || !table.contains("iso=ok") {
        return Err("self-test render_table missing expected content".to_owned());
    }
    let json = report.to_json();
    let parsed = GpuScoreboardReport::from_json(&json)
        .map_err(|e| format!("self-test JSON round-trip parse failed: {e}"))?;
    if parsed.rows.len() != report.rows.len()
        || parsed.all_measured_passed != report.all_measured_passed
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

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create temp dir `{}`: {e}", dir.display()))?;
        set_dir_mode_0755(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

fn set_dir_mode_0755(dir: &Path) -> Result<(), String> {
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
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn parse_ldd_output(stdout: &str) -> Result<Vec<PathBuf>, String> {
    parse_ldd_output_inner(stdout, true)
}

fn parse_ldd_output_inner(stdout: &str, require_resolved: bool) -> Result<Vec<PathBuf>, String> {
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
            rhs.split_whitespace().next()
        } else {
            line.split_whitespace().next()
        };
        if let Some(tok) = candidate
            && tok.starts_with('/')
        {
            let p = PathBuf::from(tok);
            if seen.insert(p.clone()) {
                out.push(p);
            }
        }
    }
    Ok(out)
}

pub fn guest_workload_path(workload: GpuWorkload) -> Option<&'static str> {
    match workload {
        GpuWorkload::NvidiaSmi => Some("/bench/nvidia-smi"),
        GpuWorkload::CudaPlain => Some("/bench/cuda_plain"),
        GpuWorkload::CudaUvm => Some("/bench/cuda_uvm"),
        GpuWorkload::Torch => None,
    }
}

pub fn map_host_argv_to_guest(workload: GpuWorkload, host_argv: &[String]) -> Option<Vec<String>> {
    let exe = guest_workload_path(workload)?;
    if host_argv.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(host_argv.len());
    out.push(exe.to_owned());
    out.extend_from_slice(&host_argv[1..]);
    Some(out)
}

pub fn guest_lib_dest_path(host_lib: &Path, guest_lib_dir: &Path) -> PathBuf {
    let is_std = ["/lib", "/lib64", "/usr/lib", "/usr/lib64"]
        .iter()
        .any(|prefix| host_lib.starts_with(prefix));
    if is_std {
        host_lib.to_path_buf()
    } else if let Some(name) = host_lib.file_name() {
        guest_lib_dir.join(name)
    } else {
        host_lib.to_path_buf()
    }
}

pub fn parse_rvisor_image_id(stdout: &str) -> Option<String> {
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

pub fn parse_ldconfig_lib_dir(stdout: &str, soname: &str) -> Option<PathBuf> {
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

pub fn privileged_command_args(
    use_sudo: bool,
    program: &Path,
    args: &[String],
) -> (PathBuf, Vec<String>) {
    if use_sudo {
        let mut full = Vec::with_capacity(args.len() + 2);
        full.push("-n".to_owned());
        full.push(program.display().to_string());
        full.extend_from_slice(args);
        (PathBuf::from("sudo"), full)
    } else {
        (program.to_path_buf(), args.to_vec())
    }
}

pub fn runsc_run_args(
    root: &Path,
    platform: &str,
    allow_unsupported: bool,
    bundle: &Path,
    cid: &str,
) -> Vec<String> {
    let mut args = vec![
        format!("--root={}", root.display()),
        format!("--platform={platform}"),
        "--network=none".to_owned(),
        "--ignore-cgroups".to_owned(),
        "--nvproxy".to_owned(),
    ];
    if allow_unsupported {
        args.push("--nvproxy-allow-unsupported-driver".to_owned());
    }
    args.push("run".to_owned());
    args.push("--bundle".to_owned());
    args.push(bundle.display().to_string());
    args.push(cid.to_owned());
    args
}

pub fn runsc_delete_args(root: &Path, cid: &str) -> Vec<String> {
    vec![
        format!("--root={}", root.display()),
        "delete".to_owned(),
        "-force".to_owned(),
        cid.to_owned(),
    ]
}

fn build_privileged_cmd(use_sudo: bool, program: &Path, args: &[String]) -> Command {
    let (exe, full_args) = privileged_command_args(use_sudo, program, args);
    let mut cmd = Command::new(exe);
    cmd.args(full_args);
    cmd
}

fn is_effective_root() -> bool {
    #[cfg(unix)]
    {
        rustix::process::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn sudo_noninteractive_ok() -> bool {
    Command::new("sudo")
        .args(["-n", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// RAII guard that force-deletes a `runsc` container on drop so panics/timeouts never leak.
struct RunscContainerGuard {
    runsc_bin: PathBuf,
    runsc_root: PathBuf,
    container_id: String,
    use_sudo: bool,
    active: bool,
}

impl RunscContainerGuard {
    fn new(runsc_bin: PathBuf, runsc_root: PathBuf, container_id: String, use_sudo: bool) -> Self {
        Self {
            runsc_bin,
            runsc_root,
            container_id,
            use_sudo,
            active: true,
        }
    }

    fn cleanup(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let args = runsc_delete_args(&self.runsc_root, &self.container_id);
        let _ = build_privileged_cmd(self.use_sudo, &self.runsc_bin, &args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

impl Drop for RunscContainerGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

struct RunscRootGuard {
    root: PathBuf,
    use_sudo: bool,
    active: bool,
}

impl RunscRootGuard {
    fn new(root: PathBuf, use_sudo: bool) -> Self {
        Self {
            root,
            use_sudo,
            active: true,
        }
    }

    fn cleanup(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if !self.root.starts_with(env::temp_dir()) {
            return;
        }
        let null_netns = self.root.join("null-netns");
        let umount_args = vec![null_netns.display().to_string()];
        let _ = build_privileged_cmd(self.use_sudo, Path::new("umount"), &umount_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let rm_args = vec![
            "-rf".to_owned(),
            "--".to_owned(),
            self.root.display().to_string(),
        ];
        let _ = build_privileged_cmd(self.use_sudo, Path::new("rm"), &rm_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

impl Drop for RunscRootGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[derive(Clone, Debug)]
struct DiscoveredGpu {
    minor: u32,
    host_gpu_id: u32,
    host_uuid: String,
    pci: String,
    pci_vendor_id: Option<u16>,
    pci_device_id: Option<u16>,
    model: String,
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

fn discover_host_gpu0() -> Result<DiscoveredGpu, String> {
    let gpus_dir = Path::new("/proc/driver/nvidia/gpus");
    let mut entries: Vec<PathBuf> = fs::read_dir(gpus_dir)
        .map_err(|e| format!("failed to read {}: {e}", gpus_dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();

    let mut best: Option<DiscoveredGpu> = None;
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

        let cand = DiscoveredGpu {
            minor,
            host_gpu_id,
            host_uuid,
            pci,
            pci_vendor_id,
            pci_device_id,
            model,
        };
        if best.as_ref().is_none_or(|b| cand.minor < b.minor) {
            best = Some(cand);
        }
    }

    best.ok_or_else(|| "no readable GPU under /proc/driver/nvidia/gpus".to_owned())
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

fn resolve_sibling_bin(explicit: Option<&Path>, name: &str) -> Option<PathBuf> {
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

fn find_nvcc() -> Option<PathBuf> {
    if let Some(cuda_home) = env::var_os("CUDA_HOME") {
        let cand = PathBuf::from(cuda_home).join("bin/nvcc");
        if cand.is_file() {
            return Some(cand);
        }
    }
    if let Some(p) = find_in_path("nvcc") {
        return Some(p);
    }
    let default = PathBuf::from("/usr/local/cuda/bin/nvcc");
    default.is_file().then_some(default)
}

fn resolve_probe_src_dir() -> PathBuf {
    const REL: &str = "crates/rvisor-warden-gpu/tools/native_gpu_probe";
    let direct = PathBuf::from(REL);
    if direct.is_dir() {
        return direct;
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(REL)
}

struct AssembledGuestImage {
    rootfs: PathBuf,
    blob_dir: PathBuf,
    image_id: String,
    file_count: usize,
    driver_entries: usize,
}

fn find_libcudart(guest_lib_dir: &Path) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(cuda_home) = env::var_os("CUDA_HOME") {
        let base = PathBuf::from(cuda_home);
        dirs.push(base.join("lib"));
        dirs.push(base.join("lib64"));
    }
    if let Some(nvcc) = find_nvcc()
        && let Some(base) = nvcc.parent().and_then(Path::parent)
    {
        dirs.push(base.join("lib"));
        dirs.push(base.join("lib64"));
    }
    if let Some(ld) = env::var_os("LD_LIBRARY_PATH") {
        dirs.extend(env::split_paths(&ld));
    }
    dirs.push(guest_lib_dir.to_path_buf());
    dirs.push(PathBuf::from("/usr/lib64"));

    for dir in dirs {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut candidates: Vec<PathBuf> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let s = name.to_str()?;
                let suffix = s.strip_prefix("libcudart.so.")?;
                if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
                    Some(e.path())
                } else {
                    None
                }
            })
            .collect();
        candidates.sort();
        if let Some(found) = candidates.pop() {
            return Some(found);
        }
    }
    None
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
    parse_ldd_output_inner(&stdout, require_resolved)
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

fn assemble_guest_image(
    tmp_dir: &Path,
    driver: &str,
    workloads: &[GpuWorkload],
    host_argvs: &BTreeMap<GpuWorkload, Result<Vec<String>, String>>,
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
    set_dir_mode_0755(&rootfs)?;
    set_dir_mode_0755(&blob_dir)?;

    for sub in ["bench", "tmp", "proc", "dev", "sys", "etc"] {
        let p = rootfs.join(sub);
        fs::create_dir_all(&p).map_err(|e| format!("failed to create `{}`: {e}", p.display()))?;
        set_dir_mode_0755(&p)?;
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
            if first_guest_exe.is_none() {
                first_guest_exe = Some(guest_exe);
            }
        }
    }
    let first_guest_exe = first_guest_exe
        .ok_or_else(|| "no supported ELF workload available to assemble guest image".to_owned())?;

    let mut dl_cfg = DriverLayerConfig::new("/", driver, arch, CapabilityMask::DEFAULT_COMPUTE);
    dl_cfg.extra_host_lib_dirs = discover_extra_nvidia_lib_dirs();
    let manifest = DriverLayerManifest::discover(&dl_cfg)
        .map_err(|e| format!("failed to discover host NVIDIA userspace for {driver}: {e}"))?;
    manifest
        .materialize(&rootfs, MaterializeMode::HardlinkOrCopy)
        .map_err(|e| format!("failed to materialize NVIDIA userspace layer: {e}"))?;
    for entry in &manifest.entries {
        let strict =
            entry.name.starts_with("libcuda.so.") || entry.name.starts_with("libnvidia-ml.so.");
        ldd_inputs.push((entry.host_path.clone(), strict));
    }

    let needs_cuda = workloads
        .iter()
        .any(|w| matches!(w, GpuWorkload::CudaPlain | GpuWorkload::CudaUvm));
    if needs_cuda && let Some(cudart) = find_libcudart(&guest_lib_dir) {
        let dest = guest_lib_dest_path(&cudart, &guest_lib_dir);
        copy_deref_to_rootfs(&cudart, &rootfs, &dest, false)?;
        ldd_inputs.push((cudart, true));
    }

    let mut copied_libs = BTreeSet::new();
    for (input, require_resolved) in &ldd_inputs {
        for lib in run_ldd(input, *require_resolved)? {
            let dest = guest_lib_dest_path(&lib, &guest_lib_dir);
            if copied_libs.insert(dest.clone()) {
                copy_deref_to_rootfs(&lib, &rootfs, &dest, false)?;
            }
        }
    }

    let file_count = normalize_rootfs_dirs_and_count_files(&rootfs)?;

    let mut import_cmd = Command::new(&image_bin);
    import_cmd
        .arg("import")
        .arg(&rootfs)
        .args(["--format", "dir", "--blob-dir"])
        .arg(&blob_dir)
        .args(["--", first_guest_exe]);
    let (stdout, stderr, _) = run_cmd_capture_both(import_cmd, Duration::from_secs(180))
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
            iters: config.iters,
            warmup: config.warmup,
            rows,
            all_measured_passed: true,
        });
    }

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
                    match run_cmd_capture_both(cmd, Duration::from_secs(180)) {
                        Ok(_) if out.is_file() => Ok(out),
                        Ok(_) => Err(format!("nvcc did not produce {}", out.display())),
                        Err(e) => Err(format!("nvcc {name}.cu failed: {e}")),
                    }
                } else {
                    Err("nvcc not found in PATH or CUDA_HOME".to_owned())
                };
                built_probes.insert(name, res);
            }
            GpuWorkload::NvidiaSmi | GpuWorkload::Torch => {}
        }
    }

    let mut host_argvs: BTreeMap<GpuWorkload, Result<Vec<String>, String>> = BTreeMap::new();
    for &w in &workloads {
        host_argvs.insert(w, workload_argv(w, config, &built_probes));
    }

    let assembled: Option<Result<AssembledGuestImage, String>> =
        if config.image.is_none() && config.rootfs.is_none() {
            Some(assemble_guest_image(
                tmp.path(),
                &driver,
                &workloads,
                &host_argvs,
            ))
        } else {
            None
        };
    let assembled_ok = assembled.as_ref().and_then(|r| r.as_ref().ok());

    let runsc_ctx: Result<RunscContext, String> = if config.skip_runsc {
        Err("skipped via --skip-runsc".to_owned())
    } else if let Some(bin) = runsc_bin {
        let priv_mode = if is_effective_root() {
            Ok(false)
        } else if sudo_noninteractive_ok() {
            Ok(true)
        } else {
            Err("runsc requires root or passwordless sudo (sudo -n true failed)".to_owned())
        };
        priv_mode.and_then(|use_sudo| {
            let bin = fs::canonicalize(&bin).unwrap_or(bin);
            let root = tmp.path().join("runsc-root");
            fs::create_dir_all(&root).map_err(|e| format!("failed to create runsc root: {e}"))?;
            set_dir_mode_0755(&root)?;
            let allow_unsupported = !runsc_supports_driver(&bin, &driver);
            let devices = discover_nvidia_oci_devices(gpu0.minor);
            let root_guard = RunscRootGuard::new(root.clone(), use_sudo);
            Ok(RunscContext {
                bin,
                root,
                platform: config.runsc_platform.clone(),
                allow_unsupported,
                use_sudo,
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
            Ok(img) => Some(format!(
                "assembled by benchmark ({} files, {} driver-layer entries, imported via rvisor-image; shared by runsc and rvisor-warden)",
                img.file_count, img.driver_entries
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

    let mut rows = Vec::with_capacity(workloads.len());
    for &workload in &workloads {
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
        );
        rows.push(row);
    }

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
        iters: config.iters,
        warmup: config.warmup,
        rows,
        all_measured_passed,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct OciCharDevice {
    path: String,
    major: u32,
    minor: u32,
}

fn discover_nvidia_oci_devices(gpu_minor: u32) -> Vec<OciCharDevice> {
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
    devices: Vec<OciCharDevice>,
    _root_guard: RunscRootGuard,
}

struct RvisorContext {
    warden_bin: PathBuf,
    broker_bin: PathBuf,
    driver: String,
    gpu_spec: String,
    platform: String,
    image: Option<(String, PathBuf)>,
    rootfs: Option<PathBuf>,
    uses_assembled_image: bool,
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

    let (image, rootfs, uses_assembled_image) =
        if let (Some(id), Some(blob_dir)) = (&config.image, &config.blob_dir) {
            (Some((id.clone(), blob_dir.clone())), None, false)
        } else if let Some(ref r) = config.rootfs {
            (None, Some(r.clone()), false)
        } else if let Some(res) = assembled {
            let img = res
                .as_ref()
                .map_err(|e| format!("guest image assembly failed: {e}"))?;
            (
                Some((img.image_id.clone(), img.blob_dir.clone())),
                None,
                true,
            )
        } else {
            return Err("no --image/--blob-dir or --rootfs supplied for rvisor-warden".to_owned());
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
        image,
        rootfs,
        uses_assembled_image,
    })
}

fn runsc_supports_driver(runsc_bin: &Path, driver: &str) -> bool {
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
    const REL: &str = "crates/rvisor-warden-gpu/tools/native_gpu_probe/torch_work.py";
    let candidates = [
        PathBuf::from(REL),
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(REL),
    ];
    for cand in candidates {
        if cand.is_file() {
            return fs::canonicalize(&cand).map_err(|e| {
                format!(
                    "failed to canonicalize torch script `{}`: {e}",
                    cand.display()
                )
            });
        }
    }
    Err(format!("torch script not found at {REL}"))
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
    }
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
) -> WorkloadRow {
    let argv = match host_argv_res {
        Ok(a) => a,
        Err(reason) => {
            return WorkloadRow {
                workload,
                native: ColumnStatus::empty(reason.clone()),
                runsc: ColumnStatus::empty(reason.clone()),
                rvisor: ColumnStatus::empty(reason),
            };
        }
    };

    let guest_argv = map_host_argv_to_guest(workload, &argv);
    let (runsc_rootfs, runsc_argv): (&Path, &[String]) = match (assembled, guest_argv.as_deref()) {
        (Some(img), Some(gargv)) => (img.rootfs.as_path(), gargv),
        _ => (Path::new("/"), argv.as_slice()),
    };
    let rvisor_skip_reason: Option<String> = match rvisor_ctx {
        Ok(vctx) if vctx.uses_assembled_image && guest_argv.is_none() => Some(format!(
            "{} requires --image/--blob-dir or --rootfs",
            workload.as_str()
        )),
        _ => None,
    };
    let rvisor_argv: &[String] = match (rvisor_ctx, guest_argv.as_deref()) {
        (Ok(vctx), Some(gargv)) if vctx.uses_assembled_image => gargv,
        _ => argv.as_slice(),
    };

    let mut native_acc = ColumnAccum::default();
    let mut runsc_acc = ColumnAccum::default();
    let mut rvisor_acc = ColumnAccum::default();

    let total_rounds = config.warmup + config.iters;
    for round in 0..total_rounds {
        let measured = round >= config.warmup;

        // 1. Native Linux
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]).env("CUDA_CACHE_DISABLE", "1");
        let res = run_cmd_capture_both(cmd, WORKLOAD_TIMEOUT);
        if measured {
            match res {
                Ok((out, err, dur)) => {
                    let combined = format!("{out}\n{err}");
                    let ioctl = parse_device_ioctl_ms(&combined);
                    let (verdict, iso) = verify_workload_output(workload, &out, None, None, false);
                    native_acc.record(Some(dur.as_secs_f64() * 1000.0), ioctl, verdict, iso);
                }
                Err(e) => native_acc.record(None, None, Err(e), None),
            }
        }

        // 2. runsc --nvproxy
        if let Ok(rctx) = runsc_ctx {
            let res = run_one_runsc(
                rctx,
                runsc_rootfs,
                runsc_argv,
                tmp_dir,
                workload.as_str(),
                round,
            );
            if measured {
                match res {
                    Ok((out, err, dur)) => {
                        let combined = format!("{out}\n{err}");
                        let ioctl = parse_device_ioctl_ms(&combined);
                        let (verdict, iso) =
                            verify_workload_output(workload, &out, None, None, false);
                        runsc_acc.record(Some(dur.as_secs_f64() * 1000.0), ioctl, verdict, iso);
                    }
                    Err(e) => runsc_acc.record(None, None, Err(e), None),
                }
            }
        }

        // 3. rvisor-warden
        if rvisor_skip_reason.is_none()
            && let Ok(vctx) = rvisor_ctx
        {
            let res = run_one_rvisor(vctx, config, rvisor_argv, tmp_dir, workload.as_str(), round);
            if measured {
                let forbidden_host = (config.guest_uuid.is_some()
                    && !gpu0.host_uuid.trim().is_empty())
                .then_some(gpu0.host_uuid.as_str());
                match res {
                    Ok((out, err, dur)) => {
                        let combined = format!("{out}\n{err}");
                        let ioctl = parse_device_ioctl_ms(&combined);
                        let (verdict, iso) = verify_workload_output(
                            workload,
                            &out,
                            config.guest_uuid.as_deref(),
                            forbidden_host,
                            true,
                        );
                        rvisor_acc.record(Some(dur.as_secs_f64() * 1000.0), ioctl, verdict, iso);
                    }
                    Err(e) => {
                        let iso = (matches!(workload, GpuWorkload::NvidiaSmi)
                            && (forbidden_host.is_some() || config.guest_uuid.is_some()))
                        .then_some(false);
                        rvisor_acc.record(None, None, Err(e), iso);
                    }
                }
            }
        }
    }

    WorkloadRow {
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
    }
}

fn run_one_runsc(
    ctx: &RunscContext,
    rootfs: &Path,
    argv: &[String],
    tmp_dir: &Path,
    workload_tag: &str,
    round: usize,
) -> Result<(String, String, Duration), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let bundle = tmp_dir.join(format!("bundle-{workload_tag}-{round}-{seq}"));
    write_gpu_oci_bundle(&bundle, rootfs, argv, &ctx.devices)?;
    let cid = format!("rvisor-gpu-{}-{seq}", std::process::id());
    let mut guard =
        RunscContainerGuard::new(ctx.bin.clone(), ctx.root.clone(), cid.clone(), ctx.use_sudo);

    let run_args = runsc_run_args(
        &ctx.root,
        &ctx.platform,
        ctx.allow_unsupported,
        &bundle,
        &cid,
    );
    let (cmd, outer_timeout) = if ctx.use_sudo
        && let Some(timeout_bin) = find_in_path("timeout")
    {
        let mut wrapped = Vec::with_capacity(run_args.len() + 4);
        wrapped.push("-k".to_owned());
        wrapped.push("5".to_owned());
        wrapped.push(WORKLOAD_TIMEOUT.as_secs().to_string());
        wrapped.push(ctx.bin.display().to_string());
        wrapped.extend(run_args);
        (
            build_privileged_cmd(true, &timeout_bin, &wrapped),
            WORKLOAD_TIMEOUT + Duration::from_secs(10),
        )
    } else {
        (
            build_privileged_cmd(ctx.use_sudo, &ctx.bin, &run_args),
            WORKLOAD_TIMEOUT,
        )
    };

    let res = run_cmd_capture_both(cmd, outer_timeout);
    guard.cleanup();
    res
}

fn write_gpu_oci_bundle(
    bundle: &Path,
    rootfs: &Path,
    argv: &[String],
    devices: &[OciCharDevice],
) -> Result<(), String> {
    let args_json: Vec<String> = argv
        .iter()
        .map(|a| format!("\"{}\"", escape_json(a)))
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
        "{{\"ociVersion\":\"1.0.0\",\"process\":{{\"user\":{{\"uid\":0,\"gid\":0}},\"args\":[{}],\"env\":[\"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\",\"CUDA_CACHE_DISABLE=1\"],\"cwd\":\"/\"}},\"root\":{{\"path\":\"{}\",\"readonly\":true}},\"hostname\":\"gpu-scoreboard\",\"mounts\":[{{\"destination\":\"/proc\",\"type\":\"proc\",\"source\":\"proc\"}},{{\"destination\":\"/dev\",\"type\":\"tmpfs\",\"source\":\"tmpfs\"}},{tmp_mount}{{\"destination\":\"/sys\",\"type\":\"sysfs\",\"source\":\"sysfs\",\"options\":[\"nosuid\",\"noexec\",\"nodev\",\"ro\"]}}],\"linux\":{{\"namespaces\":[{{\"type\":\"pid\"}},{{\"type\":\"ipc\"}},{{\"type\":\"uts\"}},{{\"type\":\"mount\"}}],\"devices\":[{}]}}}}
",
        args_json.join(","),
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
) -> Result<(String, String, Duration), String> {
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
    let broker_child = broker_cmd
        .spawn()
        .map_err(|e| format!("spawn rvisor-warden-gpuio failed: {e}"))?;
    let mut broker_guard = ChildGuard::new(broker_child);

    let deadline = Instant::now() + BROKER_READY_TIMEOUT;
    while !sock.exists() {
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
        std::thread::sleep(Duration::from_millis(5));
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
    if let Some((ref image, ref blob_dir)) = ctx.image {
        warden
            .arg("--image")
            .arg(image)
            .arg("--blob-dir")
            .arg(blob_dir)
            .arg("--")
            .args(argv);
    } else if let Some(ref rootfs) = ctx.rootfs {
        warden
            .arg("--rootfs")
            .arg(rootfs)
            .arg("--run")
            .arg(&argv[0])
            .arg("--")
            .args(&argv[1..]);
    } else {
        broker_guard.kill_and_wait();
        return Err("no --image/--blob-dir or --rootfs configured".to_owned());
    }

    let res = run_cmd_capture_both(warden, WORKLOAD_TIMEOUT);
    broker_guard.kill_and_wait();
    res
}

fn run_cmd_capture_both(
    mut cmd: Command,
    timeout: Duration,
) -> Result<(String, String, Duration), String> {
    use std::io::Read;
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
                if Instant::now() >= deadline {
                    guard.kill_and_wait();
                    return Err(format!("timed out after {timeout:?}"));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => {
                guard.kill_and_wait();
                return Err(format!("try_wait failed: {e}"));
            }
        }
    };
    let elapsed = start.elapsed();
    let stdout = String::from_utf8_lossy(&out_handle.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_handle.join().unwrap_or_default()).into_owned();
    if !status.success() {
        let why = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(format!("exited with {status}: {why}"));
    }
    Ok((stdout, stderr, elapsed))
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
        cfg.image = Some("deadbeef".to_owned());
        assert!(cfg.validate().is_err()); // missing blob_dir
        cfg.blob_dir = Some(PathBuf::from("/blobs"));
        assert!(cfg.validate().is_ok());
        cfg.rootfs = Some(PathBuf::from("/rootfs"));
        assert!(cfg.validate().is_err()); // cannot combine image and rootfs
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
        write_gpu_oci_bundle(&bundle, &rootfs, &argv, &devices).unwrap();
        let raw = fs::read_to_string(bundle.join("config.json")).unwrap();
        let val = JsonParser::new(&raw).parse_root().unwrap();
        let root = val.as_object("oci config").unwrap();
        let root_obj = root.req_value("root").unwrap().as_object("root").unwrap();
        assert_eq!(
            root_obj.req_string("path").unwrap(),
            rootfs.display().to_string()
        );
        assert!(root_obj.req_bool("readonly").unwrap());
        let linux = root.req_value("linux").unwrap().as_object("linux").unwrap();
        let dev_arr = linux.req_array("devices").unwrap();
        assert_eq!(dev_arr.len(), 3);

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
            iters: 3,
            warmup: 1,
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
\t/lib64/ld-linux-x86-64.so.2 (0x00007cf29858b000)
";
        let libs = parse_ldd_output(sample).unwrap();
        assert_eq!(
            libs,
            vec![
                PathBuf::from("/lib/x86_64-linux-gnu/libpthread.so.0"),
                PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"),
                PathBuf::from("/lib64/ld-linux-x86-64.so.2"),
            ]
        );
        assert!(
            parse_ldd_output("\tstatically linked\n")
                .unwrap()
                .is_empty()
        );
        assert!(parse_ldd_output("\tlibmissing.so.1 => not found\n").is_err());
        let lenient = parse_ldd_output_inner(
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

        let gdir = Path::new("/usr/lib/x86_64-linux-gnu");
        assert_eq!(
            guest_lib_dest_path(Path::new("/lib/x86_64-linux-gnu/libc.so.6"), gdir),
            PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6")
        );
        assert_eq!(
            guest_lib_dest_path(Path::new("/lib64/ld-linux-x86-64.so.2"), gdir),
            PathBuf::from("/lib64/ld-linux-x86-64.so.2")
        );
        assert_eq!(
            guest_lib_dest_path(Path::new("/opt/cuda/lib/libcudart.so.13"), gdir),
            PathBuf::from("/usr/lib/x86_64-linux-gnu/libcudart.so.13")
        );
    }

    #[test]
    fn parse_image_id_ldconfig_and_privileged_commands() {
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

        let run_args = runsc_run_args(
            Path::new("/tmp/r"),
            "systrap",
            true,
            Path::new("/tmp/b"),
            "cid-1",
        );
        assert_eq!(
            run_args,
            vec![
                "--root=/tmp/r",
                "--platform=systrap",
                "--network=none",
                "--ignore-cgroups",
                "--nvproxy",
                "--nvproxy-allow-unsupported-driver",
                "run",
                "--bundle",
                "/tmp/b",
                "cid-1",
            ]
        );
        let del_args = runsc_delete_args(Path::new("/tmp/r"), "cid-1");
        assert_eq!(del_args, vec!["--root=/tmp/r", "delete", "-force", "cid-1"]);

        let (exe, args) = privileged_command_args(true, Path::new("/opt/runsc"), &del_args);
        assert_eq!(exe, PathBuf::from("sudo"));
        assert_eq!(
            args,
            vec![
                "-n",
                "/opt/runsc",
                "--root=/tmp/r",
                "delete",
                "-force",
                "cid-1"
            ]
        );
        let (exe, args) = privileged_command_args(false, Path::new("/opt/runsc"), &del_args);
        assert_eq!(exe, PathBuf::from("/opt/runsc"));
        assert_eq!(args, del_args);
    }
}
