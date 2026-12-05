//! Three-column snapshot size-scaling and multi-clone memory density scoreboard
//! (`native` | `runsc` | `rvisor`, Package S7).
//!
//! Measures the exact same freestanding static probe (`probe snapshot <pages> <naps>`)
//! in the same invocation across:
//! 1. **Part A — Snapshot & Restore Scaling by Dirty Memory Size (`--sizes`):**
//!    - `native`: N/A (native host process has no sandbox snapshot).
//!    - `runsc`: rootless `unshare -Urm` OCI `checkpoint` + `restore --background=true --detach`.
//!    - `rvisor`: `rvisor-warden --control-socket` (`StartColdBoot` -> `Snapshot(Stop)` -> `StartFromManifest(Resume)`) running `probe snapshot <pages> <naps>`.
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
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, LocalDirStore, hex_encode};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, JobId, PROTOCOL_VERSION, PlacementEpoch,
    RuntimeControlMessage, RuntimeSnapshot, RuntimeSnapshotCommitted, RuntimeStartColdBoot,
    RuntimeStartFromManifest, RuntimeTerminate, SnapshotMode, SnapshotParts as ProtoParts,
    SpawnMode,
};

use crate::drain::{
    ChildGuard, escape_json, extract_json_f64, extract_json_object, extract_json_u64, percentile,
    write_atomic,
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
    /// When `true`, Part A runs full-scan verified restore (`probe snapshot-verify <pages>`),
    /// measuring both restore-to-ready and restore-to-full-scan-verified, and samples
    /// pre-restore page-cache residency via `mincore(2)` (#2097, #2886).
    pub verify_scan: bool,
    /// Optional base working directory for temporary bundles, checkpoints, and blob stores
    /// (defaults to `std::env::temp_dir()`; e.g. `/dev/shm` for tmpfs vs disk).
    pub work_dir: Option<PathBuf>,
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
            verify_scan: false,
            work_dir: None,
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

/// Page-cache residency of the snapshot/checkpoint files sampled immediately before
/// restore via `mincore(2)` (per #2097).
#[derive(Clone, Debug, PartialEq)]
pub struct CacheResidencySample {
    pub resident_pages: u64,
    pub total_pages: u64,
    pub total_bytes: u64,
    pub files: usize,
    pub residency_pct: f64,
}

/// Part A `runsc` scaling measurement for one dirty memory size.
#[derive(Clone, Debug, PartialEq)]
pub struct RunscScalingSample {
    pub checkpoint_ms: f64,
    pub checkpoint_kib: u64,
    pub restore_ms: f64,
    pub restore_verified_ms: Option<f64>,
    pub scan_ms: Option<f64>,
    pub pre_restore_residency: Option<CacheResidencySample>,
}

/// Part A `rvisor` scaling measurement for one dirty memory size.
#[derive(Clone, Debug, PartialEq)]
pub struct RvisorScalingSample {
    pub snapshot_ms: f64,
    pub stw_ms: Option<f64>,
    pub restore_ms: f64,
    pub restore_verified_ms: Option<f64>,
    pub scan_ms: Option<f64>,
    pub data_kib: u64,
    pub pre_restore_residency: Option<CacheResidencySample>,
    pub restore_read_bytes: Option<u64>,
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
    pub verify_scan: bool,
    pub work_dir_fs: String,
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
        let mode_lbl = if self.verify_scan {
            "full-scan-verified"
        } else {
            "ready-only"
        };
        let _ = writeln!(
            out,
            "=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ==="
        );
        let _ = writeln!(
            out,
            "host: {}/{} ({} CPUs) | binary_version: {} | mode: {} | storage: {} | workload: {} | {} | {}\n",
            self.host_os,
            self.host_arch,
            self.host_cpus,
            self.binary_version,
            mode_lbl,
            self.work_dir_fs,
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
                Ok(s) => {
                    let mut txt = if let (Some(v_ms), Some(sc_ms)) =
                        (s.restore_verified_ms, s.scan_ms)
                    {
                        format!(
                            "ckpt {:.2} ms, restore-ready {:.2} ms, restore+verify {:.2} ms (scan {:.2} ms), img {} KiB",
                            s.checkpoint_ms, s.restore_ms, v_ms, sc_ms, s.checkpoint_kib
                        )
                    } else {
                        format!(
                            "ckpt {:.2} ms, restore {:.2} ms, img {} KiB",
                            s.checkpoint_ms, s.restore_ms, s.checkpoint_kib
                        )
                    };
                    if let Some(ref res) = s.pre_restore_residency {
                        let _ = write!(
                            txt,
                            ", cache {:.1}% ({}/{}p)",
                            res.residency_pct, res.resident_pages, res.total_pages
                        );
                    }
                    txt
                }
                Err(e) => format!("({e})"),
            };
            let rvisor_cell = match &row.rvisor {
                Ok(s) => {
                    let stw_part = match s.stw_ms {
                        Some(stw) => format!(" (stw {stw:.2} ms)"),
                        None => " (stop)".to_owned(),
                    };
                    let mut txt = if let (Some(v_ms), Some(sc_ms)) =
                        (s.restore_verified_ms, s.scan_ms)
                    {
                        format!(
                            "snap {:.2} ms{stw_part}, lazy restore-ready {:.2} ms, restore+verify {:.2} ms (scan {:.2} ms), data {} KiB",
                            s.snapshot_ms, s.restore_ms, v_ms, sc_ms, s.data_kib
                        )
                    } else {
                        format!(
                            "snap {:.2} ms{stw_part}, lazy restore {:.2} ms, data {} KiB",
                            s.snapshot_ms, s.restore_ms, s.data_kib
                        )
                    };
                    if let Some(ref res) = s.pre_restore_residency {
                        let _ = write!(
                            txt,
                            ", cache {:.1}% ({}/{}p)",
                            res.residency_pct, res.resident_pages, res.total_pages
                        );
                    }
                    if let Some(rb) = s.restore_read_bytes {
                        let _ = write!(txt, ", io_read {} KiB", rb / 1024);
                    }
                    txt
                }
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
        let fmt_residency_json = |opt: &Option<CacheResidencySample>| -> String {
            match opt {
                Some(r) => format!(
                    ",\"pre_restore_residency\":{{\"resident_pages\":{},\"total_pages\":{},\"total_bytes\":{},\"files\":{},\"residency_pct\":{:.2}}}",
                    r.resident_pages, r.total_pages, r.total_bytes, r.files, r.residency_pct
                ),
                None => String::new(),
            }
        };
        for row in &self.scaling {
            let runsc_json = match &row.runsc {
                Ok(s) => {
                    let mut extra = String::new();
                    if let Some(v) = s.restore_verified_ms {
                        let _ = write!(extra, ",\"restore_verified_ms\":{v:.3}");
                    }
                    if let Some(sc) = s.scan_ms {
                        let _ = write!(extra, ",\"scan_ms\":{sc:.3}");
                    }
                    extra.push_str(&fmt_residency_json(&s.pre_restore_residency));
                    format!(
                        "{{\"status\":\"measured\",\"checkpoint_ms\":{:.3},\"checkpoint_kib\":{},\"restore_ms\":{:.3}{extra}}}",
                        s.checkpoint_ms, s.checkpoint_kib, s.restore_ms
                    )
                }
                Err(e) => format!("{{\"status\":\"empty\",\"reason\":\"{}\"}}", escape_json(e)),
            };
            let rvisor_json = match &row.rvisor {
                Ok(s) => {
                    let mut extra = String::new();
                    if let Some(stw) = s.stw_ms {
                        let _ = write!(extra, ",\"stw_ms\":{stw:.3}");
                    }
                    if let Some(v) = s.restore_verified_ms {
                        let _ = write!(extra, ",\"restore_verified_ms\":{v:.3}");
                    }
                    if let Some(sc) = s.scan_ms {
                        let _ = write!(extra, ",\"scan_ms\":{sc:.3}");
                    }
                    extra.push_str(&fmt_residency_json(&s.pre_restore_residency));
                    if let Some(rb) = s.restore_read_bytes {
                        let _ = write!(extra, ",\"restore_read_bytes\":{rb}");
                    }
                    format!(
                        "{{\"status\":\"measured\",\"snapshot_ms\":{:.3},\"restore_ms\":{:.3},\"data_kib\":{}{extra}}}",
                        s.snapshot_ms, s.restore_ms, s.data_kib
                    )
                }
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
            "{{\"scoreboard\":\"snapshot\",\"binary_version\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"host_cpus\":{},\"workload_kind\":\"{}\",\"runsc_release\":{},\"runsc_platform\":\"{}\",\"rvisor_platform\":\"{}\",\"verify_scan\":{},\"work_dir_fs\":\"{}\",\"density_size_bytes\":{},\"scaling\":{{{}}},\"density\":{{{}}}}}",
            escape_json(&self.binary_version),
            self.host_os,
            self.host_arch,
            self.host_cpus,
            escape_json(&self.workload_kind),
            rel_json,
            escape_json(&self.runsc_platform),
            escape_json(&self.rvisor_platform),
            self.verify_scan,
            escape_json(&self.work_dir_fs),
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
                if let Some(v) = cur.restore_verified_ms {
                    compare_metric(
                        &mut out,
                        &format!("scaling[{lbl}].runsc.restore_verified_ms"),
                        v,
                        extract_json_f64(col_obj, "\"restore_verified_ms\":"),
                        "ms",
                    );
                }
                if let Some(sc) = cur.scan_ms {
                    compare_metric(
                        &mut out,
                        &format!("scaling[{lbl}].runsc.scan_ms"),
                        sc,
                        extract_json_f64(col_obj, "\"scan_ms\":"),
                        "ms",
                    );
                }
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
                if let Some(stw) = cur.stw_ms {
                    compare_metric(
                        &mut out,
                        &format!("scaling[{lbl}].rvisor.stw_ms"),
                        stw,
                        extract_json_f64(col_obj, "\"stw_ms\":"),
                        "ms",
                    );
                }
                compare_metric(
                    &mut out,
                    &format!("scaling[{lbl}].rvisor.restore_ms"),
                    cur.restore_ms,
                    extract_json_f64(col_obj, "\"restore_ms\":"),
                    "ms",
                );
                if let Some(v) = cur.restore_verified_ms {
                    compare_metric(
                        &mut out,
                        &format!("scaling[{lbl}].rvisor.restore_verified_ms"),
                        v,
                        extract_json_f64(col_obj, "\"restore_verified_ms\":"),
                        "ms",
                    );
                }
                if let Some(sc) = cur.scan_ms {
                    compare_metric(
                        &mut out,
                        &format!("scaling[{lbl}].rvisor.scan_ms"),
                        sc,
                        extract_json_f64(col_obj, "\"scan_ms\":"),
                        "ms",
                    );
                }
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

    let tmp = TempDir::new_in(cfg.work_dir.as_deref(), "rvisor-snapshot-bench")?;
    let work_dir_fs = detect_mount_fs(&tmp.0);
    let rt_cfg = RuntimeBenchConfig {
        probe_bin: cfg.probe_bin.clone(),
        ..RuntimeBenchConfig::default()
    };
    let probe = prepare_probe_binary(&rt_cfg, &tmp.0)?;
    let probe_cmd_desc = if cfg.verify_scan {
        "probe snapshot-verify <pages>"
    } else {
        "probe snapshot <pages> <naps>"
    };
    let (probe_path, workload_kind) = match &probe {
        ProbeArtifact::FullStatic {
            path,
            freestanding: true,
        } => (
            path.clone(),
            format!("freestanding-static-elf (`{probe_cmd_desc}`)"),
        ),
        ProbeArtifact::FullStatic {
            path,
            freestanding: false,
        } => (
            path.clone(),
            format!("static-elf-probe (`{probe_cmd_desc}`)"),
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
                let res = if cfg.verify_scan {
                    measure_runsc_scaling_verified(
                        runsc_path,
                        &cfg.runsc_platform,
                        &probe_path,
                        pages,
                        &runsc_dir,
                        timeout,
                    )
                } else {
                    runsc_checkpoint_restore_samples_with_timeout(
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
                                restore_verified_ms: None,
                                scan_ms: None,
                                pre_restore_residency: None,
                            })
                            .ok_or_else(|| "runsc returned no samples".to_owned())
                    })
                };
                let _ = fs::remove_dir_all(&runsc_dir);
                res
            }
            Err(reason) => Err(reason.clone()),
        };

        let rvisor_col = match &warden_res {
            Ok(warden_path) => {
                let blob_dir = size_dir.join("warden-blobs");
                let res = if cfg.verify_scan {
                    measure_rvisor_scaling_verified(
                        warden_path,
                        &cfg.platform,
                        &probe_path,
                        pages,
                        &size_dir,
                        &blob_dir,
                        timeout,
                    )
                } else {
                    measure_warden_scaling_once(
                        warden_path,
                        &cfg.platform,
                        &probe_path,
                        pages,
                        SNAPSHOT_NAPS,
                        &blob_dir,
                        timeout,
                    )
                };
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
        verify_scan: cfg.verify_scan,
        work_dir_fs,
        density_size_bytes: cfg.density_size,
        scaling,
        density,
    })
}

/// Timing and size result of a live `rvisor-warden --control-socket` snapshot + restore roundtrip.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WardenSnapshotRoundtrip {
    pub snapshot_ms: f64,
    pub stw_ms: Option<f64>,
    pub restore_ms: f64,
    pub data_bytes: u64,
    #[allow(dead_code)]
    pub manifest_digest: [u8; 32],
}

