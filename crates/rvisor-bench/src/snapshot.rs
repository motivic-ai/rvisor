//! Three-column snapshot size-scaling and multi-clone memory density scoreboard
//! (`native` | `runsc` | `rvisor`, Package S7).
//!
//! Measures the exact same freestanding static probe (`probe snapshot <pages> <naps>`)
//! in the same invocation across:
//! 1. **Part A — Snapshot & Restore Scaling by Dirty Memory Size (`--sizes`):**
//!    - `native`: N/A (native host process has no sandbox snapshot).
//!    - `runsc`: rootless `unshare -Urm` OCI `checkpoint` + `restore --background=true --detach`.
//!    - `rvisor`: `rvisor-warden --run <probe> --snapshot-roundtrip <blob-dir> -- snapshot <pages> <naps>`.
//! 2. **Part B — Multi-Clone Density (`--clones`, `--density-size`):**
//!    Unique host PSS and `Private_Dirty` across `N` concurrent live clones:
//!    - `native`: `N` concurrent `probe snapshot` host processes.
//!    - `runsc`: 1 template checkpointed once into a shared read-only `--image-path` dir,
//!      then `N` concurrent `runsc restore --background=true --detach` containers
//!      (empirically verified: `runsc` shares a single read-only checkpoint dir across
//!      concurrent restores using distinct container IDs and bundle dirs).
//!    - `rvisor`: 1 ephemeral real control plane (`scheduler` + `api` + `worker` + `warden`),
//!      1 template sandbox snapshotted once (`mode=stop`), then `N` concurrent `mode=clone`
//!      sandboxes from that `manifest_digest`, sampling the exact descendant `rvisor-warden`
//!      process trees of this plane's own `rvisor-worker` PID plus `rvisor-worker` PSS separately.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore, hex_encode};

use crate::drain::{
    escape_json, extract_json_f64, extract_json_object, extract_json_u64, percentile, write_atomic,
};
use crate::runtime::{
    ProbeArtifact, RuntimeBenchConfig, parse_kv_f64, prepare_probe_binary, probe_runsc_version,
    resolve_runsc_bin, run_cmd_capture, runsc_checkpoint_restore_samples_with_timeout,
    runsc_oci_config,
};

const PAGE_SIZE: u64 = 4096;
/// 1200 x 50 ms = 60 s: long enough for all concurrent clones to stay alive while sampled;
/// every process/sandbox is reaped immediately by RAII guards after measurement.
const SNAPSHOT_NAPS: u64 = 1200;
const STEP_TIMEOUT: Duration = Duration::from_secs(30);

/// Parse a human byte size string (case-insensitive `k`/`kb`/`kib`, `m`/`mb`/`mib`,
/// `g`/`gb`/`gib`, or bare bytes / `b`) into bytes.
///
/// Rejects zero, overflow, invalid syntax, and values that are not a positive multiple
/// of 4096 bytes (4 KiB page size).
pub fn parse_byte_size(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty byte size".to_owned());
    }
    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    if split_idx == 0 {
        return Err(format!(
            "invalid byte size `{raw}`: expected leading digits"
        ));
    }
    let num_part = &trimmed[..split_idx];
    let suffix = trimmed[split_idx..].trim().to_ascii_lowercase();
    let base: u64 = num_part
        .parse()
        .map_err(|e| format!("invalid byte size `{raw}`: {e}"))?;
    let mult: u64 = match suffix.as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        other => {
            return Err(format!(
                "invalid byte size suffix `{other}` in `{raw}` (expected b, k/kb/kib, m/mb/mib, g/gb/gib)"
            ));
        }
    };
    let bytes = base
        .checked_mul(mult)
        .ok_or_else(|| format!("byte size `{raw}` overflows u64"))?;
    if bytes == 0 {
        return Err(format!("byte size `{raw}` must be > 0"));
    }
    if !bytes.is_multiple_of(PAGE_SIZE) {
        return Err(format!(
            "byte size `{raw}` ({bytes} B) must be a positive multiple of {PAGE_SIZE} B (4 KiB)"
        ));
    }
    Ok(bytes)
}

/// Format a byte count into a concise human label (e.g. `4 MiB`, `16 MiB`, `1 GiB`).
pub fn format_byte_size(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes.is_multiple_of(GIB) {
        format!("{} GiB", bytes / GIB)
    } else if bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Configuration for the 3-column snapshot scaling & density scoreboard (`rvisor-bench snapshot`).
#[derive(Clone, Debug)]
pub struct SnapshotBenchConfig {
    /// Dirty memory sizes in bytes for Part A (each a positive multiple of 4 KiB).
    pub sizes: Vec<u64>,
    /// Concurrent clone counts for Part B density.
    pub clones: Vec<usize>,
    /// Dirty memory size in bytes per clone for Part B density.
    pub density_size: u64,
    /// Skip Part B (multi-clone density).
    pub skip_density: bool,
    /// `RVISOR_PLATFORM` for rvisor wardens (default `"systrap"` on x86-64, `"auto"` on arm64/other).
    pub platform: String,
    /// Path to `runsc` binary (auto-detected from PATH if None).
    pub runsc_bin: Option<PathBuf>,
    /// `runsc --platform=<name>` (default `"systrap"`).
    pub runsc_platform: String,
    /// Skip `runsc` column.
    pub skip_runsc: bool,
    /// Skip `rvisor` column.
    pub skip_rvisor: bool,
    /// Optional explicit path to `rvisor-warden` binary.
    pub warden_bin: Option<PathBuf>,
    /// Optional directory holding `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-worker`, `rvisor-warden`.
    pub bin_dir: Option<PathBuf>,
    /// Optional prebuilt static probe binary.
    pub probe_bin: Option<PathBuf>,
}

impl Default for SnapshotBenchConfig {
    fn default() -> Self {
        Self {
            sizes: vec![4 * 1024 * 1024, 64 * 1024 * 1024, 256 * 1024 * 1024],
            clones: vec![1, 4, 8],
            density_size: 16 * 1024 * 1024,
            skip_density: false,
            platform: if cfg!(target_arch = "x86_64") {
                "systrap"
            } else {
                "auto"
            }
            .to_owned(),
            runsc_bin: None,
            runsc_platform: "systrap".to_owned(),
            skip_runsc: false,
            skip_rvisor: false,
            warden_bin: None,
            bin_dir: None,
            probe_bin: None,
        }
    }
}

/// Part A `runsc` scaling measurement for one dirty memory size.
#[derive(Clone, Debug, PartialEq)]
pub struct RunscScalingSample {
    pub checkpoint_ms: f64,
    pub checkpoint_kib: u64,
    pub restore_ms: f64,
}

/// Part A `rvisor` scaling measurement for one dirty memory size.
#[derive(Clone, Debug, PartialEq)]
pub struct RvisorScalingSample {
    pub snapshot_ms: f64,
    pub stw_ms: f64,
    pub restore_ms: f64,
    pub data_kib: u64,
}

/// One row of Part A (Snapshot & Restore Scaling by Dirty Memory Size).
#[derive(Clone, Debug, PartialEq)]
pub struct ScalingRow {
    pub size_bytes: u64,
    pub pages: usize,
    pub native_note: String,
    pub runsc: Result<RunscScalingSample, String>,
    pub rvisor: Result<RvisorScalingSample, String>,
}

/// One column measurement of Part B (Multi-Clone Density) for a given clone count `N`.
#[derive(Clone, Debug, PartialEq)]
pub struct DensityColumnSample {
    pub total_pss_kib: u64,
    pub avg_pss_per_clone_kib: f64,
    pub private_dirty_kib: u64,
    pub latency_p50_ms: f64,
    pub latency_max_ms: f64,
    pub proc_count: usize,
    pub used_pss: bool,
    /// Separately measured `rvisor-worker` single-process PSS (KiB), set only for the `rvisor` column.
    pub worker_pss_kib: Option<u64>,
    pub note: Option<String>,
}

/// One row of Part B (Multi-Clone Density) for a clone count `N`.
#[derive(Clone, Debug, PartialEq)]
pub struct DensityRow {
    pub clones: usize,
    pub size_bytes: u64,
    pub pages: usize,
    pub native: Result<DensityColumnSample, String>,
    pub runsc: Result<DensityColumnSample, String>,
    pub rvisor: Result<DensityColumnSample, String>,
}

/// Full 3-column snapshot scaling & multi-clone density scoreboard report.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotBenchReport {
    pub binary_version: String,
    pub host_os: &'static str,
    pub host_arch: &'static str,
    pub host_cpus: usize,
    pub workload_kind: String,
    pub runsc_release: Option<String>,
    pub runsc_platform: String,
    pub rvisor_platform: String,
    pub density_size_bytes: u64,
    pub scaling: Vec<ScalingRow>,
    pub density: Vec<DensityRow>,
}

