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

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobClass, BlobId, BlobStore, ColdBootSpec, IndexKind, LocalDirStore};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, JobId, MIN_SUPPORTED_PROTOCOL_VERSION,
    PROTOCOL_VERSION, PlacementEpoch, SnapshotMode, SnapshotParts as ProtoParts, SpawnMode,
    WardenControlMessage, WardenExec, WardenExecResult, WardenSnapshot, WardenSnapshotCommitted,
    WardenStartColdBoot, WardenStartFromManifest, WardenTerminate,
};
use rvisor_warden_gpu::snapshot::{GPU_SNAPSHOT_MAGIC, GpuSnapshotImage};

use crate::drain::{ChildGuard, escape_json, percentile, write_atomic};
use crate::gpu::{
    AssembledGuestImage, DiscoveredGpu, JsonObj, JsonParser, JsonVal, assemble_ckpt_guest_image,
    build_ckpt_probe, build_ckpt_ptx, discover_host_gpus, json_opt_str, resolve_probe_src_dir,
};
use crate::snapshot::{format_byte_size, parse_byte_size};

/// Default VRAM sizes measured for `live_snapshot_resume` and `uuid_remap_clone`.
pub const DEFAULT_VRAM_SIZES_BYTES: &[u64] =
    &[64 * 1024 * 1024, 256 * 1024 * 1024, 1024 * 1024 * 1024];

/// Default measured iterations per scenario/size.
pub const DEFAULT_RUNS: usize = 3;

/// Default regression threshold (percentage) for `--compare`.
pub const DEFAULT_MAX_REGRESSION_PCT: f64 = 15.0;

/// Minimum NVIDIA driver major version supporting `cuda-checkpoint` (R550+).
const MIN_CHECKPOINT_DRIVER_MAJOR: u32 = 550;

const BROKER_READY_TIMEOUT: Duration = Duration::from_secs(10);
const SCENARIO_TIMEOUT: Duration = Duration::from_secs(180);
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

impl HostGpuProbe {
    /// Return a pair of identical GPUs (`same model name`, distinct UUIDs) if available.
    pub fn identical_gpu_pair(&self, override_uuids: &[String]) -> Option<(String, String)> {
        if override_uuids.len() >= 2 && override_uuids[0] != override_uuids[1] {
            return Some((override_uuids[0].clone(), override_uuids[1].clone()));
        }
        for i in 0..self.gpus.len() {
            for j in (i + 1)..self.gpus.len() {
                if self.gpus[i].name == self.gpus[j].name && self.gpus[i].uuid != self.gpus[j].uuid
                {
                    return Some((self.gpus[i].uuid.clone(), self.gpus[j].uuid.clone()));
                }
            }
        }
        None
    }

    /// Return the primary GPU UUID (or first explicit override UUID).
    pub fn primary_gpu_uuid(&self, override_uuids: &[String]) -> Option<String> {
        if let Some(first) = override_uuids.first() {
            return Some(first.clone());
        }
        self.gpus.first().map(|g| g.uuid.clone())
    }

    /// Look up a probed GPU by UUID.
    pub fn find_gpu_by_uuid(&self, uuid: &str) -> Option<&ProbedNvidiaGpu> {
        self.gpus.iter().find(|g| g.uuid == uuid)
    }

    /// Every requested UUID has to be one of the host's cards, when the host has any.
    pub fn check_requested(&self, uuids: &[String]) -> Result<(), String> {
        if self.gpus.is_empty() {
            return Ok(());
        }
        match uuids.iter().find(|u| self.find_gpu_by_uuid(u).is_none()) {
            None => Ok(()),
            Some(uuid) => {
                let found: Vec<&str> = self.gpus.iter().map(|g| g.uuid.as_str()).collect();
                Err(format!(
                    "requested GPU UUID `{uuid}` not found among host GPUs (found: {})",
                    found.join(", ")
                ))
            }
        }
    }

    /// Return the primary probed GPU (matching the first override UUID if provided).
    pub fn primary_gpu(&self, override_uuids: &[String]) -> Option<&ProbedNvidiaGpu> {
        if let Some(first) = override_uuids.first() {
            return self.find_gpu_by_uuid(first);
        }
        self.gpus.first()
    }

    /// Return a pair of probed GPUs for cross-GPU UUID-remap clone.
    pub fn identical_gpu_pair_probed(
        &self,
        override_uuids: &[String],
    ) -> Option<(&ProbedNvidiaGpu, &ProbedNvidiaGpu)> {
        let (src_uuid, dst_uuid) = self.identical_gpu_pair(override_uuids)?;
        let src = self.find_gpu_by_uuid(&src_uuid)?;
        let dst = self.find_gpu_by_uuid(&dst_uuid)?;
        Some((src, dst))
    }

    /// True if driver is R550+ and either `libcuda.so.1` or `cuda-checkpoint` is present.
    pub fn supports_cuda_checkpoint(&self) -> bool {
        self.driver_major
            .is_some_and(|m| m >= MIN_CHECKPOINT_DRIVER_MAJOR)
            && (self.libcuda_present || self.cuda_checkpoint_bin.is_some())
    }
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

impl GpuSnapshotReport {
    /// Check all Step 13 invariants across every measured (available) scenario.
    ///
    /// Any scenario with a runtime `error` ALWAYS fails invariants, even if
    /// `--allow-unavailable` is set.
    pub fn validate_invariants(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        for row in &self.live_snapshot_resume {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                errors.push(format!("live_snapshot_resume ({sz}): runtime error: {err}"));
                continue;
            }
            if row.unavailable_reason.is_some() {
                continue;
            }
            if row.snapshot_pause_ms.is_none() {
                errors.push(format!(
                    "live_snapshot_resume ({sz}): missing snapshot_pause_ms samples"
                ));
            }
            if !row.source_kept_running {
                errors.push(format!(
                    "live_snapshot_resume ({sz}): source_kept_running must be true"
                ));
            }
            if row.checkpoint_count == 0 {
                errors.push(format!(
                    "live_snapshot_resume ({sz}): checkpoint_count must be >= 1"
                ));
            }
        }

        for row in &self.stop_and_restore {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                errors.push(format!("stop_and_restore ({sz}): runtime error: {err}"));
                continue;
            }
            if row.unavailable_reason.is_some() {
                continue;
            }
            if row.stop_snapshot_ms.is_none() {
                errors.push(format!(
                    "stop_and_restore ({sz}): missing stop_snapshot_ms samples"
                ));
            }
            if row.restore_ms.is_none() {
                errors.push(format!(
                    "stop_and_restore ({sz}): missing restore_ms samples"
                ));
            }
            if row.helper_resume_ms.is_none() {
                errors.push(format!(
                    "stop_and_restore ({sz}): missing helper_resume_ms samples"
                ));
            }
            if let (Some(restore), Some(helper)) = (&row.restore_ms, &row.helper_resume_ms)
                && helper.p50 > restore.p50
            {
                errors.push(format!(
                    "stop_and_restore ({sz}): helper_resume_ms p50 ({:.3}) exceeds restore_ms p50 ({:.3})",
                    helper.p50, restore.p50
                ));
            }
            if !row.verified_mismatches_zero {
                errors.push(format!(
                    "stop_and_restore ({sz}): verified_mismatches_zero must be true"
                ));
            }
            if !row.ptx_kernel_verified {
                errors.push(format!(
                    "stop_and_restore ({sz}): ptx_kernel_verified must be true"
                ));
            }
        }

        for row in &self.uuid_remap_clone {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                errors.push(format!("uuid_remap_clone ({sz}): runtime error: {err}"));
                continue;
            }
            if row.unavailable_reason.is_some() {
                continue;
            }
            if row.clone_start_and_serve_ms.is_none() {
                errors.push(format!(
                    "uuid_remap_clone ({sz}): missing clone_start_and_serve_ms samples"
                ));
            }
            if !row.uuid_remapped {
                errors.push(format!(
                    "uuid_remap_clone ({sz}): uuid_remapped must be true"
                ));
            }
            match (&row.source_gpu_uuid, &row.target_gpu_uuid) {
                (Some(src), Some(dst)) if !src.is_empty() && !dst.is_empty() && src != dst => {}
                _ => {
                    errors.push(format!(
                        "uuid_remap_clone ({sz}): source_gpu_uuid and target_gpu_uuid must be distinct non-empty UUIDs"
                    ));
                }
            }
        }

        if let Some(ref err) = self.uvm_pre_lock_refusal.error {
            errors.push(format!("uvm_pre_lock_refusal: runtime error: {err}"));
        } else if self.uvm_pre_lock_refusal.unavailable_reason.is_none() {
            if !self.uvm_pre_lock_refusal.refused {
                errors.push("uvm_pre_lock_refusal: refused must be true".to_owned());
            }
            if !self.uvm_pre_lock_refusal.sandbox_unaffected {
                errors.push("uvm_pre_lock_refusal: sandbox_unaffected must be true".to_owned());
            }
            if self.uvm_pre_lock_refusal.refusal_reason.trim().is_empty() {
                errors.push("uvm_pre_lock_refusal: refusal_reason must be non-empty".to_owned());
            }
        }

        if let Some(ref err) = self.zero_checkpoint_handover.error {
            errors.push(format!("zero_checkpoint_handover: runtime error: {err}"));
        } else if self.zero_checkpoint_handover.unavailable_reason.is_none() {
            if self.zero_checkpoint_handover.handover_pause_ms.is_none() {
                errors
                    .push("zero_checkpoint_handover: missing handover_pause_ms samples".to_owned());
            }
            if self.zero_checkpoint_handover.checkpoint_count != 0 {
                errors.push(format!(
                    "zero_checkpoint_handover: checkpoint_count must be 0 (got {})",
                    self.zero_checkpoint_handover.checkpoint_count
                ));
            }
            if self.zero_checkpoint_handover.broker_epoch_after
                <= self.zero_checkpoint_handover.broker_epoch_before
            {
                errors.push(format!(
                    "zero_checkpoint_handover: broker_epoch_after ({}) must be > broker_epoch_before ({})",
                    self.zero_checkpoint_handover.broker_epoch_after,
                    self.zero_checkpoint_handover.broker_epoch_before
                ));
            }
            if !self.zero_checkpoint_handover.uvm_active {
                errors.push("zero_checkpoint_handover: uvm_active must be true".to_owned());
            }
            if !self.zero_checkpoint_handover.guest_kept_running {
                errors.push("zero_checkpoint_handover: guest_kept_running must be true".to_owned());
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// True if any scenario row or single-run scenario encountered a runtime error.
    pub fn has_errors(&self) -> bool {
        self.live_snapshot_resume.iter().any(|r| r.error.is_some())
            || self.stop_and_restore.iter().any(|r| r.error.is_some())
            || self.uuid_remap_clone.iter().any(|r| r.error.is_some())
            || self.uvm_pre_lock_refusal.error.is_some()
            || self.zero_checkpoint_handover.error.is_some()
    }

    /// True if any scenario row or single-run scenario was unavailable on this host.
    pub fn has_unavailable(&self) -> bool {
        self.live_snapshot_resume
            .iter()
            .any(|r| r.unavailable_reason.is_some())
            || self
                .stop_and_restore
                .iter()
                .any(|r| r.unavailable_reason.is_some())
            || self
                .uuid_remap_clone
                .iter()
                .any(|r| r.unavailable_reason.is_some())
            || self.uvm_pre_lock_refusal.unavailable_reason.is_some()
            || self.zero_checkpoint_handover.unavailable_reason.is_some()
    }

    /// Render a GitHub-style Markdown scoreboard table covering all 4 Step 13 scenarios.
    pub fn render_table(&self) -> String {
        let driver = self.driver_version.as_deref().unwrap_or("none");
        let mut out = String::new();
        out.push_str(
            "=== rvisor Step 13 GPU snapshot, UUID-remap clone, UVM refusal & handover scoreboard ===\n",
        );
        out.push_str(&format!(
            "mode: {} | host: {}/{} (kernel {}) | nvidia driver: {} | gpus: {} | runs: {}\n\n",
            self.mode, self.host_os, self.host_arch, self.kernel, driver, self.gpu_count, self.runs
        ));

        out.push_str("## 1. Live Snapshot & Resume (`live_snapshot_resume`)\n\n");
        out.push_str("`PASS`: the source kept running and the manifest carries a GPU image for the UUID this run's guest sees. A live snapshot is not restored here; only stop snapshots are.\n\n");
        out.push_str("| VRAM in use | snapshot_pause_ms (p50 / p95 / max) | source_kept_running | checkpoint_count | Status |\n");
        out.push_str("|---|---|---|---|---|\n");
        for row in &self.live_snapshot_resume {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                let lat = format_percentile_cell(row.snapshot_pause_ms.as_ref());
                out.push_str(&format!(
                    "| {sz} | {lat} | {} | {} | ERROR: {err} |\n",
                    row.source_kept_running, row.checkpoint_count
                ));
            } else if let Some(ref reason) = row.unavailable_reason {
                out.push_str(&format!(
                    "| {sz} | N/A | N/A | N/A | N/A (unavailable): {reason} |\n"
                ));
            } else {
                let lat = format_percentile_cell(row.snapshot_pause_ms.as_ref());
                let status = if row.source_kept_running && row.checkpoint_count >= 1 {
                    "PASS"
                } else {
                    "FAIL"
                };
                out.push_str(&format!(
                    "| {sz} | {lat} | {} | {} | {status} |\n",
                    row.source_kept_running, row.checkpoint_count
                ));
            }
        }

        out.push_str("\n## 1b. Stop Snapshot & Restore on Same Card (`stop_and_restore`)\n\n");
        out.push_str("| VRAM in use | stop_snapshot_ms (p50 / p95 / max) | restore_ms (p50 / p95 / max) | helper_resume_ms (p50 / p95 / max) | verified_mismatches_zero | ptx_kernel_verified | Status |\n");
        out.push_str("|---|---|---|---|---|---|---|\n");
        for row in &self.stop_and_restore {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                let stop_lat = format_percentile_cell(row.stop_snapshot_ms.as_ref());
                let res_lat = format_percentile_cell(row.restore_ms.as_ref());
                let helper_lat = format_percentile_cell(row.helper_resume_ms.as_ref());
                out.push_str(&format!(
                    "| {sz} | {stop_lat} | {res_lat} | {helper_lat} | {} | {} | ERROR: {err} |\n",
                    row.verified_mismatches_zero, row.ptx_kernel_verified
                ));
            } else if let Some(ref reason) = row.unavailable_reason {
                out.push_str(&format!(
                    "| {sz} | N/A | N/A | N/A | N/A | N/A | N/A (unavailable): {reason} |\n"
                ));
            } else {
                let stop_lat = format_percentile_cell(row.stop_snapshot_ms.as_ref());
                let res_lat = format_percentile_cell(row.restore_ms.as_ref());
                let helper_lat = format_percentile_cell(row.helper_resume_ms.as_ref());
                let helper_within_restore = match (&row.restore_ms, &row.helper_resume_ms) {
                    (Some(restore), Some(helper)) => helper.p50 <= restore.p50,
                    _ => false,
                };
                let status = if row.stop_snapshot_ms.is_some()
                    && helper_within_restore
                    && row.verified_mismatches_zero
                    && row.ptx_kernel_verified
                {
                    "PASS"
                } else {
                    "FAIL"
                };
                out.push_str(&format!(
                    "| {sz} | {stop_lat} | {res_lat} | {helper_lat} | {} | {} | {status} |\n",
                    row.verified_mismatches_zero, row.ptx_kernel_verified
                ));
            }
        }

        out.push_str("\n## 2. UUID-Remap Clone (`uuid_remap_clone`)\n\n");
        out.push_str("| VRAM in use | clone_start_and_serve_ms (p50 / p95 / max) | Source -> Target UUID | uuid_remapped | Status |\n");
        out.push_str("|---|---|---|---|---|\n");
        for row in &self.uuid_remap_clone {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                let lat = format_percentile_cell(row.clone_start_and_serve_ms.as_ref());
                let pair = format!(
                    "{} -> {}",
                    row.source_gpu_uuid.as_deref().unwrap_or("none"),
                    row.target_gpu_uuid.as_deref().unwrap_or("none")
                );
                out.push_str(&format!(
                    "| {sz} | {lat} | {pair} | {} | ERROR: {err} |\n",
                    row.uuid_remapped
                ));
            } else if let Some(ref reason) = row.unavailable_reason {
                out.push_str(&format!(
                    "| {sz} | N/A | N/A | N/A | N/A (unavailable): {reason} |\n"
                ));
            } else {
                let lat = format_percentile_cell(row.clone_start_and_serve_ms.as_ref());
                let pair = format!(
                    "{} -> {}",
                    row.source_gpu_uuid.as_deref().unwrap_or("none"),
                    row.target_gpu_uuid.as_deref().unwrap_or("none")
                );
                let status = if row.uuid_remapped { "PASS" } else { "FAIL" };
                out.push_str(&format!(
                    "| {sz} | {lat} | {pair} | {} | {status} |\n",
                    row.uuid_remapped
                ));
            }
        }

        out.push_str("\n## 3. UVM Pre-Lock Refusal (`uvm_pre_lock_refusal`)\n\n");
        out.push_str(
            "| refused | refusal_latency_ms | sandbox_unaffected | refusal_reason | Status |\n",
        );
        out.push_str("|---|---|---|---|---|\n");
        let uvm = &self.uvm_pre_lock_refusal;
        if let Some(ref err) = uvm.error {
            let lat = uvm
                .refusal_latency_ms
                .map(|v| format!("{v:.3} ms"))
                .unwrap_or_else(|| "N/A".to_owned());
            out.push_str(&format!(
                "| {} | {lat} | {} | {} | ERROR: {err} |\n",
                uvm.refused, uvm.sandbox_unaffected, uvm.refusal_reason
            ));
        } else if let Some(ref reason) = uvm.unavailable_reason {
            out.push_str(&format!(
                "| N/A | N/A | N/A | N/A | N/A (unavailable): {reason} |\n"
            ));
        } else {
            let lat = uvm
                .refusal_latency_ms
                .map(|v| format!("{v:.3} ms"))
                .unwrap_or_else(|| "N/A".to_owned());
            let status = if uvm.refused && uvm.sandbox_unaffected {
                "PASS"
            } else {
                "FAIL"
            };
            out.push_str(&format!(
                "| {} | {lat} | {} | {} | {status} |\n",
                uvm.refused, uvm.sandbox_unaffected, uvm.refusal_reason
            ));
        }

        out.push_str("\n## 4. Zero-Checkpoint Warden Handover (`zero_checkpoint_handover`)\n\n");
        out.push_str("| handover_pause_ms (p50 / p95 / max) | checkpoint_count | broker_epoch (before -> after) | uvm_active | guest_kept_running | Status |\n");
        out.push_str("|---|---|---|---|---|---|\n");
        let ho = &self.zero_checkpoint_handover;
        if let Some(ref err) = ho.error {
            let lat = format_percentile_cell(ho.handover_pause_ms.as_ref());
            out.push_str(&format!(
                "| {lat} | {} | {} -> {} | {} | {} | ERROR: {err} |\n",
                ho.checkpoint_count,
                ho.broker_epoch_before,
                ho.broker_epoch_after,
                ho.uvm_active,
                ho.guest_kept_running
            ));
        } else if let Some(ref reason) = ho.unavailable_reason {
            out.push_str(&format!(
                "| N/A | N/A | N/A | N/A | N/A | N/A (unavailable): {reason} |\n"
            ));
        } else {
            let lat = format_percentile_cell(ho.handover_pause_ms.as_ref());
            let status = if ho.checkpoint_count == 0
                && ho.broker_epoch_after > ho.broker_epoch_before
                && ho.uvm_active
                && ho.guest_kept_running
            {
                "PASS"
            } else {
                "FAIL"
            };
            out.push_str(&format!(
                "| {lat} | {} | {} -> {} | {} | {} | {status} |\n",
                ho.checkpoint_count,
                ho.broker_epoch_before,
                ho.broker_epoch_after,
                ho.uvm_active,
                ho.guest_kept_running
            ));
        }

        if !self.missing_prerequisites.is_empty() {
            out.push_str("\nMissing host prerequisites:\n");
            for item in &self.missing_prerequisites {
                out.push_str(&format!("  - {item}\n"));
            }
        }
        out.push_str(&format!(
            "\ninvariants_passed: {}\n",
            self.invariants_passed
        ));
        out
    }

    /// Alias for [`Self::render_table`].
    pub fn format_table(&self) -> String {
        self.render_table()
    }

    /// Serialize report to compact JSON without external dependencies.
    pub fn to_json(&self) -> String {
        let live_rows: Vec<String> = self
            .live_snapshot_resume
            .iter()
            .map(|r| {
                format!(
                    "{{\"vram_bytes\":{},\"snapshot_pause_ms\":{},\"source_kept_running\":{},\"checkpoint_count\":{},\"unavailable_reason\":{},\"error\":{}}}",
                    r.vram_bytes,
                    opt_percentile_to_json(r.snapshot_pause_ms.as_ref()),
                    r.source_kept_running,
                    r.checkpoint_count,
                    json_opt_str(r.unavailable_reason.as_deref()),
                    json_opt_str(r.error.as_deref()),
                )
            })
            .collect();

        let stop_rows: Vec<String> = self
            .stop_and_restore
            .iter()
            .map(|r| {
                format!(
                    "{{\"vram_bytes\":{},\"stop_snapshot_ms\":{},\"restore_ms\":{},\"helper_resume_ms\":{},\"verified_mismatches_zero\":{},\"ptx_kernel_verified\":{},\"unavailable_reason\":{},\"error\":{}}}",
                    r.vram_bytes,
                    opt_percentile_to_json(r.stop_snapshot_ms.as_ref()),
                    opt_percentile_to_json(r.restore_ms.as_ref()),
                    opt_percentile_to_json(r.helper_resume_ms.as_ref()),
                    r.verified_mismatches_zero,
                    r.ptx_kernel_verified,
                    json_opt_str(r.unavailable_reason.as_deref()),
                    json_opt_str(r.error.as_deref()),
                )
            })
            .collect();

        let clone_rows: Vec<String> = self
            .uuid_remap_clone
            .iter()
            .map(|r| {
                format!(
                    "{{\"vram_bytes\":{},\"clone_start_and_serve_ms\":{},\"source_gpu_uuid\":{},\"target_gpu_uuid\":{},\"uuid_remapped\":{},\"unavailable_reason\":{},\"error\":{}}}",
                    r.vram_bytes,
                    opt_percentile_to_json(r.clone_start_and_serve_ms.as_ref()),
                    json_opt_str(r.source_gpu_uuid.as_deref()),
                    json_opt_str(r.target_gpu_uuid.as_deref()),
                    r.uuid_remapped,
                    json_opt_str(r.unavailable_reason.as_deref()),
                    json_opt_str(r.error.as_deref()),
                )
            })
            .collect();

        let uvm = &self.uvm_pre_lock_refusal;
        let uvm_lat = uvm
            .refusal_latency_ms
            .map(|v| format!("{v:.3}"))
            .unwrap_or_else(|| "null".to_owned());
        let uvm_json = format!(
            "{{\"refused\":{},\"refusal_latency_ms\":{uvm_lat},\"sandbox_unaffected\":{},\"refusal_reason\":\"{}\",\"unavailable_reason\":{},\"error\":{}}}",
            uvm.refused,
            uvm.sandbox_unaffected,
            escape_json(&uvm.refusal_reason),
            json_opt_str(uvm.unavailable_reason.as_deref()),
            json_opt_str(uvm.error.as_deref()),
        );

        let ho = &self.zero_checkpoint_handover;
        let ho_json = format!(
            "{{\"handover_pause_ms\":{},\"checkpoint_count\":{},\"broker_epoch_before\":{},\"broker_epoch_after\":{},\"uvm_active\":{},\"guest_kept_running\":{},\"unavailable_reason\":{},\"error\":{}}}",
            opt_percentile_to_json(ho.handover_pause_ms.as_ref()),
            ho.checkpoint_count,
            ho.broker_epoch_before,
            ho.broker_epoch_after,
            ho.uvm_active,
            ho.guest_kept_running,
            json_opt_str(ho.unavailable_reason.as_deref()),
            json_opt_str(ho.error.as_deref()),
        );

        let missing_json: Vec<String> = self
            .missing_prerequisites
            .iter()
            .map(|s| format!("\"{}\"", escape_json(s)))
            .collect();

        format!(
            "{{\"scoreboard\":\"gpu-snapshot\",\"mode\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"kernel\":\"{}\",\"driver_version\":{},\"gpu_count\":{},\"runs\":{},\"invariants_passed\":{},\"missing_prerequisites\":[{}],\"live_snapshot_resume\":[{}],\"stop_and_restore\":[{}],\"uuid_remap_clone\":[{}],\"uvm_pre_lock_refusal\":{uvm_json},\"zero_checkpoint_handover\":{ho_json}}}",
            escape_json(&self.mode),
            escape_json(&self.host_os),
            escape_json(&self.host_arch),
            escape_json(&self.kernel),
            json_opt_str(self.driver_version.as_deref()),
            self.gpu_count,
            self.runs,
            self.invariants_passed,
            missing_json.join(","),
            live_rows.join(","),
            stop_rows.join(","),
            clone_rows.join(","),
        )
    }

    /// Alias for [`Self::to_json`].
    pub fn format_json(&self) -> String {
        self.to_json()
    }

    /// Parse a report from JSON produced by [`Self::to_json`].
    pub fn from_json(s: &str) -> Result<Self, String> {
        let root = JsonParser::new(s).parse_root()?;
        let obj = root.as_object("gpu-snapshot report")?;
        reject_unknown_fields(
            obj,
            "gpu-snapshot report",
            &[
                "scoreboard",
                "mode",
                "host_os",
                "host_arch",
                "kernel",
                "driver_version",
                "gpu_count",
                "runs",
                "invariants_passed",
                "missing_prerequisites",
                "live_snapshot_resume",
                "stop_and_restore",
                "uuid_remap_clone",
                "uvm_pre_lock_refusal",
                "zero_checkpoint_handover",
            ],
        )?;

        let mode = obj.req_string("mode")?;
        let host_os = obj.req_string("host_os")?;
        let host_arch = obj.req_string("host_arch")?;
        let kernel = obj.req_string("kernel")?;
        let driver_version = obj.opt_string("driver_version")?;
        let gpu_count = obj.req_usize("gpu_count")?;
        let runs = obj.req_usize("runs")?;
        let invariants_passed = obj.req_bool("invariants_passed")?;

        let mut missing_prerequisites = Vec::new();
        for item in obj.req_array("missing_prerequisites")? {
            match item {
                JsonVal::Str(s) => missing_prerequisites.push(s.clone()),
                _ => return Err("expected string in `missing_prerequisites`".to_owned()),
            }
        }

        let mut live_snapshot_resume = Vec::new();
        for item in obj.req_array("live_snapshot_resume")? {
            let row = item.as_object("live_snapshot_resume row")?;
            reject_unknown_fields(
                row,
                "live_snapshot_resume row",
                &[
                    "vram_bytes",
                    "snapshot_pause_ms",
                    "source_kept_running",
                    "checkpoint_count",
                    "unavailable_reason",
                    "error",
                ],
            )?;
            live_snapshot_resume.push(LiveSnapshotResumeRow {
                vram_bytes: row.req_u64("vram_bytes")?,
                snapshot_pause_ms: opt_percentile_from_json(row.req_value("snapshot_pause_ms")?)?,
                source_kept_running: row.req_bool("source_kept_running")?,
                checkpoint_count: row.req_u64("checkpoint_count")?,
                unavailable_reason: row.opt_string("unavailable_reason")?,
                error: row.opt_string("error")?,
            });
        }

        let mut stop_and_restore = Vec::new();
        for item in obj.req_array("stop_and_restore")? {
            let row = item.as_object("stop_and_restore row")?;
            reject_unknown_fields(
                row,
                "stop_and_restore row",
                &[
                    "vram_bytes",
                    "stop_snapshot_ms",
                    "restore_ms",
                    "helper_resume_ms",
                    "verified_mismatches_zero",
                    "ptx_kernel_verified",
                    "unavailable_reason",
                    "error",
                ],
            )?;
            stop_and_restore.push(StopRestoreRow {
                vram_bytes: row.req_u64("vram_bytes")?,
                stop_snapshot_ms: opt_percentile_from_json(row.req_value("stop_snapshot_ms")?)?,
                restore_ms: opt_percentile_from_json(row.req_value("restore_ms")?)?,
                helper_resume_ms: opt_percentile_from_json(row.req_value("helper_resume_ms")?)?,
                verified_mismatches_zero: row.req_bool("verified_mismatches_zero")?,
                ptx_kernel_verified: row.req_bool("ptx_kernel_verified")?,
                unavailable_reason: row.opt_string("unavailable_reason")?,
                error: row.opt_string("error")?,
            });
        }

        let mut uuid_remap_clone = Vec::new();
        for item in obj.req_array("uuid_remap_clone")? {
            let row = item.as_object("uuid_remap_clone row")?;
            reject_unknown_fields(
                row,
                "uuid_remap_clone row",
                &[
                    "vram_bytes",
                    "clone_start_and_serve_ms",
                    "source_gpu_uuid",
                    "target_gpu_uuid",
                    "uuid_remapped",
                    "unavailable_reason",
                    "error",
                ],
            )?;
            uuid_remap_clone.push(UuidRemapCloneRow {
                vram_bytes: row.req_u64("vram_bytes")?,
                clone_start_and_serve_ms: opt_percentile_from_json(
                    row.req_value("clone_start_and_serve_ms")?,
                )?,
                source_gpu_uuid: row.opt_string("source_gpu_uuid")?,
                target_gpu_uuid: row.opt_string("target_gpu_uuid")?,
                uuid_remapped: row.req_bool("uuid_remapped")?,
                unavailable_reason: row.opt_string("unavailable_reason")?,
                error: row.opt_string("error")?,
            });
        }

        let uvm_obj = obj
            .req_value("uvm_pre_lock_refusal")?
            .as_object("uvm_pre_lock_refusal")?;
        reject_unknown_fields(
            uvm_obj,
            "uvm_pre_lock_refusal",
            &[
                "refused",
                "refusal_latency_ms",
                "sandbox_unaffected",
                "refusal_reason",
                "unavailable_reason",
                "error",
            ],
        )?;
        let uvm_pre_lock_refusal = UvmPreLockRefusalResult {
            refused: uvm_obj.req_bool("refused")?,
            refusal_latency_ms: uvm_obj.opt_f64("refusal_latency_ms")?,
            sandbox_unaffected: uvm_obj.req_bool("sandbox_unaffected")?,
            refusal_reason: uvm_obj.req_string("refusal_reason")?,
            unavailable_reason: uvm_obj.opt_string("unavailable_reason")?,
            error: uvm_obj.opt_string("error")?,
        };

        let ho_obj = obj
            .req_value("zero_checkpoint_handover")?
            .as_object("zero_checkpoint_handover")?;
        reject_unknown_fields(
            ho_obj,
            "zero_checkpoint_handover",
            &[
                "handover_pause_ms",
                "checkpoint_count",
                "broker_epoch_before",
                "broker_epoch_after",
                "uvm_active",
                "guest_kept_running",
                "unavailable_reason",
                "error",
            ],
        )?;
        let zero_checkpoint_handover = ZeroCheckpointHandoverResult {
            handover_pause_ms: opt_percentile_from_json(ho_obj.req_value("handover_pause_ms")?)?,
            checkpoint_count: ho_obj.req_u64("checkpoint_count")?,
            broker_epoch_before: ho_obj.req_u64("broker_epoch_before")?,
            broker_epoch_after: ho_obj.req_u64("broker_epoch_after")?,
            uvm_active: ho_obj.req_bool("uvm_active")?,
            guest_kept_running: ho_obj.req_bool("guest_kept_running")?,
            unavailable_reason: ho_obj.opt_string("unavailable_reason")?,
            error: ho_obj.opt_string("error")?,
        };

        Ok(Self {
            mode,
            host_os,
            host_arch,
            kernel,
            driver_version,
            gpu_count,
            runs,
            live_snapshot_resume,
            stop_and_restore,
            uuid_remap_clone,
            uvm_pre_lock_refusal,
            zero_checkpoint_handover,
            missing_prerequisites,
            invariants_passed,
        })
    }

    /// Atomically save this report as JSON to `path`.
    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.to_json() + "\n"))
    }
}