#[cfg(any(unix, test))]
fn stage_probe_cold_boot_spec(
    blob_dir: &Path,
    probe: &Path,
    pages: usize,
    naps: Option<u64>,
) -> Result<(LocalDirStore, BlobId), String> {
    fs::create_dir_all(blob_dir).map_err(|e| format!("create blob dir: {e}"))?;
    let store = LocalDirStore::open(blob_dir).map_err(|e| format!("open blob store: {e}"))?;
    let elf = fs::read(probe).map_err(|e| format!("read probe ELF `{}`: {e}", probe.display()))?;
    let (image, _) = store
        .put_data(&elf)
        .map_err(|e| format!("store probe ELF: {e}"))?;
    let probe_name = probe
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("probe")
        .to_owned();
    let mut argv = vec![probe_name, "snapshot".to_owned(), pages.to_string()];
    if let Some(naps) = naps {
        argv.push(naps.to_string());
    }
    let spec = ColdBootSpec {
        image,
        argv,
        env: Vec::new(),
        tty: false,
        options: Default::default(),
    };
    let (spec_blob, _) = store
        .put_cold_boot_spec(&spec)
        .map_err(|e| format!("store ColdBootSpec: {e}"))?;
    Ok((store, spec_blob))
}

#[cfg(any(unix, test))]
fn manifest_tree_bytes(store: &LocalDirStore, manifest: BlobId) -> u64 {
    if manifest.is_zero() {
        return 0;
    }
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut total = 0u64;
    queue.push_back(manifest);
    while let Some(id) = queue.pop_front() {
        if id.is_zero() || !visited.insert(id) {
            continue;
        }
        if let Ok(Some(meta)) = store.head(&id) {
            total = total.saturating_add(meta.size);
        }
        if id.tag.is_index()
            && let Ok(env) = store.get_index(&id)
        {
            for child in env.refs {
                if !child.is_zero() && !visited.contains(&child) {
                    queue.push_back(child);
                }
            }
        }
    }
    total
}

#[cfg(any(unix, test))]
fn snapshot_data_bytes(store: &LocalDirStore, committed: &RuntimeSnapshotCommitted) -> u64 {
    if committed.bytes_written > 0 {
        committed.bytes_written
    } else {
        manifest_tree_bytes(store, committed.manifest)
    }
}

#[cfg(unix)]
fn control_run_dir(blob_dir: &Path) -> Result<TempDir, String> {
    // Unix `sockaddr_un.sun_path` is 104 bytes on macOS and 108 bytes on Linux.
    // Prefer a unique subdir under `blob_dir`, falling back to `std::env::temp_dir()`
    // if the resulting socket path would exceed 96 bytes.
    const MAX_SOCK_PATH_BYTES: usize = 96;
    let candidate = TempDir::new_in(Some(blob_dir), "c")?;
    if candidate.0.join("s2.sock").as_os_str().len() <= MAX_SOCK_PATH_BYTES {
        return Ok(candidate);
    }
    drop(candidate);
    TempDir::new_in(None, "rvc")
}