impl SnapshotBenchReport {
    /// Format clean Markdown tables with explicit metadata header.
    pub fn format_table(&self) -> String {
        let mut out = String::new();
        let runsc_hdr = match &self.runsc_release {
            Some(rel) => format!("runsc ({rel}, --platform={})", self.runsc_platform),
            None => format!("runsc (--platform={})", self.runsc_platform),
        };
        let rvisor_hdr = format!("rvisor (RVISOR_PLATFORM={})", self.rvisor_platform);
        let _ = writeln!(
            out,
            "=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ==="
        );
        let _ = writeln!(
            out,
            "host: {}/{} ({} CPUs) | binary_version: {} | workload: {} | {} | {}\n",
            self.host_os,
            self.host_arch,
            self.host_cpus,
            self.binary_version,
            self.workload_kind,
            runsc_hdr,
            rvisor_hdr
        );

        let _ = writeln!(
            out,
            "### Part A: Snapshot & Restore Scaling by Dirty Memory Size\n"
        );
        let _ = writeln!(
            out,
            "| Dirty Size | native (host) | {runsc_hdr} | {rvisor_hdr} |"
        );
        let _ = writeln!(out, "|---|---|---|---|");
        for row in &self.scaling {
            let size_lbl = format!("{} ({} pages)", format_byte_size(row.size_bytes), row.pages);
            let runsc_cell = match &row.runsc {
                Ok(s) => format!(
                    "ckpt {:.2} ms, restore {:.2} ms, img {} KiB",
                    s.checkpoint_ms, s.restore_ms, s.checkpoint_kib
                ),
                Err(e) => format!("({e})"),
            };
            let rvisor_cell = match &row.rvisor {
                Ok(s) => format!(
                    "snap {:.2} ms (stw {:.2} ms), lazy restore {:.2} ms, data {} KiB",
                    s.snapshot_ms, s.stw_ms, s.restore_ms, s.data_kib
                ),
                Err(e) => format!("({e})"),
            };
            let _ = writeln!(
                out,
                "| {size_lbl} | ({}) | {runsc_cell} | {rvisor_cell} |",
                row.native_note
            );
        }

        if !self.density.is_empty() {
            let _ = writeln!(
                out,
                "\n### Part B: Multi-Clone Density ({} dirty per clone, live concurrent host PSS)\n",
                format_byte_size(self.density_size_bytes)
            );
            let _ = writeln!(
                out,
                "| Clones (N) | native (host) | {runsc_hdr} | {rvisor_hdr} |"
            );
            let _ = writeln!(out, "|---|---|---|---|");
            for row in &self.density {
                let fmt_col = |res: &Result<DensityColumnSample, String>,
                               is_rvisor: bool|
                 -> String {
                    match res {
                        Ok(s) => {
                            let mut txt = format!(
                                "total {} KiB ({:.1} KiB/clone), priv_dirty {} KiB, lat p50/max {:.2}/{:.2} ms, procs={}",
                                s.total_pss_kib,
                                s.avg_pss_per_clone_kib,
                                s.private_dirty_kib,
                                s.latency_p50_ms,
                                s.latency_max_ms,
                                s.proc_count
                            );
                            if !s.used_pss {
                                txt.push_str(" [VmRSS fallback]");
                            }
                            if is_rvisor && let Some(w) = s.worker_pss_kib {
                                let _ = write!(txt, "; worker_pss={w} KiB");
                            }
                            if let Some(ref note) = s.note {
                                let _ = write!(txt, "; {note}");
                            }
                            txt
                        }
                        Err(e) => format!("({e})"),
                    }
                };
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} |",
                    row.clones,
                    fmt_col(&row.native, false),
                    fmt_col(&row.runsc, false),
                    fmt_col(&row.rvisor, true),
                );
            }
        }
        out
    }

    /// Emit compact JSON report (compatible with `--save` / `--compare`).
    pub fn format_json(&self) -> String {
        let rel_json = match &self.runsc_release {
            Some(r) => format!("\"{}\"", escape_json(r)),
            None => "null".to_owned(),
        };
        let mut scaling_entries = Vec::with_capacity(self.scaling.len());
        for row in &self.scaling {
            let runsc_json = match &row.runsc {
                Ok(s) => format!(
                    "{{\"status\":\"measured\",\"checkpoint_ms\":{:.3},\"checkpoint_kib\":{},\"restore_ms\":{:.3}}}",
                    s.checkpoint_ms, s.checkpoint_kib, s.restore_ms
                ),
                Err(e) => format!("{{\"status\":\"empty\",\"reason\":\"{}\"}}", escape_json(e)),
            };
            let rvisor_json = match &row.rvisor {
                Ok(s) => format!(
                    "{{\"status\":\"measured\",\"snapshot_ms\":{:.3},\"stw_ms\":{:.3},\"restore_ms\":{:.3},\"data_kib\":{}}}",
                    s.snapshot_ms, s.stw_ms, s.restore_ms, s.data_kib
                ),
                Err(e) => format!("{{\"status\":\"empty\",\"reason\":\"{}\"}}", escape_json(e)),
            };
            scaling_entries.push(format!(
                "\"size_{}\":{{\"size_bytes\":{},\"label\":\"{}\",\"pages\":{},\"native\":{{\"status\":\"empty\",\"reason\":\"{}\"}},\"runsc\":{},\"rvisor\":{}}}",
                row.size_bytes,
                row.size_bytes,
                escape_json(&format_byte_size(row.size_bytes)),
                row.pages,
                escape_json(&row.native_note),
                runsc_json,
                rvisor_json
            ));
        }

        let mut density_entries = Vec::with_capacity(self.density.len());
        for row in &self.density {
            let fmt_col = |res: &Result<DensityColumnSample, String>| -> String {
                match res {
                    Ok(s) => {
                        let worker_part = match s.worker_pss_kib {
                            Some(w) => format!(",\"worker_pss_kib\":{w}"),
                            None => String::new(),
                        };
                        let note_part = match &s.note {
                            Some(n) => format!(",\"note\":\"{}\"", escape_json(n)),
                            None => String::new(),
                        };
                        format!(
                            "{{\"status\":\"measured\",\"total_pss_kib\":{},\"avg_pss_per_clone_kib\":{:.3},\"private_dirty_kib\":{},\"latency_p50_ms\":{:.3},\"latency_max_ms\":{:.3},\"proc_count\":{},\"used_pss\":{}{}{}}}",
                            s.total_pss_kib,
                            s.avg_pss_per_clone_kib,
                            s.private_dirty_kib,
                            s.latency_p50_ms,
                            s.latency_max_ms,
                            s.proc_count,
                            s.used_pss,
                            worker_part,
                            note_part
                        )
                    }
                    Err(e) => format!("{{\"status\":\"empty\",\"reason\":\"{}\"}}", escape_json(e)),
                }
            };
            density_entries.push(format!(
                "\"clones_{}\":{{\"clones\":{},\"size_bytes\":{},\"pages\":{},\"native\":{},\"runsc\":{},\"rvisor\":{}}}",
                row.clones,
                row.clones,
                row.size_bytes,
                row.pages,
                fmt_col(&row.native),
                fmt_col(&row.runsc),
                fmt_col(&row.rvisor)
            ));
        }

        format!(
            "{{\"scoreboard\":\"snapshot\",\"binary_version\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"host_cpus\":{},\"workload_kind\":\"{}\",\"runsc_release\":{},\"runsc_platform\":\"{}\",\"rvisor_platform\":\"{}\",\"density_size_bytes\":{},\"scaling\":{{{}}},\"density\":{{{}}}}}",
            escape_json(&self.binary_version),
            self.host_os,
            self.host_arch,
            self.host_cpus,
            escape_json(&self.workload_kind),
            rel_json,
            escape_json(&self.runsc_platform),
            escape_json(&self.rvisor_platform),
            self.density_size_bytes,
            scaling_entries.join(","),
            density_entries.join(","),
        )
    }

    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.format_json() + "\n"))
    }

    pub fn compare_baseline_file(&self, baseline_path: &Path) -> Result<String, String> {
        let raw = fs::read_to_string(baseline_path).map_err(|e| {
            format!(
                "failed to read snapshot baseline `{}`: {e}",
                baseline_path.display()
            )
        })?;
        let scaling_obj = extract_json_object(&raw, "\"scaling\":")
            .ok_or_else(|| "baseline JSON missing `scaling` object".to_owned())?;
        let density_obj = extract_json_object(&raw, "\"density\":");

        let mut out = format!(
            "--- Snapshot Comparison vs Baseline ({}) ---\n",
            baseline_path.display()
        );
        for row in &self.scaling {
            let row_key = format!("\"size_{}\":", row.size_bytes);
            let Some(row_obj) = extract_json_object(scaling_obj, &row_key) else {
                continue;
            };
            let lbl = format_byte_size(row.size_bytes);
            if let Ok(cur) = &row.runsc
                && let Some(col_obj) = extract_json_object(row_obj, "\"runsc\":")
                && col_obj.contains("\"status\":\"measured\"")
            {
                compare_metric(
                    &mut out,
                    &format!("scaling[{lbl}].runsc.checkpoint_ms"),
                    cur.checkpoint_ms,
                    extract_json_f64(col_obj, "\"checkpoint_ms\":"),
                    "ms",
                );
                compare_metric(
                    &mut out,
                    &format!("scaling[{lbl}].runsc.restore_ms"),
                    cur.restore_ms,
                    extract_json_f64(col_obj, "\"restore_ms\":"),
                    "ms",
                );
            }
            if let Ok(cur) = &row.rvisor
                && let Some(col_obj) = extract_json_object(row_obj, "\"rvisor\":")
                && col_obj.contains("\"status\":\"measured\"")
            {
                compare_metric(
                    &mut out,
                    &format!("scaling[{lbl}].rvisor.snapshot_ms"),
                    cur.snapshot_ms,
                    extract_json_f64(col_obj, "\"snapshot_ms\":"),
                    "ms",
                );
                compare_metric(
                    &mut out,
                    &format!("scaling[{lbl}].rvisor.stw_ms"),
                    cur.stw_ms,
                    extract_json_f64(col_obj, "\"stw_ms\":"),
                    "ms",
                );
                compare_metric(
                    &mut out,
                    &format!("scaling[{lbl}].rvisor.restore_ms"),
                    cur.restore_ms,
                    extract_json_f64(col_obj, "\"restore_ms\":"),
                    "ms",
                );
            }
        }
        if let Some(density_obj) = density_obj {
            for row in &self.density {
                let row_key = format!("\"clones_{}\":", row.clones);
                let Some(row_obj) = extract_json_object(density_obj, &row_key) else {
                    continue;
                };
                if extract_json_u64(row_obj, "\"size_bytes\":") != Some(row.size_bytes) {
                    continue;
                }
                for (name, res) in [
                    ("native", &row.native),
                    ("runsc", &row.runsc),
                    ("rvisor", &row.rvisor),
                ] {
                    let col_key = format!("\"{name}\":");
                    if let Ok(cur) = res
                        && let Some(col_obj) = extract_json_object(row_obj, &col_key)
                        && col_obj.contains("\"status\":\"measured\"")
                    {
                        compare_metric(
                            &mut out,
                            &format!("density[N={}].{name}.avg_pss_per_clone_kib", row.clones),
                            cur.avg_pss_per_clone_kib,
                            extract_json_f64(col_obj, "\"avg_pss_per_clone_kib\":"),
                            "KiB",
                        );
                        compare_metric(
                            &mut out,
                            &format!("density[N={}].{name}.latency_p50_ms", row.clones),
                            cur.latency_p50_ms,
                            extract_json_f64(col_obj, "\"latency_p50_ms\":"),
                            "ms",
                        );
                    }
                }
            }
        }
        Ok(out)
    }
}