/// Result of comparing a [`GpuSnapshotReport`] against a saved baseline.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuSnapshotComparison {
    pub compared_metrics: usize,
    pub regressions: Vec<String>,
    pub summary: String,
}

impl GpuSnapshotComparison {
    pub fn passed(&self) -> bool {
        self.regressions.is_empty()
    }
}

/// Compare `current` against `baseline`, flagging any p50 pause/clone-start regression
/// exceeding `max_regression_pct`, non-finite measurements, or regressions from a 0 ms baseline.
pub fn compare_gpu_snapshot_reports(
    current: &GpuSnapshotReport,
    baseline: &GpuSnapshotReport,
    max_regression_pct: f64,
) -> GpuSnapshotComparison {
    let mut out = format!(
        "--- GPU Snapshot Comparison vs Baseline (max_regression_pct={max_regression_pct:.1}%) ---\n"
    );
    let mut compared_metrics = 0usize;
    let mut regressions = Vec::new();

    if !max_regression_pct.is_finite() || max_regression_pct < 0.0 {
        let msg = format!(
            "invalid max_regression_pct ({max_regression_pct}): must be a finite number >= 0"
        );
        out.push_str(&format!("  [REGRESSION] {msg}\n"));
        regressions.push(msg);
        return GpuSnapshotComparison {
            compared_metrics,
            regressions,
            summary: out,
        };
    }

    let baseline_has_rows = !baseline.live_snapshot_resume.is_empty()
        || !baseline.stop_and_restore.is_empty()
        || !baseline.uuid_remap_clone.is_empty()
        || baseline
            .zero_checkpoint_handover
            .handover_pause_ms
            .is_some();

    let mut check_opt_metric = |label: &str,
                                cur: Option<&PercentileSummary>,
                                row_present: bool,
                                base: &PercentileSummary| {
        let Some(cur_lat) = cur else {
            let reason = if row_present {
                "not measured (N/A) in current report"
            } else {
                "missing in current report"
            };
            out.push_str(&format!(
                "  {label:<38} : N/A vs {:.3} ms ({reason}) [REGRESSION]\n",
                base.p50
            ));
            regressions.push(format!("{label}: {reason} (baseline {:.3} ms)", base.p50));
            return;
        };
        let cur_ms = cur_lat.p50;
        let base_ms = base.p50;
        compared_metrics += 1;
        if !cur_ms.is_finite() || !base_ms.is_finite() {
            out.push_str(&format!(
                "  {label:<38} : {cur_ms} vs {base_ms} ms (non-finite) [REGRESSION]\n"
            ));
            regressions.push(format!(
                "{label}: non-finite latency measurement (current={cur_ms}, baseline={base_ms})"
            ));
            return;
        }
        if cur_ms < 0.0 || base_ms < 0.0 {
            out.push_str(&format!(
                "  {label:<38} : {cur_ms:.3} vs {base_ms:.3} ms (negative) [REGRESSION]\n"
            ));
            regressions.push(format!(
                "{label}: negative latency measurement (current={cur_ms:.3} ms, baseline={base_ms:.3} ms)"
            ));
            return;
        }
        let delta = cur_ms - base_ms;
        if base_ms == 0.0 {
            if cur_ms > 0.0 {
                out.push_str(&format!(
                    "  {label:<38} : {cur_ms:.3} vs {base_ms:.3} ms ({delta:+.3} ms / +inf%) [REGRESSION]\n"
                ));
                regressions.push(format!(
                    "{label}: {cur_ms:.3} ms vs baseline 0.000 ms (+inf% > +{max_regression_pct:.1}%)"
                ));
            } else {
                out.push_str(&format!(
                    "  {label:<38} : {cur_ms:.3} vs {base_ms:.3} ms (+0.000 ms / +0.0%)\n"
                ));
            }
            return;
        }
        let pct = (delta / base_ms) * 100.0;
        let regressed = !pct.is_finite() || pct > max_regression_pct;
        let tag = if regressed { " [REGRESSION]" } else { "" };
        out.push_str(&format!(
            "  {label:<38} : {cur_ms:.3} vs {base_ms:.3} ms ({delta:+.3} ms / {pct:+.1}%){tag}\n"
        ));
        if regressed {
            regressions.push(format!(
                "{label}: {cur_ms:.3} ms vs baseline {base_ms:.3} ms ({pct:+.1}% > +{max_regression_pct:.1}%)"
            ));
        }
    };

    for base_row in &baseline.live_snapshot_resume {
        let Some(base_lat) = &base_row.snapshot_pause_ms else {
            continue;
        };
        let label = format!(
            "live_snapshot_resume[{}].p50",
            format_byte_size(base_row.vram_bytes)
        );
        let cur_row = current
            .live_snapshot_resume
            .iter()
            .find(|c| c.vram_bytes == base_row.vram_bytes);
        check_opt_metric(
            &label,
            cur_row.and_then(|c| c.snapshot_pause_ms.as_ref()),
            cur_row.is_some(),
            base_lat,
        );
    }

    for base_row in &baseline.stop_and_restore {
        let sz = format_byte_size(base_row.vram_bytes);
        let cur_row = current
            .stop_and_restore
            .iter()
            .find(|c| c.vram_bytes == base_row.vram_bytes);
        if let Some(base_lat) = &base_row.stop_snapshot_ms {
            check_opt_metric(
                &format!("stop_and_restore[{sz}].stop.p50"),
                cur_row.and_then(|c| c.stop_snapshot_ms.as_ref()),
                cur_row.is_some(),
                base_lat,
            );
        }
        if let Some(base_lat) = &base_row.restore_ms {
            check_opt_metric(
                &format!("stop_and_restore[{sz}].restore.p50"),
                cur_row.and_then(|c| c.restore_ms.as_ref()),
                cur_row.is_some(),
                base_lat,
            );
        }
        if let Some(base_lat) = &base_row.helper_resume_ms {
            check_opt_metric(
                &format!("stop_and_restore[{sz}].helper_resume.p50"),
                cur_row.and_then(|c| c.helper_resume_ms.as_ref()),
                cur_row.is_some(),
                base_lat,
            );
        }
    }

    for base_row in &baseline.uuid_remap_clone {
        let Some(base_lat) = &base_row.clone_start_and_serve_ms else {
            continue;
        };
        let label = format!(
            "uuid_remap_clone[{}].p50",
            format_byte_size(base_row.vram_bytes)
        );
        let cur_row = current
            .uuid_remap_clone
            .iter()
            .find(|c| c.vram_bytes == base_row.vram_bytes);
        check_opt_metric(
            &label,
            cur_row.and_then(|c| c.clone_start_and_serve_ms.as_ref()),
            cur_row.is_some(),
            base_lat,
        );
    }

    if let Some(base_ho) = &baseline.zero_checkpoint_handover.handover_pause_ms {
        check_opt_metric(
            "zero_checkpoint_handover.p50",
            current.zero_checkpoint_handover.handover_pause_ms.as_ref(),
            true,
            base_ho,
        );
    }

    if compared_metrics == 0 {
        if baseline_has_rows {
            let msg =
                "no overlapping measured metrics between current report and non-empty baseline";
            out.push_str(&format!("  [REGRESSION] {msg}\n"));
            regressions.push(msg.to_owned());
        } else {
            out.push_str(
                "  (no overlapping measured metrics between current report and baseline)\n",
            );
        }
    }

    GpuSnapshotComparison {
        compared_metrics,
        regressions,
        summary: out,
    }
}

// ---------------------------------------------------------------------------
// Entry point: self-test & native execution
// ---------------------------------------------------------------------------

/// Run the Step 13 `gpu-snapshot` scoreboard (or deterministic offline `--self-test`).
pub fn run_gpu_snapshot_scoreboard(
    config: &GpuSnapshotConfig,
) -> Result<GpuSnapshotReport, String> {
    config.validate()?;
    if config.self_test {
        return run_self_test(config);
    }
    run_native_gpu_snapshot(config)
}