/// Run a live `rvisor-warden` stop-snapshot and lazy resume roundtrip over the
/// production `--control-socket` protocol (`StartColdBoot` -> guest `ready` ->
/// `Snapshot(Stop)` -> `Terminate` -> `StartFromManifest(Resume)` -> `Terminate`).
#[cfg(unix)]
pub(crate) fn run_warden_control_snapshot_roundtrip(
    mut warden_cmd: impl FnMut() -> Command,
    probe: &Path,
    pages: usize,
    naps: Option<u64>,
    blob_dir: &Path,
    timeout: Duration,
) -> Result<WardenSnapshotRoundtrip, String> {
    let (store, spec_blob) = stage_probe_cold_boot_spec(blob_dir, probe, pages, naps)?;
    let lease_ms = u64::try_from(timeout.as_millis())
        .unwrap_or(900_000)
        .max(120_000);
    let job_id = JobId::new(1, pages as u64 + 1);

    let run_dir = control_run_dir(blob_dir)?;
    let sock1 = run_dir.0.join("s1.sock");
    let journal1 = run_dir.0.join("j1.jrn");
    let sock2 = run_dir.0.join("s2.sock");
    let journal2 = run_dir.0.join("j2.jrn");

    let (committed, snapshot_ms) = {
        let mut s1 =
            CpuControlWardenSession::spawn_cmd(warden_cmd(), &sock1, blob_dir, &journal1, timeout)?;
        let res = s1
            .link
            .drive_source_snapshot(job_id, spec_blob, lease_ms, timeout)?;
        s1.finish()?;
        res
    };

    let data_bytes = snapshot_data_bytes(&store, &committed);

    let restore_ms = {
        let mut s2 =
            CpuControlWardenSession::spawn_cmd(warden_cmd(), &sock2, blob_dir, &journal2, timeout)?;
        let res = s2
            .link
            .drive_restore_from_manifest(job_id, committed.manifest, lease_ms)?;
        s2.finish()?;
        res
    };

    Ok(WardenSnapshotRoundtrip {
        snapshot_ms,
        stw_ms: None,
        restore_ms,
        data_bytes,
        manifest_digest: committed.manifest.digest,
    })
}

#[cfg(not(unix))]
pub(crate) fn run_warden_control_snapshot_roundtrip(
    _warden_cmd: impl FnMut() -> Command,
    _probe: &Path,
    _pages: usize,
    _naps: Option<u64>,
    _blob_dir: &Path,
    _timeout: Duration,
) -> Result<WardenSnapshotRoundtrip, String> {
    Err("control-socket snapshot requires Unix".to_owned())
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
    let warden_cmd = || {
        let mut cmd = Command::new(warden_bin);
        if platform == "auto" {
            cmd.env_remove("RVISOR_PLATFORM");
        } else {
            cmd.env("RVISOR_PLATFORM", platform);
        }
        cmd
    };
    let sample = run_warden_control_snapshot_roundtrip(
        warden_cmd,
        probe,
        pages,
        Some(naps),
        blob_dir,
        timeout,
    )?;
    Ok(RvisorScalingSample {
        snapshot_ms: sample.snapshot_ms,
        stw_ms: sample.stw_ms,
        restore_ms: sample.restore_ms,
        restore_verified_ms: None,
        scan_ms: None,
        data_kib: sample.data_bytes / 1024,
        pre_restore_residency: None,
        restore_read_bytes: None,
    })
}

/// Detect the filesystem type and mount point backing `path` from `/proc/self/mountinfo`.
pub fn detect_mount_fs(path: &Path) -> String {
    if !cfg!(target_os = "linux") {
        return format!("{} (non-linux)", env::consts::OS);
    }
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") else {
        return "unknown (mountinfo unreadable)".to_owned();
    };
    parse_mountinfo_fs(&mountinfo, &canon).unwrap_or_else(|| "unknown".to_owned())
}

/// Parse `/proc/self/mountinfo` to find the longest-prefix mount for `canonical_path`.
pub fn parse_mountinfo_fs(mountinfo: &str, canonical_path: &Path) -> Option<String> {
    let target = canonical_path.to_str()?;
    let mut best_len = 0usize;
    let mut best: Option<String> = None;
    for line in mountinfo.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let pre_fields: Vec<&str> = pre.split_whitespace().collect();
        if pre_fields.len() < 5 {
            continue;
        }
        let mount_point = pre_fields[4]
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\134", "\\");
        let fs_type = post.split_whitespace().next()?;
        let matches = if mount_point == "/" {
            target.starts_with('/')
        } else {
            target == mount_point
                || target
                    .strip_prefix(&mount_point)
                    .is_some_and(|rest| rest.starts_with('/'))
        };
        if matches && mount_point.len() >= best_len {
            best_len = mount_point.len();
            best = Some(format!("{fs_type} ({mount_point})"));
        }
    }
    best
}

fn collect_regular_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("read_dir `{}` for residency: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read_dir entry in `{}`: {e}", dir.display()))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("stat `{}` for residency: {e}", path.display()))?;
        if meta.file_type().is_dir() {
            collect_regular_files(&path, out)?;
        } else if meta.file_type().is_file() {
            out.push(path);
        }
    }
    Ok(())
}