fn compare_metric(out: &mut String, label: &str, cur: f64, base: Option<f64>, unit: &str) {
    if let Some(base) = base {
        let pct = if base > 0.0 {
            ((cur - base) / base) * 100.0
        } else {
            0.0
        };
        let _ = writeln!(
            out,
            "  {label:<42}: {cur:.3} {unit} vs {base:.3} {unit} ({:+.3} {unit} / {:+.1}%)",
            cur - base,
            pct
        );
    }
}

fn timeout_for_size(size_bytes: u64) -> Duration {
    let mib = size_bytes / (1024 * 1024);
    let secs = 60u64.saturating_add(mib / 8).min(900);
    Duration::from_secs(secs)
}

/// Run the 3-column snapshot scaling & multi-clone memory density scoreboard.
pub fn run_snapshot_scoreboard(cfg: &SnapshotBenchConfig) -> Result<SnapshotBenchReport, String> {
    if cfg.sizes.is_empty() {
        return Err("--sizes must specify at least one size".to_owned());
    }
    for &sz in &cfg.sizes {
        if sz == 0 || !sz.is_multiple_of(PAGE_SIZE) {
            return Err(format!(
                "invalid size {sz} B: must be a positive multiple of {PAGE_SIZE} B"
            ));
        }
    }
    if !cfg.skip_density {
        if cfg.clones.is_empty() {
            return Err("--clones must specify at least one clone count".to_owned());
        }
        for &n in &cfg.clones {
            if n == 0 {
                return Err("--clones values must be >= 1".to_owned());
            }
        }
        if cfg.density_size == 0 || !cfg.density_size.is_multiple_of(PAGE_SIZE) {
            return Err(format!(
                "invalid --density-size {} B: must be a positive multiple of {PAGE_SIZE} B",
                cfg.density_size
            ));
        }
    }

    let tmp = TempDir::new("rvisor-snapshot-bench")?;
    let rt_cfg = RuntimeBenchConfig {
        probe_bin: cfg.probe_bin.clone(),
        ..RuntimeBenchConfig::default()
    };
    let probe = prepare_probe_binary(&rt_cfg, &tmp.0)?;
    let (probe_path, workload_kind) = match &probe {
        ProbeArtifact::FullStatic {
            path,
            freestanding: true,
        } => (
            path.clone(),
            "freestanding-static-elf (`probe snapshot <pages> <naps>`)".to_owned(),
        ),
        ProbeArtifact::FullStatic {
            path,
            freestanding: false,
        } => (
            path.clone(),
            "static-elf-probe (`probe snapshot <pages> <naps>`)".to_owned(),
        ),
        ProbeArtifact::NoopOnly(_) => {
            return Err("snapshot scoreboard requires a static C compiler (`gcc`/`cc`/`clang`) to build the probe".to_owned());
        }
    };

    let runsc_res: Result<PathBuf, String> = if cfg.skip_runsc {
        Err("skipped via --skip-runsc".to_owned())
    } else if !cfg!(target_os = "linux") {
        Err("runsc OCI checkpoint/restore requires Linux".to_owned())
    } else {
        resolve_runsc_bin(cfg.runsc_bin.as_deref())
            .ok_or_else(|| "runsc not found in PATH".to_owned())
    };
    let runsc_release = runsc_res.as_ref().ok().and_then(|p| probe_runsc_version(p));

    let warden_res: Result<PathBuf, String> = if cfg.skip_rvisor {
        Err("skipped via --skip-rvisor".to_owned())
    } else {
        resolve_warden_bin(cfg)
    };

    let plane_bins_res: Result<BinDir, String> = if cfg.skip_rvisor {
        Err("skipped via --skip-rvisor".to_owned())
    } else {
        BinDir::resolve(cfg.bin_dir.as_deref(), cfg.warden_bin.as_deref())
    };

    // Part A: Snapshot & Restore Scaling by Dirty Memory Size
    let mut scaling = Vec::with_capacity(cfg.sizes.len());
    for (idx, &size_bytes) in cfg.sizes.iter().enumerate() {
        let pages = usize::try_from(size_bytes / PAGE_SIZE)
            .map_err(|_| format!("size {size_bytes} exceeds usize page count"))?;
        let timeout = timeout_for_size(size_bytes);
        let size_dir = tmp.0.join(format!("scaling-{idx}-{size_bytes}"));
        fs::create_dir_all(&size_dir).map_err(|e| format!("create scaling temp dir: {e}"))?;

        let runsc_col = match &runsc_res {
            Ok(runsc_path) => {
                let runsc_dir = size_dir.join("runsc");
                let res = runsc_checkpoint_restore_samples_with_timeout(
                    runsc_path,
                    &cfg.runsc_platform,
                    &probe_path,
                    pages,
                    SNAPSHOT_NAPS,
                    1,
                    &runsc_dir,
                    timeout,
                )
                .and_then(|v| {
                    v.into_iter()
                        .next()
                        .map(|s| RunscScalingSample {
                            checkpoint_ms: s.checkpoint_ms,
                            checkpoint_kib: s.checkpoint_bytes / 1024,
                            restore_ms: s.restore_ms,
                        })
                        .ok_or_else(|| "runsc returned no samples".to_owned())
                });
                let _ = fs::remove_dir_all(&runsc_dir);
                res
            }
            Err(reason) => Err(reason.clone()),
        };

        let rvisor_col = match &warden_res {
            Ok(warden_path) => {
                let blob_dir = size_dir.join("warden-blobs");
                let res = measure_warden_scaling_once(
                    warden_path,
                    &cfg.platform,
                    &probe_path,
                    pages,
                    SNAPSHOT_NAPS,
                    &blob_dir,
                    timeout,
                );
                let _ = fs::remove_dir_all(&blob_dir);
                res
            }
            Err(reason) => Err(reason.clone()),
        };

        let _ = fs::remove_dir_all(&size_dir);
        scaling.push(ScalingRow {
            size_bytes,
            pages,
            native_note: "n/a: native host process has no sandbox snapshot".to_owned(),
            runsc: runsc_col,
            rvisor: rvisor_col,
        });
    }

    // Part B: Multi-Clone Density
    let mut density = Vec::new();
    if !cfg.skip_density {
        let pages = usize::try_from(cfg.density_size / PAGE_SIZE)
            .map_err(|_| format!("density size {} exceeds usize page count", cfg.density_size))?;
        let base_timeout = timeout_for_size(cfg.density_size);
        for &n in &cfg.clones {
            let density_dir = tmp.0.join(format!("density-n{n}"));
            fs::create_dir_all(&density_dir)
                .map_err(|e| format!("create density temp dir: {e}"))?;
            let timeout = base_timeout + Duration::from_secs((n as u64).saturating_mul(10));

            let native = measure_native_density(&probe_path, pages, SNAPSHOT_NAPS, n, timeout);

            let runsc = match &runsc_res {
                Ok(runsc_path) => {
                    let dir = density_dir.join("runsc");
                    let res = measure_runsc_density(
                        runsc_path,
                        &cfg.runsc_platform,
                        &probe_path,
                        pages,
                        SNAPSHOT_NAPS,
                        n,
                        &dir,
                        timeout,
                    );
                    let _ = fs::remove_dir_all(&dir);
                    res
                }
                Err(reason) => Err(reason.clone()),
            };

            let rvisor = match &plane_bins_res {
                Ok(bins) => {
                    let dir = density_dir.join("plane");
                    let res = measure_rvisor_density(
                        bins,
                        &cfg.platform,
                        &probe_path,
                        pages,
                        SNAPSHOT_NAPS,
                        n,
                        &dir,
                        timeout,
                    );
                    let _ = fs::remove_dir_all(&dir);
                    res
                }
                Err(reason) => Err(reason.clone()),
            };

            let _ = fs::remove_dir_all(&density_dir);
            density.push(DensityRow {
                clones: n,
                size_bytes: cfg.density_size,
                pages,
                native,
                runsc,
                rvisor,
            });
        }
    }

    Ok(SnapshotBenchReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: env::consts::OS,
        host_arch: env::consts::ARCH,
        host_cpus: thread::available_parallelism().map_or(1, |n| n.get()),
        workload_kind,
        runsc_release,
        runsc_platform: cfg.runsc_platform.clone(),
        rvisor_platform: cfg.platform.clone(),
        density_size_bytes: cfg.density_size,
        scaling,
        density,
    })
}