fn run_self_test(config: &GpuSnapshotConfig) -> Result<GpuSnapshotReport, String> {
    // 1. Validate CLI/config error paths.
    let bad_runs = GpuSnapshotConfig {
        runs: 0,
        ..GpuSnapshotConfig::default()
    };
    if bad_runs.validate().is_ok() {
        return Err("self-test: expected runs=0 validation to fail".to_owned());
    }
    if GpuSnapshotConfig::parse_vram_sizes("0MiB").is_ok() {
        return Err("self-test: expected 0MiB vram size to fail".to_owned());
    }
    if GpuSnapshotConfig::parse_vram_sizes("123B").is_ok() {
        return Err("self-test: expected unaligned byte size to fail".to_owned());
    }

    // 2. Build deterministic synthetic Step 13 report across requested VRAM sizes.
    let src_uuid = config
        .gpu_uuids
        .first()
        .cloned()
        .unwrap_or_else(|| "GPU-11111111-2222-3333-4444-555555555555".to_owned());
    let dst_uuid = config
        .gpu_uuids
        .get(1)
        .cloned()
        .filter(|u| u != &src_uuid)
        .unwrap_or_else(|| "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned());

    let mut live_rows = Vec::with_capacity(config.vram_sizes.len());
    let mut stop_rows = Vec::with_capacity(config.vram_sizes.len());
    let mut clone_rows = Vec::with_capacity(config.vram_sizes.len());
    for &vram_bytes in &config.vram_sizes {
        let vram_mib = vram_bytes as f64 / (1024.0 * 1024.0);
        // Realistic linear VRAM scaling (lock overhead + copy bandwidth).
        let base_pause = 210.0 + vram_mib * 0.22;
        let base_clone = 140.0 + vram_mib * 0.18;
        let base_helper_resume = 100.0 + vram_mib * 0.14;
        let pause_samples: Vec<f64> = (0..config.runs)
            .map(|i| base_pause + (i as f64) * 1.5)
            .collect();
        let clone_samples: Vec<f64> = (0..config.runs)
            .map(|i| base_clone + (i as f64) * 1.2)
            .collect();
        let helper_resume_samples: Vec<f64> = (0..config.runs)
            .map(|i| (base_helper_resume + (i as f64)).round())
            .collect();

        live_rows.push(LiveSnapshotResumeRow {
            vram_bytes,
            snapshot_pause_ms: PercentileSummary::from_samples(&pause_samples),
            source_kept_running: true,
            checkpoint_count: config.runs as u64,
            unavailable_reason: None,
            error: None,
        });
        stop_rows.push(StopRestoreRow {
            vram_bytes,
            stop_snapshot_ms: PercentileSummary::from_samples(&pause_samples),
            restore_ms: PercentileSummary::from_samples(&clone_samples),
            helper_resume_ms: PercentileSummary::from_samples(&helper_resume_samples),
            verified_mismatches_zero: true,
            ptx_kernel_verified: true,
            unavailable_reason: None,
            error: None,
        });
        clone_rows.push(UuidRemapCloneRow {
            vram_bytes,
            clone_start_and_serve_ms: PercentileSummary::from_samples(&clone_samples),
            source_gpu_uuid: Some(src_uuid.clone()),
            target_gpu_uuid: Some(dst_uuid.clone()),
            uuid_remapped: true,
            unavailable_reason: None,
            error: None,
        });
    }

    let handover_samples: Vec<f64> = (0..config.runs).map(|i| 0.26 + (i as f64) * 0.02).collect();

    let mut report = GpuSnapshotReport {
        mode: "self-test".to_owned(),
        host_os: env::consts::OS.to_owned(),
        host_arch: env::consts::ARCH.to_owned(),
        kernel: read_kernel_release(),
        driver_version: Some("self-test-580.95.05".to_owned()),
        gpu_count: 2,
        runs: config.runs,
        live_snapshot_resume: live_rows,
        stop_and_restore: stop_rows,
        uuid_remap_clone: clone_rows,
        uvm_pre_lock_refusal: UvmPreLockRefusalResult {
            refused: true,
            refusal_latency_ms: Some(0.085),
            sandbox_unaffected: true,
            refusal_reason: "NotCheckpointable: UVM memory active".to_owned(),
            unavailable_reason: None,
            error: None,
        },
        zero_checkpoint_handover: ZeroCheckpointHandoverResult {
            handover_pause_ms: PercentileSummary::from_samples(&handover_samples),
            checkpoint_count: 0,
            broker_epoch_before: 1,
            broker_epoch_after: 2,
            uvm_active: true,
            guest_kept_running: true,
            unavailable_reason: None,
            error: None,
        },
        missing_prerequisites: Vec::new(),
        invariants_passed: false,
    };

    // 3. Verify all 4 Step 13 invariants pass on valid report.
    report
        .validate_invariants()
        .map_err(|errs| format!("self-test invariants failed: {}", errs.join("; ")))?;
    report.invariants_passed = true;

    // 4. Verify negative invariant checks catch every violation.
    let mut bad_uvm = report.clone();
    bad_uvm.uvm_pre_lock_refusal.refused = false;
    if bad_uvm.validate_invariants().is_ok() {
        return Err("self-test: UVM refused=false was not rejected".to_owned());
    }

    let mut bad_ho = report.clone();
    bad_ho.zero_checkpoint_handover.checkpoint_count = 1;
    if bad_ho.validate_invariants().is_ok() {
        return Err("self-test: handover checkpoint_count=1 was not rejected".to_owned());
    }

    let mut bad_epoch = report.clone();
    bad_epoch.zero_checkpoint_handover.broker_epoch_after =
        bad_epoch.zero_checkpoint_handover.broker_epoch_before;
    if bad_epoch.validate_invariants().is_ok() {
        return Err("self-test: non-advancing broker epoch was not rejected".to_owned());
    }

    let mut bad_live = report.clone();
    bad_live.live_snapshot_resume[0].source_kept_running = false;
    if bad_live.validate_invariants().is_ok() {
        return Err("self-test: source_kept_running=false was not rejected".to_owned());
    }

    let mut bad_clone = report.clone();
    bad_clone.uuid_remap_clone[0].uuid_remapped = false;
    if bad_clone.validate_invariants().is_ok() {
        return Err("self-test: uuid_remapped=false was not rejected".to_owned());
    }

    // 5. Verify Markdown table rendering and JSON round-trip parsing.
    let table = report.render_table();
    for needle in [
        "live_snapshot_resume",
        "uuid_remap_clone",
        "uvm_pre_lock_refusal",
        "zero_checkpoint_handover",
        "invariants_passed: true",
    ] {
        if !table.contains(needle) {
            return Err(format!("self-test: render_table missing `{needle}`"));
        }
    }
    let json = report.to_json();
    let parsed = GpuSnapshotReport::from_json(&json)
        .map_err(|e| format!("self-test JSON round-trip parse failed: {e}"))?;
    if parsed.live_snapshot_resume.len() != report.live_snapshot_resume.len()
        || parsed.uuid_remap_clone.len() != report.uuid_remap_clone.len()
        || !parsed.uvm_pre_lock_refusal.refused
        || parsed.zero_checkpoint_handover.checkpoint_count != 0
    {
        return Err("self-test JSON round-trip content mismatch".to_owned());
    }

    // 6. Verify baseline comparison (clean pass + regression detection).
    let cmp_ok = compare_gpu_snapshot_reports(&report, &parsed, config.max_regression_pct);
    if !cmp_ok.passed() || cmp_ok.compared_metrics == 0 {
        return Err("self-test baseline comparison against self failed".to_owned());
    }
    let mut regressed = report.clone();
    if let Some(ref mut p) = regressed.live_snapshot_resume[0].snapshot_pause_ms {
        p.p50 *= 1.5;
    }
    let cmp_bad = compare_gpu_snapshot_reports(&regressed, &parsed, config.max_regression_pct);
    if cmp_bad.passed() || cmp_bad.regressions.is_empty() {
        return Err("self-test baseline comparison failed to detect regression".to_owned());
    }

    Ok(report)
}

// ---------------------------------------------------------------------------
// Host probing & native execution
// ---------------------------------------------------------------------------

/// Normalize a PCI bus ID from `nvidia-smi` (e.g. `00000000:00:04.0` or `0000:00:04.0`)
/// into canonical `dddd:bb:ss.f` lowercase hex matching `rvisor-warden-gpu`.
pub fn normalize_pci_bus_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (domain_s, rest) = trimmed.split_once(':')?;
    let (bus_s, rest) = rest.split_once(':')?;
    let (slot_s, func_s) = rest.split_once('.')?;
    let domain = u32::from_str_radix(domain_s, 16).ok()?;
    let bus = u8::from_str_radix(bus_s, 16).ok()?;
    let slot = u8::from_str_radix(slot_s, 16).ok()?;
    let func = u8::from_str_radix(func_s, 16).ok()?;
    if domain > 0xffff || slot > 0x1f || func > 0x7 {
        return None;
    }
    Some(format!("{domain:04x}:{bus:02x}:{slot:02x}.{func:x}"))
}

/// Derive NVIDIA RM `gpu_id` from a PCI bus address `dddd:bb:ss.f`, matching
/// `rvisor-warden-gpuio` and `crates/rvisor-bench/src/gpu.rs`.
pub fn parse_pci_rm_id(pci: &str) -> Option<u32> {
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

/// Format a `--nvidia-gpu` specification matching `crates/rvisor-warden-gpu/src/sandbox.rs`:
/// `minor=<index>,id=<rm_id>,uuid=<host_uuid>,pci=<pci_bus_id>,guest-uuid=<guest_uuid>,guest-pci=<guest_pci>`.
pub fn format_nvidia_gpu_spec(
    gpu: &ProbedNvidiaGpu,
    guest_uuid: &str,
    guest_pci: &str,
) -> Result<String, String> {
    let pci = normalize_pci_bus_id(&gpu.pci_bus_id).ok_or_else(|| {
        format!(
            "invalid or missing PCI bus ID `{}` for GPU {}",
            gpu.pci_bus_id, gpu.uuid
        )
    })?;
    let rm_id = parse_pci_rm_id(&pci)
        .ok_or_else(|| format!("cannot derive RM GPU ID from PCI bus ID `{pci}`"))?;
    Ok(format!(
        "minor={},id={rm_id:#x},uuid={},pci={},guest-uuid={},guest-pci={}",
        gpu.index, gpu.uuid, pci, guest_uuid, guest_pci
    ))
}

/// Build the exact `rvisor-warden` CLI argument list for direct GPU probe execution,
/// conforming to `crates/rvisor-warden/src/cli.rs` and `crates/rvisor-warden-gpu/src/sandbox.rs`.
///
/// Never passes `--snapshot-roundtrip` alongside `--gpu-broker`, which `rvisor-warden`
/// explicitly rejects.
pub fn build_warden_gpu_run_args(
    broker_sock: &Path,
    driver_version: &str,
    gpu_spec: &str,
    probe_bin: &Path,
    probe_args: &[String],
) -> Vec<String> {
    let mut args = vec![
        "--gpu-broker".to_owned(),
        broker_sock.display().to_string(),
        "--nvidia-driver".to_owned(),
        driver_version.to_owned(),
        "--nvidia-gpu".to_owned(),
        gpu_spec.to_owned(),
        "--run".to_owned(),
        probe_bin.display().to_string(),
        "--".to_owned(),
    ];
    args.extend(probe_args.iter().cloned());
    args
}

/// Parse CSV output from:
/// `nvidia-smi --query-gpu=index,name,uuid,pci.bus_id,memory.total,driver_version --format=csv,noheader,nounits`
pub fn parse_nvidia_smi_csv(stdout: &str) -> Vec<ProbedNvidiaGpu> {
    let mut gpus = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if parts.len() < 6 {
            continue;
        }
        let Ok(index) = parts[0].parse::<u32>() else {
            continue;
        };
        let name = parts[1].to_owned();
        let uuid = parts[2].to_owned();
        let pci_bus_id = normalize_pci_bus_id(parts[3]).unwrap_or_else(|| parts[3].to_owned());
        let memory_total_mib = parts[4].parse::<u64>().unwrap_or(0);
        let driver_version = parts[5].to_owned();
        if uuid.is_empty() {
            continue;
        }
        gpus.push(ProbedNvidiaGpu {
            index,
            name,
            uuid,
            pci_bus_id,
            memory_total_mib,
            driver_version,
        });
    }
    gpus
}

/// Parse the major driver branch from a version string such as `"580.95.05"`.
pub fn parse_driver_major(version: &str) -> Option<u32> {
    let first = version.trim().split('.').next()?;
    first.parse::<u32>().ok()
}

/// Probe the current host for NVIDIA GPUs, R550+ checkpoint tooling, and rvisor binaries.
pub fn probe_host_gpu_prerequisites(config: &GpuSnapshotConfig) -> HostGpuProbe {
    let mut gpus = Vec::new();
    let mut driver_version = read_nvidia_driver_version();
    let mut missing = Vec::new();

    if let Some(smi) = find_in_path("nvidia-smi")
        && let Ok(out) = Command::new(smi)
            .args([
                "--query-gpu=index,name,uuid,pci.bus_id,memory.total,driver_version",
                "--format=csv,noheader,nounits",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        && out.status.success()
    {
        gpus = parse_nvidia_smi_csv(&String::from_utf8_lossy(&out.stdout));
        if driver_version.is_none()
            && let Some(first) = gpus.first()
            && !first.driver_version.is_empty()
        {
            driver_version = Some(first.driver_version.clone());
        }
    }

    if gpus.is_empty() && config.gpu_uuids.is_empty() {
        missing.push("no NVIDIA GPUs detected via `nvidia-smi`".to_owned());
    }

    let driver_major = driver_version.as_deref().and_then(parse_driver_major);
    let cuda_checkpoint_bin = find_in_path("cuda-checkpoint");
    let libcuda_present = detect_libcuda_so_1();

    match driver_major {
        None => missing.push("NVIDIA kernel driver not detected (requires R550+)".to_owned()),
        Some(m) if m < MIN_CHECKPOINT_DRIVER_MAJOR => missing.push(format!(
            "NVIDIA driver R{m} is older than R{MIN_CHECKPOINT_DRIVER_MAJOR} required for cuda-checkpoint"
        )),
        Some(_) => {}
    }

    if cuda_checkpoint_bin.is_none() && !libcuda_present {
        missing.push("neither `cuda-checkpoint` nor `libcuda.so.1` found on host".to_owned());
    }

    let warden_bin = resolve_sibling_bin(config.warden.as_deref(), "rvisor-warden");
    if warden_bin.is_none() {
        missing.push("`rvisor-warden` binary not found (pass --warden <path>)".to_owned());
    }

    let gpuio_broker_bin =
        resolve_sibling_bin(config.gpuio_broker.as_deref(), "rvisor-warden-gpuio");
    if gpuio_broker_bin.is_none() {
        missing
            .push("`rvisor-warden-gpuio` binary not found (pass --gpuio-broker <path>)".to_owned());
    }

    let probe = HostGpuProbe {
        gpus,
        driver_version,
        driver_major,
        cuda_checkpoint_bin,
        libcuda_present,
        warden_bin,
        gpuio_broker_bin,
        missing_prerequisites: Vec::new(),
    };

    if probe.identical_gpu_pair(&config.gpu_uuids).is_none() {
        missing.push(format!(
            "cross-GPU UUID-remap clone requires >= 2 identical GPUs (found {})",
            probe.gpus.len()
        ));
    }

    HostGpuProbe {
        missing_prerequisites: missing,
        ..probe
    }
}

pub(crate) fn select_host_gpu<'a>(
    gpus: &'a [DiscoveredGpu],
    requested_uuid: Option<&str>,
) -> Result<&'a DiscoveredGpu, String> {
    if gpus.is_empty() {
        return Err("no NVIDIA GPUs discovered on host".to_owned());
    }
    match requested_uuid {
        None => Ok(&gpus[0]),
        Some(uuid) => gpus.iter().find(|g| g.host_uuid == uuid).ok_or_else(|| {
            let found: Vec<&str> = gpus
                .iter()
                .map(|g| g.host_uuid.as_str())
                .filter(|u| !u.is_empty())
                .collect();
            let found_str = if found.is_empty() {
                "(none)".to_owned()
            } else {
                found.join(", ")
            };
            format!("requested GPU UUID `{uuid}` not found among host GPUs (found: {found_str})")
        }),
    }
}

fn build_ckpt_probe_and_ptx<F1, F2>(
    build_probe: F1,
    build_ptx: F2,
) -> Result<(PathBuf, PathBuf), AssembledCtxError>
where
    F1: FnOnce() -> Result<PathBuf, String>,
    F2: FnOnce() -> Result<PathBuf, String>,
{
    let ckpt_bin = build_probe().map_err(AssembledCtxError::BuildError)?;
    let ptx_bin = build_ptx().map_err(AssembledCtxError::BuildError)?;
    Ok((ckpt_bin, ptx_bin))
}