/// Sample page-cache residency of all regular files under `dir` using `probe residency`
/// (`mincore(2)` in 64 MiB windows, per #2097).
pub fn sample_dir_residency(probe: &Path, dir: &Path) -> Result<CacheResidencySample, String> {
    let mut files = Vec::new();
    collect_regular_files(dir, &mut files)?;
    files.sort();
    let mut stdin_payload = String::new();
    for f in &files {
        let s = f
            .to_str()
            .ok_or_else(|| format!("non-UTF8 path in residency scan: {}", f.display()))?;
        stdin_payload.push_str(s);
        stdin_payload.push('\n');
    }

    let mut child = Command::new(probe)
        .arg("residency")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn probe residency: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_payload.as_bytes())
            .map_err(|e| format!("write paths to probe residency stdin: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("wait probe residency: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(format!(
            "probe residency exited with {} (stdout={}, stderr={})",
            output.status,
            stdout.trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_residency_line(&stdout)
}

fn parse_residency_line(line: &str) -> Result<CacheResidencySample, String> {
    let resident_pages = parse_kv_u64(line, "residency_pages=")
        .ok_or_else(|| format!("missing residency_pages in `{}`", line.trim()))?;
    let total_pages = parse_kv_u64(line, "total_pages=")
        .ok_or_else(|| format!("missing total_pages in `{}`", line.trim()))?;
    let total_bytes = parse_kv_u64(line, "total_bytes=")
        .ok_or_else(|| format!("missing total_bytes in `{}`", line.trim()))?;
    let files = parse_kv_u64(line, "files=")
        .ok_or_else(|| format!("missing files in `{}`", line.trim()))? as usize;
    let errors = parse_kv_u64(line, "errors=").unwrap_or(0);
    if errors != 0 {
        return Err(format!(
            "probe residency reported {errors} errors: {}",
            line.trim()
        ));
    }
    let residency_pct = if total_pages > 0 {
        (resident_pages as f64 / total_pages as f64) * 100.0
    } else {
        0.0
    };
    Ok(CacheResidencySample {
        resident_pages,
        total_pages,
        total_bytes,
        files,
        residency_pct,
    })
}

fn parse_kv_u64(text: &str, prefix: &str) -> Option<u64> {
    for line in text.lines() {
        for tok in line.split_whitespace() {
            if let Some(val) = tok.strip_prefix(prefix)
                && let Ok(parsed) = val.parse::<u64>()
            {
                return Some(parsed);
            }
        }
    }
    None
}

fn parse_kv_str<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    for line in text.lines() {
        for tok in line.split_whitespace() {
            if let Some(val) = tok.strip_prefix(prefix) {
                return Some(val);
            }
        }
    }
    None
}

fn runsc_verify_oci_config(pages: usize) -> String {
    format!(
        concat!(
            "{{\n",
            "  \"ociVersion\": \"1.0.0\",\n",
            "  \"process\": {{\n",
            "    \"terminal\": false,\n",
            "    \"user\": {{ \"uid\": 0, \"gid\": 0 }},\n",
            "    \"args\": [\"/probe\", \"snapshot-verify\", \"{pages}\"],\n",
            "    \"env\": [\"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"],\n",
            "    \"cwd\": \"/\",\n",
            "    \"capabilities\": {{ \"bounding\": [], \"effective\": [], \"inheritable\": [], \"permitted\": [] }},\n",
            "    \"rlimits\": [{{ \"type\": \"RLIMIT_NOFILE\", \"hard\": 1024, \"soft\": 1024 }}],\n",
            "    \"noNewPrivileges\": true\n",
            "  }},\n",
            "  \"root\": {{ \"path\": \"rootfs\", \"readonly\": false }},\n",
            "  \"hostname\": \"rvisor-bench\",\n",
            "  \"mounts\": [\n",
            "    {{ \"destination\": \"/proc\", \"type\": \"proc\", \"source\": \"proc\" }},\n",
            "    {{ \"destination\": \"/dev\", \"type\": \"tmpfs\", \"source\": \"tmpfs\" }},\n",
            "    {{ \"destination\": \"/tmp\", \"type\": \"tmpfs\", \"source\": \"tmpfs\" }}\n",
            "  ],\n",
            "  \"linux\": {{\n",
            "    \"namespaces\": [\n",
            "      {{ \"type\": \"pid\" }},\n",
            "      {{ \"type\": \"ipc\" }},\n",
            "      {{ \"type\": \"uts\" }},\n",
            "      {{ \"type\": \"mount\" }}\n",
            "    ]\n",
            "  }}\n",
            "}}\n"
        ),
        pages = pages
    )
}

/// Measure `runsc` checkpoint, pre-restore cache residency, restore-to-ready, and
/// restore-to-full-scan-verified using `probe snapshot-verify <pages>` inside `unshare -Urm`.
fn measure_runsc_scaling_verified(
    runsc_path: &Path,
    platform: &str,
    probe_path: &Path,
    pages: usize,
    dir: &Path,
    timeout: Duration,
) -> Result<RunscScalingSample, String> {
    let oci_config = runsc_verify_oci_config(pages);
    let wait_iters_ready = (timeout.as_secs().max(10) * 200).max(2500);
    let wait_iters_verify = (timeout.as_secs().max(10) * 1000).max(10000);

    let bundle_dir = dir.join("bundle");
    let rootfs_dir = bundle_dir.join("rootfs");
    let root_dir = dir.join("root");
    let ckpt_dir = dir.join("ckpt");
    let out1 = dir.join("out1.log");
    let out2 = dir.join("out2.log");
    let errf = dir.join("err.log");

    fs::create_dir_all(&rootfs_dir).map_err(|e| format!("create rootfs dir: {e}"))?;
    fs::create_dir_all(&root_dir).map_err(|e| format!("create root dir: {e}"))?;
    fs::create_dir_all(&ckpt_dir).map_err(|e| format!("create ckpt dir: {e}"))?;
    fs::copy(probe_path, rootfs_dir.join("probe"))
        .map_err(|e| format!("copy probe into bundle: {e}"))?;
    fs::write(bundle_dir.join("config.json"), &oci_config)
        .map_err(|e| format!("write OCI config.json: {e}"))?;

    const SCRIPT: &str = r#"
set -eu
RUNSC="$1"
PLAT="$2"
ROOT="$3"
BUNDLE="$4"
CKPT="$5"
OUT1="$6"
OUT2="$7"
ERRF="$8"
PROBE="$9"
WAIT_READY="${10}"
WAIT_VERIFY="${11}"
C1="rvb-src"
C2="rvb-dst"
cleanup() {
  "$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none delete -force "$C1" >/dev/null 2>&1 || true
  "$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none delete -force "$C2" >/dev/null 2>&1 || true
}
trap cleanup EXIT

"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none create --bundle "$BUNDLE" "$C1" >"$OUT1" 2>"$ERRF"
"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none start "$C1" >>"$ERRF" 2>&1

READY=0
i=0
while [ "$i" -lt "$WAIT_READY" ]; do
  if grep -q "^ready " "$OUT1" 2>/dev/null; then
    READY=1
    break
  fi
  sleep 0.005
  i=$((i + 1))
done
if [ "$READY" -ne 1 ]; then
  echo "guest did not print ready within timeout" >&2
  cat "$ERRF" >&2 || true
  exit 1
fi
READY_LINE=$(grep "^ready " "$OUT1" | head -n 1)

T0=$(date +%s%N)
"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none checkpoint --image-path="$CKPT" "$C1" >>"$ERRF" 2>&1
T1=$(date +%s%N)

CKPT_BYTES=0
for f in "$CKPT"/*; do
  if [ -f "$f" ]; then
    SZ=$(wc -c < "$f")
    CKPT_BYTES=$((CKPT_BYTES + SZ))
  fi
done

"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none delete -force "$C1" >>"$ERRF" 2>&1

RES_LINE=$(find "$CKPT" -type f | sort | "$PROBE" residency)

T2=$(date +%s%N)
"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none restore --bundle "$BUNDLE" --image-path="$CKPT" --background=true --detach "$C2" >"$OUT2" 2>>"$ERRF"
T3=$(date +%s%N)

"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none kill "$C2" USR1 >>"$ERRF" 2>&1

VERIFIED=0
i=0
while [ "$i" -lt "$WAIT_VERIFY" ]; do
  if tr -d '\0' < "$OUT2" 2>/dev/null | grep -q "^verified "; then
    T4=$(date +%s%N)
    VERIFIED=1
    break
  fi
  sleep 0.001
  i=$((i + 1))
done
if [ "$VERIFIED" -ne 1 ]; then
  echo "restored guest did not print verified within timeout" >&2
  tr -d '\0' < "$OUT2" >&2 || true
  cat "$ERRF" >&2 || true
  exit 1
fi
VER_LINE=$(tr -d '\0' < "$OUT2" | grep "^verified " | head -n 1)

CKPT_NS=$((T1 - T0))
REST_NS=$((T3 - T2))
REST_VER_NS=$((T4 - T2))
echo "ckpt_ns=$CKPT_NS restore_ns=$REST_NS restore_verified_ns=$REST_VER_NS ckpt_bytes=$CKPT_BYTES"
echo "$READY_LINE"
echo "$VER_LINE"
echo "$RES_LINE"
"#;

    let mut cmd = Command::new("unshare");
    cmd.args(["-Urm", "--", "sh", "-c", SCRIPT, "_"])
        .arg(runsc_path)
        .arg(platform)
        .arg(&root_dir)
        .arg(&bundle_dir)
        .arg(&ckpt_dir)
        .arg(&out1)
        .arg(&out2)
        .arg(&errf)
        .arg(probe_path)
        .arg(wait_iters_ready.to_string())
        .arg(wait_iters_verify.to_string());

    let (stdout, _) = run_cmd_capture(cmd, timeout).map_err(|err| {
        let err_detail = fs::read_to_string(&errf)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let full = match err_detail {
            Some(d) => format!("{err}; {d}"),
            None => err,
        };
        let short = full.lines().next().unwrap_or(&full);
        format!("unshare -Urm OCI verified checkpoint unavailable: {short}")
    })?;

    let ckpt_ns = parse_kv_f64(&stdout, "ckpt_ns=")
        .ok_or_else(|| format!("missing ckpt_ns in runsc output: {}", stdout.trim()))?;
    let rest_ns = parse_kv_f64(&stdout, "restore_ns=")
        .ok_or_else(|| format!("missing restore_ns in runsc output: {}", stdout.trim()))?;
    let rest_ver_ns = parse_kv_f64(&stdout, "restore_verified_ns=").ok_or_else(|| {
        format!(
            "missing restore_verified_ns in runsc output: {}",
            stdout.trim()
        )
    })?;
    let ckpt_bytes = parse_kv_u64(&stdout, "ckpt_bytes=").unwrap_or(0);

    let expected = parse_kv_str(&stdout, "expected=").ok_or_else(|| {
        format!(
            "missing expected checksum in runsc output: {}",
            stdout.trim()
        )
    })?;
    let verified_line = stdout
        .lines()
        .find(|l| l.starts_with("verified "))
        .ok_or_else(|| format!("missing verified line in runsc output: {}", stdout.trim()))?;
    let got_pages = parse_kv_u64(verified_line, "pages=").unwrap_or(0) as usize;
    let mismatches = parse_kv_u64(verified_line, "mismatches=").unwrap_or(u64::MAX);
    let checksum = parse_kv_str(verified_line, "checksum=").unwrap_or("");
    let scan_ns = parse_kv_f64(verified_line, "scan_ns=")
        .ok_or_else(|| format!("missing scan_ns in `{verified_line}`"))?;
    if got_pages != pages || mismatches != 0 || checksum != expected {
        return Err(format!(
            "runsc full-scan verification mismatch: pages={got_pages} (want {pages}), mismatches={mismatches}, checksum={checksum} (want {expected})"
        ));
    }

    let res_line = stdout
        .lines()
        .find(|l| l.starts_with("residency_pages="))
        .ok_or_else(|| format!("missing residency line in runsc output: {}", stdout.trim()))?;
    let residency = parse_residency_line(res_line)?;

    Ok(RunscScalingSample {
        checkpoint_ms: ckpt_ns / 1_000_000.0,
        checkpoint_kib: ckpt_bytes / 1024,
        restore_ms: rest_ns / 1_000_000.0,
        restore_verified_ms: Some(rest_ver_ns / 1_000_000.0),
        scan_ms: Some(scan_ns / 1_000_000.0),
        pre_restore_residency: Some(residency),
    })
}

fn read_proc_io_read_bytes(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("read_bytes:") {
            return rest.trim().parse::<u64>().ok();
        }
    }
    None
}

#[cfg(unix)]
struct ControlLink {
    conn: std::os::unix::net::UnixStream,
    stdout_rx: Receiver<String>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
}

#[cfg(unix)]
impl ControlLink {
    fn handshake(
        conn: std::os::unix::net::UnixStream,
        stdout_rx: Receiver<String>,
        stderr_lines: Arc<Mutex<Vec<String>>>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let _ = conn.set_read_timeout(Some(timeout));
        let _ = conn.set_write_timeout(Some(timeout));
        let mut link = Self {
            conn,
            stdout_rx,
            stderr_lines,
        };
        link.send(
            &RuntimeControlMessage::Hello {
                min_protocol_version: PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
            0,
        )?;
        match link.recv()? {
            RuntimeControlMessage::HelloAck { .. } => Ok(link),
            RuntimeControlMessage::Error { code, message } => Err(format!(
                "control Hello failed ({code}): {message} (stderr: {})",
                link.stderr_summary()
            )),
            other => Err(format!("control Hello expected HelloAck, got {other:?}")),
        }
    }

    fn stderr_summary(&self) -> String {
        self.stderr_lines
            .lock()
            .map(|g| g.join(" | "))
            .unwrap_or_default()
    }

    fn send(&mut self, msg: &RuntimeControlMessage, seq: u64) -> Result<(), String> {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, seq)
            .map_err(|e| format!("encode control frame: {e}"))?;
        self.conn
            .write_all(&frame)
            .map_err(|e| format!("write control frame: {e}"))
    }

    fn recv(&mut self) -> Result<RuntimeControlMessage, String> {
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
        if len > 16 * 1024 * 1024 {
            return Err(format!("control frame payload too large: {len} bytes"));
        }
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
        RuntimeControlMessage::decode_frame(&full)
            .map(|(_, message)| message)
            .map_err(|e| format!("decode control message: {e}"))
    }

    fn recv_ready(&mut self, context: &str) -> Result<(), String> {
        loop {
            match self.recv()? {
                RuntimeControlMessage::Ready => return Ok(()),
                RuntimeControlMessage::GuestReady => continue,
                RuntimeControlMessage::Error { code, message } => {
                    return Err(format!(
                        "{context} failed ({code}): {message} (stderr: {})",
                        self.stderr_summary()
                    ));
                }
                other => {
                    return Err(format!(
                        "{context} expected Ready, got {other:?} (stderr: {})",
                        self.stderr_summary()
                    ));
                }
            }
        }
    }

    fn wait_stdout_line<F>(&self, pred: F, timeout: Duration) -> Result<String, String>
    where
        F: Fn(&str) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!(
                    "timed out waiting for warden stdout line; saw={seen:?}; stderr={}",
                    self.stderr_summary()
                ));
            }
            match self.stdout_rx.recv_timeout(rem) {
                Ok(line) => {
                    if pred(&line) {
                        return Ok(line);
                    }
                    seen.push(line);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "timed out waiting for warden stdout line; saw={seen:?}; stderr={}",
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

    fn wait_exited(&mut self) -> Result<ExitRecord, String> {
        loop {
            match self.recv()? {
                RuntimeControlMessage::Exited(rec) => return Ok(rec),
                RuntimeControlMessage::GuestReady => continue,
                RuntimeControlMessage::Error { code, message } => {
                    return Err(format!(
                        "warden error ({code}) waiting for Exited: {message} (stderr: {})",
                        self.stderr_summary()
                    ));
                }
                other => {
                    return Err(format!(
                        "unexpected control message while waiting for Exited: {other:?}"
                    ));
                }
            }
        }
    }

    fn drive_source_snapshot(
        &mut self,
        job_id: JobId,
        spec_blob: BlobId,
        lease_ms: u64,
        timeout: Duration,
    ) -> Result<(RuntimeSnapshotCommitted, f64), String> {
        self.send(
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob,
                lease_deadline_ms: lease_ms,
            }),
            1,
        )?;
        self.recv_ready("source StartColdBoot")?;
        self.wait_stdout_line(|l| l == "ready" || l.starts_with("ready "), timeout)?;

        let t_snap = Instant::now();
        self.send(
            &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Stop,
                parts: ProtoParts::FS_AND_MEMORY,
            }),
            2,
        )?;
        let committed = loop {
            match self.recv()? {
                RuntimeControlMessage::SnapshotCommitted(c) => break c,
                RuntimeControlMessage::GuestReady => continue,
                RuntimeControlMessage::Error { code, message } => {
                    return Err(format!(
                        "Stop snapshot failed ({code}): {message} (stderr: {})",
                        self.stderr_summary()
                    ));
                }
                other => {
                    return Err(format!(
                        "unexpected Stop snapshot reply: {other:?} (stderr: {})",
                        self.stderr_summary()
                    ));
                }
            }
        };
        let snapshot_ms = t_snap.elapsed().as_secs_f64() * 1000.0;

        self.send(
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
            3,
        )?;
        let exit1 = self.wait_exited()?;
        if exit1.reason != ExitReason::Moved {
            return Err(format!(
                "source warden after Stop snapshot expected Moved, got {:?}",
                exit1.reason
            ));
        }
        Ok((committed, snapshot_ms))
    }

    fn drive_restore_from_manifest(
        &mut self,
        job_id: JobId,
        manifest: BlobId,
        lease_ms: u64,
    ) -> Result<f64, String> {
        let t_restore = Instant::now();
        self.send(
            &RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
                job_id,
                worker_id: 2,
                attempt: Attempt(2),
                epoch: PlacementEpoch(2),
                manifest,
                spec_blob: BlobId::ZERO,
                mode: SpawnMode::Resume,
                lease_deadline_ms: lease_ms,
            }),
            1,
        )?;
        self.recv_ready("StartFromManifest restore")?;
        let restore_ms = t_restore.elapsed().as_secs_f64() * 1000.0;

        self.send(
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
            2,
        )?;
        let _ = self.wait_exited()?;
        Ok(restore_ms)
    }
}

#[cfg(unix)]
struct CpuControlWardenSession {
    child: ChildGuard,
    link: ControlLink,
    stdin: Option<std::process::ChildStdin>,
}

#[cfg(unix)]
impl CpuControlWardenSession {
    fn spawn(
        warden: &Path,
        platform: &str,
        control_sock: &Path,
        blob_dir: &Path,
        exit_journal: &Path,
        timeout: Duration,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(warden);
        if platform == "auto" {
            cmd.env_remove("RVISOR_PLATFORM");
        } else {
            cmd.env("RVISOR_PLATFORM", platform);
        }
        Self::spawn_cmd(cmd, control_sock, blob_dir, exit_journal, timeout)
    }

    fn spawn_cmd(
        mut cmd: Command,
        control_sock: &Path,
        blob_dir: &Path,
        exit_journal: &Path,
        timeout: Duration,
    ) -> Result<Self, String> {
        let prog = cmd.get_program().to_string_lossy().into_owned();
        cmd.args([
            "--control-socket",
            control_sock.to_str().ok_or("non-UTF8 control_sock")?,
            "--blob-dir",
            blob_dir.to_str().ok_or("non-UTF8 blob_dir")?,
            "--exit-journal",
            exit_journal.to_str().ok_or("non-UTF8 exit_journal")?,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn `{prog}`: {e}"))?;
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
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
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

        let connect_wait = timeout.min(Duration::from_secs(10));
        let deadline = Instant::now() + connect_wait;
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
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => {
                    return Err(format!(
                        "connect to control socket `{}` failed: {e}",
                        control_sock.display()
                    ));
                }
            }
        };

        let link = ControlLink::handshake(conn, rx, stderr_lines, timeout)?;
        Ok(Self {
            child: guard,
            link,
            stdin,
        })
    }

    fn pid(&mut self) -> u32 {
        self.child.inner_mut().id()
    }

    fn stderr_summary(&self) -> String {
        self.link.stderr_summary()
    }

    fn send(&mut self, msg: &RuntimeControlMessage, seq: u64) -> Result<(), String> {
        self.link.send(msg, seq)
    }

    fn recv(&mut self) -> Result<RuntimeControlMessage, String> {
        self.link.recv()
    }

    fn wait_stdout_line<F>(&self, pred: F, timeout: Duration) -> Result<String, String>
    where
        F: Fn(&str) -> bool,
    {
        self.link.wait_stdout_line(pred, timeout)
    }

    fn write_stdin_line(&mut self) -> Result<(), String> {
        let Some(ref mut stdin) = self.stdin else {
            return Err("warden stdin unavailable".to_owned());
        };
        stdin
            .write_all(b"\n")
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("write trigger to warden stdin: {e}"))
    }

    fn wait_exited(&mut self) -> Result<ExitRecord, String> {
        self.link.wait_exited()
    }

    fn finish(self) -> Result<(), String> {
        let Self {
            mut child,
            link,
            stdin,
        } = self;
        drop(stdin);
        drop(link);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match child.inner_mut().try_wait() {
                Ok(Some(_)) => {
                    child.mark_reaped();
                    return Ok(());
                }
                Err(e) => return Err(format!("wait warden exit: {e}")),
                Ok(None) => {}
            }
            if Instant::now() >= deadline {
                let _ = child.kill_and_wait_for(Duration::from_secs(5));
                return Err("warden did not exit within 30s".to_owned());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Measure `rvisor-warden` stop-snapshot, pre-restore cache residency, lazy restore-to-ready,
/// and restore-to-full-scan-verified via the warden control socket (`StartColdBoot` ->
/// `Snapshot(Stop)` -> `StartFromManifest(Resume)` -> stdin wake -> `verified`).
#[cfg(unix)]
fn measure_rvisor_scaling_verified(
    warden_bin: &Path,
    platform: &str,
    probe: &Path,
    pages: usize,
    work_dir: &Path,
    blob_dir: &Path,
    timeout: Duration,
) -> Result<RvisorScalingSample, String> {
    fs::create_dir_all(blob_dir).map_err(|e| format!("create blob dir: {e}"))?;
    let store = LocalDirStore::open(blob_dir).map_err(|e| format!("open blob store: {e}"))?;
    let elf = fs::read(probe).map_err(|e| format!("read probe ELF: {e}"))?;
    let (image, _) = store
        .put_data(&elf)
        .map_err(|e| format!("store probe ELF: {e}"))?;
    let spec = ColdBootSpec {
        image,
        argv: vec![
            "probe".to_owned(),
            "snapshot-verify".to_owned(),
            pages.to_string(),
        ],
        env: Vec::new(),
        tty: false,
        options: Default::default(),
    };
    let (spec_blob, _) = store
        .put_cold_boot_spec(&spec)
        .map_err(|e| format!("store ColdBootSpec: {e}"))?;

    let lease_ms = u64::try_from(timeout.as_millis())
        .unwrap_or(900_000)
        .max(120_000);
    let job_id = JobId::new(1, pages as u64 + 1);

    let sock1 = work_dir.join("warden-src.sock");
    let journal1 = work_dir.join("warden-src.journal");
    let sock2 = work_dir.join("warden-dst.sock");
    let journal2 = work_dir.join("warden-dst.journal");

    let (manifest_id, snapshot_ms, bytes_written, expected_checksum) = {
        let mut s1 = CpuControlWardenSession::spawn(
            warden_bin, platform, &sock1, blob_dir, &journal1, timeout,
        )?;
        s1.send(
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob,
                lease_deadline_ms: lease_ms,
            }),
            1,
        )?;
        match s1.recv()? {
            RuntimeControlMessage::Ready => {}
            other => {
                return Err(format!(
                    "source StartColdBoot expected Ready, got {other:?} (stderr: {})",
                    s1.stderr_summary()
                ));
            }
        }
        let ready_line = s1.wait_stdout_line(|l| l.starts_with("ready "), timeout)?;
        let expected = parse_kv_str(&ready_line, "expected=")
            .ok_or_else(|| format!("missing expected checksum in `{ready_line}`"))?
            .to_owned();

        let t_snap = Instant::now();
        s1.send(
            &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Stop,
                parts: ProtoParts::FS_AND_MEMORY,
            }),
            2,
        )?;
        let committed = match s1.recv()? {
            RuntimeControlMessage::SnapshotCommitted(c) => c,
            RuntimeControlMessage::Error { code, message } => {
                return Err(format!(
                    "Stop snapshot failed ({code}): {message} (stderr: {})",
                    s1.stderr_summary()
                ));
            }
            other => return Err(format!("unexpected Stop snapshot reply: {other:?}")),
        };
        let snapshot_ms = t_snap.elapsed().as_secs_f64() * 1000.0;

        s1.send(
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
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
        (
            committed.manifest,
            snapshot_ms,
            committed.bytes_written,
            expected,
        )
    };

    // Sample page-cache residency of the blob store immediately before restore (#2097).
    let residency = sample_dir_residency(probe, blob_dir)?;

    let mut s2 =
        CpuControlWardenSession::spawn(warden_bin, platform, &sock2, blob_dir, &journal2, timeout)?;
    let io_before = read_proc_io_read_bytes(s2.pid());

    let t_restore = Instant::now();
    s2.send(
        &RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
            job_id,
            worker_id: 2,
            attempt: Attempt(2),
            epoch: PlacementEpoch(2),
            manifest: manifest_id,
            spec_blob: BlobId::ZERO,
            mode: SpawnMode::Resume,
            lease_deadline_ms: lease_ms,
        }),
        1,
    )?;
    match s2.recv()? {
        RuntimeControlMessage::Ready => {}
        RuntimeControlMessage::Error { code, message } => {
            return Err(format!(
                "StartFromManifest restore failed ({code}): {message} (stderr: {})",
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
    let restore_ms = t_restore.elapsed().as_secs_f64() * 1000.0;

    s2.write_stdin_line()?;
    let verified_line = s2.wait_stdout_line(|l| l.starts_with("verified "), timeout)?;
    let restore_verified_ms = t_restore.elapsed().as_secs_f64() * 1000.0;
    let io_after = read_proc_io_read_bytes(s2.pid());
    let restore_read_bytes = match (io_before, io_after) {
        (Some(b), Some(a)) => Some(a.saturating_sub(b)),
        _ => None,
    };

    let got_pages = parse_kv_u64(&verified_line, "pages=").unwrap_or(0) as usize;
    let mismatches = parse_kv_u64(&verified_line, "mismatches=").unwrap_or(u64::MAX);
    let checksum = parse_kv_str(&verified_line, "checksum=").unwrap_or("");
    let scan_ns = parse_kv_f64(&verified_line, "scan_ns=")
        .ok_or_else(|| format!("missing scan_ns in `{verified_line}`"))?;
    if got_pages != pages || mismatches != 0 || checksum != expected_checksum {
        return Err(format!(
            "rvisor full-scan verification mismatch: pages={got_pages} (want {pages}), mismatches={mismatches}, checksum={checksum} (want {expected_checksum})"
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

    let _ = fs::remove_file(&sock1);
    let _ = fs::remove_file(&journal1);
    let _ = fs::remove_file(&sock2);
    let _ = fs::remove_file(&journal2);

    Ok(RvisorScalingSample {
        snapshot_ms,
        stw_ms: None,
        restore_ms,
        restore_verified_ms: Some(restore_verified_ms),
        scan_ms: Some(scan_ns / 1_000_000.0),
        data_kib: bytes_written / 1024,
        pre_restore_residency: Some(residency),
        restore_read_bytes,
    })
}

#[cfg(not(unix))]
fn measure_rvisor_scaling_verified(
    _warden_bin: &Path,
    _platform: &str,
    _probe: &Path,
    _pages: usize,
    _work_dir: &Path,
    _blob_dir: &Path,
    _timeout: Duration,
) -> Result<RvisorScalingSample, String> {
    Err("rvisor verified snapshot scaling requires Unix".to_owned())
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
    fn new_in(base: Option<&Path>, prefix: &str) -> Result<Self, String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = base.map_or_else(env::temp_dir, Path::to_path_buf);
        let dir = root.join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("create temp dir `{}`: {e}", dir.display()))?;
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

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_residency_and_snapshot_verify_work_natively() {
        let tmp = TempDir::new_in(None, "rvisor-probe-res-ver").expect("temp dir");
        let probe =
            prepare_probe_binary(&RuntimeBenchConfig::default(), &tmp.0).expect("compile probe");
        let ProbeArtifact::FullStatic {
            path: probe_path, ..
        } = probe
        else {
            panic!("expected FullStatic probe on Linux");
        };

        // 1. Test `probe residency` via sample_dir_residency on a freshly written 64 KiB file.
        let data_dir = tmp.0.join("res-data");
        fs::create_dir_all(&data_dir).expect("mkdir");
        fs::write(data_dir.join("a.bin"), vec![0xABu8; 65_536]).expect("write a.bin");
        let res = sample_dir_residency(&probe_path, &data_dir).expect("sample_dir_residency");
        assert_eq!(res.files, 1);
        assert_eq!(res.total_bytes, 65_536);
        assert_eq!(res.total_pages, 16);
        assert!(
            res.resident_pages > 0 && res.resident_pages <= 16,
            "unexpected residency: {res:?}"
        );

        // 2. Test `probe snapshot-verify 64` woken via stdin newline.
        let mut child = Command::new(&probe_path)
            .args(["snapshot-verify", "64"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn probe snapshot-verify");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(b"\n").expect("write trigger");
        drop(stdin);
        let out = child.wait_with_output().expect("wait probe");
        assert!(
            out.status.success(),
            "probe snapshot-verify failed: status={:?} stdout={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("ready pages=64 expected="),
            "stdout={stdout}"
        );
        assert!(
            stdout.contains("verified pages=64 mismatches=0 checksum="),
            "stdout={stdout}"
        );

        // 3. Test `probe snapshot-verify 64` woken via SIGUSR1 with stdin=/dev/null.
        let mut child2 = Command::new(&probe_path)
            .args(["snapshot-verify", "64"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn probe snapshot-verify usr1");
        let pid2 = child2.id();
        let stdout2 = child2.stdout.take().expect("stdout2");
        let mut reader = BufReader::new(stdout2);
        let mut ready_line = String::new();
        reader.read_line(&mut ready_line).expect("read ready");
        assert!(
            ready_line.starts_with("ready pages=64 expected="),
            "ready_line={ready_line:?}"
        );
        signal(pid2, "-USR1");
        let mut ver_line = String::new();
        reader.read_line(&mut ver_line).expect("read verified");
        let status2 = child2.wait().expect("wait child2");
        assert!(status2.success(), "child2 status={status2:?}");
        assert!(
            ver_line.starts_with("verified pages=64 mismatches=0 checksum="),
            "ver_line={ver_line:?}"
        );
    }

    #[cfg(unix)]
    fn read_mock_frame(
        stream: &mut std::os::unix::net::UnixStream,
    ) -> (u64, RuntimeControlMessage) {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr).expect("read mock header");
        let len = FrameHeader::decode(&hdr)
            .expect("decode mock header")
            .payload_len as usize;
        let mut full = hdr.to_vec();
        full.resize(FrameHeader::WIRE_LEN + len, 0);
        stream
            .read_exact(&mut full[FrameHeader::WIRE_LEN..])
            .expect("read mock payload");
        let (header, msg) = RuntimeControlMessage::decode_frame(&full).expect("decode mock frame");
        (header.correlation_id, msg)
    }

    #[cfg(unix)]
    fn write_mock_frame(
        stream: &mut std::os::unix::net::UnixStream,
        seq: u64,
        msg: &RuntimeControlMessage,
    ) {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, seq)
            .expect("encode mock frame");
        stream.write_all(&frame).expect("write mock frame");
    }

    #[cfg(unix)]
    fn mock_exit_record(
        job_id: JobId,
        worker_id: u64,
        epoch: u64,
        attempt: u32,
        reason: ExitReason,
    ) -> ExitRecord {
        ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id,
            reason,
            worker_id,
            epoch: PlacementEpoch(epoch),
            attempt: Attempt(attempt),
            exit_code: 0,
            exited_at_unix_ms: 1,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        }
    }

    #[cfg(unix)]
    #[test]
    fn control_snapshot_roundtrip_happy_path_over_unix_socket() {
        use std::os::unix::net::{UnixListener, UnixStream};

        let tmp = TempDir::new_in(None, "rvc-test").expect("temp dir");
        let probe_path = tmp.0.join("fake-probe");
        let fake_elf = b"\x7fELFmock-probe-binary";
        fs::write(&probe_path, fake_elf).expect("write fake probe");
        let blob_dir = tmp.0.join("blobs");

        let (store, spec_blob) = stage_probe_cold_boot_spec(&blob_dir, &probe_path, 16, Some(120))
            .expect("stage ColdBootSpec");
        let decoded_spec = store
            .get_cold_boot_spec(&spec_blob)
            .expect("read ColdBootSpec");
        assert_eq!(
            decoded_spec.argv,
            vec!["fake-probe", "snapshot", "16", "120"]
        );
        assert!(!decoded_spec.tty);
        assert!(decoded_spec.env.is_empty());

        let (data_blob, _) = store.put_data(&[0x5Au8; 8192]).expect("put data blob");
        let manifest_env = rvisor_blob::IndexEnvelope::new(
            rvisor_blob::IndexKind::Manifest,
            vec![data_blob],
            b"mock-manifest".to_vec(),
        );
        let (manifest_id, _) = store.put_index(&manifest_env).expect("put manifest");

        let job_id = JobId::new(1, 17);
        let lease_ms = 120_000;
        let timeout = Duration::from_secs(5);

        let sock1 = tmp.0.join("s1.sock");
        let listener1 = UnixListener::bind(&sock1).expect("bind mock src socket");
        let (stdout_tx1, stdout_rx1) = mpsc::channel();
        let src_server = thread::spawn(move || {
            let (mut conn, _) = listener1.accept().expect("accept src");
            let (seq, msg) = read_mock_frame(&mut conn);
            assert!(matches!(msg, RuntimeControlMessage::Hello { .. }));
            write_mock_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                },
            );

            let (seq, msg) = read_mock_frame(&mut conn);
            match msg {
                RuntimeControlMessage::StartColdBoot(req) => {
                    assert_eq!(req.job_id, job_id);
                    assert_eq!(req.spec_blob, spec_blob);
                    assert_eq!(req.attempt, Attempt(1));
                    assert_eq!(req.epoch, PlacementEpoch(1));
                }
                other => panic!("expected StartColdBoot, got {other:?}"),
            }
            write_mock_frame(&mut conn, seq, &RuntimeControlMessage::Ready);
            stdout_tx1
                .send("ready pages=16".to_owned())
                .expect("send guest ready");

            let (seq, msg) = read_mock_frame(&mut conn);
            match msg {
                RuntimeControlMessage::Snapshot(snap) => {
                    assert_eq!(snap.mode, SnapshotMode::Stop);
                    assert_eq!(snap.parts, ProtoParts::FS_AND_MEMORY);
                }
                other => panic!("expected Snapshot, got {other:?}"),
            }
            write_mock_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::SnapshotCommitted(RuntimeSnapshotCommitted {
                    manifest: manifest_id,
                    captured_parts: ProtoParts::FS_AND_MEMORY,
                    bytes_written: 65_536,
                }),
            );

            let (seq, msg) = read_mock_frame(&mut conn);
            assert!(matches!(msg, RuntimeControlMessage::Terminate(_)));
            write_mock_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::Exited(mock_exit_record(
                    job_id,
                    1,
                    1,
                    1,
                    ExitReason::Moved,
                )),
            );
        });

        let mut link1 = ControlLink::handshake(
            UnixStream::connect(&sock1).expect("connect src"),
            stdout_rx1,
            Arc::new(Mutex::new(Vec::new())),
            timeout,
        )
        .expect("src handshake");
        let (committed, snapshot_ms) = link1
            .drive_source_snapshot(job_id, spec_blob, lease_ms, timeout)
            .expect("drive_source_snapshot");
        src_server.join().expect("join src server");

        let data_bytes = snapshot_data_bytes(&store, &committed);
        assert_eq!(data_bytes, 65_536);
        assert_eq!(committed.manifest, manifest_id);

        let sock2 = tmp.0.join("s2.sock");
        let listener2 = UnixListener::bind(&sock2).expect("bind mock dst socket");
        let (_stdout_tx2, stdout_rx2) = mpsc::channel();
        let dst_server = thread::spawn(move || {
            let (mut conn, _) = listener2.accept().expect("accept dst");
            let (seq, msg) = read_mock_frame(&mut conn);
            assert!(matches!(msg, RuntimeControlMessage::Hello { .. }));
            write_mock_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                },
            );

            let (seq, msg) = read_mock_frame(&mut conn);
            match msg {
                RuntimeControlMessage::StartFromManifest(req) => {
                    assert_eq!(req.job_id, job_id);
                    assert_eq!(req.manifest, manifest_id);
                    assert_eq!(req.mode, SpawnMode::Resume);
                    assert_eq!(req.attempt, Attempt(2));
                    assert_eq!(req.epoch, PlacementEpoch(2));
                }
                other => panic!("expected StartFromManifest, got {other:?}"),
            }
            write_mock_frame(&mut conn, seq, &RuntimeControlMessage::Ready);

            let (seq, msg) = read_mock_frame(&mut conn);
            assert!(matches!(msg, RuntimeControlMessage::Terminate(_)));
            write_mock_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::Exited(mock_exit_record(
                    job_id,
                    2,
                    2,
                    2,
                    ExitReason::Killed,
                )),
            );
        });

        let mut link2 = ControlLink::handshake(
            UnixStream::connect(&sock2).expect("connect dst"),
            stdout_rx2,
            Arc::new(Mutex::new(Vec::new())),
            timeout,
        )
        .expect("dst handshake");
        let restore_ms = link2
            .drive_restore_from_manifest(job_id, committed.manifest, lease_ms)
            .expect("drive_restore_from_manifest");
        dst_server.join().expect("join dst server");

        let roundtrip = WardenSnapshotRoundtrip {
            snapshot_ms,
            stw_ms: None,
            restore_ms,
            data_bytes,
            manifest_digest: committed.manifest.digest,
        };
        assert!(roundtrip.snapshot_ms >= 0.0);
        assert!(roundtrip.restore_ms >= 0.0);
        assert_eq!(roundtrip.stw_ms, None);
        assert_eq!(roundtrip.data_bytes, 65_536);
        assert_eq!(roundtrip.manifest_digest, manifest_id.digest);
    }

    #[cfg(unix)]
    #[test]
    fn control_snapshot_propagates_early_error_frames() {
        use std::os::unix::net::{UnixListener, UnixStream};

        let tmp = TempDir::new_in(None, "rvc-err").expect("temp dir");
        let job_id = JobId::new(1, 99);
        let timeout = Duration::from_secs(5);

        // 1. Error on StartColdBoot
        let sock1 = tmp.0.join("e1.sock");
        let listener1 = UnixListener::bind(&sock1).expect("bind e1");
        let (_tx1, rx1) = mpsc::channel();
        let h1 = thread::spawn(move || {
            let (mut conn, _) = listener1.accept().expect("accept e1");
            let (seq, _) = read_mock_frame(&mut conn);
            write_mock_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                },
            );
            let (seq, _) = read_mock_frame(&mut conn);
            write_mock_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::Error {
                    code: -22,
                    message: "bad cold boot spec".to_owned(),
                },
            );
        });
        let mut link1 = ControlLink::handshake(
            UnixStream::connect(&sock1).expect("connect e1"),
            rx1,
            Arc::new(Mutex::new(Vec::new())),
            timeout,
        )
        .expect("handshake e1");
        let err1 = link1
            .drive_source_snapshot(job_id, BlobId::ZERO, 120_000, timeout)
            .expect_err("expected StartColdBoot error");
        assert!(
            err1.contains("-22") && err1.contains("bad cold boot spec"),
            "err1={err1}"
        );
        h1.join().expect("join h1");

        // 2. Error on StartFromManifest
        let sock2 = tmp.0.join("e2.sock");
        let listener2 = UnixListener::bind(&sock2).expect("bind e2");
        let (_tx2, rx2) = mpsc::channel();
        let h2 = thread::spawn(move || {
            let (mut conn, _) = listener2.accept().expect("accept e2");
            let (seq, _) = read_mock_frame(&mut conn);
            write_mock_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                },
            );
            let (seq, _) = read_mock_frame(&mut conn);
            write_mock_frame(
                &mut conn,
                seq,
                &RuntimeControlMessage::Error {
                    code: -5,
                    message: "corrupt manifest".to_owned(),
                },
            );
        });
        let mut link2 = ControlLink::handshake(
            UnixStream::connect(&sock2).expect("connect e2"),
            rx2,
            Arc::new(Mutex::new(Vec::new())),
            timeout,
        )
        .expect("handshake e2");
        let err2 = link2
            .drive_restore_from_manifest(job_id, BlobId::ZERO, 120_000)
            .expect_err("expected StartFromManifest error");
        assert!(
            err2.contains("-5") && err2.contains("corrupt manifest"),
            "err2={err2}"
        );
        h2.join().expect("join h2");
    }

    #[test]
    fn snapshot_data_bytes_uses_wire_bytes_or_manifest_tree_fallback() {
        let tmp = TempDir::new_in(None, "rvc-bytes").expect("temp dir");
        let store = LocalDirStore::open(&tmp.0).expect("open store");
        let (d1, m1) = store.put_data(&[1u8; 4096]).expect("put d1");
        let (d2, m2) = store.put_data(&[2u8; 12_288]).expect("put d2");
        let child_env = rvisor_blob::IndexEnvelope::new(
            rvisor_blob::IndexKind::ExtentTreeNode,
            vec![d1, d2, d1],
            b"extent-node".to_vec(),
        );
        let (child_id, child_meta) = store.put_index(&child_env).expect("put child index");
        let manifest_env = rvisor_blob::IndexEnvelope::new(
            rvisor_blob::IndexKind::Manifest,
            vec![child_id, d2],
            b"manifest-payload".to_vec(),
        );
        let (manifest_id, manifest_meta) = store.put_index(&manifest_env).expect("put manifest");

        let reported = RuntimeSnapshotCommitted {
            manifest: manifest_id,
            captured_parts: ProtoParts::FS_AND_MEMORY,
            bytes_written: 99_999,
        };
        assert_eq!(snapshot_data_bytes(&store, &reported), 99_999);

        let fallback = RuntimeSnapshotCommitted {
            manifest: manifest_id,
            captured_parts: ProtoParts::FS_AND_MEMORY,
            bytes_written: 0,
        };
        let expected = manifest_meta.size + child_meta.size + m1.size + m2.size;
        assert_eq!(snapshot_data_bytes(&store, &fallback), expected);
    }
}