fn measure_warden_scaling_once(
    warden_bin: &Path,
    platform: &str,
    probe: &Path,
    pages: usize,
    naps: u64,
    blob_dir: &Path,
    timeout: Duration,
) -> Result<RvisorScalingSample, String> {
    let mut cmd = Command::new(warden_bin);
    if platform == "auto" {
        cmd.env_remove("RVISOR_PLATFORM");
    } else {
        cmd.env("RVISOR_PLATFORM", platform);
    }
    cmd.arg("--run")
        .arg(probe)
        .arg("--snapshot-roundtrip")
        .arg(blob_dir)
        .arg("--")
        .arg("snapshot")
        .arg(pages.to_string())
        .arg(naps.to_string());

    let (stdout, _) = run_cmd_capture(cmd, timeout)?;
    let snapshot_ms = parse_kv_f64(&stdout, "snapshot_ms=")
        .ok_or_else(|| format!("missing snapshot_ms in warden output: {}", stdout.trim()))?;
    let stw_ms = parse_kv_f64(&stdout, "stw_ms=").unwrap_or(0.0);
    let restore_ms = parse_kv_f64(&stdout, "restore_ms=")
        .ok_or_else(|| format!("missing restore_ms in warden output: {}", stdout.trim()))?;
    let data_bytes = parse_kv_f64(&stdout, "data_bytes=").unwrap_or(0.0) as u64;
    Ok(RvisorScalingSample {
        snapshot_ms,
        stw_ms,
        restore_ms,
        data_kib: data_bytes / 1024,
    })
}

/// Spawn `n` concurrent native `probe snapshot <pages> <naps>` processes, wait for all
/// to print `ready`, sample host PSS + `Private_Dirty` across all `n` trees, then reap all.
fn measure_native_density(
    probe: &Path,
    pages: usize,
    naps: u64,
    n: usize,
    timeout: Duration,
) -> Result<DensityColumnSample, String> {
    let pages_s = pages.to_string();
    let naps_s = naps.to_string();
    let mut guards: Vec<TreeChildGuard> = Vec::with_capacity(n);
    let mut rxs: Vec<Receiver<Result<(String, Instant), String>>> = Vec::with_capacity(n);
    let mut starts: Vec<Instant> = Vec::with_capacity(n);
    let mut pids: Vec<u32> = Vec::with_capacity(n);

    for _ in 0..n {
        let mut cmd = Command::new(probe);
        cmd.args(["snapshot", &pages_s, &naps_s])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let t0 = Instant::now();
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn native probe: {e}"))?;
        let pid = child.id();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "native probe stdout not piped".to_owned())?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let res = reader
                .read_line(&mut line)
                .map(|_| (line, Instant::now()))
                .map_err(|e| format!("read native stdout: {e}"));
            let _ = tx.send(res);
        });
        guards.push(TreeChildGuard(Some(child)));
        rxs.push(rx);
        starts.push(t0);
        pids.push(pid);
    }

    let deadline = Instant::now() + timeout;
    let mut latencies_ms = Vec::with_capacity(n);
    for (idx, rx) in rxs.into_iter().enumerate() {
        let rem = deadline.saturating_duration_since(Instant::now());
        let (line, at) = rx
            .recv_timeout(rem)
            .map_err(|_| format!("native clone {idx}/{n} timed out waiting for ready"))??;
        if !line.trim_start().starts_with("ready") {
            return Err(format!(
                "native clone {idx}/{n} printed unexpected line: {line:?}"
            ));
        }
        latencies_ms.push(at.duration_since(starts[idx]).as_secs_f64() * 1000.0);
    }

    for (idx, guard) in guards.iter_mut().enumerate() {
        match guard.inner().try_wait() {
            Ok(None) => {}
            Ok(Some(status)) => {
                return Err(format!(
                    "native clone {idx}/{n} (pid={}) exited before PSS sampling with {status}",
                    pids[idx]
                ));
            }
            Err(e) => {
                return Err(format!(
                    "failed to check liveness of native clone {idx}/{n} (pid={}): {e}",
                    pids[idx]
                ));
            }
        }
    }

    let mem = sample_linux_trees_memory_kib(&pids, None);
    drop(guards);
    if mem.proc_count != n {
        return Err(format!(
            "expected {n} live native clone processes during PSS sampling, found {} (pids={pids:?})",
            mem.proc_count
        ));
    }

    latencies_ms.sort_by(f64::total_cmp);
    let p50 = percentile(&latencies_ms, 50.0);
    let max = latencies_ms.last().copied().unwrap_or(0.0);
    Ok(DensityColumnSample {
        total_pss_kib: mem.pss_kib,
        avg_pss_per_clone_kib: mem.pss_kib as f64 / n as f64,
        private_dirty_kib: mem.private_dirty_kib,
        latency_p50_ms: p50,
        latency_max_ms: max,
        proc_count: mem.proc_count,
        used_pss: mem.used_pss,
        worker_pss_kib: None,
        note: None,
    })
}