fn run_native_gpu_snapshot(config: &GpuSnapshotConfig) -> Result<GpuSnapshotReport, String> {
    let probe = probe_host_gpu_prerequisites(config);
    let kernel = read_kernel_release();

    probe.check_requested(&config.gpu_uuids)?;

    let primary_gpu = probe.primary_gpu(&config.gpu_uuids);
    let clone_pair = probe.identical_gpu_pair_probed(&config.gpu_uuids);
    let driver_version = probe.driver_version.as_deref();

    // Determine per-scenario pre-flight readiness truthfully (`unavailable_reason` ONLY).
    let base_gpu_err = if primary_gpu.is_none() {
        Some("no NVIDIA GPU detected on host".to_owned())
    } else if driver_version.is_none() {
        Some("NVIDIA driver version not detected on host".to_owned())
    } else if probe.warden_bin.is_none() {
        Some("rvisor-warden binary not found (pass --warden)".to_owned())
    } else if probe.gpuio_broker_bin.is_none() {
        Some("rvisor-warden-gpuio binary not found (pass --gpuio-broker)".to_owned())
    } else {
        None
    };

    let primary_gpu_spec = match (&base_gpu_err, primary_gpu) {
        (None, Some(gpu)) => Some(format_nvidia_gpu_spec(gpu, &gpu.uuid, DEFAULT_GUEST_PCI)),
        _ => None,
    };
    let base_gpu_err = match (base_gpu_err, &primary_gpu_spec) {
        (Some(e), _) => Some(e),
        (None, Some(Err(e))) => Some(format!("host GPU metadata incomplete: {e}")),
        _ => None,
    };

    let checkpoint_err = if let Some(ref e) = base_gpu_err {
        Some(e.clone())
    } else if !probe.supports_cuda_checkpoint() {
        Some("requires NVIDIA driver R550+ with libcuda.so.1 or cuda-checkpoint binary".to_owned())
    } else {
        None
    };

    let helper_bin = resolve_sibling_bin(None, "rvisor-gpu-checkpoint").or_else(|| {
        probe
            .gpuio_broker_bin
            .as_deref()
            .and_then(Path::parent)
            .map(|d| d.join("rvisor-gpu-checkpoint"))
            .filter(|p| p.is_file())
    });

    // Assemble the ckpt + rvisor-gpu-checkpoint guest image once (reusing gpu.rs)
    // whenever the host can run CUDA checkpoint scenarios.
    let mut assembled_tmp: Option<TempDirGuard> = None;
    let assembled_ctx: Result<(AssembledGuestImage, String), AssembledCtxError> =
        if let Some(ref reason) = checkpoint_err {
            Err(AssembledCtxError::Unavailable(reason.clone()))
        } else if let Some(ref helper) = helper_bin {
            let driver = driver_version.expect("checked above");
            let requested_uuid = config.gpu_uuids.first().map(String::as_str);
            match TempDirGuard::new("rvisor-gpu-snap-img") {
                Ok(tmp) => {
                    let stop = AtomicBool::new(false);
                    let src_dir = resolve_probe_src_dir();
                    let ckpt_host = tmp.path().join("ckpt");
                    let ptx_host = tmp.path().join("ckpt_kernel.ptx");
                    let gpu_spec = discover_host_gpus().and_then(|gpus| {
                        select_host_gpu(&gpus, requested_uuid).map(|g| g.to_warden_gpu_spec())
                    });
                    let res = match (
                        build_ckpt_probe_and_ptx(
                            || build_ckpt_probe(&src_dir, &ckpt_host, &stop),
                            || build_ckpt_ptx(&src_dir, &ptx_host, &stop),
                        ),
                        gpu_spec,
                    ) {
                        (Ok((ckpt_bin, ptx_bin)), Ok(spec)) => assemble_ckpt_guest_image(
                            tmp.path(),
                            driver,
                            &ckpt_bin,
                            helper,
                            Some(&ptx_bin),
                            &stop,
                        )
                        .map(|img| (img, spec))
                        .map_err(AssembledCtxError::BuildError),
                        (Err(e), _) => Err(e),
                        (_, Err(e)) => Err(AssembledCtxError::BuildError(e)),
                    };
                    assembled_tmp = Some(tmp);
                    res
                }
                Err(e) => Err(AssembledCtxError::BuildError(e)),
            }
        } else {
            Err(AssembledCtxError::Unavailable(
                "rvisor-gpu-checkpoint binary not found beside rvisor-bench".to_owned(),
            ))
        };
    let _keep_assembled_tmp = assembled_tmp;

    let clone_gpu_spec = match (&checkpoint_err, clone_pair) {
        (None, Some((src, dst))) => Some(format_nvidia_gpu_spec(dst, &src.uuid, DEFAULT_GUEST_PCI)),
        _ => None,
    };
    let clone_err = if let Some(ref e) = checkpoint_err {
        Some(e.clone())
    } else if clone_pair.is_none() {
        Some(format!(
            "cross-GPU UUID-remap clone requires >= 2 identical GPUs on this host (found {})",
            probe.gpus.len()
        ))
    } else if config.cuda_probe.as_ref().is_none_or(|p| !p.is_file()) {
        Some("CUDA probe binary not supplied or missing (pass --cuda-probe <path>)".to_owned())
    } else if let Some(Err(ref e)) = clone_gpu_spec {
        Some(format!("target GPU metadata incomplete: {e}"))
    } else {
        None
    };

    let handover_err = if let Some(ref e) = base_gpu_err {
        Some(e.clone())
    } else if config.uvm_probe.as_ref().is_none_or(|p| !p.is_file()) {
        Some("UVM probe binary not supplied or missing (pass --uvm-probe <path>)".to_owned())
    } else {
        None
    };

    let mut live_snapshot_resume = Vec::with_capacity(config.vram_sizes.len());
    let mut stop_and_restore = Vec::with_capacity(config.vram_sizes.len());
    let mut uuid_remap_clone = Vec::with_capacity(config.vram_sizes.len());

    // 1. live_snapshot_resume + 1b. stop_and_restore
    if let Some(ref reason) = checkpoint_err {
        for &vram_bytes in &config.vram_sizes {
            live_snapshot_resume.push(LiveSnapshotResumeRow {
                vram_bytes,
                snapshot_pause_ms: None,
                source_kept_running: false,
                checkpoint_count: 0,
                unavailable_reason: Some(reason.clone()),
                error: None,
            });
            stop_and_restore.push(StopRestoreRow {
                vram_bytes,
                stop_snapshot_ms: None,
                restore_ms: None,
                helper_resume_ms: None,
                verified_mismatches_zero: false,
                ptx_kernel_verified: false,
                unavailable_reason: Some(reason.clone()),
                error: None,
            });
        }
    } else if let Some(cuda_probe) = config.cuda_probe.as_deref().filter(|p| p.is_file()) {
        let warden = probe.warden_bin.as_deref().expect("checked above");
        let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
        let driver = driver_version.expect("checked above");
        let gpu_spec = primary_gpu_spec
            .as_ref()
            .expect("checked above")
            .as_ref()
            .expect("checked above");
        for &vram_bytes in &config.vram_sizes {
            let row = run_native_live_snapshot_row(
                warden,
                broker,
                cuda_probe,
                driver,
                gpu_spec,
                vram_bytes,
                config.runs,
            );
            live_snapshot_resume.push(row);
            stop_and_restore.push(StopRestoreRow {
                vram_bytes,
                stop_snapshot_ms: None,
                restore_ms: None,
                helper_resume_ms: None,
                verified_mismatches_zero: false,
                ptx_kernel_verified: false,
                unavailable_reason: Some("skipped when custom --cuda-probe is set".to_owned()),
                error: None,
            });
        }
    } else {
        match &assembled_ctx {
            Ok((image, gpu_spec)) => {
                let warden = probe.warden_bin.as_deref().expect("checked above");
                let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
                let driver = driver_version.expect("checked above");
                for &vram_bytes in &config.vram_sizes {
                    live_snapshot_resume.push(run_control_live_snapshot_row(
                        warden,
                        broker,
                        image,
                        driver,
                        gpu_spec,
                        vram_bytes,
                        config.runs,
                    ));
                    stop_and_restore.push(run_control_stop_restore_row(
                        warden,
                        broker,
                        image,
                        driver,
                        gpu_spec,
                        vram_bytes,
                        config.runs,
                    ));
                }
            }
            Err(ctx_err) => {
                for &vram_bytes in &config.vram_sizes {
                    live_snapshot_resume.push(assembled_ctx_live_row(vram_bytes, ctx_err));
                    stop_and_restore.push(assembled_ctx_stop_restore_row(vram_bytes, ctx_err));
                }
            }
        }
    }

    // 2. uuid_remap_clone
    if let Some(ref reason) = clone_err {
        for &vram_bytes in &config.vram_sizes {
            uuid_remap_clone.push(UuidRemapCloneRow {
                vram_bytes,
                clone_start_and_serve_ms: None,
                source_gpu_uuid: clone_pair.map(|(s, _)| s.uuid.clone()),
                target_gpu_uuid: clone_pair.map(|(_, d)| d.uuid.clone()),
                uuid_remapped: false,
                unavailable_reason: Some(reason.clone()),
                error: None,
            });
        }
    } else {
        let warden = probe.warden_bin.as_deref().expect("checked above");
        let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
        let cuda_probe = config.cuda_probe.as_deref().expect("checked above");
        let driver = driver_version.expect("checked above");
        let (src_gpu, dst_gpu) = clone_pair.expect("checked above");
        let gpu_spec = clone_gpu_spec
            .as_ref()
            .expect("checked above")
            .as_ref()
            .expect("checked above");
        for &vram_bytes in &config.vram_sizes {
            let row = run_native_uuid_remap_clone_row(
                warden,
                broker,
                cuda_probe,
                driver,
                gpu_spec,
                &src_gpu.uuid,
                &dst_gpu.uuid,
                vram_bytes,
                config.runs,
            );
            uuid_remap_clone.push(row);
        }
    }

    // 3. uvm_pre_lock_refusal
    let uvm_pre_lock_refusal = if let Some(uvm_probe) =
        config.uvm_probe.as_deref().filter(|p| p.is_file())
        && base_gpu_err.is_none()
    {
        let warden = probe.warden_bin.as_deref().expect("checked above");
        let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
        let driver = driver_version.expect("checked above");
        let gpu_spec = primary_gpu_spec
            .as_ref()
            .expect("checked above")
            .as_ref()
            .expect("checked above");
        run_native_uvm_refusal(warden, broker, uvm_probe, driver, gpu_spec)
    } else {
        match &assembled_ctx {
            Ok((image, gpu_spec)) => {
                let warden = probe.warden_bin.as_deref().expect("checked above");
                let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
                let driver = driver_version.expect("checked above");
                run_control_uvm_refusal(warden, broker, image, driver, gpu_spec)
            }
            Err(ctx_err) => assembled_ctx_uvm_result(ctx_err),
        }
    };

    // 4. zero_checkpoint_handover
    let zero_checkpoint_handover = if let Some(ref reason) = handover_err {
        ZeroCheckpointHandoverResult {
            handover_pause_ms: None,
            checkpoint_count: 0,
            broker_epoch_before: 0,
            broker_epoch_after: 0,
            uvm_active: false,
            guest_kept_running: false,
            unavailable_reason: Some(reason.clone()),
            error: None,
        }
    } else {
        let warden = probe.warden_bin.as_deref().expect("checked above");
        let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
        let uvm_probe = config.uvm_probe.as_deref().expect("checked above");
        let driver = driver_version.expect("checked above");
        let gpu_spec = primary_gpu_spec
            .as_ref()
            .expect("checked above")
            .as_ref()
            .expect("checked above");
        run_native_zero_checkpoint_handover(
            warden,
            broker,
            uvm_probe,
            driver,
            gpu_spec,
            config.runs,
        )
    };

    let mut report = GpuSnapshotReport {
        mode: "native".to_owned(),
        host_os: env::consts::OS.to_owned(),
        host_arch: env::consts::ARCH.to_owned(),
        kernel,
        driver_version: probe.driver_version,
        gpu_count: probe.gpus.len(),
        runs: config.runs,
        live_snapshot_resume,
        stop_and_restore,
        uuid_remap_clone,
        uvm_pre_lock_refusal,
        zero_checkpoint_handover,
        missing_prerequisites: probe.missing_prerequisites,
        invariants_passed: false,
    };
    report.invariants_passed = report.validate_invariants().is_ok();
    Ok(report)
}

pub(crate) struct TempDirGuard(PathBuf);

impl TempDirGuard {
    pub(crate) fn new(prefix: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create temp dir `{}`: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn spawn_gpuio_broker(
    broker_bin: &Path,
    sock_path: &Path,
) -> Result<ChildGuard, String> {
    let child = Command::new(broker_bin)
        .arg("--socket")
        .arg(sock_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn `{}`: {e}", broker_bin.display()))?;
    let mut guard = ChildGuard::new(child);

    let deadline = Instant::now() + BROKER_READY_TIMEOUT;
    while Instant::now() < deadline {
        if sock_path.exists() {
            return Ok(guard);
        }
        if let Ok(Some(status)) = guard.inner_mut().try_wait() {
            guard.mark_reaped();
            return Err(format!(
                "gpuio broker exited early with {status} before creating {}",
                sock_path.display()
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(format!(
        "timed out waiting for gpuio broker socket {}",
        sock_path.display()
    ))
}

pub(crate) fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Result<(String, String, Duration), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn command: {e}"))?;
    let mut guard = ChildGuard::new(child);
    let mut stdout_pipe = guard.inner_mut().stdout.take();
    let mut stderr_pipe = guard.inner_mut().stderr.take();

    let out_handle = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_string(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_string(&mut buf);
        }
        buf
    });

    let deadline = start + timeout;
    let status = loop {
        match guard.inner_mut().try_wait() {
            Ok(Some(st)) => {
                guard.mark_reaped();
                break st;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    guard.kill_and_wait();
                    return Err(format!("command timed out after {}s", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                guard.kill_and_wait();
                return Err(format!("try_wait failed: {e}"));
            }
        }
    };
    let elapsed = start.elapsed();
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    if !status.success() {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(format!("command exited with {status}: {detail}"));
    }
    Ok((stdout, stderr, elapsed))
}

pub(crate) fn parse_blob_id_hex(hex: &str) -> Result<BlobId, String> {
    if hex.len() != BlobId::WIRE_LEN * 2 {
        return Err(format!("invalid BlobId hex length: {}", hex.len()));
    }
    let mut bytes = [0u8; BlobId::WIRE_LEN];
    for (idx, chunk) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let s = std::str::from_utf8(chunk).map_err(|_| "non-UTF8 BlobId hex".to_owned())?;
        bytes[idx] =
            u8::from_str_radix(s, 16).map_err(|_| format!("invalid hex byte `{s}` in BlobId"))?;
    }
    Ok(BlobId::from_bytes(bytes))
}

fn parse_ready_pid(line: &str) -> Option<u32> {
    let rest = line.strip_prefix("READY pid=")?;
    let tok = rest.split_whitespace().next()?;
    tok.parse::<u32>().ok().filter(|&p| p > 0)
}

const GPU_CHECKPOINT_RESUME_PREFIX: &str = "rvisor-warden: GPU checkpoint resume took ";
const GPU_CHECKPOINT_RESUME_FAILED_PREFIX: &str =
    "rvisor-warden: GPU checkpoint resume failed after ";
const GPU_CHECKPOINT_RESUME_SUFFIX: &str = " ms";
const GPU_CHECKPOINT_RESUME_READ_PREFIX: &str = "rvisor-warden: GPU checkpoint resume read: ";

/// The rest of the first line that starts with `prefix`, waiting up to `timeout` for it.
fn wait_for_line(lines: &Mutex<Vec<String>>, prefix: &str, timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let found = lines.lock().ok().and_then(|g| {
            g.iter()
                .find_map(|l| l.trim().strip_prefix(prefix))
                .map(str::to_owned)
        });
        if found.is_some() || Instant::now() >= deadline {
            return found;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn parse_helper_resume_ms(lines: &[String]) -> Result<f64, String> {
    let mut found: Option<u64> = None;
    for line in lines {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(GPU_CHECKPOINT_RESUME_PREFIX) else {
            continue;
        };
        let Some(num_str) = rest.strip_suffix(GPU_CHECKPOINT_RESUME_SUFFIX) else {
            return Err(format!(
                "malformed GPU checkpoint resume timing line on warden stderr: `{trimmed}`"
            ));
        };
        if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "invalid GPU checkpoint resume duration `{num_str}` in warden stderr line: `{trimmed}`"
            ));
        }
        let ms: u64 = num_str.parse().map_err(|e| {
            format!(
                "invalid GPU checkpoint resume duration `{num_str}` in warden stderr line `{trimmed}`: {e}"
            )
        })?;
        if found.is_some() {
            return Err(format!(
                "expected exactly one `{GPU_CHECKPOINT_RESUME_PREFIX}<N>{GPU_CHECKPOINT_RESUME_SUFFIX}` line on warden stderr, found multiple"
            ));
        }
        found = Some(ms);
    }
    match found {
        Some(ms) => Ok(ms as f64),
        None => Err(format!(
            "missing `{GPU_CHECKPOINT_RESUME_PREFIX}<N>{GPU_CHECKPOINT_RESUME_SUFFIX}` line on warden stderr"
        )),
    }
}

#[cfg(unix)]
pub(crate) struct ControlWardenSession {
    child: ChildGuard,
    conn: std::os::unix::net::UnixStream,
    stdin: Option<std::process::ChildStdin>,
    stdout_rx: mpsc::Receiver<String>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    stdout_log: StampedLog,
}

/// Every stdout line of a child with the wall-clock time, in nanoseconds, it was read at.
pub(crate) type StampedLog = Arc<Mutex<Vec<(u64, String)>>>;

pub(crate) fn realtime_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

#[cfg(unix)]
impl ControlWardenSession {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        warden: &Path,
        control_sock: &Path,
        blob_dir: &Path,
        exit_journal: &Path,
        broker_sock: &Path,
        driver: &str,
        gpu_spec: &str,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(warden);
        cmd.args([
            "--control-socket",
            control_sock.to_str().ok_or("non-UTF8 control_sock")?,
            "--blob-dir",
            blob_dir.to_str().ok_or("non-UTF8 blob_dir")?,
            "--exit-journal",
            exit_journal.to_str().ok_or("non-UTF8 exit_journal")?,
            "--gpu-broker",
            broker_sock.to_str().ok_or("non-UTF8 broker_sock")?,
            "--nvidia-driver",
            driver,
            "--nvidia-gpu",
            gpu_spec,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn `{}`: {e}", warden.display()))?;
        let mut guard = ChildGuard::new(child);
        let stdin = guard.inner_mut().stdin.take();
        let stdout = guard
            .inner_mut()
            .stdout
            .take()
            .ok_or("missing warden stdout")?;
        let stderr = guard
            .inner_mut()
            .stderr
            .take()
            .ok_or("missing warden stderr")?;

        let (tx, rx) = mpsc::channel();
        let stdout_log = StampedLog::default();
        let log = Arc::clone(&stdout_log);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(mut g) = log.lock() {
                    g.push((realtime_ns(), line.clone()));
                }
                let _ = tx.send(line);
            }
        });
        let stderr_lines = Arc::new(Mutex::new(Vec::new()));
        let stderr_clone = Arc::clone(&stderr_lines);
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Ok(mut g) = stderr_clone.lock()
                    && g.len() < 128
                {
                    g.push(line);
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let conn = loop {
            match std::os::unix::net::UnixStream::connect(control_sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    if let Ok(Some(st)) = guard.inner_mut().try_wait() {
                        guard.mark_reaped();
                        let err_tail = stderr_lines
                            .lock()
                            .map(|g| g.join(" | "))
                            .unwrap_or_default();
                        return Err(format!(
                            "rvisor-warden exited before control socket ready ({st}): {err_tail}"
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(format!(
                        "connect to control socket `{}` failed: {e}",
                        control_sock.display()
                    ));
                }
            }
        };
        let _ = conn.set_read_timeout(Some(SCENARIO_TIMEOUT));
        let _ = conn.set_write_timeout(Some(SCENARIO_TIMEOUT));
        let mut session = Self {
            child: guard,
            conn,
            stdin,
            stdout_rx: rx,
            stderr_lines,
            stdout_log,
        };
        session.send(
            &WardenControlMessage::Hello {
                min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
            0,
        )?;
        match session.recv()? {
            WardenControlMessage::HelloAck { .. } => Ok(session),
            other => Err(format!("control Hello expected HelloAck, got {other:?}")),
        }
    }

    pub(crate) fn stdout_log(&self) -> StampedLog {
        Arc::clone(&self.stdout_log)
    }

    pub(crate) fn pid(&mut self) -> u32 {
        self.child.inner_mut().id()
    }

    pub(crate) fn control_writer(&self) -> Result<std::os::unix::net::UnixStream, String> {
        self.conn
            .try_clone()
            .map_err(|e| format!("clone control socket: {e}"))
    }

    pub(crate) fn wait_for_exit(&mut self) -> Result<std::process::ExitStatus, String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let error = loop {
            match self.child.inner_mut().try_wait() {
                Ok(Some(status)) => {
                    self.child.mark_reaped();
                    return Ok(status);
                }
                Err(e) => break format!("try_wait warden: {e}"),
                Ok(None) => {}
            }
            if Instant::now() >= deadline {
                break "warden did not exit within 30s".to_owned();
            }
            thread::sleep(Duration::from_millis(10));
        };
        match self.child.kill_and_wait_for(REAP_TIMEOUT) {
            Ok(()) => Err(error),
            Err(e) => Err(format!("{error}; warden {e}")),
        }
    }

    pub(crate) fn set_read_timeout(&mut self, timeout: Duration) {
        let _ = self.conn.set_read_timeout(Some(timeout));
    }

    pub(crate) fn stderr_summary(&self) -> String {
        self.stderr_lines
            .lock()
            .map(|g| g.join(" | "))
            .unwrap_or_default()
    }

    fn stderr_line(&self, prefix: &str, timeout: Duration) -> Option<String> {
        wait_for_line(&self.stderr_lines, prefix, timeout)
    }

    /// The warden writes a failed resume's timing lines before its `Error` frame, but the
    /// reader of its stderr pipe may trail the frame.
    pub(crate) fn wait_resume_failure_lines(&self) {
        let _ = self.stderr_line(GPU_CHECKPOINT_RESUME_FAILED_PREFIX, Duration::from_secs(2));
        let _ = self.stderr_line(
            GPU_CHECKPOINT_RESUME_READ_PREFIX,
            Duration::from_millis(500),
        );
    }

    pub(crate) fn resume_read_line(&self, timeout: Duration) -> String {
        self.stderr_line(GPU_CHECKPOINT_RESUME_READ_PREFIX, timeout)
            .unwrap_or_default()
    }

    pub(crate) fn helper_failed_ms(&self) -> Option<f64> {
        self.stderr_line(GPU_CHECKPOINT_RESUME_FAILED_PREFIX, Duration::from_secs(2))?
            .strip_suffix(GPU_CHECKPOINT_RESUME_SUFFIX)?
            .parse::<u64>()
            .ok()
            .map(|ms| ms as f64)
    }

    pub(crate) fn wait_helper_resume_ms(&self, timeout: Duration) -> Result<f64, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let snapshot: Vec<String> = self
                .stderr_lines
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            if snapshot
                .iter()
                .any(|l| l.trim().starts_with(GPU_CHECKPOINT_RESUME_PREFIX))
            {
                return parse_helper_resume_ms(&snapshot);
            }
            if Instant::now() >= deadline {
                return parse_helper_resume_ms(&snapshot)
                    .map_err(|e| format!("{e} (stderr: {})", snapshot.join(" | ")));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub(crate) fn send(&mut self, msg: &WardenControlMessage, seq: u64) -> Result<(), String> {
        Self::send_on(&mut self.conn, msg, seq)
    }

    pub(crate) fn send_on(
        conn: &mut std::os::unix::net::UnixStream,
        msg: &WardenControlMessage,
        seq: u64,
    ) -> Result<(), String> {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, seq)
            .map_err(|e| format!("encode control frame: {e}"))?;
        conn.write_all(&frame)
            .map_err(|e| format!("write control frame: {e}"))
    }

    pub(crate) fn recv(&mut self) -> Result<WardenControlMessage, String> {
        self.recv_frame().map(|(_, message)| message)
    }

    pub(crate) fn recv_frame(&mut self) -> Result<(u64, WardenControlMessage), String> {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        self.conn.read_exact(&mut hdr).map_err(|e| {
            format!(
                "read control header failed: {e} (stderr: {})",
                self.stderr_summary()
            )
        })?;
        let len = FrameHeader::decode(&hdr)
            .map_err(|e| format!("decode control header: {e}"))?
            .payload_len as usize;
        let mut full = hdr.to_vec();
        full.resize(FrameHeader::WIRE_LEN + len, 0);
        self.conn
            .read_exact(&mut full[FrameHeader::WIRE_LEN..])
            .map_err(|e| {
                format!(
                    "read control payload failed: {e} (stderr: {})",
                    self.stderr_summary()
                )
            })?;
        WardenControlMessage::decode_frame(&full)
            .map(|(header, message)| (header.correlation_id, message))
            .map_err(|e| format!("decode control message: {e}"))
    }

    fn wait_stdout_line<F>(
        &self,
        pred: F,
        timeout: Duration,
    ) -> Result<(String, Vec<String>), String>
    where
        F: Fn(&str) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!(
                    "timed out waiting for stdout line; saw={seen:?}; stderr={}",
                    self.stderr_summary()
                ));
            }
            match self.stdout_rx.recv_timeout(rem) {
                Ok(line) => {
                    if pred(&line) {
                        return Ok((line, seen));
                    }
                    seen.push(line);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "timed out waiting for stdout line; saw={seen:?}; stderr={}",
                        self.stderr_summary()
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "warden stdout closed before expected line; saw={seen:?}; stderr={}",
                        self.stderr_summary()
                    ));
                }
            }
        }
    }

    fn write_stdin_line(&mut self) -> Result<(), String> {
        let Some(ref mut stdin) = self.stdin else {
            return Err("warden stdin already closed".to_owned());
        };
        stdin
            .write_all(b"verify\n")
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("write warden stdin: {e}"))
    }

    fn exec(&mut self, seq: u64, argv: Vec<String>) -> Result<WardenExecResult, String> {
        self.send(
            &WardenControlMessage::Exec(WardenExec {
                argv,
                env: Vec::new(),
                workdir: None,
                timeout_ms: 30_000,
            }),
            seq,
        )?;
        match self.recv()? {
            WardenControlMessage::ExecResult(res) => Ok(res),
            WardenControlMessage::Error { code, message } => {
                Err(format!("warden Exec error ({code}): {message}"))
            }
            other => Err(format!("unexpected response to Exec: {other:?}")),
        }
    }

    pub(crate) fn wait_exited(&mut self) -> Result<ExitRecord, String> {
        loop {
            match self.recv()? {
                WardenControlMessage::Exited(rec) => return Ok(rec),
                WardenControlMessage::Error { code, message } => {
                    return Err(format!("warden error before Exited ({code}): {message}"));
                }
                _ => {}
            }
        }
    }

    pub(crate) fn finish(mut self) -> Result<(), String> {
        drop(self.stdin.take());
        drop(self.conn);
        let stderr_summary = || {
            self.stderr_lines
                .lock()
                .map(|g| g.join(" | "))
                .unwrap_or_default()
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match self.child.inner_mut().try_wait() {
                Ok(Some(st)) => {
                    self.child.mark_reaped();
                    if st.success() {
                        return Ok(());
                    }
                    return Err(format!("warden exited with {st}: {}", stderr_summary()));
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(None) => {
                    self.child.kill_and_wait();
                    return Err(format!(
                        "warden did not exit within 15s: {}",
                        stderr_summary()
                    ));
                }
                Err(e) => {
                    self.child.kill_and_wait();
                    return Err(format!("try_wait warden: {e}"));
                }
            }
        }
    }
}

fn check_guest_state_running(
    #[cfg(unix)] session: &mut ControlWardenSession,
    seq: u64,
    pid: u32,
) -> Result<String, String> {
    #[cfg(unix)]
    {
        let res = session.exec(
            seq,
            vec!["/bench/ckpt".into(), "state".into(), pid.to_string()],
        )?;
        match res {
            WardenExecResult::Exited {
                exit_code: 0,
                stdout,
                ..
            } => {
                let line = String::from_utf8_lossy(&stdout).trim().to_owned();
                if !line.starts_with("state=running") {
                    return Err(format!(
                        "expected target pid {pid} state=running, got `{line}`"
                    ));
                }
                Ok(line)
            }
            WardenExecResult::Exited {
                exit_code,
                stdout,
                stderr,
            } => Err(format!(
                "ckpt state {pid} exited {exit_code}: stdout=`{}` stderr=`{}`",
                String::from_utf8_lossy(&stdout).trim(),
                String::from_utf8_lossy(&stderr).trim()
            )),
            WardenExecResult::Failed { code, message } => {
                Err(format!("ckpt state {pid} exec failed ({code}): {message}"))
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (seq, pid);
        Err("control socket GPU snapshot requires Unix".to_owned())
    }
}

/// The UUID the guest of a `--nvidia-gpu` spec sees: its `guest-uuid`, or the card's own.
fn spec_visible_uuid(gpu_spec: &str) -> Option<&str> {
    let field = |key: &str| gpu_spec.split(',').find_map(|f| f.strip_prefix(key));
    field("guest-uuid=").or_else(|| field("uuid="))
}

/// Verify that a committed GPU snapshot manifest exists in `store`, reported
/// `bytes_written > 0`, carries `SnapshotParts::GPU`, has `IndexKind::Manifest`,
/// and references a valid `GpuSnapshotImage` data blob for the UUID `gpu_spec`'s guest sees.
pub(crate) fn verify_committed_gpu_manifest(
    store: &dyn BlobStore,
    committed: &WardenSnapshotCommitted,
    gpu_spec: &str,
) -> Result<(), String> {
    if committed.bytes_written == 0 {
        return Err("committed GPU snapshot reported bytes_written == 0".to_owned());
    }
    if !committed.captured_parts.contains(ProtoParts::GPU) {
        return Err(format!(
            "committed snapshot manifest {:?} does not include SnapshotParts::GPU (captured_parts={:#x})",
            committed.manifest, committed.captured_parts.0
        ));
    }
    let env = store.get_index(&committed.manifest).map_err(|e| {
        format!(
            "failed to load committed manifest {:?}: {e}",
            committed.manifest
        )
    })?;
    if env.kind != IndexKind::Manifest {
        return Err(format!(
            "committed manifest {:?} has kind {:?}, expected IndexKind::Manifest",
            committed.manifest, env.kind
        ));
    }
    let mut last_gpu_decode_err: Option<String> = None;
    for blob_id in &env.refs {
        if blob_id.tag.class() != BlobClass::Data {
            continue;
        }
        let bytes = store
            .get_verified(blob_id)
            .map_err(|e| format!("failed to verify manifest data blob {blob_id:?}: {e}"))?;
        match GpuSnapshotImage::from_bytes(&bytes) {
            Ok(image) => {
                let uuids = &image.hardware.gpu_uuids;
                if uuids.is_empty() {
                    return Err(format!(
                        "committed manifest {:?} GPU image blob {blob_id:?} has zero gpu_uuids",
                        committed.manifest
                    ));
                }
                let visible = spec_visible_uuid(gpu_spec);
                if !uuids
                    .iter()
                    .any(|u| Some(u.to_string().as_str()) == visible)
                {
                    return Err(format!(
                        "committed manifest {:?} GPU image is for {uuids:?}, not for the UUID this run's guest sees ({visible:?})",
                        committed.manifest
                    ));
                }
                return Ok(());
            }
            Err(err) => {
                if bytes.starts_with(&GPU_SNAPSHOT_MAGIC) {
                    last_gpu_decode_err = Some(format!("{blob_id:?}: {err}"));
                }
            }
        }
    }
    if let Some(err) = last_gpu_decode_err {
        Err(format!(
            "committed manifest {:?} has corrupt GPU snapshot image ({err})",
            committed.manifest
        ))
    } else {
        Err(format!(
            "committed manifest {:?} carries no GPU snapshot image",
            committed.manifest
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn run_control_live_snapshot_row(
    warden: &Path,
    broker: &Path,
    image: &AssembledGuestImage,
    driver_version: &str,
    gpu_spec: &str,
    vram_bytes: u64,
    runs: usize,
) -> LiveSnapshotResumeRow {
    #[cfg(not(unix))]
    {
        let _ = (warden, broker, image, driver_version, gpu_spec, runs);
        return LiveSnapshotResumeRow {
            vram_bytes,
            snapshot_pause_ms: None,
            source_kept_running: false,
            checkpoint_count: 0,
            unavailable_reason: Some("control-socket GPU snapshot requires Unix".to_owned()),
            error: None,
        };
    }

    #[cfg(unix)]
    {
        let mib = (vram_bytes / (1024 * 1024)).max(1);
        let mut samples = Vec::with_capacity(runs);
        let mut checkpoint_count = 0u64;

        let image_blob = match parse_blob_id_hex(&image.image_id) {
            Ok(id) => id,
            Err(e) => {
                return LiveSnapshotResumeRow {
                    vram_bytes,
                    snapshot_pause_ms: None,
                    source_kept_running: false,
                    checkpoint_count: 0,
                    unavailable_reason: None,
                    error: Some(e),
                };
            }
        };

        for run_idx in 0..runs {
            let res: Result<f64, String> = (|| {
                let tmp = TempDirGuard::new("rvisor-gpu-snap-live")?;
                let broker_sock = tmp.path().join("gpuio.sock");
                let control_sock = tmp.path().join("control.sock");
                let journal = tmp.path().join("exit.journal");
                let mut broker_guard = spawn_gpuio_broker(broker, &broker_sock)?;

                let store = LocalDirStore::open(&image.blob_dir)
                    .map_err(|e| format!("open blob dir: {e}"))?;
                let env_vars = vec![
                    "PATH=/bench:/usr/local/bin:/usr/bin:/bin".to_owned(),
                    "CKPT_PTX=/bench/ckpt_kernel.ptx".to_owned(),
                ];
                let (spec_blob, _) = store
                    .put_cold_boot_spec(&ColdBootSpec {
                        image: image_blob,
                        argv: vec!["/bench/ckpt".into(), "hold".into(), mib.to_string()],
                        env: env_vars,
                        tty: false,
                        options: Default::default(),
                    })
                    .map_err(|e| format!("put cold boot spec: {e}"))?;

                let mut session = ControlWardenSession::spawn(
                    warden,
                    &control_sock,
                    &image.blob_dir,
                    &journal,
                    &broker_sock,
                    driver_version,
                    gpu_spec,
                )?;

                session.send(
                    &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                        job_id: JobId::new(20, 100 + run_idx as u64),
                        worker_id: 1,
                        attempt: Attempt(1),
                        epoch: PlacementEpoch(1),
                        spec_blob,
                        lease_deadline_ms: 120_000,
                    }),
                    1,
                )?;
                match session.recv()? {
                    WardenControlMessage::Ready => {}
                    other => {
                        return Err(format!(
                            "StartColdBoot expected Ready, got {other:?} (stderr: {})",
                            session.stderr_summary()
                        ));
                    }
                }

                let (ready_line, _) = session
                    .wait_stdout_line(|l| l.starts_with("READY "), Duration::from_secs(60))?;
                let target_pid = parse_ready_pid(&ready_line)
                    .ok_or_else(|| format!("unparseable READY line: `{ready_line}`"))?;

                let t0 = Instant::now();
                session.send(
                    &WardenControlMessage::Snapshot(WardenSnapshot {
                        epoch: PlacementEpoch(1),
                        mode: SnapshotMode::Fork,
                        parts: ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0),
                    }),
                    2,
                )?;
                let committed = match session.recv()? {
                    WardenControlMessage::SnapshotCommitted(c) => c,
                    WardenControlMessage::Error { code, message } => {
                        let rollback_state = check_guest_state_running(&mut session, 3, target_pid)
                            .unwrap_or_else(|e| format!("state-check-err: {e}"));
                        let rollback_verify = session
                            .write_stdin_line()
                            .and_then(|()| {
                                session.wait_stdout_line(
                                    |l| l.starts_with("VERIFY "),
                                    Duration::from_secs(30),
                                )
                            })
                            .map(|(line, _)| line)
                            .unwrap_or_else(|e| format!("verify-err: {e}"));
                        eprintln!(
                            "gpu-snapshot [live {mib}MiB run={run_idx}]: {ready_line} | snapshot refused ({code}): {message} | post-rollback: {rollback_state} | {rollback_verify}"
                        );
                        return Err(format!(
                            "live GPU snapshot failed ({code}): {message} (stderr: {})",
                            session.stderr_summary()
                        ));
                    }
                    other => return Err(format!("unexpected snapshot reply: {other:?}")),
                };
                let pause_ms = t0.elapsed().as_secs_f64() * 1000.0;
                verify_committed_gpu_manifest(&store, &committed, gpu_spec)?;

                let state_line = check_guest_state_running(&mut session, 3, target_pid)?;
                session.write_stdin_line()?;
                let (verify_line, verify_prior) = session
                    .wait_stdout_line(|l| l.starts_with("VERIFY "), Duration::from_secs(60))?;
                if !verify_line.starts_with("VERIFY ok mismatches=0") {
                    return Err(format!(
                        "device memory verification failed: `{verify_line}` (prior: {verify_prior:?})"
                    ));
                }
                let exit = session.wait_exited()?;
                if exit.reason != ExitReason::Exited || exit.exit_code != 0 {
                    return Err(format!(
                        "expected clean Exited(0), got {:?} ({})",
                        exit.reason, exit.exit_code
                    ));
                }
                session.finish()?;
                broker_guard.kill_and_wait();
                eprintln!(
                    "gpu-snapshot [live {mib}MiB run={run_idx}]: {ready_line} | committed={}B pause_ms={pause_ms:.2} | {state_line} | {verify_line}",
                    committed.bytes_written
                );
                Ok(pause_ms)
            })();

            match res {
                Ok(ms) => {
                    samples.push(ms);
                    checkpoint_count += 1;
                }
                Err(e) => {
                    return LiveSnapshotResumeRow {
                        vram_bytes,
                        snapshot_pause_ms: PercentileSummary::from_samples(&samples),
                        source_kept_running: false,
                        checkpoint_count,
                        unavailable_reason: None,
                        error: Some(e),
                    };
                }
            }
        }

        LiveSnapshotResumeRow {
            vram_bytes,
            snapshot_pause_ms: PercentileSummary::from_samples(&samples),
            source_kept_running: true,
            checkpoint_count,
            unavailable_reason: None,
            error: None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_control_stop_restore_row(
    warden: &Path,
    broker: &Path,
    image: &AssembledGuestImage,
    driver_version: &str,
    gpu_spec: &str,
    vram_bytes: u64,
    runs: usize,
) -> StopRestoreRow {
    #[cfg(not(unix))]
    {
        let _ = (warden, broker, image, driver_version, gpu_spec, runs);
        return StopRestoreRow {
            vram_bytes,
            stop_snapshot_ms: None,
            restore_ms: None,
            helper_resume_ms: None,
            verified_mismatches_zero: false,
            ptx_kernel_verified: false,
            unavailable_reason: Some("control-socket GPU restore requires Unix".to_owned()),
            error: None,
        };
    }

    #[cfg(unix)]
    {
        let mib = (vram_bytes / (1024 * 1024)).max(1);
        let mut stop_samples = Vec::with_capacity(runs);
        let mut restore_samples = Vec::with_capacity(runs);
        let mut helper_samples = Vec::with_capacity(runs);

        let image_blob = match parse_blob_id_hex(&image.image_id) {
            Ok(id) => id,
            Err(e) => {
                return StopRestoreRow {
                    vram_bytes,
                    stop_snapshot_ms: None,
                    restore_ms: None,
                    helper_resume_ms: None,
                    verified_mismatches_zero: false,
                    ptx_kernel_verified: false,
                    unavailable_reason: None,
                    error: Some(e),
                };
            }
        };

        for run_idx in 0..runs {
            let res: Result<(f64, f64, f64), String> = (|| {
                let tmp = TempDirGuard::new("rvisor-gpu-snap-stop")?;
                let broker1_sock = tmp.path().join("gpuio-1.sock");
                let control1_sock = tmp.path().join("control-1.sock");
                let journal1 = tmp.path().join("exit-1.journal");
                let job_id = JobId::new(21, 100 + run_idx as u64);

                let store = LocalDirStore::open(&image.blob_dir)
                    .map_err(|e| format!("open blob dir: {e}"))?;
                let env_vars = vec![
                    "PATH=/bench:/usr/local/bin:/usr/bin:/bin".to_owned(),
                    "CKPT_PTX=/bench/ckpt_kernel.ptx".to_owned(),
                ];
                let (spec_blob, _) = store
                    .put_cold_boot_spec(&ColdBootSpec {
                        image: image_blob,
                        argv: vec!["/bench/ckpt".into(), "hold".into(), mib.to_string()],
                        env: env_vars,
                        tty: false,
                        options: Default::default(),
                    })
                    .map_err(|e| format!("put cold boot spec: {e}"))?;

                let (manifest_id, target_pid, stop_ms) = {
                    let mut broker1 = spawn_gpuio_broker(broker, &broker1_sock)?;
                    let mut s1 = ControlWardenSession::spawn(
                        warden,
                        &control1_sock,
                        &image.blob_dir,
                        &journal1,
                        &broker1_sock,
                        driver_version,
                        gpu_spec,
                    )?;
                    s1.send(
                        &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                            job_id,
                            worker_id: 1,
                            attempt: Attempt(1),
                            epoch: PlacementEpoch(1),
                            spec_blob,
                            lease_deadline_ms: 120_000,
                        }),
                        1,
                    )?;
                    match s1.recv()? {
                        WardenControlMessage::Ready => {}
                        other => {
                            return Err(format!(
                                "source StartColdBoot expected Ready, got {other:?} (stderr: {})",
                                s1.stderr_summary()
                            ));
                        }
                    }
                    let (ready_line, _) =
                        s1.wait_stdout_line(|l| l.starts_with("READY "), Duration::from_secs(60))?;
                    let target_pid = parse_ready_pid(&ready_line)
                        .ok_or_else(|| format!("unparseable READY line: `{ready_line}`"))?;

                    let t0 = Instant::now();
                    s1.send(
                        &WardenControlMessage::Snapshot(WardenSnapshot {
                            epoch: PlacementEpoch(1),
                            mode: SnapshotMode::Stop,
                            parts: ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0),
                        }),
                        2,
                    )?;
                    let committed = match s1.recv()? {
                        WardenControlMessage::SnapshotCommitted(c) => c,
                        WardenControlMessage::Error { code, message } => {
                            return Err(format!(
                                "Stop GPU snapshot failed ({code}): {message} (stderr: {})",
                                s1.stderr_summary()
                            ));
                        }
                        other => return Err(format!("unexpected Stop snapshot reply: {other:?}")),
                    };
                    let stop_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    verify_committed_gpu_manifest(&store, &committed, gpu_spec)?;

                    s1.send(
                        &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
                        3,
                    )?;
                    let exit1 = s1.wait_exited()?;
                    if exit1.reason != ExitReason::Moved {
                        return Err(format!(
                            "source warden after Stop snapshot expected Moved, got {:?}",
                            exit1.reason
                        ));
                    }
                    s1.finish()?;
                    broker1.kill_and_wait();
                    eprintln!(
                        "gpu-snapshot [stop {mib}MiB run={run_idx}]: {ready_line} | committed={}B stop_ms={stop_ms:.2} | source exited Moved",
                        committed.bytes_written
                    );
                    (committed.manifest, target_pid, stop_ms)
                };

                // Restore into a brand-new warden with a brand-new broker on the same card.
                let broker2_sock = tmp.path().join("gpuio-2.sock");
                let control2_sock = tmp.path().join("control-2.sock");
                let journal2 = tmp.path().join("exit-2.journal");
                let mut broker2 = spawn_gpuio_broker(broker, &broker2_sock)?;
                let mut s2 = ControlWardenSession::spawn(
                    warden,
                    &control2_sock,
                    &image.blob_dir,
                    &journal2,
                    &broker2_sock,
                    driver_version,
                    gpu_spec,
                )?;

                let t1 = Instant::now();
                s2.send(
                    &WardenControlMessage::StartFromManifest(WardenStartFromManifest {
                        job_id,
                        worker_id: 2,
                        attempt: Attempt(2),
                        epoch: PlacementEpoch(2),
                        manifest: manifest_id,
                        spec_blob: BlobId::ZERO,
                        mode: SpawnMode::Resume,
                        lease_deadline_ms: 120_000,
                    }),
                    1,
                )?;
                match s2.recv()? {
                    WardenControlMessage::Ready => {}
                    WardenControlMessage::Error { code, message } => {
                        let reply_ms = t1.elapsed().as_millis();
                        s2.wait_resume_failure_lines();
                        return Err(format!(
                            "StartFromManifest restore failed ({code}): {message}, {reply_ms} ms after the request (stderr: {})",
                            s2.stderr_summary()
                        ));
                    }
                    other => {
                        return Err(format!(
                            "StartFromManifest expected Ready, got {other:?} (stderr: {})",
                            s2.stderr_summary()
                        ));
                    }
                }
                let restore_ms = t1.elapsed().as_secs_f64() * 1000.0;
                let helper_ms = s2.wait_helper_resume_ms(Duration::from_secs(2))?;
                let resume_read = s2.resume_read_line(Duration::from_millis(500));

                let state_line = check_guest_state_running(&mut s2, 2, target_pid)?;
                s2.write_stdin_line()?;
                let (verify_line, verify_prior) =
                    s2.wait_stdout_line(|l| l.starts_with("VERIFY "), Duration::from_secs(60))?;
                if !verify_line.starts_with("VERIFY ok mismatches=0") {
                    return Err(format!(
                        "restored target verification failed: `{verify_line}` (prior: {verify_prior:?})"
                    ));
                }
                let exit2 = s2.wait_exited()?;
                if exit2.reason != ExitReason::Exited || exit2.exit_code != 0 {
                    return Err(format!(
                        "restored warden expected Exited(0), got {:?} ({})",
                        exit2.reason, exit2.exit_code
                    ));
                }
                s2.finish()?;
                broker2.kill_and_wait();
                eprintln!(
                    "gpu-snapshot [restore {mib}MiB run={run_idx}]: restore_ms={restore_ms:.2} helper_resume_ms={helper_ms:.0} | {resume_read} | {state_line} | ptx=true | {verify_line}"
                );
                Ok((stop_ms, restore_ms, helper_ms))
            })();

            match res {
                Ok((stop_ms, restore_ms, helper_ms)) => {
                    stop_samples.push(stop_ms);
                    restore_samples.push(restore_ms);
                    helper_samples.push(helper_ms);
                }
                Err(e) => {
                    return StopRestoreRow {
                        vram_bytes,
                        stop_snapshot_ms: PercentileSummary::from_samples(&stop_samples),
                        restore_ms: PercentileSummary::from_samples(&restore_samples),
                        helper_resume_ms: PercentileSummary::from_samples(&helper_samples),
                        verified_mismatches_zero: false,
                        ptx_kernel_verified: false,
                        unavailable_reason: None,
                        error: Some(e),
                    };
                }
            }
        }

        StopRestoreRow {
            vram_bytes,
            stop_snapshot_ms: PercentileSummary::from_samples(&stop_samples),
            restore_ms: PercentileSummary::from_samples(&restore_samples),
            helper_resume_ms: PercentileSummary::from_samples(&helper_samples),
            verified_mismatches_zero: true,
            ptx_kernel_verified: true,
            unavailable_reason: None,
            error: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AssembledCtxError {
    Unavailable(String),
    BuildError(String),
}

fn assembled_ctx_live_row(vram_bytes: u64, err: &AssembledCtxError) -> LiveSnapshotResumeRow {
    let (unavailable_reason, error) = match err {
        AssembledCtxError::Unavailable(r) => (Some(r.clone()), None),
        AssembledCtxError::BuildError(e) => (None, Some(e.clone())),
    };
    LiveSnapshotResumeRow {
        vram_bytes,
        snapshot_pause_ms: None,
        source_kept_running: false,
        checkpoint_count: 0,
        unavailable_reason,
        error,
    }
}

fn assembled_ctx_stop_restore_row(vram_bytes: u64, err: &AssembledCtxError) -> StopRestoreRow {
    let (unavailable_reason, error) = match err {
        AssembledCtxError::Unavailable(r) => (Some(r.clone()), None),
        AssembledCtxError::BuildError(e) => (None, Some(e.clone())),
    };
    StopRestoreRow {
        vram_bytes,
        stop_snapshot_ms: None,
        restore_ms: None,
        helper_resume_ms: None,
        verified_mismatches_zero: false,
        ptx_kernel_verified: false,
        unavailable_reason,
        error,
    }
}

fn assembled_ctx_uvm_result(err: &AssembledCtxError) -> UvmPreLockRefusalResult {
    let (unavailable_reason, error) = match err {
        AssembledCtxError::Unavailable(r) => (Some(r.clone()), None),
        AssembledCtxError::BuildError(e) => (None, Some(e.clone())),
    };
    UvmPreLockRefusalResult {
        refused: false,
        refusal_latency_ms: None,
        sandbox_unaffected: false,
        refusal_reason: String::new(),
        unavailable_reason,
        error,
    }
}

fn validate_control_uvm_refusal_message(message: &str) -> Result<(), String> {
    if message.starts_with("NotCheckpointable:") {
        Ok(())
    } else {
        Err(format!(
            "managed snapshot expected warden NotCheckpointable: refusal, got: `{message}`"
        ))
    }
}

fn run_control_uvm_refusal(
    warden: &Path,
    broker: &Path,
    image: &AssembledGuestImage,
    driver_version: &str,
    gpu_spec: &str,
) -> UvmPreLockRefusalResult {
    #[cfg(not(unix))]
    {
        let _ = (warden, broker, image, driver_version, gpu_spec);
        return UvmPreLockRefusalResult {
            refused: false,
            refusal_latency_ms: None,
            sandbox_unaffected: false,
            refusal_reason: String::new(),
            unavailable_reason: Some("control-socket UVM refusal requires Unix".to_owned()),
            error: None,
        };
    }

    #[cfg(unix)]
    {
        let res: Result<(f64, String), String> = (|| {
            let image_blob = parse_blob_id_hex(&image.image_id)?;
            let tmp = TempDirGuard::new("rvisor-gpu-snap-uvm")?;
            let broker_sock = tmp.path().join("gpuio.sock");
            let control_sock = tmp.path().join("control.sock");
            let journal = tmp.path().join("exit.journal");
            let mut broker_guard = spawn_gpuio_broker(broker, &broker_sock)?;

            let store =
                LocalDirStore::open(&image.blob_dir).map_err(|e| format!("open blob dir: {e}"))?;
            let (spec_blob, _) = store
                .put_cold_boot_spec(&ColdBootSpec {
                    image: image_blob,
                    argv: vec![
                        "/bench/ckpt".into(),
                        "hold".into(),
                        "64".into(),
                        "managed".into(),
                    ],
                    env: vec!["PATH=/bench:/usr/local/bin:/usr/bin:/bin".to_owned()],
                    tty: false,
                    options: Default::default(),
                })
                .map_err(|e| format!("put cold boot spec: {e}"))?;

            let mut session = ControlWardenSession::spawn(
                warden,
                &control_sock,
                &image.blob_dir,
                &journal,
                &broker_sock,
                driver_version,
                gpu_spec,
            )?;

            session.send(
                &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                    job_id: JobId::new(22, 1),
                    worker_id: 1,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    spec_blob,
                    lease_deadline_ms: 120_000,
                }),
                1,
            )?;
            match session.recv()? {
                WardenControlMessage::Ready => {}
                other => {
                    return Err(format!(
                        "managed StartColdBoot expected Ready, got {other:?} (stderr: {})",
                        session.stderr_summary()
                    ));
                }
            }
            let (ready_line, _) =
                session.wait_stdout_line(|l| l.starts_with("READY "), Duration::from_secs(60))?;
            let target_pid = parse_ready_pid(&ready_line)
                .ok_or_else(|| format!("unparseable READY line: `{ready_line}`"))?;

            let t0 = Instant::now();
            session.send(
                &WardenControlMessage::Snapshot(WardenSnapshot {
                    epoch: PlacementEpoch(1),
                    mode: SnapshotMode::Fork,
                    parts: ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0),
                }),
                2,
            )?;
            let refusal_reason = match session.recv()? {
                WardenControlMessage::Error { message, .. } => {
                    validate_control_uvm_refusal_message(&message)?;
                    message
                }
                WardenControlMessage::SnapshotCommitted(c) => {
                    return Err(format!(
                        "managed-memory snapshot unexpectedly committed ({c:?})"
                    ));
                }
                other => return Err(format!("unexpected reply to managed snapshot: {other:?}")),
            };
            let refusal_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let state_line = check_guest_state_running(&mut session, 3, target_pid)?;
            session.write_stdin_line()?;
            let (verify_line, verify_prior) =
                session.wait_stdout_line(|l| l.starts_with("VERIFY "), Duration::from_secs(60))?;
            if !verify_line.starts_with("VERIFY ok mismatches=0") {
                return Err(format!(
                    "managed target verification failed after refusal (refusal={refusal_reason:?}, state={state_line:?}): `{verify_line}` (prior: {verify_prior:?})"
                ));
            }
            let exit = session.wait_exited()?;
            if exit.reason != ExitReason::Exited || exit.exit_code != 0 {
                return Err(format!(
                    "managed target expected Exited(0) after refusal, got {:?} ({})",
                    exit.reason, exit.exit_code
                ));
            }
            session.finish()?;
            broker_guard.kill_and_wait();
            eprintln!(
                "gpu-snapshot [managed]: {ready_line} | refused ({refusal_ms:.2}ms): {refusal_reason} | {state_line} | {verify_line}"
            );
            Ok((refusal_ms, refusal_reason))
        })();

        match res {
            Ok((ms, reason)) => UvmPreLockRefusalResult {
                refused: true,
                refusal_latency_ms: Some(ms),
                sandbox_unaffected: true,
                refusal_reason: reason,
                unavailable_reason: None,
                error: None,
            },
            Err(e) => UvmPreLockRefusalResult {
                refused: false,
                refusal_latency_ms: None,
                sandbox_unaffected: false,
                refusal_reason: String::new(),
                unavailable_reason: None,
                error: Some(e),
            },
        }
    }
}

/// Parsed telemetry emitted by the `live_snapshot_resume` probe.
#[derive(Clone, Debug, PartialEq)]
struct LiveSnapshotTelemetry {
    snapshot_pause_ms: f64,
    source_kept_running: bool,
    checkpoint_count: u64,
}

/// Parsed telemetry emitted by the `uuid_remap_clone` probe.
#[derive(Clone, Debug, PartialEq)]
struct UuidRemapCloneTelemetry {
    clone_start_and_serve_ms: f64,
    uuid_remapped: bool,
}

/// Parsed telemetry emitted by the `uvm_pre_lock_refusal` probe.
#[derive(Clone, Debug, PartialEq)]
struct UvmRefusalTelemetry {
    refused: bool,
    refusal_latency_ms: f64,
    lock_call_count: u64,
    sandbox_unaffected: bool,
    refusal_reason: String,
}

/// Parsed telemetry emitted by the `zero_checkpoint_handover` probe.
#[derive(Clone, Debug, PartialEq)]
struct HandoverTelemetry {
    handover_pause_ms: f64,
    checkpoint_count: u64,
    broker_epoch_before: u64,
    broker_epoch_after: u64,
    uvm_active: bool,
    guest_kept_running: bool,
}

fn parse_live_snapshot_telemetry(
    text: &str,
    fallback_elapsed_ms: f64,
) -> Result<LiveSnapshotTelemetry, String> {
    let snapshot_pause_ms = match opt_kv_f64_strict(text, "snapshot_pause_ms")? {
        Some(v) => v,
        None => match opt_kv_f64_strict(text, "snapshot_ms")? {
            Some(v) => v,
            None => fallback_elapsed_ms,
        },
    };
    let source_kept_running = req_kv_bool(text, "source_kept_running")?;
    let checkpoint_count = req_kv_u64(text, "checkpoint_count")?;
    Ok(LiveSnapshotTelemetry {
        snapshot_pause_ms,
        source_kept_running,
        checkpoint_count,
    })
}

fn parse_uuid_remap_clone_telemetry(
    text: &str,
    fallback_elapsed_ms: f64,
) -> Result<UuidRemapCloneTelemetry, String> {
    let clone_start_and_serve_ms = match opt_kv_f64_strict(text, "clone_start_and_serve_ms")? {
        Some(v) => v,
        None => match opt_kv_f64_strict(text, "restore_ms")? {
            Some(v) => v,
            None => fallback_elapsed_ms,
        },
    };
    let uuid_remapped = req_kv_bool(text, "uuid_remapped")?;
    Ok(UuidRemapCloneTelemetry {
        clone_start_and_serve_ms,
        uuid_remapped,
    })
}

fn parse_uvm_refusal_telemetry(
    text: &str,
    fallback_elapsed_ms: f64,
) -> Result<UvmRefusalTelemetry, String> {
    let refused = req_kv_bool(text, "refused")?;
    let refusal_latency_ms =
        opt_kv_f64_strict(text, "refusal_latency_ms")?.unwrap_or(fallback_elapsed_ms);
    let lock_call_count = req_kv_u64(text, "lock_call_count")?;
    let sandbox_unaffected = req_kv_bool(text, "sandbox_unaffected")?;
    let refusal_reason = req_kv_str(text, "refusal_reason")?;
    Ok(UvmRefusalTelemetry {
        refused,
        refusal_latency_ms,
        lock_call_count,
        sandbox_unaffected,
        refusal_reason,
    })
}

fn parse_handover_telemetry(
    text: &str,
    fallback_elapsed_ms: f64,
) -> Result<HandoverTelemetry, String> {
    let handover_pause_ms =
        opt_kv_f64_strict(text, "handover_pause_ms")?.unwrap_or(fallback_elapsed_ms);
    let checkpoint_count = req_kv_u64(text, "checkpoint_count")?;
    let broker_epoch_before = req_kv_u64(text, "broker_epoch_before")?;
    let broker_epoch_after = req_kv_u64(text, "broker_epoch_after")?;
    let uvm_active = req_kv_bool(text, "uvm_active")?;
    let guest_kept_running = req_kv_bool(text, "guest_kept_running")?;
    Ok(HandoverTelemetry {
        handover_pause_ms,
        checkpoint_count,
        broker_epoch_before,
        broker_epoch_after,
        uvm_active,
        guest_kept_running,
    })
}

fn run_native_live_snapshot_row(
    warden: &Path,
    broker: &Path,
    cuda_probe: &Path,
    driver_version: &str,
    gpu_spec: &str,
    vram_bytes: u64,
    runs: usize,
) -> LiveSnapshotResumeRow {
    let tmp = match TempDirGuard::new("rvisor-gpu-snap-live") {
        Ok(t) => t,
        Err(e) => {
            return LiveSnapshotResumeRow {
                vram_bytes,
                snapshot_pause_ms: None,
                source_kept_running: false,
                checkpoint_count: 0,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };
    let sock = tmp.path().join("gpuio.sock");
    let _broker_guard = match spawn_gpuio_broker(broker, &sock) {
        Ok(g) => g,
        Err(e) => {
            return LiveSnapshotResumeRow {
                vram_bytes,
                snapshot_pause_ms: None,
                source_kept_running: false,
                checkpoint_count: 0,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };

    let mut samples = Vec::with_capacity(runs);
    let mut source_kept_running = true;
    let mut checkpoint_count = 0u64;

    for _run_idx in 0..runs {
        let probe_args = vec![
            "--vram-bytes".to_owned(),
            vram_bytes.to_string(),
            "--live-snapshot".to_owned(),
        ];
        let argv =
            build_warden_gpu_run_args(&sock, driver_version, gpu_spec, cuda_probe, &probe_args);
        let mut cmd = Command::new(warden);
        cmd.args(&argv);
        match run_command_with_timeout(cmd, SCENARIO_TIMEOUT) {
            Ok((stdout, stderr, elapsed)) => {
                let combined = format!("{stdout}\n{stderr}");
                match parse_live_snapshot_telemetry(&combined, elapsed.as_secs_f64() * 1000.0) {
                    Ok(t) => {
                        samples.push(t.snapshot_pause_ms);
                        source_kept_running = source_kept_running && t.source_kept_running;
                        checkpoint_count = checkpoint_count.saturating_add(t.checkpoint_count);
                    }
                    Err(e) => {
                        return LiveSnapshotResumeRow {
                            vram_bytes,
                            snapshot_pause_ms: PercentileSummary::from_samples(&samples),
                            source_kept_running: false,
                            checkpoint_count,
                            unavailable_reason: None,
                            error: Some(e),
                        };
                    }
                }
            }
            Err(e) => {
                return LiveSnapshotResumeRow {
                    vram_bytes,
                    snapshot_pause_ms: PercentileSummary::from_samples(&samples),
                    source_kept_running: false,
                    checkpoint_count,
                    unavailable_reason: None,
                    error: Some(format!("native live_snapshot_resume failed: {e}")),
                };
            }
        }
    }

    LiveSnapshotResumeRow {
        vram_bytes,
        snapshot_pause_ms: PercentileSummary::from_samples(&samples),
        source_kept_running,
        checkpoint_count,
        unavailable_reason: None,
        error: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_native_uuid_remap_clone_row(
    warden: &Path,
    broker: &Path,
    cuda_probe: &Path,
    driver_version: &str,
    gpu_spec: &str,
    src_uuid: &str,
    dst_uuid: &str,
    vram_bytes: u64,
    runs: usize,
) -> UuidRemapCloneRow {
    let tmp = match TempDirGuard::new("rvisor-gpu-snap-clone") {
        Ok(t) => t,
        Err(e) => {
            return UuidRemapCloneRow {
                vram_bytes,
                clone_start_and_serve_ms: None,
                source_gpu_uuid: Some(src_uuid.to_owned()),
                target_gpu_uuid: Some(dst_uuid.to_owned()),
                uuid_remapped: false,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };
    let sock = tmp.path().join("gpuio.sock");
    let _broker_guard = match spawn_gpuio_broker(broker, &sock) {
        Ok(g) => g,
        Err(e) => {
            return UuidRemapCloneRow {
                vram_bytes,
                clone_start_and_serve_ms: None,
                source_gpu_uuid: Some(src_uuid.to_owned()),
                target_gpu_uuid: Some(dst_uuid.to_owned()),
                uuid_remapped: false,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };

    let mut samples = Vec::with_capacity(runs);
    let mut uuid_remapped = true;

    for _run_idx in 0..runs {
        let probe_args = vec![
            "--vram-bytes".to_owned(),
            vram_bytes.to_string(),
            "--clone-serve".to_owned(),
        ];
        let argv =
            build_warden_gpu_run_args(&sock, driver_version, gpu_spec, cuda_probe, &probe_args);
        let mut cmd = Command::new(warden);
        cmd.args(&argv);
        match run_command_with_timeout(cmd, SCENARIO_TIMEOUT) {
            Ok((stdout, stderr, elapsed)) => {
                let combined = format!("{stdout}\n{stderr}");
                match parse_uuid_remap_clone_telemetry(&combined, elapsed.as_secs_f64() * 1000.0) {
                    Ok(t) => {
                        samples.push(t.clone_start_and_serve_ms);
                        uuid_remapped = uuid_remapped && t.uuid_remapped;
                    }
                    Err(e) => {
                        return UuidRemapCloneRow {
                            vram_bytes,
                            clone_start_and_serve_ms: PercentileSummary::from_samples(&samples),
                            source_gpu_uuid: Some(src_uuid.to_owned()),
                            target_gpu_uuid: Some(dst_uuid.to_owned()),
                            uuid_remapped: false,
                            unavailable_reason: None,
                            error: Some(e),
                        };
                    }
                }
            }
            Err(e) => {
                return UuidRemapCloneRow {
                    vram_bytes,
                    clone_start_and_serve_ms: PercentileSummary::from_samples(&samples),
                    source_gpu_uuid: Some(src_uuid.to_owned()),
                    target_gpu_uuid: Some(dst_uuid.to_owned()),
                    uuid_remapped: false,
                    unavailable_reason: None,
                    error: Some(format!("native uuid_remap_clone failed: {e}")),
                };
            }
        }
    }

    UuidRemapCloneRow {
        vram_bytes,
        clone_start_and_serve_ms: PercentileSummary::from_samples(&samples),
        source_gpu_uuid: Some(src_uuid.to_owned()),
        target_gpu_uuid: Some(dst_uuid.to_owned()),
        uuid_remapped,
        unavailable_reason: None,
        error: None,
    }
}

fn run_native_uvm_refusal(
    warden: &Path,
    broker: &Path,
    uvm_probe: &Path,
    driver_version: &str,
    gpu_spec: &str,
) -> UvmPreLockRefusalResult {
    let tmp = match TempDirGuard::new("rvisor-gpu-snap-uvm") {
        Ok(t) => t,
        Err(e) => {
            return UvmPreLockRefusalResult {
                refused: false,
                refusal_latency_ms: None,
                sandbox_unaffected: false,
                refusal_reason: String::new(),
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };
    let sock = tmp.path().join("gpuio.sock");
    let _broker_guard = match spawn_gpuio_broker(broker, &sock) {
        Ok(g) => g,
        Err(e) => {
            return UvmPreLockRefusalResult {
                refused: false,
                refusal_latency_ms: None,
                sandbox_unaffected: false,
                refusal_reason: String::new(),
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };

    let probe_args = vec!["--expect-pre-lock-refusal".to_owned()];
    let argv = build_warden_gpu_run_args(&sock, driver_version, gpu_spec, uvm_probe, &probe_args);
    let mut cmd = Command::new(warden);
    cmd.args(&argv);

    match run_command_with_timeout(cmd, SCENARIO_TIMEOUT) {
        Ok((stdout, stderr, elapsed)) => {
            let combined = format!("{stdout}\n{stderr}");
            match parse_uvm_refusal_telemetry(&combined, elapsed.as_secs_f64() * 1000.0) {
                Ok(t) => {
                    let error = if t.lock_call_count != 0 {
                        Some(format!(
                            "expected 0 cuCheckpointProcessLock calls before refusal, got {}",
                            t.lock_call_count
                        ))
                    } else {
                        None
                    };
                    UvmPreLockRefusalResult {
                        refused: t.refused,
                        refusal_latency_ms: Some(t.refusal_latency_ms),
                        sandbox_unaffected: t.sandbox_unaffected,
                        refusal_reason: t.refusal_reason,
                        unavailable_reason: None,
                        error,
                    }
                }
                Err(e) => UvmPreLockRefusalResult {
                    refused: false,
                    refusal_latency_ms: None,
                    sandbox_unaffected: false,
                    refusal_reason: String::new(),
                    unavailable_reason: None,
                    error: Some(e),
                },
            }
        }
        Err(e) => UvmPreLockRefusalResult {
            refused: false,
            refusal_latency_ms: None,
            sandbox_unaffected: false,
            refusal_reason: String::new(),
            unavailable_reason: None,
            error: Some(format!("native uvm_pre_lock_refusal failed: {e}")),
        },
    }
}

fn run_native_zero_checkpoint_handover(
    warden: &Path,
    broker: &Path,
    uvm_probe: &Path,
    driver_version: &str,
    gpu_spec: &str,
    runs: usize,
) -> ZeroCheckpointHandoverResult {
    let tmp = match TempDirGuard::new("rvisor-gpu-snap-handover") {
        Ok(t) => t,
        Err(e) => {
            return ZeroCheckpointHandoverResult {
                handover_pause_ms: None,
                checkpoint_count: 0,
                broker_epoch_before: 0,
                broker_epoch_after: 0,
                uvm_active: false,
                guest_kept_running: false,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };
    let sock = tmp.path().join("gpuio.sock");
    let _broker_guard = match spawn_gpuio_broker(broker, &sock) {
        Ok(g) => g,
        Err(e) => {
            return ZeroCheckpointHandoverResult {
                handover_pause_ms: None,
                checkpoint_count: 0,
                broker_epoch_before: 0,
                broker_epoch_after: 0,
                uvm_active: false,
                guest_kept_running: false,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };

    let mut samples = Vec::with_capacity(runs);
    let mut checkpoint_count = 0u64;
    let mut broker_epoch_before = 0u64;
    let mut broker_epoch_after = 0u64;
    let mut uvm_active = true;
    let mut guest_kept_running = true;

    for run_idx in 0..runs {
        let probe_args = vec!["--handover-zero-checkpoint".to_owned()];
        let argv =
            build_warden_gpu_run_args(&sock, driver_version, gpu_spec, uvm_probe, &probe_args);
        let mut cmd = Command::new(warden);
        cmd.args(&argv);
        match run_command_with_timeout(cmd, SCENARIO_TIMEOUT) {
            Ok((stdout, stderr, elapsed)) => {
                let combined = format!("{stdout}\n{stderr}");
                match parse_handover_telemetry(&combined, elapsed.as_secs_f64() * 1000.0) {
                    Ok(t) => {
                        samples.push(t.handover_pause_ms);
                        checkpoint_count = checkpoint_count.saturating_add(t.checkpoint_count);
                        if run_idx == 0 {
                            broker_epoch_before = t.broker_epoch_before;
                        }
                        broker_epoch_after = t.broker_epoch_after;
                        uvm_active = uvm_active && t.uvm_active;
                        guest_kept_running = guest_kept_running && t.guest_kept_running;
                    }
                    Err(e) => {
                        return ZeroCheckpointHandoverResult {
                            handover_pause_ms: PercentileSummary::from_samples(&samples),
                            checkpoint_count,
                            broker_epoch_before,
                            broker_epoch_after,
                            uvm_active: false,
                            guest_kept_running: false,
                            unavailable_reason: None,
                            error: Some(e),
                        };
                    }
                }
            }
            Err(e) => {
                return ZeroCheckpointHandoverResult {
                    handover_pause_ms: PercentileSummary::from_samples(&samples),
                    checkpoint_count,
                    broker_epoch_before,
                    broker_epoch_after,
                    uvm_active: false,
                    guest_kept_running: false,
                    unavailable_reason: None,
                    error: Some(format!("native zero_checkpoint_handover failed: {e}")),
                };
            }
        }
    }

    ZeroCheckpointHandoverResult {
        handover_pause_ms: PercentileSummary::from_samples(&samples),
        checkpoint_count,
        broker_epoch_before,
        broker_epoch_after,
        uvm_active,
        guest_kept_running,
        unavailable_reason: None,
        error: None,
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn format_percentile_cell(p: Option<&PercentileSummary>) -> String {
    match p {
        Some(s) => format!("{:.2} / {:.2} / {:.2} ms", s.p50, s.p95, s.max),
        None => "N/A".to_owned(),
    }
}

fn opt_percentile_to_json(p: Option<&PercentileSummary>) -> String {
    match p {
        None => "null".to_owned(),
        Some(s) => {
            let samples: Vec<String> = s.samples.iter().map(|v| format!("{v:.3}")).collect();
            format!(
                "{{\"p50\":{:.3},\"p95\":{:.3},\"max\":{:.3},\"samples\":[{}]}}",
                s.p50,
                s.p95,
                s.max,
                samples.join(",")
            )
        }
    }
}

fn reject_unknown_fields(obj: &JsonObj, ctx: &str, allowed: &[&str]) -> Result<(), String> {
    for key in obj.0.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unknown JSON field `{key}` in {ctx}"));
        }
    }
    Ok(())
}

fn opt_percentile_from_json(val: &JsonVal) -> Result<Option<PercentileSummary>, String> {
    match val {
        JsonVal::Null => Ok(None),
        v => {
            let obj = v.as_object("percentile summary")?;
            reject_unknown_fields(obj, "percentile summary", &["p50", "p95", "max", "samples"])?;
            let p50 = obj.req_f64("p50")?;
            let p95 = obj.req_f64("p95")?;
            let max = obj.req_f64("max")?;
            let mut samples = Vec::new();
            for item in obj.req_array("samples")? {
                samples.push(item.as_f64("sample")?);
            }
            Ok(Some(PercentileSummary {
                p50,
                p95,
                max,
                samples,
            }))
        }
    }
}

pub(crate) fn read_kernel_release() -> String {
    if let Ok(s) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "unknown".to_owned()
}

pub(crate) fn read_nvidia_driver_version() -> Option<String> {
    let raw = fs::read_to_string("/sys/module/nvidia/version").ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(crate) fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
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
        if let Some(parent) = dir.parent() {
            let cand2 = parent.join(name);
            if cand2.is_file() {
                return Some(cand2);
            }
        }
    }
    None
}

fn detect_libcuda_so_1() -> bool {
    const CANDIDATES: &[&str] = &[
        "/usr/lib/x86_64-linux-gnu/libcuda.so.1",
        "/usr/lib/aarch64-linux-gnu/libcuda.so.1",
        "/usr/lib64/libcuda.so.1",
        "/usr/lib/libcuda.so.1",
    ];
    if CANDIDATES.iter().any(|p| Path::new(p).is_file()) {
        return true;
    }
    if let Ok(out) = Command::new("ldconfig")
        .arg("-p")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        && out.status.success()
    {
        return String::from_utf8_lossy(&out.stdout).contains("libcuda.so.1");
    }
    false
}

fn opt_kv_f64_strict(text: &str, key: &str) -> Result<Option<f64>, String> {
    let prefix = format!("{key}=");
    for tok in text.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(&prefix) {
            let num = rest.trim_end_matches([',', ';']);
            return match num.parse::<f64>() {
                Ok(v) if v.is_finite() && v >= 0.0 => Ok(Some(v)),
                _ => Err(format!("missing/invalid probe telemetry key `{key}`")),
            };
        }
    }
    Ok(None)
}

fn req_kv_u64(text: &str, key: &str) -> Result<u64, String> {
    let prefix = format!("{key}=");
    for tok in text.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(&prefix) {
            let digits = rest.trim_end_matches([',', ';']);
            return digits
                .parse::<u64>()
                .map_err(|_| format!("missing/invalid probe telemetry key `{key}`"));
        }
    }
    Err(format!("missing/invalid probe telemetry key `{key}`"))
}

fn req_kv_bool(text: &str, key: &str) -> Result<bool, String> {
    let prefix = format!("{key}=");
    for tok in text.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(&prefix) {
            let val = rest.trim_end_matches([',', ';']);
            return match val.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => Ok(true),
                "false" | "0" | "no" => Ok(false),
                _ => Err(format!("missing/invalid probe telemetry key `{key}`")),
            };
        }
    }
    Err(format!("missing/invalid probe telemetry key `{key}`"))
}

fn req_kv_str(text: &str, key: &str) -> Result<String, String> {
    let prefix = format!("{key}=");
    for line in text.lines() {
        if let Some(idx) = line.find(&prefix) {
            let val = line[idx + prefix.len()..].trim();
            if !val.is_empty() {
                return Ok(val.to_owned());
            }
            return Err(format!("missing/invalid probe telemetry key `{key}`"));
        }
    }
    Err(format!("missing/invalid probe telemetry key `{key}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_that_arrives_after_the_call_is_found_and_a_missing_one_times_out() {
        let lines = Arc::new(Mutex::new(vec!["noise".to_owned()]));
        let late = Arc::clone(&lines);
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            late.lock().unwrap().push("  key: value".to_owned());
        });
        assert_eq!(
            wait_for_line(&lines, "key: ", Duration::from_secs(10)).as_deref(),
            Some("value")
        );
        writer.join().unwrap();
        let start = Instant::now();
        assert_eq!(
            wait_for_line(&lines, "absent", Duration::from_millis(30)),
            None
        );
        assert!(start.elapsed() >= Duration::from_millis(30));
    }

    #[test]
    fn config_validation_and_vram_size_parsing() {
        let cfg = GpuSnapshotConfig::default();
        assert_eq!(cfg.runs, 3);
        assert_eq!(cfg.vram_sizes, DEFAULT_VRAM_SIZES_BYTES);
        assert!(cfg.validate().is_ok());

        let parsed = GpuSnapshotConfig::parse_vram_sizes("64MiB, 256MiB, 1GiB").unwrap();
        assert_eq!(parsed, DEFAULT_VRAM_SIZES_BYTES);
        assert!(GpuSnapshotConfig::parse_vram_sizes("").is_err());
        assert!(GpuSnapshotConfig::parse_vram_sizes("0MiB").is_err());
        assert!(GpuSnapshotConfig::parse_vram_sizes("500B").is_err());

        let bad = GpuSnapshotConfig {
            runs: 0,
            ..GpuSnapshotConfig::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn parse_nvidia_smi_csv_and_identical_pair_detection() {
        let csv = "\
0, NVIDIA H100 80GB HBM3, GPU-11111111-2222-3333-4444-555555555555, 00000000:00:04.0, 81559, 580.95.05
1, NVIDIA H100 80GB HBM3, GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee, 00000000:00:05.0, 81559, 580.95.05
";
        let gpus = parse_nvidia_smi_csv(csv);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].index, 0);
        assert_eq!(gpus[0].name, "NVIDIA H100 80GB HBM3");
        assert_eq!(gpus[0].pci_bus_id, "0000:00:04.0");
        assert_eq!(gpus[0].memory_total_mib, 81559);
        assert_eq!(parse_driver_major(&gpus[0].driver_version), Some(580));
        assert_eq!(gpus[1].pci_bus_id, "0000:00:05.0");

        let probe = HostGpuProbe {
            gpus,
            driver_version: Some("580.95.05".to_owned()),
            driver_major: Some(580),
            cuda_checkpoint_bin: None,
            libcuda_present: true,
            warden_bin: None,
            gpuio_broker_bin: None,
            missing_prerequisites: Vec::new(),
        };
        assert!(probe.supports_cuda_checkpoint());
        let pair = probe.identical_gpu_pair(&[]).unwrap();
        assert_eq!(pair.0, "GPU-11111111-2222-3333-4444-555555555555");
        assert_eq!(pair.1, "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");

        let unknown = "GPU-00000000-0000-0000-0000-000000000000".to_owned();
        assert_eq!(probe.check_requested(&[]), Ok(()));
        assert_eq!(
            probe.check_requested(&[pair.0.clone(), pair.1.clone()]),
            Ok(())
        );
        let second = probe
            .check_requested(&[pair.0.clone(), unknown.clone()])
            .unwrap_err();
        assert!(
            second.contains(&unknown) && second.contains(&pair.1),
            "{second}"
        );
        assert!(probe.check_requested(&[unknown.clone(), pair.0]).is_err());
        let no_card = HostGpuProbe {
            gpus: Vec::new(),
            ..probe
        };
        assert_eq!(no_card.check_requested(&[unknown]), Ok(()));
    }

    #[test]
    fn warden_cli_argv_matches_warden_contract_and_never_combines_snapshot_roundtrip() {
        let gpu0 = ProbedNvidiaGpu {
            index: 0,
            name: "NVIDIA H100 80GB HBM3".to_owned(),
            uuid: "GPU-11111111-2222-3333-4444-555555555555".to_owned(),
            pci_bus_id: "00000000:01:04.0".to_owned(),
            memory_total_mib: 81559,
            driver_version: "580.95.05".to_owned(),
        };
        let gpu1 = ProbedNvidiaGpu {
            index: 1,
            name: "NVIDIA H100 80GB HBM3".to_owned(),
            uuid: "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
            pci_bus_id: "0000:02:05.0".to_owned(),
            memory_total_mib: 81559,
            driver_version: "580.95.05".to_owned(),
        };

        let live_spec =
            format_nvidia_gpu_spec(&gpu0, &gpu0.uuid, DEFAULT_GUEST_PCI).expect("live spec");
        assert_eq!(
            live_spec,
            "minor=0,id=0x104,uuid=GPU-11111111-2222-3333-4444-555555555555,pci=0000:01:04.0,guest-uuid=GPU-11111111-2222-3333-4444-555555555555,guest-pci=0000:00:00.0"
        );

        let clone_spec =
            format_nvidia_gpu_spec(&gpu1, &gpu0.uuid, DEFAULT_GUEST_PCI).expect("clone spec");
        assert_eq!(
            clone_spec,
            "minor=1,id=0x205,uuid=GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee,pci=0000:02:05.0,guest-uuid=GPU-11111111-2222-3333-4444-555555555555,guest-pci=0000:00:00.0"
        );

        let argv = build_warden_gpu_run_args(
            Path::new("/tmp/gpuio.sock"),
            "580.95.05",
            &clone_spec,
            Path::new("/opt/cuda_probe"),
            &[
                "--vram-bytes".to_owned(),
                "67108864".to_owned(),
                "--clone-serve".to_owned(),
            ],
        );
        assert_eq!(
            argv,
            vec![
                "--gpu-broker",
                "/tmp/gpuio.sock",
                "--nvidia-driver",
                "580.95.05",
                "--nvidia-gpu",
                clone_spec.as_str(),
                "--run",
                "/opt/cuda_probe",
                "--",
                "--vram-bytes",
                "67108864",
                "--clone-serve",
            ]
        );
        assert!(!argv.iter().any(|a| a.starts_with("--snapshot-roundtrip")));
    }

    #[test]
    fn missing_or_invalid_probe_telemetry_keys_error_and_fail_invariants() {
        // Scenario 1: live_snapshot_resume
        assert!(
            parse_live_snapshot_telemetry("snapshot_pause_ms=12.5 checkpoint_count=1", 10.0)
                .unwrap_err()
                .contains("source_kept_running")
        );
        assert!(
            parse_live_snapshot_telemetry("source_kept_running=true", 10.0)
                .unwrap_err()
                .contains("checkpoint_count")
        );
        assert!(
            parse_live_snapshot_telemetry("source_kept_running=maybe checkpoint_count=1", 10.0)
                .unwrap_err()
                .contains("source_kept_running")
        );
        let ok_live = parse_live_snapshot_telemetry(
            "snapshot_pause_ms=14.2 source_kept_running=true checkpoint_count=1",
            10.0,
        )
        .expect("valid live telemetry");
        assert!(ok_live.source_kept_running);
        assert_eq!(ok_live.checkpoint_count, 1);

        // Scenario 2: uuid_remap_clone
        assert!(
            parse_uuid_remap_clone_telemetry("clone_start_and_serve_ms=20.0", 10.0)
                .unwrap_err()
                .contains("uuid_remapped")
        );
        assert!(
            parse_uuid_remap_clone_telemetry("uuid_remapped=notabool", 10.0)
                .unwrap_err()
                .contains("uuid_remapped")
        );
        let ok_clone = parse_uuid_remap_clone_telemetry(
            "clone_start_and_serve_ms=18.5 uuid_remapped=true",
            10.0,
        )
        .expect("valid clone telemetry");
        assert!(ok_clone.uuid_remapped);

        // Scenario 3: uvm_pre_lock_refusal
        assert!(
            parse_uvm_refusal_telemetry(
                "refused=true sandbox_unaffected=true refusal_reason=UVM active",
                1.0
            )
            .unwrap_err()
            .contains("lock_call_count")
        );
        assert!(
            parse_uvm_refusal_telemetry(
                "refused=true lock_call_count=0 sandbox_unaffected=true",
                1.0
            )
            .unwrap_err()
            .contains("refusal_reason")
        );
        let ok_uvm = parse_uvm_refusal_telemetry(
            "refused=true refusal_latency_ms=0.12 lock_call_count=0 sandbox_unaffected=true\nrefusal_reason=UVM memory active",
            1.0,
        )
        .expect("valid uvm telemetry");
        assert!(ok_uvm.refused);
        assert_eq!(ok_uvm.lock_call_count, 0);

        // Scenario 4: zero_checkpoint_handover
        for (missing_key, sample) in [
            (
                "checkpoint_count",
                "broker_epoch_before=1 broker_epoch_after=2 uvm_active=true guest_kept_running=true",
            ),
            (
                "broker_epoch_before",
                "checkpoint_count=0 broker_epoch_after=2 uvm_active=true guest_kept_running=true",
            ),
            (
                "broker_epoch_after",
                "checkpoint_count=0 broker_epoch_before=1 uvm_active=true guest_kept_running=true",
            ),
            (
                "uvm_active",
                "checkpoint_count=0 broker_epoch_before=1 broker_epoch_after=2 guest_kept_running=true",
            ),
            (
                "guest_kept_running",
                "checkpoint_count=0 broker_epoch_before=1 broker_epoch_after=2 uvm_active=true",
            ),
        ] {
            let err = parse_handover_telemetry(sample, 1.0).unwrap_err();
            assert!(
                err.contains(missing_key),
                "expected error mentioning `{missing_key}`, got `{err}`"
            );
        }

        // Verify a report carrying a telemetry error fails `validate_invariants()`.
        let cfg = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![64 * 1024 * 1024],
            runs: 1,
            ..GpuSnapshotConfig::default()
        };
        let mut report = run_gpu_snapshot_scoreboard(&cfg).expect("self-test");
        report.live_snapshot_resume[0].error =
            Some("missing/invalid probe telemetry key `source_kept_running`".to_owned());
        assert!(report.has_errors());
        let errs = report.validate_invariants().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("runtime error")));
        let table = report.render_table();
        assert!(table.contains("ERROR: missing/invalid probe telemetry key `source_kept_running`"));
        let roundtrip = GpuSnapshotReport::from_json(&report.to_json()).expect("roundtrip error");
        assert_eq!(
            roundtrip.live_snapshot_resume[0].error.as_deref(),
            Some("missing/invalid probe telemetry key `source_kept_running`")
        );
    }

    #[test]
    fn compare_handles_zero_baseline_and_non_finite_floats() {
        let cfg = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![64 * 1024 * 1024],
            runs: 2,
            ..GpuSnapshotConfig::default()
        };
        let mut baseline = run_gpu_snapshot_scoreboard(&cfg).expect("baseline");
        let mut current = baseline.clone();

        // base_ms == 0.0 -> cur_ms > 0.0 must be flagged as a regression.
        baseline.live_snapshot_resume[0]
            .snapshot_pause_ms
            .as_mut()
            .unwrap()
            .p50 = 0.0;
        current.live_snapshot_resume[0]
            .snapshot_pause_ms
            .as_mut()
            .unwrap()
            .p50 = 5.0;
        let cmp = compare_gpu_snapshot_reports(&current, &baseline, 15.0);
        assert!(!cmp.passed());
        assert!(cmp.regressions.iter().any(|r| r.contains("+inf%")));

        // Non-finite latency must be rejected as a regression.
        let mut nan_cur = baseline.clone();
        nan_cur
            .zero_checkpoint_handover
            .handover_pause_ms
            .as_mut()
            .unwrap()
            .p50 = f64::NAN;
        let cmp_nan = compare_gpu_snapshot_reports(&nan_cur, &baseline, 15.0);
        assert!(!cmp_nan.passed());
        assert!(cmp_nan.regressions.iter().any(|r| r.contains("non-finite")));

        // Non-finite JSON literal (1e400 -> f64::INFINITY) must fail parsing.
        let bad_json = baseline.to_json().replace("0.085", "1e400");
        let parse_err = GpuSnapshotReport::from_json(&bad_json).unwrap_err();
        assert!(parse_err.contains("non-finite"), "got: {parse_err}");
    }

    #[test]
    fn self_test_runs_and_roundtrips_json_and_comparison() {
        let cfg = GpuSnapshotConfig {
            self_test: true,
            runs: 3,
            ..GpuSnapshotConfig::default()
        };
        let report = run_gpu_snapshot_scoreboard(&cfg).expect("self-test should pass");
        assert_eq!(report.mode, "self-test");
        assert!(report.invariants_passed);
        assert!(!report.has_unavailable());
        assert_eq!(report.live_snapshot_resume.len(), 3);
        assert_eq!(report.uuid_remap_clone.len(), 3);
        assert!(report.uvm_pre_lock_refusal.refused);
        assert!(report.uvm_pre_lock_refusal.sandbox_unaffected);
        assert_eq!(report.zero_checkpoint_handover.checkpoint_count, 0);
        assert!(
            report.zero_checkpoint_handover.broker_epoch_after
                > report.zero_checkpoint_handover.broker_epoch_before
        );

        let json = report.to_json();
        let parsed = GpuSnapshotReport::from_json(&json).expect("parse json");
        assert_eq!(parsed.live_snapshot_resume.len(), 3);
        assert_eq!(parsed.uuid_remap_clone.len(), 3);
        assert!(parsed.uvm_pre_lock_refusal.refused);
        assert_eq!(parsed.zero_checkpoint_handover.checkpoint_count, 0);

        let cmp = compare_gpu_snapshot_reports(&report, &parsed, 15.0);
        assert!(cmp.passed());
        assert_eq!(cmp.compared_metrics, 16); // 3 live + 9 stop/restore/helper + 3 clone + 1 handover
    }

    #[test]
    fn baseline_comparison_detects_pause_stop_restore_and_clone_regressions() {
        let cfg = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![64 * 1024 * 1024],
            runs: 3,
            ..GpuSnapshotConfig::default()
        };
        let baseline = run_gpu_snapshot_scoreboard(&cfg).expect("baseline");
        let mut current = baseline.clone();
        current.live_snapshot_resume[0]
            .snapshot_pause_ms
            .as_mut()
            .unwrap()
            .p50 *= 1.30;
        current.stop_and_restore[0]
            .stop_snapshot_ms
            .as_mut()
            .unwrap()
            .p50 *= 1.30;
        current.stop_and_restore[0].restore_ms.as_mut().unwrap().p50 *= 1.30;
        current.uuid_remap_clone[0]
            .clone_start_and_serve_ms
            .as_mut()
            .unwrap()
            .p50 *= 1.25;

        let cmp = compare_gpu_snapshot_reports(&current, &baseline, 15.0);
        assert!(!cmp.passed());
        assert_eq!(cmp.regressions.len(), 4);
        assert!(cmp.summary.contains("[REGRESSION]"));
    }

    #[test]
    fn assembled_ctx_error_distinguishes_unavailable_from_build_error() {
        let cfg = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![64 * 1024 * 1024],
            runs: 1,
            ..GpuSnapshotConfig::default()
        };
        let base = run_gpu_snapshot_scoreboard(&cfg).expect("self-test report");

        let unavail = AssembledCtxError::Unavailable("no helper binary".to_owned());
        let mut unavail_report = base.clone();
        unavail_report.live_snapshot_resume =
            vec![assembled_ctx_live_row(64 * 1024 * 1024, &unavail)];
        unavail_report.stop_and_restore =
            vec![assembled_ctx_stop_restore_row(64 * 1024 * 1024, &unavail)];
        unavail_report.uvm_pre_lock_refusal = assembled_ctx_uvm_result(&unavail);
        assert!(unavail_report.has_unavailable());
        assert!(!unavail_report.has_errors());
        assert!(unavail_report.validate_invariants().is_ok());

        let build_err = AssembledCtxError::BuildError("cc ckpt.c failed".to_owned());
        let mut build_err_report = base;
        build_err_report.live_snapshot_resume =
            vec![assembled_ctx_live_row(64 * 1024 * 1024, &build_err)];
        build_err_report.stop_and_restore =
            vec![assembled_ctx_stop_restore_row(64 * 1024 * 1024, &build_err)];
        build_err_report.uvm_pre_lock_refusal = assembled_ctx_uvm_result(&build_err);
        assert!(!build_err_report.has_unavailable());
        assert!(build_err_report.has_errors());
        let errs = build_err_report
            .validate_invariants()
            .expect_err("build errors must fail invariants even with --allow-unavailable");
        assert!(errs.len() >= 3, "expected errors on all 3 rows: {errs:?}");
    }

    #[test]
    fn control_uvm_refusal_requires_warden_not_checkpointable_prefix() {
        assert!(
            validate_control_uvm_refusal_message(
                "NotCheckpointable: sandbox has active UVM memory"
            )
            .is_ok()
        );
        let err = validate_control_uvm_refusal_message(
            "rvisor-gpu-checkpoint quiesce failed: process is not checkpointable",
        )
        .expect_err("helper-side refusal must fail");
        assert!(err.contains("NotCheckpointable:"), "got: {err}");
    }

    #[test]
    fn native_mode_without_prerequisites_marks_unavailable_truthfully() {
        let cfg = GpuSnapshotConfig {
            vram_sizes: vec![64 * 1024 * 1024],
            runs: 2,
            warden: Some(PathBuf::from("/nonexistent/rvisor-warden")),
            gpuio_broker: Some(PathBuf::from("/nonexistent/rvisor-warden-gpuio")),
            cuda_probe: Some(PathBuf::from("/nonexistent/cuda_probe")),
            uvm_probe: Some(PathBuf::from("/nonexistent/uvm_probe")),
            allow_unavailable: true,
            self_test: false,
            ..GpuSnapshotConfig::default()
        };
        let report = run_gpu_snapshot_scoreboard(&cfg).expect("native unavailable report");
        assert_eq!(report.mode, "native");
        assert!(report.has_unavailable());
        assert!(report.live_snapshot_resume[0].snapshot_pause_ms.is_none());
        assert!(report.live_snapshot_resume[0].unavailable_reason.is_some());
        assert!(report.uuid_remap_clone[0].unavailable_reason.is_some());
        assert!(report.uvm_pre_lock_refusal.unavailable_reason.is_some());
        assert!(report.zero_checkpoint_handover.unavailable_reason.is_some());

        let table = report.render_table();
        assert!(table.contains("N/A"));
        let json = report.to_json();
        let roundtrip = GpuSnapshotReport::from_json(&json).expect("roundtrip unavailable json");
        assert!(roundtrip.has_unavailable());
    }

    #[test]
    fn helper_resume_line_is_parsed_once_and_strictly() {
        let l = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<String>>();
        let good = "rvisor-warden: GPU checkpoint resume took 1234 ms";
        assert_eq!(parse_helper_resume_ms(&l(&["noise", good])), Ok(1234.0));
        assert!(
            parse_helper_resume_ms(&l(&["noise"]))
                .unwrap_err()
                .starts_with("missing")
        );
        assert!(
            parse_helper_resume_ms(&l(&[good, good]))
                .unwrap_err()
                .contains("found multiple")
        );
        for bad in [
            "rvisor-warden: GPU checkpoint resume took 12.5 ms",
            "rvisor-warden: GPU checkpoint resume took  ms",
            "rvisor-warden: GPU checkpoint resume took 12 s",
        ] {
            assert!(parse_helper_resume_ms(&l(&[bad])).is_err(), "{bad}");
        }
    }

    #[test]
    fn helper_resume_is_required_bounded_by_restore_and_in_the_json() {
        let cfg = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![64 * 1024 * 1024],
            runs: 1,
            ..GpuSnapshotConfig::default()
        };
        let base = run_gpu_snapshot_scoreboard(&cfg).expect("self-test report");
        base.validate_invariants().expect("self-test invariants");
        assert!(
            base.render_table()
                .contains("helper_resume_ms (p50 / p95 / max)")
        );
        let stop_row = |r: &GpuSnapshotReport| -> String {
            r.render_table()
                .lines()
                .find(|l| l.starts_with("| 64 MiB |") && l.matches('|').count() == 8)
                .expect("stop_and_restore 64 MiB row")
                .to_owned()
        };
        let has_err = |r: &GpuSnapshotReport, what: &str| {
            r.validate_invariants()
                .unwrap_err()
                .iter()
                .any(|e| e.contains(what))
        };
        assert!(stop_row(&base).ends_with("| PASS |"));

        let mut missing = base.clone();
        missing.stop_and_restore[0].helper_resume_ms = None;
        assert!(has_err(&missing, "missing helper_resume_ms"));
        assert!(!stop_row(&missing).ends_with("| PASS |"));

        let mut above = base.clone();
        let restore_p50 = above.stop_and_restore[0].restore_ms.as_ref().unwrap().p50;
        above.stop_and_restore[0].helper_resume_ms =
            PercentileSummary::from_samples(&[restore_p50 + 1.0]);
        assert!(has_err(&above, "exceeds restore_ms"));
        assert!(!stop_row(&above).ends_with("| PASS |"));

        let json = base.to_json();
        assert!(GpuSnapshotReport::from_json(&json).is_ok());
        let without = json.replacen("\"helper_resume_ms\":", "\"helper_resume_gone\":", 1);
        assert_ne!(without, json);
        assert!(GpuSnapshotReport::from_json(&without).is_err());
    }

    #[test]
    fn stop_restore_ptx_and_timing_invariants_and_ptx_build_error() {
        let ptx_err = build_ckpt_probe_and_ptx(
            || Ok(PathBuf::from("/tmp/ckpt")),
            || Err("nvcc not found".to_owned()),
        )
        .unwrap_err();
        assert_eq!(
            ptx_err,
            AssembledCtxError::BuildError("nvcc not found".to_owned())
        );

        let cfg = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![64 * 1024 * 1024],
            runs: 1,
            ..GpuSnapshotConfig::default()
        };
        let base = run_gpu_snapshot_scoreboard(&cfg).expect("self-test report");

        let stop_row_line = |report: &GpuSnapshotReport| -> String {
            report
                .render_table()
                .lines()
                .find(|l| l.starts_with("| 64 MiB |") && l.matches('|').count() == 8)
                .expect("stop_and_restore 64 MiB row")
                .to_owned()
        };
        assert!(stop_row_line(&base).ends_with("| PASS |"));

        let mut no_ptx = base.clone();
        no_ptx.stop_and_restore[0].ptx_kernel_verified = false;
        let errs = no_ptx.validate_invariants().unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("ptx_kernel_verified")),
            "got: {errs:?}"
        );
        let line = stop_row_line(&no_ptx);
        assert!(!line.contains("PASS"), "row must not render PASS: {line}");
        assert!(line.ends_with("| FAIL |"), "row must render FAIL: {line}");

        let mut no_stop_ms = base.clone();
        no_stop_ms.stop_and_restore[0].stop_snapshot_ms = None;
        let errs = no_stop_ms.validate_invariants().unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("stop_snapshot_ms")),
            "got: {errs:?}"
        );
        let line = stop_row_line(&no_stop_ms);
        assert!(!line.contains("PASS"), "row must not render PASS: {line}");

        let mut no_restore_ms = base;
        no_restore_ms.stop_and_restore[0].restore_ms = None;
        let errs = no_restore_ms.validate_invariants().unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("restore_ms")),
            "got: {errs:?}"
        );
        let line = stop_row_line(&no_restore_ms);
        assert!(!line.contains("PASS"), "row must not render PASS: {line}");
    }

    #[test]
    fn verify_committed_gpu_manifest_checks_gpu_image_and_bytes_written() {
        use rvisor_blob::{IndexEnvelope, MemoryStore};
        use rvisor_warden_gpu::nvidia::GpuUuid;
        use rvisor_warden_gpu::object_tree::RmObjectTreeSnapshot;
        use rvisor_warden_gpu::snapshot::{
            CheckpointStorageMode, GpuHardwareSpec, GpuSnapshotState,
        };

        let store = MemoryStore::new();
        let image = GpuSnapshotImage {
            hardware: GpuHardwareSpec {
                model_name: "NVIDIA L40S".to_owned(),
                pci_vendor_id: 0x10DE,
                pci_device_id: 0x26B9,
                driver_version: "580.95.05".to_owned(),
                slice_profile: None,
                gpu_uuids: vec![GpuUuid([0x11; 16])],
            },
            state: GpuSnapshotState {
                headroom_bytes: 0,
                tracked_vram_bytes: 0,
                guest_ram_checkpoint_bytes: 0,
                spilled_bytes: 0,
                spill_window_bytes: None,
                storage_mode: CheckpointStorageMode::GuestRam,
                gate_armed: false,
                parked_tasks: Vec::new(),
                object_tree: RmObjectTreeSnapshot::default(),
            },
            cuda_processes: Vec::new(),
            pinned_extents: Vec::new(),
            custom_storage_extents: Vec::new(),
        };
        let (gpu_blob, _) = store.put_data(&image.to_bytes()).unwrap();
        let (manifest_id, _) = store
            .put_index(&IndexEnvelope::new(
                IndexKind::Manifest,
                vec![gpu_blob],
                b"manifest-payload".to_vec(),
            ))
            .unwrap();

        let gpu_parts = ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0);
        let ok_committed = WardenSnapshotCommitted {
            manifest: manifest_id,
            captured_parts: gpu_parts,
            bytes_written: 4096,
        };
        let host =
            "minor=0,id=0x100,uuid=GPU-22222222-2222-2222-2222-222222222222,pci=0000:00:1e.0";
        let spec = format!(
            "{host},guest-uuid=GPU-11111111-1111-1111-1111-111111111111,guest-pci=0000:00:04.0"
        );
        let spec = spec.as_str();
        verify_committed_gpu_manifest(&store, &ok_committed, spec).unwrap();
        let unmapped =
            "minor=0,id=0x100,uuid=GPU-11111111-1111-1111-1111-111111111111,pci=0000:00:1e.0";
        verify_committed_gpu_manifest(&store, &ok_committed, unmapped).unwrap();

        // The image carries the UUID the guest sees: the host card's own UUID is not it.
        for other in [
            host.to_owned(),
            format!("{unmapped},guest-uuid=GPU-33333333-3333-3333-3333-333333333333"),
        ] {
            let err = verify_committed_gpu_manifest(&store, &ok_committed, &other).unwrap_err();
            assert!(
                err.contains("not for the UUID this run's guest sees"),
                "{err}"
            );
        }

        // Manifest without a GPU snapshot image blob must fail.
        let (other_blob, _) = store.put_data(b"not-a-gpu-image").unwrap();
        let (no_gpu_manifest, _) = store
            .put_index(&IndexEnvelope::new(
                IndexKind::Manifest,
                vec![other_blob],
                b"manifest-payload".to_vec(),
            ))
            .unwrap();
        let err = verify_committed_gpu_manifest(
            &store,
            &WardenSnapshotCommitted {
                manifest: no_gpu_manifest,
                captured_parts: gpu_parts,
                bytes_written: 4096,
            },
            spec,
        )
        .unwrap_err();
        assert!(err.contains("no GPU snapshot image"), "got: {err}");

        // bytes_written == 0 must fail.
        let err = verify_committed_gpu_manifest(
            &store,
            &WardenSnapshotCommitted {
                manifest: manifest_id,
                captured_parts: gpu_parts,
                bytes_written: 0,
            },
            spec,
        )
        .unwrap_err();
        assert!(err.contains("bytes_written == 0"), "got: {err}");

        // Missing SnapshotParts::GPU must fail.
        let err = verify_committed_gpu_manifest(
            &store,
            &WardenSnapshotCommitted {
                manifest: manifest_id,
                captured_parts: ProtoParts::FS_AND_MEMORY,
                bytes_written: 4096,
            },
            spec,
        )
        .unwrap_err();
        assert!(err.contains("SnapshotParts::GPU"), "got: {err}");

        // Non-Manifest index kind must fail.
        let (spec_id, _) = store
            .put_index(&IndexEnvelope::new(
                IndexKind::Spec,
                vec![gpu_blob],
                b"spec".to_vec(),
            ))
            .unwrap();
        let err = verify_committed_gpu_manifest(
            &store,
            &WardenSnapshotCommitted {
                manifest: spec_id,
                captured_parts: gpu_parts,
                bytes_written: 4096,
            },
            spec,
        )
        .unwrap_err();
        assert!(err.contains("IndexKind::Manifest"), "got: {err}");

        // Corrupt RVGS blob must fail.
        let (corrupt_blob, _) = store.put_data(b"RVGS\xff\xff").unwrap();
        let (corrupt_manifest, _) = store
            .put_index(&IndexEnvelope::new(
                IndexKind::Manifest,
                vec![corrupt_blob],
                b"manifest".to_vec(),
            ))
            .unwrap();
        let err = verify_committed_gpu_manifest(
            &store,
            &WardenSnapshotCommitted {
                manifest: corrupt_manifest,
                captured_parts: gpu_parts,
                bytes_written: 4096,
            },
            spec,
        )
        .unwrap_err();
        assert!(err.contains("corrupt GPU snapshot image"), "got: {err}");
    }

    #[test]
    fn compare_fails_on_missing_row_na_row_and_zero_overlap() {
        let cfg = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![64 * 1024 * 1024, 256 * 1024 * 1024],
            runs: 2,
            ..GpuSnapshotConfig::default()
        };
        let baseline = run_gpu_snapshot_scoreboard(&cfg).expect("baseline");

        // 1. Missing row in current report must fail.
        let mut missing_row = baseline.clone();
        missing_row.stop_and_restore.pop();
        let cmp_missing = compare_gpu_snapshot_reports(&missing_row, &baseline, 15.0);
        assert!(!cmp_missing.passed());
        assert!(
            cmp_missing
                .regressions
                .iter()
                .any(|r| r.contains("stop_and_restore[256 MiB]") && r.contains("missing")),
            "got: {:?}",
            cmp_missing.regressions
        );

        // 2. N/A row in current report where baseline was measured must fail.
        let mut na_row = baseline.clone();
        na_row.live_snapshot_resume[1].snapshot_pause_ms = None;
        na_row.live_snapshot_resume[1].unavailable_reason = Some("unavailable".to_owned());
        let cmp_na = compare_gpu_snapshot_reports(&na_row, &baseline, 15.0);
        assert!(!cmp_na.passed());
        assert!(
            cmp_na
                .regressions
                .iter()
                .any(|r| r.contains("live_snapshot_resume[256 MiB]") && r.contains("N/A")),
            "got: {:?}",
            cmp_na.regressions
        );

        // 3. Zero overlap between non-empty baseline and current must fail.
        let cfg_64 = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![64 * 1024 * 1024],
            runs: 2,
            ..GpuSnapshotConfig::default()
        };
        let cfg_256 = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![256 * 1024 * 1024],
            runs: 2,
            ..GpuSnapshotConfig::default()
        };
        let mut base_64 = run_gpu_snapshot_scoreboard(&cfg_64).expect("base 64");
        base_64.zero_checkpoint_handover.handover_pause_ms = None;
        let mut cur_256 = run_gpu_snapshot_scoreboard(&cfg_256).expect("cur 256");
        cur_256.zero_checkpoint_handover.handover_pause_ms = None;
        let cmp_zero = compare_gpu_snapshot_reports(&cur_256, &base_64, 15.0);
        assert_eq!(cmp_zero.compared_metrics, 0);
        assert!(!cmp_zero.passed());
        assert!(
            cmp_zero
                .regressions
                .iter()
                .any(|r| r.contains("no overlapping")),
            "got: {:?}",
            cmp_zero.regressions
        );

        // 4. All-N/A non-empty baseline vs all-N/A current must also fail (no vacuous pass).
        let mut all_na = base_64;
        all_na.live_snapshot_resume[0].snapshot_pause_ms = None;
        all_na.stop_and_restore[0].stop_snapshot_ms = None;
        all_na.stop_and_restore[0].restore_ms = None;
        all_na.stop_and_restore[0].helper_resume_ms = None;
        all_na.uuid_remap_clone[0].clone_start_and_serve_ms = None;
        let cmp_all_na = compare_gpu_snapshot_reports(&all_na, &all_na, 15.0);
        assert_eq!(cmp_all_na.compared_metrics, 0);
        assert!(!cmp_all_na.passed());
    }

    #[test]
    fn from_json_rejects_legacy_lock_call_count_and_missing_stop_and_restore() {
        let cfg = GpuSnapshotConfig {
            self_test: true,
            vram_sizes: vec![64 * 1024 * 1024],
            runs: 1,
            ..GpuSnapshotConfig::default()
        };
        let json = run_gpu_snapshot_scoreboard(&cfg)
            .expect("self-test")
            .to_json();

        // Legacy `lock_call_count` inside `uvm_pre_lock_refusal` must be rejected.
        let with_lock_count = json.replacen(
            "\"uvm_pre_lock_refusal\":{",
            "\"uvm_pre_lock_refusal\":{\"lock_call_count\":0,",
            1,
        );
        assert_ne!(with_lock_count, json);
        let err = GpuSnapshotReport::from_json(&with_lock_count).unwrap_err();
        assert!(err.contains("lock_call_count"), "got: {err}");

        // Legacy baseline omitting `stop_and_restore` must be rejected.
        let start = json.find("\"stop_and_restore\":").unwrap();
        let next = json[start..].find(",\"uuid_remap_clone\":").unwrap() + start + 1;
        let without_stop = format!("{}{}", &json[..start], &json[next..]);
        let err = GpuSnapshotReport::from_json(&without_stop).unwrap_err();
        assert!(err.contains("stop_and_restore"), "got: {err}");
    }

    #[test]
    fn select_host_gpu_defaults_to_first_selects_named_and_errors_on_unknown_uuid() {
        let gpus = vec![
            DiscoveredGpu {
                minor: 0,
                host_gpu_id: 0x100,
                host_uuid: "GPU-11111111-2222-3333-4444-555555555555".to_owned(),
                pci: "0000:01:00.0".to_owned(),
                pci_vendor_id: Some(0x10de),
                pci_device_id: Some(0x2330),
                model: "NVIDIA H100 80GB HBM3".to_owned(),
            },
            DiscoveredGpu {
                minor: 1,
                host_gpu_id: 0x200,
                host_uuid: "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
                pci: "0000:02:00.0".to_owned(),
                pci_vendor_id: Some(0x10de),
                pci_device_id: Some(0x26b9),
                model: "NVIDIA L40S".to_owned(),
            },
        ];

        // Default selects first GPU with its pci-id.
        let first = select_host_gpu(&gpus, None).expect("default gpu");
        assert_eq!(first.minor, 0);
        let first_spec = first.to_warden_gpu_spec();
        assert!(first_spec.contains("uuid=GPU-11111111-2222-3333-4444-555555555555"));
        assert!(first_spec.contains("pci-id=10de:2330"));

        // Named UUID selects the matching GPU with its pci-id.
        let second =
            select_host_gpu(&gpus, Some("GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")).unwrap();
        assert_eq!(second.minor, 1);
        let second_spec = second.to_warden_gpu_spec();
        assert!(second_spec.contains("uuid=GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        assert!(second_spec.contains("pci-id=10de:26b9"));

        // Unknown UUID returns an error naming the requested UUID and every discovered UUID.
        let err =
            select_host_gpu(&gpus, Some("GPU-deadbeef-0000-0000-0000-000000000000")).unwrap_err();
        assert!(err.contains("GPU-deadbeef-0000-0000-0000-000000000000"));
        assert!(err.contains("GPU-11111111-2222-3333-4444-555555555555"));
        assert!(err.contains("GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
    }
}