/// Measure `runsc` multi-clone density inside `unshare -Urm`:
/// 1 template container -> checkpoint once into a shared read-only `--image-path` dir ->
/// delete template -> `N` concurrent `runsc restore --background=true --detach` containers
/// (each with its own container ID and bundle dir) -> sample host PSS across all `N`
/// sandbox+gofer trees -> teardown via stdin EOF + EXIT trap + RAII guard.
#[allow(clippy::too_many_arguments)]
fn measure_runsc_density(
    runsc_path: &Path,
    platform: &str,
    probe: &Path,
    pages: usize,
    naps: u64,
    n: usize,
    dir: &Path,
    timeout: Duration,
) -> Result<DensityColumnSample, String> {
    let oci_config = runsc_oci_config(pages, naps);
    let root_dir = dir.join("root");
    let ckpt_dir = dir.join("ckpt");
    let bundles_dir = dir.join("bundles");
    let errf = dir.join("err.log");
    fs::create_dir_all(&root_dir).map_err(|e| format!("create runsc root dir: {e}"))?;
    fs::create_dir_all(&ckpt_dir).map_err(|e| format!("create runsc ckpt dir: {e}"))?;
    fs::create_dir_all(&bundles_dir).map_err(|e| format!("create runsc bundles dir: {e}"))?;

    // Template bundle + N clone bundles.
    let setup_bundle = |bdir: &Path| -> Result<(), String> {
        let rootfs = bdir.join("rootfs");
        fs::create_dir_all(&rootfs).map_err(|e| format!("create rootfs: {e}"))?;
        fs::copy(probe, rootfs.join("probe")).map_err(|e| format!("copy probe: {e}"))?;
        fs::write(bdir.join("config.json"), &oci_config)
            .map_err(|e| format!("write config.json: {e}"))?;
        Ok(())
    };
    let tmpl_bundle = bundles_dir.join("tmpl");
    setup_bundle(&tmpl_bundle)?;
    for i in 0..n {
        setup_bundle(&bundles_dir.join(format!("c{i}")))?;
    }

    let wait_iters = (timeout.as_secs().max(10) * 100).max(2500);
    const SCRIPT: &str = r#"
set -eu
RUNSC="$1"
PLAT="$2"
ROOT="$3"
BUNDLES="$4"
CKPT="$5"
N="$6"
ERRF="$7"
WAIT_ITERS="$8"

cleanup() {
  trap - EXIT TERM INT
  "$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none delete -force "rvb-tmpl" >/dev/null 2>&1 || true
  i=0
  while [ "$i" -lt "$N" ]; do
    "$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none delete -force "rvb-c$i" >/dev/null 2>&1 || true
    i=$((i + 1))
  done
}
trap cleanup EXIT
trap 'cleanup; exit 143' TERM
trap 'cleanup; exit 130' INT

OUT_TMPL="$BUNDLES/tmpl.out"
"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none create --bundle "$BUNDLES/tmpl" "rvb-tmpl" >"$OUT_TMPL" 2>"$ERRF"
"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none start "rvb-tmpl" >>"$ERRF" 2>&1

READY=0
i=0
while [ "$i" -lt "$WAIT_ITERS" ]; do
  if grep -q "ready" "$OUT_TMPL" 2>/dev/null; then
    READY=1
    break
  fi
  sleep 0.005
  i=$((i + 1))
done
if [ "$READY" -ne 1 ]; then
  echo "template did not print ready within timeout" >&2
  exit 1
fi

"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none checkpoint --image-path="$CKPT" "rvb-tmpl" >>"$ERRF" 2>&1
"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none delete -force "rvb-tmpl" >>"$ERRF" 2>&1

# Launch N concurrent restores sharing the single read-only checkpoint image dir.
i=0
while [ "$i" -lt "$N" ]; do
  (
    T0=$(date +%s%N)
    "$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none restore \
      --bundle "$BUNDLES/c$i" --image-path="$CKPT" --background=true --detach "rvb-c$i" \
      >"$BUNDLES/c$i.out" 2>>"$ERRF"
    T1=$(date +%s%N)
    echo $((T1 - T0)) >"$BUNDLES/c$i.ns"
  ) &
  i=$((i + 1))
done
wait

LATS=""
PIDS=""
i=0
while [ "$i" -lt "$N" ]; do
  CID="rvb-c$i"
  STATE=$("$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none state "$CID" 2>>"$ERRF")
  echo "$STATE" | grep -q '"status": "running"'
  SPID=$(echo "$STATE" | sed -n 's/.*"pid": *\([0-9][0-9]*\).*/\1/p' | head -n 1)
  if [ -n "$SPID" ]; then
    PIDS="${PIDS:+$PIDS,}$SPID"
  fi
  STFILE="$ROOT/${CID}_sandbox:${CID}.state"
  if [ -f "$STFILE" ]; then
    GPID=$(sed -n 's/.*"goferPid": *\([0-9][0-9]*\).*/\1/p' "$STFILE" | head -n 1)
    if [ -n "$GPID" ] && [ "$GPID" != "0" ]; then
      PIDS="${PIDS:+$PIDS,}$GPID"
    fi
  fi
  NS=$(cat "$BUNDLES/c$i.ns")
  LATS="${LATS:+$LATS,}$NS"
  i=$((i + 1))
done

echo "READY pids=$PIDS lats_ns=$LATS"
# Hold all N restored containers alive until parent closes stdin after sampling /proc.
read _ || true
"#;

    let mut cmd = Command::new("unshare");
    cmd.args(["-Urm", "--", "sh", "-c", SCRIPT, "_"])
        .arg(runsc_path)
        .arg(platform)
        .arg(&root_dir)
        .arg(&bundles_dir)
        .arg(&ckpt_dir)
        .arg(n.to_string())
        .arg(&errf)
        .arg(wait_iters.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn unshare runsc density: {e}"))?;
    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "runsc density stdout not piped".to_owned())?;
    let stderr_pipe = child.stderr.take();
    let mut guard = TreeChildGuard(Some(child));

    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout_pipe);
        let mut line = String::new();
        let res = reader
            .read_line(&mut line)
            .map(|_| line)
            .map_err(|e| format!("read runsc density stdout: {e}"));
        let _ = tx.send(res);
    });
    let err_handle = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_string(&mut buf);
        }
        buf
    });

    let line_res = rx.recv_timeout(timeout);
    let result = match line_res {
        Ok(Ok(line)) if line.starts_with("READY ") => {
            let pids_str = line
                .split_whitespace()
                .find_map(|t| t.strip_prefix("pids="))
                .unwrap_or("");
            let lats_str = line
                .split_whitespace()
                .find_map(|t| t.strip_prefix("lats_ns="))
                .unwrap_or("");
            let pids: Vec<u32> = pids_str
                .split(',')
                .filter_map(|s| s.parse::<u32>().ok())
                .filter(|&p| p > 1)
                .collect();
            let mut lats_ms: Vec<f64> = lats_str
                .split(',')
                .filter_map(|s| s.parse::<f64>().ok())
                .map(|ns| ns / 1_000_000.0)
                .collect();
            if pids.is_empty() || lats_ms.len() != n {
                Err(format!(
                    "unexpected runsc density READY line: {}",
                    line.trim()
                ))
            } else {
                let mem = sample_linux_trees_memory_kib(&pids, None);
                lats_ms.sort_by(f64::total_cmp);
                let p50 = percentile(&lats_ms, 50.0);
                let max = lats_ms.last().copied().unwrap_or(0.0);
                Ok(DensityColumnSample {
                    total_pss_kib: mem.pss_kib,
                    avg_pss_per_clone_kib: mem.pss_kib as f64 / n as f64,
                    private_dirty_kib: mem.private_dirty_kib,
                    latency_p50_ms: p50,
                    latency_max_ms: max,
                    proc_count: mem.proc_count,
                    used_pss: mem.used_pss,
                    worker_pss_kib: None,
                    note: Some("shared ro image-path".to_owned()),
                })
            }
        }
        Ok(Ok(other)) => {
            let err_log = fs::read_to_string(&errf).unwrap_or_default();
            let first = err_log.lines().next().unwrap_or("");
            Err(format!(
                "runsc density failed (output={:?}, err={first:?})",
                other.trim()
            ))
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err(format!("runsc density timed out after {timeout:?}")),
    };

    // Signal the shell script to run its cleanup trap (`runsc delete -force` on all N containers).
    drop(stdin_pipe);
    if result.is_err() {
        // On error or timeout the helper may not be at `read _`; send SIGTERM first so its
        // TERM trap runs `runsc delete -force`, giving a brief grace period before SIGKILL.
        signal(guard.inner().id(), "-TERM");
        let term_deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < term_deadline {
            if let Ok(Some(_)) = guard.inner().try_wait() {
                guard.0 = None;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    } else {
        let teardown_deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < teardown_deadline {
            if let Ok(Some(_)) = guard.inner().try_wait() {
                guard.0 = None;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if guard.0.is_some() {
            signal(guard.inner().id(), "-TERM");
            let term_deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < term_deadline {
                if let Ok(Some(_)) = guard.inner().try_wait() {
                    guard.0 = None;
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
    drop(guard);

    if let Err(ref e) = result
        && e.contains("err=\"\"")
    {
        let stderr_txt = err_handle.join().unwrap_or_default();
        if !stderr_txt.trim().is_empty() {
            return Err(format!("{e}; stderr={}", stderr_txt.trim()));
        }
    }
    result
}

/// Measure `rvisor` multi-clone density through an ephemeral real control plane:
/// 1 template sandbox (`probe snapshot <pages> <naps>`) -> `mode=stop` snapshot ->
/// verify template warden exited -> `N` concurrent `mode=clone` sandboxes ->
/// sample `/proc/<pid>/smaps_rollup` across this plane's `rvisor-worker` descendants
/// (clone wardens + stubs) AND separately sample `rvisor-worker` itself ->
/// terminate all `N` clones and tear down the plane cleanly.
#[allow(clippy::too_many_arguments)]
fn measure_rvisor_density(
    bins: &BinDir,
    platform: &str,
    probe: &Path,
    pages: usize,
    naps: u64,
    n: usize,
    dir: &Path,
    timeout: Duration,
) -> Result<DensityColumnSample, String> {
    let mut plane = Plane::start(bins, dir, platform)?;
    let store = LocalDirStore::open(dir.join("blobs")).map_err(|e| e.to_string())?;
    let elf = fs::read(probe).map_err(|e| e.to_string())?;
    let (image, _) = store.put_data(&elf).map_err(|e| e.to_string())?;
    let spec = ColdBootSpec {
        image,
        argv: vec![
            "probe".into(),
            "snapshot".into(),
            pages.to_string(),
            naps.to_string(),
        ],
        env: Vec::new(),
        tty: false,
        options: Default::default(),
    };
    let (spec_blob, _) = store.put_cold_boot_spec(&spec).map_err(|e| e.to_string())?;
    let cold_body = format!(
        "spec_digest={}\nimage_digest={}\nwait_ready=true\n",
        hex_encode(&spec_blob.digest),
        hex_encode(&image.digest)
    );

    let run = |plane: &mut Plane| -> Result<DensityColumnSample, String> {
        let template_job = plane.start_parked(&cold_body, timeout)?;
        let (manifest, _) = plane.snapshot(&template_job, "stop", timeout)?;

        // Wait until the stopped template warden process has exited so only the N clones remain.
        let worker_pid = plane.worker_pid();
        let drain_deadline = Instant::now() + Duration::from_secs(10);
        let mut drained = false;
        while Instant::now() < drain_deadline {
            if direct_children_of(worker_pid).is_empty() {
                drained = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if !drained {
            let remaining = direct_children_of(worker_pid);
            if !remaining.is_empty() {
                return Err(format!(
                    "template warden did not exit within 10s after stop snapshot (worker pid={worker_pid}, remaining child pids={remaining:?})"
                ));
            }
        }

        // Launch N concurrent `mode=clone` creates against the plane's API.
        let api_addr = plane.api_addr;
        let mut handles = Vec::with_capacity(n);
        for _ in 0..n {
            let body = format!(
                "request_id={}\nmode=clone\nmanifest_digest={manifest}\nwait_ready=true\n",
                next_request_id()
            );
            handles.push(thread::spawn(move || {
                let t0 = Instant::now();
                let (status, resp) =
                    http_timeout(api_addr, "POST", "/v1/sandboxes", &body, timeout)?;
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if status != 200 && status != 201 {
                    return Err(format!("clone create failed ({status}): {}", resp.trim()));
                }
                let job = resp
                    .lines()
                    .find_map(|l| l.strip_prefix("job_id="))
                    .map(|v| v.trim().to_owned())
                    .ok_or_else(|| format!("no job_id in clone response: {resp:?}"))?;
                let state = resp
                    .lines()
                    .find_map(|l| l.strip_prefix("state="))
                    .map(str::trim);
                if state != Some("running") {
                    return Err(format!("clone {job} not running: {}", resp.trim()));
                }
                Ok::<(String, f64), String>((job, elapsed_ms))
            }));
        }

        let mut clone_jobs = Vec::with_capacity(n);
        let mut latencies_ms = Vec::with_capacity(n);
        let mut first_err: Option<String> = None;
        for h in handles {
            match h.join() {
                Ok(Ok((job, ms))) => {
                    clone_jobs.push(job);
                    latencies_ms.push(ms);
                }
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(_) => {
                    if first_err.is_none() {
                        first_err = Some("clone worker thread panicked".to_owned());
                    }
                }
            }
        }
        if let Some(err) = first_err {
            for job in &clone_jobs {
                let _ = plane.terminate(job);
            }
            return Err(err);
        }

        // Sample exact descendant warden trees of THIS plane's worker PID (excluding worker itself).
        let warden_roots = direct_children_of(worker_pid);
        if warden_roots.len() != n {
            for job in &clone_jobs {
                let _ = plane.terminate(job);
            }
            return Err(format!(
                "expected {n} live rvisor-warden clone roots under worker pid={worker_pid}, found {} ({warden_roots:?})",
                warden_roots.len()
            ));
        }
        let clones_mem = sample_linux_trees_memory_kib(&warden_roots, Some(worker_pid));
        let worker_mem = sample_single_pid_memory_kib(worker_pid);

        for job in &clone_jobs {
            let _ = plane.terminate(job);
        }
        if clones_mem.proc_count < n {
            return Err(format!(
                "expected at least {n} live processes in rvisor clone trees, sampled {}",
                clones_mem.proc_count
            ));
        }

        latencies_ms.sort_by(f64::total_cmp);
        let p50 = percentile(&latencies_ms, 50.0);
        let max = latencies_ms.last().copied().unwrap_or(0.0);
        Ok(DensityColumnSample {
            total_pss_kib: clones_mem.pss_kib,
            avg_pss_per_clone_kib: clones_mem.pss_kib as f64 / n as f64,
            private_dirty_kib: clones_mem.private_dirty_kib,
            latency_p50_ms: p50,
            latency_max_ms: max,
            proc_count: clones_mem.proc_count,
            used_pss: clones_mem.used_pss,
            worker_pss_kib: Some(worker_mem.pss_kib),
            note: None,
        })
    };

    run(&mut plane).map_err(|e| format!("{e}{}", plane.diagnostics()))
}

// ---------------------------------------------------------------------------
// Linux `/proc` process-tree PSS & Private_Dirty sampling
// ---------------------------------------------------------------------------

struct ProcMemSummary {
    pss_kib: u64,
    private_dirty_kib: u64,
    proc_count: usize,
    used_pss: bool,
}

fn direct_children_of(parent_pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(status) = fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("PPid:") {
                if rest.trim().parse::<u32>().ok() == Some(parent_pid) {
                    out.push(pid);
                }
                break;
            }
        }
    }
    out
}

fn read_smaps_rollup_kib(pid: u32) -> Option<(u64, u64)> {
    let text = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let mut pss: Option<u64> = None;
    let mut priv_dirty: u64 = 0;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pss:") {
            pss = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("Private_Dirty:") {
            priv_dirty = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    pss.map(|p| (p, priv_dirty))
}

fn read_vmrss_kib(pid: u32) -> u64 {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return 0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    0
}

fn sample_single_pid_memory_kib(pid: u32) -> ProcMemSummary {
    match read_smaps_rollup_kib(pid) {
        Some((pss, priv_dirty)) => ProcMemSummary {
            pss_kib: pss,
            private_dirty_kib: priv_dirty,
            proc_count: 1,
            used_pss: true,
        },
        None => ProcMemSummary {
            pss_kib: read_vmrss_kib(pid),
            private_dirty_kib: 0,
            proc_count: 1,
            used_pss: false,
        },
    }
}

/// Sample deduplicated host PSS and `Private_Dirty` across `root_pids` and all their Linux
/// descendants via `/proc`. Never scans unrelated processes on the shared host.
fn sample_linux_trees_memory_kib(root_pids: &[u32], exclude_pid: Option<u32>) -> ProcMemSummary {
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut rss_by_pid: HashMap<u32, u64> = HashMap::new();

    let Ok(entries) = fs::read_dir("/proc") else {
        return ProcMemSummary {
            pss_kib: 0,
            private_dirty_kib: 0,
            proc_count: 0,
            used_pss: false,
        };
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(status) = fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let mut ppid: Option<u32> = None;
        let mut rss: u64 = 0;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("PPid:") {
                ppid = rest.trim().parse::<u32>().ok();
            } else if let Some(rest) = line.strip_prefix("VmRSS:") {
                rss = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            }
        }
        if let Some(p) = ppid {
            children_by_ppid.entry(p).or_default().push(pid);
        }
        rss_by_pid.insert(pid, rss);
    }

    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    for &root in root_pids {
        if Some(root) == exclude_pid {
            continue;
        }
        if rss_by_pid.contains_key(&root) && seen.insert(root) {
            queue.push_back(root);
        }
    }

    let mut total_pss = 0u64;
    let mut total_priv_dirty = 0u64;
    let mut count = 0usize;
    let mut all_pss = true;
    while let Some(pid) = queue.pop_front() {
        match read_smaps_rollup_kib(pid) {
            Some((pss, priv_dirty)) => {
                total_pss = total_pss.saturating_add(pss);
                total_priv_dirty = total_priv_dirty.saturating_add(priv_dirty);
            }
            None => {
                all_pss = false;
                let rss = rss_by_pid.get(&pid).copied().unwrap_or(0);
                total_pss = total_pss.saturating_add(rss);
            }
        }
        count += 1;
        if let Some(kids) = children_by_ppid.get(&pid) {
            for &kid in kids {
                if Some(kid) != exclude_pid && seen.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
    }

    ProcMemSummary {
        pss_kib: total_pss,
        private_dirty_kib: total_priv_dirty,
        proc_count: count,
        used_pss: all_pss && count > 0,
    }
}

// ---------------------------------------------------------------------------
// Ephemeral control plane & RAII process/tempdir guards (Test Isolation Rules)
// ---------------------------------------------------------------------------

struct BinDir {
    scheduler: PathBuf,
    api: PathBuf,
    worker: PathBuf,
    warden: PathBuf,
}

impl BinDir {
    fn resolve(bin_dir: Option<&Path>, warden_override: Option<&Path>) -> Result<Self, String> {
        let dir = match bin_dir {
            Some(d) => d.to_path_buf(),
            None => match warden_override.and_then(Path::parent) {
                Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                _ => env::current_exe()
                    .map_err(|e| e.to_string())?
                    .parent()
                    .ok_or("current_exe has no parent")?
                    .to_path_buf(),
            },
        };
        let get = |name: &str| {
            let p = dir.join(name);
            if p.is_file() {
                Ok(p)
            } else {
                Err(format!(
                    "{} missing (pass --bin-dir <dir> or run via `cargo xtask bench snapshot`)",
                    p.display()
                ))
            }
        };
        let warden = match warden_override {
            Some(w) if w.is_file() => w.to_path_buf(),
            Some(w) => return Err(format!("warden binary not found at {}", w.display())),
            None => get("rvisor-warden")?,
        };
        Ok(Self {
            scheduler: get("rvisor-infra-scheduler")?,
            api: get("rvisor-infra-api")?,
            worker: get("rvisor-worker")?,
            warden,
        })
    }
}

fn resolve_warden_bin(cfg: &SnapshotBenchConfig) -> Result<PathBuf, String> {
    if let Some(ref w) = cfg.warden_bin {
        return if w.is_file() {
            Ok(w.clone())
        } else {
            Err(format!("warden binary not found at {}", w.display()))
        };
    }
    if let Some(ref dir) = cfg.bin_dir {
        let p = dir.join("rvisor-warden");
        return if p.is_file() {
            Ok(p)
        } else {
            Err(format!("rvisor-warden not found in {}", dir.display()))
        };
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let p = dir.join("rvisor-warden");
        if p.is_file() {
            return Ok(p);
        }
    }
    Err("rvisor-warden not found (pass --warden-bin or --bin-dir, or run via `cargo xtask bench snapshot`)".to_owned())
}

struct Plane {
    _sched: TreeChildGuard,
    api: TreeChildGuard,
    worker: TreeChildGuard,
    api_addr: SocketAddr,
    output: Receiver<String>,
    dir: PathBuf,
}

impl Plane {
    fn start(bins: &BinDir, dir: &Path, platform: &str) -> Result<Self, String> {
        for d in ["sched", "api", "blobs", "journal"] {
            fs::create_dir_all(dir.join(d)).map_err(|e| e.to_string())?;
        }
        let sched_addr_file = dir.join("sched.addr");
        let mut sched = Command::new(&bins.scheduler);
        sched
            .args(["--listen", "127.0.0.1:0", "--state-dir"])
            .arg(dir.join("sched"))
            .arg("--addr-file")
            .arg(&sched_addr_file);
        let sched = spawn_logged(&mut sched, &dir.join("sched.stderr"), Stdio::null())?;
        let sched_addr = wait_addr_file(&sched_addr_file)?;

        let api_addr_file = dir.join("api.addr");
        let mut api = Command::new(&bins.api);
        api.args(["--listen", "127.0.0.1:0", "--scheduler"])
            .arg(sched_addr.to_string())
            .arg("--state-dir")
            .arg(dir.join("api"))
            .arg("--addr-file")
            .arg(&api_addr_file);
        let api = spawn_logged(&mut api, &dir.join("api.stderr"), Stdio::null())?;
        let api_addr = wait_addr_file(&api_addr_file)?;

        let mut worker = Command::new(&bins.worker);
        if platform == "auto" {
            worker.env_remove("RVISOR_PLATFORM");
        } else {
            worker.env("RVISOR_PLATFORM", platform);
        }
        worker
            .arg("--control-plane")
            .arg(sched_addr.to_string())
            .args(["--listen", "127.0.0.1:0", "--blob-dir"])
            .arg(dir.join("blobs"))
            .arg("--journal-dir")
            .arg(dir.join("journal"))
            .arg("--warden-bin")
            .arg(&bins.warden)
            .args(["--warden-pool-size", "0", "--inherit-warden-stdout"]);
        let mut worker = spawn_logged(&mut worker, &dir.join("worker.stderr"), Stdio::piped())?;
        let stdout = worker.inner().stdout.take().expect("piped stdout");
        let (tx, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            _sched: sched,
            api,
            worker,
            api_addr,
            output,
            dir: dir.to_path_buf(),
        })
    }

    fn worker_pid(&mut self) -> u32 {
        self.worker.inner().id()
    }

    fn diagnostics(&self) -> String {
        let mut out = String::new();
        for name in ["sched", "api", "worker"] {
            let text =
                fs::read_to_string(self.dir.join(format!("{name}.stderr"))).unwrap_or_default();
            let tail: Vec<&str> = text.lines().rev().take(5).collect();
            if !tail.is_empty() {
                let _ = write!(
                    out,
                    " [{name} stderr: {}]",
                    tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
                );
            }
        }
        out
    }

    fn start_parked(&mut self, body: &str, timeout: Duration) -> Result<String, String> {
        let deadline = Instant::now() + timeout;
        let full_body = format!("request_id={}\n{body}", next_request_id());
        let resp = loop {
            self.api.check_alive("rvisor-infra-api")?;
            self.worker.check_alive("rvisor-worker")?;
            let (status, resp) =
                http_timeout(self.api_addr, "POST", "/v1/sandboxes", &full_body, timeout)?;
            if status == 200 || status == 201 {
                break resp;
            }
            if status == 503 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            return Err(format!(
                "template create failed ({status}): {}",
                resp.trim()
            ));
        };
        let job = resp
            .lines()
            .find_map(|l| l.strip_prefix("job_id="))
            .map(|v| v.trim().to_owned())
            .ok_or_else(|| format!("no job_id in {resp:?}"))?;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            let line = self
                .output
                .recv_timeout(rem)
                .map_err(|_| format!("no ready line from template job {job}"))?;
            if line.starts_with("ready pages=") {
                return Ok(job);
            }
        }
    }

    fn snapshot(
        &mut self,
        job: &str,
        mode: &str,
        timeout: Duration,
    ) -> Result<(String, f64), String> {
        self.worker.check_alive("rvisor-worker")?;
        let t0 = Instant::now();
        let (status, resp) = http_timeout(
            self.api_addr,
            "POST",
            &format!("/v1/sandboxes/{job}/snapshot"),
            &format!("mode={mode}\n"),
            timeout,
        )?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if status != 200 {
            return Err(format!(
                "{mode} snapshot of {job} failed ({status}): {}",
                resp.trim()
            ));
        }
        let digest = resp
            .lines()
            .find_map(|l| l.strip_prefix("manifest_digest="))
            .ok_or_else(|| format!("no manifest_digest in {resp:?}"))?;
        Ok((digest.trim().to_owned(), elapsed_ms))
    }

    fn terminate(&mut self, job: &str) -> Result<(), String> {
        let (status, resp) = http_timeout(
            self.api_addr,
            "POST",
            &format!("/v1/sandboxes/{job}/terminate"),
            "grace_ms=0\n",
            STEP_TIMEOUT,
        )?;
        if status != 200 {
            return Err(format!(
                "terminate {job} failed ({status}): {}",
                resp.trim()
            ));
        }
        Ok(())
    }
}

fn http_timeout(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let mut s = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    let _ = s.set_nodelay(true);
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = String::new();
    s.read_to_string(&mut raw).map_err(|e| e.to_string())?;
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("bad HTTP response {raw:?}"))?;
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    Ok((status, body))
}

fn wait_addr_file(path: &Path) -> Result<SocketAddr, String> {
    let deadline = Instant::now() + STEP_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(addr) = text.trim().parse()
        {
            return Ok(addr);
        }
        thread::sleep(Duration::from_millis(5));
    }
    Err(format!("{} not written", path.display()))
}

fn spawn_logged(cmd: &mut Command, stderr: &Path, stdout: Stdio) -> Result<TreeChildGuard, String> {
    let err = File::create(stderr).map_err(|e| e.to_string())?;
    let child = cmd
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("spawn {:?}: {e}", cmd.get_program()))?;
    Ok(TreeChildGuard(Some(child)))
}

fn realtime_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

fn next_request_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = realtime_ns() ^ (u64::from(std::process::id()) << 32);
    format!("{:016x}{:016x}", splitmix64(seed), splitmix64(seed ^ n))
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// RAII child guard that SIGSTOPs and SIGKILLs the child and all its `/proc` descendants on drop.
struct TreeChildGuard(Option<Child>);

impl TreeChildGuard {
    fn inner(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already reaped")
    }

    fn check_alive(&mut self, label: &str) -> Result<(), String> {
        match self.0.as_mut().map(Child::try_wait) {
            Some(Ok(Some(status))) => Err(format!("{label} exited with {status}")),
            _ => Ok(()),
        }
    }
}

impl Drop for TreeChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        signal(child.id(), "-STOP");
        let descendants = frozen_descendants(child.id());
        let _ = child.kill();
        for (pid, start) in descendants.into_iter().rev() {
            if proc_starttime(pid) == Some(start) {
                signal(pid, "-KILL");
            }
        }
        let _ = child.wait();
    }
}

fn proc_starttime(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = text.get(text.rfind(')')? + 2..)?;
    after.split_whitespace().nth(19)?.parse().ok()
}

fn signal(pid: u32, sig: &str) {
    let _ = Command::new("kill")
        .args([sig, &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn frozen_descendants(root: u32) -> Vec<(u32, u64)> {
    let me = std::process::id();
    let mut seen = BTreeSet::new();
    let mut queue = vec![root];
    let mut out = Vec::new();
    while let Some(pid) = queue.pop() {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Ok(text) = fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in text
                .split_whitespace()
                .filter_map(|t| t.parse::<u32>().ok())
            {
                if child > 1
                    && child != root
                    && child != me
                    && seen.insert(child)
                    && let Some(start) = proc_starttime(child)
                {
                    signal(child, "-STOP");
                    out.push((child, start));
                    queue.push(child);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_byte_size_accepts_valid_units() {
        assert_eq!(parse_byte_size("4096").unwrap(), 4096);
        assert_eq!(parse_byte_size("4096b").unwrap(), 4096);
        assert_eq!(parse_byte_size("4k").unwrap(), 4 * 1024);
        assert_eq!(parse_byte_size("4KB").unwrap(), 4 * 1024);
        assert_eq!(parse_byte_size("4KiB").unwrap(), 4 * 1024);
        assert_eq!(parse_byte_size("4m").unwrap(), 4 * 1024 * 1024);
        assert_eq!(parse_byte_size("64M").unwrap(), 64 * 1024 * 1024);
        assert_eq!(parse_byte_size("256MiB").unwrap(), 256 * 1024 * 1024);
        assert_eq!(parse_byte_size("1g").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_byte_size("2GiB").unwrap(), 2 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parse_byte_size_rejects_invalid_zero_unaligned_and_overflow() {
        assert!(parse_byte_size("").is_err());
        assert!(parse_byte_size("0").is_err());
        assert!(parse_byte_size("0m").is_err());
        assert!(parse_byte_size("123").is_err());
        assert!(parse_byte_size("1k").is_err());
        assert!(parse_byte_size("garbage").is_err());
        assert!(parse_byte_size("-4m").is_err());
        assert!(parse_byte_size("99999999999999999999g").is_err());
        assert!(parse_byte_size("4tb").is_err());
    }
}
