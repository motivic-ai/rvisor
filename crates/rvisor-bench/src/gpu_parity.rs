//! GPU checkpoint and restore parity scoreboard (`rvisor-bench gpu-parity`).
//!
//! One probe binary (`ckpt serve`, see `crates/rvisor-warden-gpu/tools/native_gpu_probe/ckpt.c`)
//! runs in every column: `native` (on the host, around the driver's own `cuda-checkpoint`),
//! `runsc` (gVisor, the comparison point) and `warden`. It launches a kernel over its device
//! memory in a loop and logs every launch with both clocks, and it checks every byte after any
//! gap. The scores are read from that log:
//!
//! - `live_interruption_ms`: the longest time between two completed launches on the source,
//!   from the last one before the checkpoint request to the first one after its acknowledgement
//!   (the probe's monotonic clock).
//! - `stop_to_durable_ms`: the stop request to every snapshot file and its directory `fsync`ed
//!   by this harness, after the runtime's own acknowledgement.
//! - `restore_to_ready_ms`: the restore request to the runtime's own "ready". What that word
//!   means differs per column, so this is never compared across columns on its own.
//! - `restore_to_verified_ms`: the restore request to the first full byte check that passes on
//!   the destination (wall clock on both sides, one host).
//!
//! With `--columns warden --clone`, a second warden starts from the live snapshot on the same
//! card while the source serves. The row times clone readiness and verification, measures the
//! longest source launch gap over that interval, and samples device memory with both running.
//!
//! A step that did not run is unavailable with its reason, never a pass and never a zero. Every
//! repeat is a raw row, failed ones included.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, JobId, PlacementEpoch, SnapshotMode, SnapshotParts, SpawnMode,
    WardenControlMessage, WardenSnapshot, WardenSnapshotCommitted, WardenStartColdBoot,
    WardenStartFromManifest, WardenTerminate,
};

use crate::drain::{ChildGuard, escape_json, percentile, write_atomic};
use crate::gpu::{
    AssembledGuestImage, OciCharDevice, RunscContainerGuard, RunscRootGuard,
    assemble_ckpt_guest_image, build_ckpt_probe, build_ckpt_ptx, discover_host_gpu0,
    discover_host_gpus, discover_nvidia_oci_devices, is_effective_root, privileged_cmd,
    resolve_probe_src_dir, runsc_root_arg, runsc_supports_driver, set_dir_mode_0755,
    sudo_noninteractive_ok, validate_confined_dir, write_gpu_oci_bundle,
};
use crate::gpu_snapshot::{
    ControlWardenSession, REAP_TIMEOUT, StampedLog, TempDirGuard, find_in_path, parse_blob_id_hex,
    read_kernel_release, read_nvidia_driver_version, realtime_ns, resolve_sibling_bin,
    run_command_with_timeout, select_host_gpu, spawn_gpuio_broker, verify_committed_gpu_manifest,
};
use crate::runtime::{probe_runsc_version, resolve_runsc_bin};
use crate::snapshot::format_byte_size;

pub const COLUMNS: [&str; 3] = ["native", "runsc", "warden"];

const LEASE_MS: u64 = 900_000;
const STEP_TIMEOUT: Duration = Duration::from_secs(600);
const RESTORE_START_ID: u64 = 1;
const SETTLE_OPS: usize = 20;

/// Every metric a row can carry: key, whether it is one of the four scores, and what it is.
pub const METRICS: &[(&str, bool, &str)] = &[
    (
        "live_interruption_ms",
        true,
        "longest gap between completed launches across a live checkpoint",
    ),
    (
        "stop_to_durable_ms",
        true,
        "stop request to snapshot files fsynced",
    ),
    (
        "restore_to_ready_ms",
        true,
        "restore request to the runtime's own ready",
    ),
    (
        "restore_to_verified_ms",
        true,
        "restore request to first full byte check passed",
    ),
    (
        "live_request_to_ack_ms",
        false,
        "live checkpoint request to acknowledgement",
    ),
    (
        "live_request_to_durable_ms",
        false,
        "live checkpoint request to snapshot files fsynced",
    ),
    (
        "live_ops_before_durable",
        false,
        "launches completed on the source between the live request and durable",
    ),
    (
        "stop_request_to_ack_ms",
        false,
        "stop request to acknowledgement",
    ),
    (
        "restore_to_first_op_ms",
        false,
        "restore request to first completed launch",
    ),
    (
        "source_full_check_ms",
        false,
        "the probe's first full check on the source: the end of the launch before it to its own end",
    ),
    (
        "restore_full_check_ms",
        false,
        "the same on the destination, inside restore_to_verified_ms",
    ),
    (
        "live_restore_to_ready_ms",
        false,
        "restore of the live checkpoint: request to the runtime's own ready",
    ),
    (
        "live_restore_to_verified_ms",
        false,
        "restore of the live checkpoint: request to first full byte check passed",
    ),
    (
        "clone_to_ready_ms",
        false,
        "clone request to the second warden's ready",
    ),
    (
        "clone_to_verified_ms",
        false,
        "clone request to its first full byte check passed",
    ),
    (
        "clone_helper_resume_ms",
        false,
        "the guest helper's resume inside the clone",
    ),
    (
        "clone_disk_read_bytes",
        false,
        "storage bytes read by the clone's process tree, sampled after the harness sees the first full check (a lower bound from readable /proc/<pid>/io counters at sampling time)",
    ),
    (
        "clone_source_longest_gap_ms",
        false,
        "longest gap between completed source launches from clone request through verification",
    ),
    (
        "clone_device_used_bytes",
        false,
        "device memory in use with the verified clone and source running on the same card",
    ),
    (
        "restore_message_to_ready_ms",
        false,
        "the start message to ready, with the runtime's processes already started",
    ),
    (
        "helper_resume_ms",
        false,
        "the guest helper's resume inside the restore",
    ),
    (
        "resume_longest_gap_ms",
        false,
        "longest time the warden saw without a page brought in during the helper's resume, when it reports one",
    ),
    (
        "fault_after_ms",
        false,
        "start message to the injected restore fault",
    ),
    (
        "fault_read_bytes",
        false,
        "bytes the destination's processes had read from storage at the fault",
    ),
    (
        "fault_to_reply_ms",
        false,
        "restore fault to the warden's answer to the start message",
    ),
    (
        "fault_to_exit_ms",
        false,
        "restore fault to the end of the warden process",
    ),
    (
        "fault_helper_failed_ms",
        false,
        "the warden's time in the helper's resume until failure",
    ),
    (
        "fault_device_used_before_bytes",
        false,
        "device memory in use before the destination starts",
    ),
    (
        "fault_device_used_bytes",
        false,
        "device memory in use after the destination and its broker ended",
    ),
    ("driver_lock_ms", false, "cuda-checkpoint lock"),
    (
        "driver_checkpoint_ms",
        false,
        "cuda-checkpoint checkpoint (device to host)",
    ),
    (
        "driver_restore_ms",
        false,
        "cuda-checkpoint restore (host to device)",
    ),
    ("driver_unlock_ms", false, "cuda-checkpoint unlock"),
    ("device_bytes", false, "device memory the probe allocated"),
    (
        "live_snapshot_bytes",
        false,
        "bytes of the files the live checkpoint wrote",
    ),
    (
        "stop_snapshot_bytes",
        false,
        "bytes of the files the stop checkpoint wrote",
    ),
    (
        "stop_snapshot_files",
        false,
        "files the stop checkpoint wrote",
    ),
    (
        "stop_durable_listing_ms",
        false,
        "inside stop_to_durable_ms: the harness finding what to fsync (a listing of the whole store under Warden, of the image directory under runsc)",
    ),
    (
        "runsc_wrapper_ms",
        false,
        "an empty run of the wrapper every runsc command goes through (`sudo -n -- timeout`, or `timeout` as root); inside each runsc score, not subtracted",
    ),
    (
        "restore_disk_read_bytes",
        false,
        "bytes the destination's processes read from storage (/proc/<pid>/io read_bytes of those alive at the first full check: a lower bound)",
    ),
    (
        "live_restore_disk_read_bytes",
        false,
        "the same lower bound for the restore of the live checkpoint; with the cache kept, anything above a few MiB means part of that snapshot had left the page cache",
    ),
    (
        "restore_read_calls",
        false,
        "read system calls of the destination's processes (/proc/<pid>/io syscr, a lower bound likewise)",
    ),
    (
        "restore_read_call_bytes",
        false,
        "bytes those read calls returned (/proc/<pid>/io rchar)",
    ),
    (
        "backing_page_in_calls",
        false,
        "the warden's lazy backings during the helper's resume: page-in calls (its own counters, from its stderr line)",
    ),
    (
        "backing_pages_faulted",
        false,
        "the same: pages those calls installed",
    ),
    ("backing_blob_reads", false, "the same: reads of the store"),
    (
        "backing_read_bytes",
        false,
        "the same: bytes those reads returned",
    ),
    (
        "cache_dropped_bytes",
        false,
        "bytes of the snapshot files whose page cache was dropped before each restore (everything written to the store since the image import; the guest image stays cached in every column)",
    ),
    (
        "source_peak_rss_bytes",
        false,
        "sum of VmHWM over the source runtime's process tree; memory two of its processes map is counted in each",
    ),
    (
        "restore_peak_rss_bytes",
        false,
        "sum of VmHWM over the destination runtime's process tree, counted the same way",
    ),
    (
        "source_pss_bytes",
        false,
        "sum of Pss over the Warden source's process tree at the stop acknowledgement, shared memory counted once; natively the one process's peak RSS above is the figure to compare",
    ),
    (
        "restore_pss_bytes",
        false,
        "sum of Pss over the destination runtime's process tree after its first full check",
    ),
    (
        "clock_offset_min_ms",
        false,
        "smallest (harness read time - probe wall clock) over the launches; negative is a probe clock ahead",
    ),
    (
        "clock_offset_max_ms",
        false,
        "largest (harness read time - probe wall clock) over the launches",
    ),
];

/// What `--restore-fault` does to the restore from the stop snapshot while it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreFault {
    /// `SIGSTOP` to the destination's GPU broker, so that its driver calls stop returning.
    StallBroker,
    /// `Terminate` on the destination's control socket.
    Terminate,
}

impl RestoreFault {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "stall-broker" => Ok(Self::StallBroker),
            "terminate" => Ok(Self::Terminate),
            _ => Err(format!(
                "unknown --restore-fault `{raw}` (expected stall-broker or terminate)"
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuParityConfig {
    pub vram_sizes: Vec<u64>,
    pub runs: usize,
    pub columns: Vec<String>,
    pub warden: Option<PathBuf>,
    pub gpuio_broker: Option<PathBuf>,
    pub cuda_checkpoint: Option<PathBuf>,
    pub runsc: Option<PathBuf>,
    /// Drop the page cache of every snapshot file in the store before each restore.
    pub drop_cache: bool,
    pub clone_live: bool,
    pub restore_fault: Option<RestoreFault>,
    pub restore_fault_after: Duration,
    pub restore_fault_reply_within: Option<Duration>,
}

impl Default for GpuParityConfig {
    fn default() -> Self {
        Self {
            vram_sizes: vec![1 << 30, 4 << 30],
            runs: 3,
            columns: COLUMNS.iter().map(|c| (*c).to_owned()).collect(),
            warden: None,
            gpuio_broker: None,
            cuda_checkpoint: None,
            runsc: None,
            drop_cache: true,
            clone_live: false,
            restore_fault: None,
            restore_fault_after: Duration::from_secs(30),
            restore_fault_reply_within: None,
        }
    }
}

impl GpuParityConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.runs == 0 {
            return Err("--runs must be at least 1".to_owned());
        }
        if self.vram_sizes.is_empty() || self.vram_sizes.iter().any(|&b| b < (1 << 20)) {
            return Err("--vram-sizes needs sizes of at least 1 MiB".to_owned());
        }
        if self.restore_fault.is_some() && self.columns != ["warden"] {
            return Err("--restore-fault requires --columns to be exactly warden".to_owned());
        }
        if self.clone_live && self.columns != ["warden"] {
            return Err("--clone requires --columns to be exactly warden".to_owned());
        }
        if self.clone_live && self.restore_fault.is_some() {
            return Err("--clone cannot be used with --restore-fault".to_owned());
        }
        if self.restore_fault_after.is_zero() {
            return Err("--restore-fault-after requires a positive integer in seconds".to_owned());
        }
        if self.restore_fault_after >= STEP_TIMEOUT {
            return Err(format!(
                "--restore-fault-after must be less than {} seconds",
                STEP_TIMEOUT.as_secs()
            ));
        }
        if let Some(limit) = self.restore_fault_reply_within {
            if self.restore_fault.is_none() {
                return Err("--restore-fault-reply-within requires --restore-fault".to_owned());
            }
            if limit.is_zero() || limit.subsec_nanos() != 0 {
                return Err(
                    "--restore-fault-reply-within requires a positive integer in seconds"
                        .to_owned(),
                );
            }
        }
        if self.columns.is_empty() {
            return Err("--columns must name at least one column".to_owned());
        }
        for c in &self.columns {
            if !COLUMNS.contains(&c.as_str()) {
                return Err(format!(
                    "unknown column `{c}` (expected {})",
                    COLUMNS.join(", ")
                ));
            }
        }
        Ok(())
    }

    fn fault_description(&self) -> Option<String> {
        let name = match self.restore_fault? {
            RestoreFault::StallBroker => "stall-broker",
            RestoreFault::Terminate => "terminate",
        };
        let mut text = format!("{name} after {} s", self.restore_fault_after.as_secs());
        if let Some(limit) = self.restore_fault_reply_within {
            text.push_str(&format!(", reply within {} s", limit.as_secs()));
        }
        Some(text)
    }
}

/// One line of the probe's serving log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeLine {
    Ready {
        pid: u32,
        dev_bytes: u64,
    },
    Op {
        seq: u64,
        mono_done_ns: u64,
        real_done_ns: u64,
    },
    Full {
        seq: u64,
        mismatches: u64,
        real_done_ns: u64,
        ok: bool,
    },
    Failed(String),
    Other,
}

fn kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|tok| tok.strip_prefix(key)?.strip_prefix('='))
}

fn kv_u64(line: &str, key: &str) -> Option<u64> {
    kv(line, key)?.parse().ok()
}

pub fn parse_probe_line(line: &str) -> ProbeLine {
    let line = line.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    let parsed = if line.starts_with("READY ") {
        (|| {
            Some(ProbeLine::Ready {
                pid: kv(line, "pid")?.parse().ok()?,
                dev_bytes: kv_u64(line, "dev_bytes")?,
            })
        })()
    } else if line.starts_with("OP ") && line.ends_with(" ok") {
        (|| {
            Some(ProbeLine::Op {
                seq: kv_u64(line, "seq")?,
                mono_done_ns: kv_u64(line, "mono_done_ns")?,
                real_done_ns: kv_u64(line, "real_done_ns")?,
            })
        })()
    } else if line.starts_with("FULL ") {
        (|| {
            Some(ProbeLine::Full {
                seq: kv_u64(line, "seq")?,
                mismatches: kv_u64(line, "mismatches")?,
                real_done_ns: kv_u64(line, "real_done_ns")?,
                ok: line.ends_with(" ok"),
            })
        })()
    } else if line.starts_with("OP ") {
        Some(ProbeLine::Failed(line.to_owned()))
    } else {
        Some(ProbeLine::Other)
    };
    parsed.unwrap_or_else(|| ProbeLine::Failed(format!("unparseable probe line: `{line}`")))
}

/// A completed launch: `(seq, mono_done_ns, real_done_ns)`.
type Op = (u64, u64, u64);

fn ops_of(lines: &[(u64, String)]) -> Vec<Op> {
    lines
        .iter()
        .filter_map(|(_, l)| match parse_probe_line(l) {
            ProbeLine::Op {
                seq,
                mono_done_ns,
                real_done_ns,
            } => Some((seq, mono_done_ns, real_done_ns)),
            _ => None,
        })
        .collect()
}

/// The longest time between two consecutive completed launches, from the last one completed
/// at or before `request_real_ns` to the first one completed after `ack_real_ns`.
pub fn live_interruption_ms(
    ops: &[Op],
    request_real_ns: u64,
    ack_real_ns: u64,
) -> Result<f64, String> {
    let before = ops
        .iter()
        .rposition(|&(_, _, real)| real <= request_real_ns)
        .ok_or("no launch completed before the checkpoint request")?;
    let after = ops
        .iter()
        .position(|&(_, _, real)| real > ack_real_ns)
        .ok_or("no launch completed on the source after the checkpoint was acknowledged")?;
    if ack_real_ns < request_real_ns || before > after {
        return Err("the wall clock went backwards across the checkpoint".into());
    }
    let mut longest = 0u64;
    for pair in ops[before..=after].windows(2) {
        if pair[0].0.checked_add(1) != Some(pair[1].0) {
            return Err(format!(
                "launch sequence jumps from {} to {} across the checkpoint",
                pair[0].0, pair[1].0
            ));
        }
        longest = longest.max(pair[1].1.saturating_sub(pair[0].1));
    }
    Ok(longest as f64 / 1e6)
}

fn ops_completed_between(ops: &[Op], from_real_ns: u64, to_real_ns: u64) -> usize {
    ops.iter()
        .filter(|&&(_, _, real)| real > from_real_ns && real <= to_real_ns)
        .count()
}

fn clone_source_gap(
    lines: &[(u64, String)],
    request_line: usize,
    request: u64,
    verified: u64,
) -> Option<Result<f64, String>> {
    let Some(start) = lines.get(..request_line).and_then(|prefix| {
        prefix
            .iter()
            .rposition(|(_, line)| matches!(parse_probe_line(line), ProbeLine::Op { .. }))
    }) else {
        return Some(Err(
            "no source launch logged before the clone request".into()
        ));
    };
    if let Err(e) = check_clocks("the source", &lines[start..]) {
        return Some(Err(e));
    }
    let ops = ops_of(&lines[start..]);
    if ops.windows(2).any(|pair| pair[0].2 > pair[1].2) || ops[0].2 > request || request > verified
    {
        return Some(Err(
            "realtime went backwards across the clone request and verification".into(),
        ));
    }
    (ops.last()?.2 > verified).then(|| live_interruption_ms(&ops, request, verified))
}

/// One repeat of one column at one size.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunRow {
    pub column: String,
    pub vram_bytes: u64,
    pub run: usize,
    pub values: BTreeMap<&'static str, f64>,
    pub unavailable: BTreeMap<&'static str, String>,
    pub error: Option<String>,
}

impl RunRow {
    fn new(column: &str, vram_bytes: u64, run: usize) -> Self {
        Self {
            column: column.to_owned(),
            vram_bytes,
            run,
            ..Self::default()
        }
    }

    fn set(&mut self, key: &'static str, value: f64) {
        debug_assert!(METRICS.iter().any(|m| m.0 == key));
        self.values.insert(key, value);
    }

    fn lacks(&mut self, keys: &[&'static str], reason: &str) {
        for key in keys {
            self.unavailable.insert(key, reason.to_owned());
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuParityReport {
    pub kernel: String,
    pub driver_version: Option<String>,
    pub gpu_name: Option<String>,
    pub probe_sha256: Option<String>,
    pub runsc_version: Option<String>,
    pub clone_live: bool,
    pub restore_fault: Option<String>,
    pub cache: &'static str,
    pub columns: Vec<String>,
    pub column_unavailable: BTreeMap<String, String>,
    pub rows: Vec<RunRow>,
}

impl GpuParityReport {
    /// The report of a host where the probe cannot be built: no column can run.
    fn without_probe(mut self, why: &str) -> Self {
        for column in &self.columns {
            self.column_unavailable
                .insert(column.clone(), format!("the probe was not built: {why}"));
        }
        self
    }

    /// True when every requested column produced every repeat without an error, and every
    /// score of every column has a value or a reason.
    pub fn passed(&self) -> bool {
        self.column_unavailable.is_empty()
            && !self.rows.is_empty()
            && self.rows.iter().all(|r| r.error.is_none())
            && self.unexplained_scores().is_empty()
    }

    /// `(column, size, score)` for every score a column ran for and neither measured,
    /// marked unavailable, nor failed.
    pub fn unexplained_scores(&self) -> Vec<(String, u64, &'static str)> {
        let mut ran: Vec<(&str, u64)> = self
            .rows
            .iter()
            .map(|r| (r.column.as_str(), r.vram_bytes))
            .collect();
        ran.sort_unstable();
        ran.dedup();
        let mut out = Vec::new();
        for (column, size) in ran {
            for &(key, score, _) in METRICS {
                if score && self.cell(column, size, key) == UNEXPLAINED {
                    out.push((column.to_owned(), size, key));
                }
            }
        }
        out
    }

    fn samples(&self, column: &str, vram_bytes: u64, key: &str) -> Vec<f64> {
        self.rows
            .iter()
            .filter(|r| r.column == column && r.vram_bytes == vram_bytes && r.error.is_none())
            .filter_map(|r| r.values.get(key).copied())
            .collect()
    }

    fn cell(&self, column: &str, vram_bytes: u64, key: &str) -> String {
        if let Some(reason) = self.column_unavailable.get(column) {
            return format!("unavailable: {reason}");
        }
        let mut samples = self.samples(column, vram_bytes, key);
        if samples.is_empty() {
            let rows: Vec<&RunRow> = self
                .rows
                .iter()
                .filter(|r| r.column == column && r.vram_bytes == vram_bytes)
                .collect();
            if let Some(reason) = rows.iter().find_map(|r| r.unavailable.get(key)) {
                return format!("unavailable: {reason}");
            }
            let score = METRICS.iter().any(|m| m.0 == key && m.1);
            return if !score || rows.is_empty() {
                String::new()
            } else if rows.iter().any(|r| r.error.is_some()) {
                "failed (see raw rows)".to_owned()
            } else {
                UNEXPLAINED.to_owned()
            };
        }
        samples.sort_by(f64::total_cmp);
        let unit = |v: f64| {
            if key.ends_with("_bytes") {
                format!("{:.1} MiB", v / (1u64 << 20) as f64)
            } else if key.ends_with("_ms") {
                format!("{v:.1}")
            } else {
                format!("{v:.0}")
            }
        };
        format!(
            "{} [{} .. {}] (n={})",
            unit(percentile(&samples, 50.0)),
            unit(samples[0]),
            unit(samples[samples.len() - 1]),
            samples.len()
        )
    }

    pub fn render_table(&self) -> String {
        let mut out = String::new();
        out.push_str("=== rvisor GPU checkpoint parity scoreboard ===\n");
        out.push_str(&format!(
            "kernel: {} | driver: {} | gpu: {} | snapshot page cache before each restore: {}\n",
            self.kernel,
            self.driver_version.as_deref().unwrap_or("unknown"),
            self.gpu_name.as_deref().unwrap_or("unknown"),
            self.cache
        ));
        out.push_str(&format!(
            "probe sha256: {} | runsc: {}\n",
            self.probe_sha256.as_deref().unwrap_or("unknown"),
            self.runsc_version.as_deref().unwrap_or("not run")
        ));
        if let Some(fault) = &self.restore_fault {
            out.push_str(&format!("restore fault: {fault}\n"));
        }
        if self.clone_live {
            out.push_str("clone: live snapshot on the source GPU\n");
        }
        for (column, reason) in &self.column_unavailable {
            out.push_str(&format!("column {column} unavailable: {reason}\n"));
        }
        out.push_str("cells: median [min .. max] (n) over the repeats that completed\n");
        let mut sizes: Vec<u64> = self.rows.iter().map(|r| r.vram_bytes).collect();
        sizes.sort_unstable();
        sizes.dedup();
        for size in sizes {
            out.push_str(&format!(
                "\n--- device memory {} ---\n",
                format_byte_size(size)
            ));
            out.push_str("| metric |");
            for c in &self.columns {
                out.push_str(&format!(" {c} |"));
            }
            out.push_str("\n|---|");
            out.push_str(&"---|".repeat(self.columns.len()));
            out.push('\n');
            for &(key, score, _) in METRICS {
                let cells: Vec<String> = self
                    .columns
                    .iter()
                    .map(|c| self.cell(c, size, key))
                    .collect();
                let measured_somewhere = cells
                    .iter()
                    .zip(&self.columns)
                    .any(|(cell, c)| !cell.is_empty() && !self.column_unavailable.contains_key(c));
                if !measured_somewhere {
                    continue;
                }
                out.push_str(&format!(
                    "| {}{key} |",
                    if score { "**score** " } else { "" }
                ));
                for cell in cells {
                    out.push_str(&format!(" {cell} |"));
                }
                out.push('\n');
            }
        }
        let failed: Vec<&RunRow> = self.rows.iter().filter(|r| r.error.is_some()).collect();
        if !failed.is_empty() {
            out.push_str("\nfailed repeats:\n");
            for r in failed {
                out.push_str(&format!(
                    "- {} {} run {}: {}\n",
                    r.column,
                    format_byte_size(r.vram_bytes),
                    r.run,
                    r.error.as_deref().unwrap_or_default()
                ));
            }
        }
        out
    }

    pub fn to_json(&self) -> String {
        let opt = |v: &Option<String>| match v {
            Some(s) => format!("\"{}\"", escape_json(s)),
            None => "null".to_owned(),
        };
        let rows: Vec<String> = self
            .rows
            .iter()
            .map(|r| {
                let values: Vec<String> = r
                    .values
                    .iter()
                    .map(|(k, v)| format!("\"{k}\":{v}"))
                    .collect();
                let lacks: Vec<String> = r
                    .unavailable
                    .iter()
                    .map(|(k, v)| format!("\"{k}\":\"{}\"", escape_json(v)))
                    .collect();
                format!(
                    "{{\"column\":\"{}\",\"vram_bytes\":{},\"run\":{},\"values\":{{{}}},\"unavailable\":{{{}}},\"error\":{}}}",
                    r.column,
                    r.vram_bytes,
                    r.run,
                    values.join(","),
                    lacks.join(","),
                    opt(&r.error)
                )
            })
            .collect();
        let column_unavailable: Vec<String> = self
            .column_unavailable
            .iter()
            .map(|(k, v)| format!("\"{k}\":\"{}\"", escape_json(v)))
            .collect();
        let clone = if self.clone_live {
            "\"clone\":true,"
        } else {
            ""
        };
        format!(
            "{{\"scoreboard\":\"gpu-parity\",\"kernel\":\"{}\",\"driver_version\":{},\"gpu_name\":{},\"probe_sha256\":{},\"runsc_version\":{},\"restore_fault\":{},{clone}\"cache\":\"{}\",\"column_unavailable\":{{{}}},\"rows\":[{}]}}",
            escape_json(&self.kernel),
            opt(&self.driver_version),
            opt(&self.gpu_name),
            opt(&self.probe_sha256),
            opt(&self.runsc_version),
            opt(&self.restore_fault),
            self.cache,
            column_unavailable.join(","),
            rows.join(",")
        )
    }

    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &self.to_json())
    }
}

fn wait_log<T>(
    log: &StampedLog,
    timeout: Duration,
    what: &str,
    mut pred: impl FnMut(&[(u64, String)]) -> Option<Result<T, String>>,
) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let found = {
            let lines = log
                .lock()
                .map_err(|_| "probe log lock poisoned".to_owned())?;
            if let Some(bad) = lines
                .iter()
                .find(|(_, l)| matches!(parse_probe_line(l), ProbeLine::Failed(_)))
            {
                return Err(format!("probe reported a failure: `{}`", bad.1));
            }
            pred(&lines)
        };
        if let Some(res) = found {
            return res;
        }
        if Instant::now() >= deadline {
            let tail: Vec<String> = log
                .lock()
                .map(|l| l.iter().rev().take(3).map(|(_, s)| s.clone()).collect())
                .unwrap_or_default();
            return Err(format!(
                "timed out after {}s waiting for {what}; last probe lines: {tail:?}",
                timeout.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Waits for `READY`, the first full check, and a few launches after it.
fn wait_serving(log: &StampedLog) -> Result<u64, String> {
    wait_log(log, STEP_TIMEOUT, "the probe to serve", |lines| {
        let mut dev_bytes = None;
        let mut full_at = None;
        for (i, (_, l)) in lines.iter().enumerate() {
            match parse_probe_line(l) {
                ProbeLine::Ready { dev_bytes: b, .. } => dev_bytes = Some(b),
                ProbeLine::Full { ok: true, .. } if full_at.is_none() => full_at = Some(i),
                ProbeLine::Full { ok: false, .. } => {
                    return Some(Err(format!("full check failed: `{l}`")));
                }
                _ => {}
            }
        }
        let settled = ops_of(&lines[full_at?..]).len() >= SETTLE_OPS;
        settled.then(|| dev_bytes.ok_or_else(|| "no READY line before serving".to_owned()))
    })
}

/// Waits for the full check that follows the gap and for a launch completed after
/// `after_real_ns`. The check can land just before the acknowledgement is read.
fn wait_served_after(log: &StampedLog, from_line: usize, after_real_ns: u64) -> Result<(), String> {
    wait_log(
        log,
        STEP_TIMEOUT,
        "a full check and a launch after the checkpoint",
        |lines| {
            let mut op_after = false;
            let mut checked = false;
            for (_, l) in &lines[from_line.min(lines.len())..] {
                match parse_probe_line(l) {
                    ProbeLine::Op { real_done_ns, .. } => op_after |= real_done_ns > after_real_ns,
                    ProbeLine::Full { ok: false, .. } => {
                        return Some(Err(format!("full check failed: `{l}`")));
                    }
                    ProbeLine::Full { ok: true, .. } => checked = true,
                    _ => {}
                }
            }
            (op_after && checked).then_some(Ok(()))
        },
    )
}

fn log_len(log: &StampedLog) -> usize {
    log.lock().map(|l| l.len()).unwrap_or(0)
}

fn log_snapshot(log: &StampedLog) -> Vec<(u64, String)> {
    log.lock().map(|l| l.clone()).unwrap_or_default()
}

fn set_clock_offsets(row: &mut RunRow, lines: &[(u64, String)]) {
    let offsets: Vec<f64> = lines
        .iter()
        .filter_map(|(read_ns, l)| match parse_probe_line(l) {
            ProbeLine::Op { real_done_ns, .. } => {
                Some((*read_ns as f64 - real_done_ns as f64) / 1e6)
            }
            _ => None,
        })
        .collect();
    if let Some(min) = offsets.iter().copied().min_by(f64::total_cmp) {
        row.set("clock_offset_min_ms", min);
    }
    if let Some(max) = offsets.iter().copied().max_by(f64::total_cmp) {
        row.set("clock_offset_max_ms", max);
    }
}

/// How long the probe's first full check took: from the end of the launch it follows to its own
/// end.
fn first_full_check_ms(lines: &[(u64, String)]) -> Option<f64> {
    let mut last_op = None;
    for (_, l) in lines {
        match parse_probe_line(l) {
            ProbeLine::Op {
                seq, real_done_ns, ..
            } => last_op = Some((seq, real_done_ns)),
            ProbeLine::Full {
                seq, real_done_ns, ..
            } => {
                let (op_seq, op_done) = last_op?;
                return (op_seq == seq).then(|| ms_between(op_done, real_done_ns));
            }
            _ => {}
        }
    }
    None
}

fn set_first_full_check(row: &mut RunRow, key: &'static str, lines: &[(u64, String)]) {
    if let Some(ms) = first_full_check_ms(lines) {
        row.set(key, ms);
    }
}

fn ms_between(from_real_ns: u64, to_real_ns: u64) -> f64 {
    (to_real_ns as f64 - from_real_ns as f64) / 1e6
}

/// Every file under `dir` with its length and modification time.
type Listing = BTreeMap<PathBuf, (u64, Option<SystemTime>)>;

fn list_files(dir: &Path) -> Result<Listing, String> {
    let mut files = Listing::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(d) = pending.pop() {
        for entry in fs::read_dir(&d).map_err(|e| format!("read {}: {e}", d.display()))? {
            let entry = entry.map_err(|e| format!("read {}: {e}", d.display()))?;
            let meta = entry
                .metadata()
                .map_err(|e| format!("stat {}: {e}", entry.path().display()))?;
            if meta.is_dir() {
                pending.push(entry.path());
            } else if meta.is_file() {
                files.insert(entry.path(), (meta.len(), meta.modified().ok()));
            }
        }
    }
    Ok(files)
}

/// The files under `dir` that `before` does not have as they are now, and their total length.
fn new_files(dir: &Path, before: &Listing) -> Result<(Vec<PathBuf>, u64), String> {
    let mut files = Vec::new();
    let mut bytes = 0u64;
    for (path, state) in list_files(dir)? {
        if before.get(&path) != Some(&state) {
            bytes += state.0;
            files.push(path);
        }
    }
    Ok((files, bytes))
}

/// `fsync`s every file under `dir` that `before` does not have as it is now, and the
/// directories holding them. Returns those files, their total length and the milliseconds the
/// listing took.
fn fsync_new_files(dir: &Path, before: &Listing) -> Result<(Vec<PathBuf>, u64, f64), String> {
    let t0 = Instant::now();
    let (files, bytes) = new_files(dir, before)?;
    let listing_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut dirs = Vec::new();
    for path in &files {
        fs::File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("fsync {}: {e}", path.display()))?;
        dirs.extend(path.parent().map(Path::to_path_buf));
    }
    dirs.sort();
    dirs.dedup();
    for d in dirs {
        fs::File::open(&d)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("fsync {}: {e}", d.display()))?;
    }
    Ok((files, bytes, listing_ms))
}

/// Drops the page cache of each file, one file at a time (`POSIX_FADV_DONTNEED`, through
/// `dd iflag=nocache count=0` when it takes privilege to open the file), so nothing else on a
/// shared host is touched.
fn drop_page_cache(files: &[PathBuf], use_sudo: bool) -> Result<(), String> {
    for f in files {
        if !use_sudo {
            fs::File::open(f)
                .and_then(|file| {
                    file.sync_all()?;
                    Ok(rustix::fs::fadvise(
                        &file,
                        0,
                        None,
                        rustix::fs::Advice::DontNeed,
                    )?)
                })
                .map_err(|e| format!("drop page cache of {}: {e}", f.display()))?;
            continue;
        }
        let status = privileged_cmd(use_sudo, "dd")
            .arg(format!("if={}", f.display()))
            .args(["iflag=nocache", "count=0", "status=none"])
            .stdin(Stdio::null())
            .status()
            .map_err(|e| format!("dd iflag=nocache: {e}"))?;
        if !status.success() {
            return Err(format!("dd iflag=nocache {} exited {status}", f.display()));
        }
    }
    Ok(())
}

/// Drops the page cache of everything each directory has gained since its listing, whichever
/// snapshot or repeat wrote it. Returns the bytes of those files.
fn drop_caches_since(stores: &[(&Path, &Listing)], use_sudo: bool) -> Result<f64, String> {
    let mut total = 0u64;
    for (dir, before) in stores {
        let (files, bytes) = new_files(dir, before)?;
        drop_page_cache(&files, use_sudo)?;
        total += bytes;
    }
    Ok(total as f64)
}

/// `root` and its descendants.
fn tree_pids(root: u32) -> Vec<u32> {
    let mut parent_of = BTreeMap::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(ppid) = proc_field(pid, "status", "PPid:") {
            parent_of.insert(pid, ppid as u32);
        }
    }
    let mut tree = vec![root];
    let mut i = 0;
    while i < tree.len() {
        for (&pid, &ppid) in &parent_of {
            if ppid == tree[i] && !tree.contains(&pid) {
                tree.push(pid);
            }
        }
        i += 1;
    }
    tree
}

fn proc_field(pid: u32, file: &str, name: &str) -> Option<u64> {
    fs::read_to_string(format!("/proc/{pid}/{file}"))
        .ok()?
        .lines()
        .find_map(|l| {
            l.strip_prefix(name)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
}

/// The sum of one `/proc/<pid>/<file>` field over `root` and its descendants.
fn tree_sum(root: u32, file: &str, name: &str) -> Option<f64> {
    let values: Vec<u64> = tree_pids(root)
        .into_iter()
        .filter_map(|pid| proc_field(pid, file, name))
        .collect();
    (!values.is_empty()).then(|| values.iter().sum::<u64>() as f64)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat(stat: &str) -> Option<(u32, u64)> {
    let (_, fields) = stat.rsplit_once(')')?;
    let mut fields = fields.split_whitespace();
    Some((fields.nth(1)?.parse().ok()?, fields.nth(17)?.parse().ok()?))
}

type FaultTree = BTreeMap<u32, (u64, rustix::fd::OwnedFd)>;

fn pidfd_exited(fd: &rustix::fd::OwnedFd, deadline: Instant) -> Result<bool, String> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    loop {
        let timeout = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))
            .expect("pidfd wait is at most five seconds");
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Ok(false),
            Ok(_) if fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP) => {
                return Ok(true);
            }
            Ok(_) => {
                return Err(format!(
                    "unexpected pidfd poll events: {:?}",
                    fds[0].revents()
                ));
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(format!("poll pidfd: {e}")),
        }
    }
}

#[cfg(target_os = "linux")]
fn record_tree(root: u32, tree: &mut FaultTree) -> Result<(), String> {
    use rustix::process::{Pid, PidfdFlags, pidfd_open};

    for pid in tree_pids(root) {
        let raw = Pid::from_raw(pid as i32).ok_or("invalid destination PID")?;
        let fd = match pidfd_open(raw, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => continue,
            Err(e) => return Err(format!("pidfd_open({pid}): {e}")),
        };
        let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("read /proc/{pid}/stat: {e}")),
        };
        let (parent, start) =
            parse_proc_stat(&stat).ok_or_else(|| format!("invalid /proc/{pid}/stat"))?;
        if pid != root {
            let Some((_, parent_fd)) = tree.get(&parent) else {
                continue;
            };
            // Verify that the observed parent PID still belongs to the recorded parent.
            if pidfd_exited(parent_fd, Instant::now())? {
                continue;
            }
        }
        tree.insert(pid, (start, fd));
    }
    Ok(())
}

fn check_running(root: u32, tree: &FaultTree) -> Result<(), String> {
    match tree.get(&root) {
        Some((_, fd)) if !pidfd_exited(fd, Instant::now())? => Ok(()),
        _ => Err(format!(
            "destination warden {root} was not seen running just before the fault"
        )),
    }
}

#[cfg(not(target_os = "linux"))]
fn record_tree(_root: u32, _tree: &mut FaultTree) -> Result<(), String> {
    Err("recording destination pidfds requires Linux".to_owned())
}

fn signal(pid: u32, sig: &str) -> Result<(), String> {
    let status = Command::new("kill")
        .args([sig, &pid.to_string()])
        .status()
        .map_err(|e| format!("kill {sig} {pid}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("kill {sig} {pid}: {status}"))
    }
}

fn check_survivors(tree: FaultTree) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut errors = Vec::new();
    for (pid, (start, fd)) in tree {
        match pidfd_exited(&fd, deadline) {
            Ok(true) => continue,
            Err(e) => {
                errors.push(format!("pid {pid}: {e}"));
                continue;
            }
            Ok(false) => errors.push(format!(
                "destination pid {pid} (start {start}) survived the warden"
            )),
        }
        #[cfg(target_os = "linux")]
        if let Err(e) = rustix::process::pidfd_send_signal(&fd, rustix::process::Signal::KILL) {
            errors.push(format!("pidfd_send_signal({pid}): {e}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join(", "))
    }
}

fn parse_device_memory_bytes(stdout: &str) -> Option<u64> {
    stdout.trim().parse::<u64>().ok()?.checked_mul(1 << 20)
}

fn parse_device_used_and_total_bytes(stdout: &str) -> Option<(u64, u64)> {
    let mut lines = stdout.trim().lines();
    let (used, total) = lines.next()?.split_once(',')?;
    if lines.next().is_some() {
        return None;
    }
    Some((
        parse_device_memory_bytes(used)?,
        parse_device_memory_bytes(total)?,
    ))
}

fn query_device_memory(uuid: &str, fields: &str, timeout: Duration) -> Result<String, String> {
    if uuid.is_empty() {
        return Err("selected GPU has no UUID".to_owned());
    }
    let mut cmd = Command::new("nvidia-smi");
    cmd.args(["-i", uuid])
        .arg(format!("--query-gpu={fields}"))
        .arg("--format=csv,noheader,nounits");
    let (stdout, _, _) =
        run_command_with_timeout(cmd, timeout).map_err(|e| format!("nvidia-smi -i {uuid}: {e}"))?;
    Ok(stdout)
}

fn device_used_bytes(uuid: &str, timeout: Duration) -> Result<u64, String> {
    let stdout = query_device_memory(uuid, "memory.used", timeout)?;
    parse_device_memory_bytes(&stdout)
        .ok_or_else(|| format!("invalid nvidia-smi memory.used for {uuid}: {stdout:?}"))
}

fn device_used_and_total_bytes(uuid: &str) -> Result<(u64, u64), String> {
    let stdout = query_device_memory(uuid, "memory.used,memory.total", Duration::from_secs(10))?;
    parse_device_used_and_total_bytes(&stdout).ok_or_else(|| {
        format!("invalid nvidia-smi memory.used,memory.total for {uuid}: {stdout:?}")
    })
}

fn clone_fits(row: &mut RunRow, used: u64, device_bytes: u64, total: u64) -> bool {
    if u128::from(used) + u128::from(device_bytes) + (512 << 20) <= u128::from(total) {
        return true;
    }
    let reason = format!(
        "{used} bytes used + {device_bytes} probe bytes + 512 MiB exceeds {total} bytes total"
    );
    for &(key, _, _) in METRICS {
        if key.starts_with("clone_") {
            row.lacks(&[key], &reason);
        }
    }
    false
}

fn check_device_memory(row: &mut RunRow, uuid: &str, before: u64) -> Result<(), String> {
    let timeout = Duration::from_secs(10);
    let deadline = Instant::now() + timeout;
    let limit = before.saturating_add(64 << 20);
    let mut remaining = timeout;
    loop {
        let used = device_used_bytes(uuid, remaining)?;
        row.set("fault_device_used_bytes", used as f64);
        if used <= limit {
            return Ok(());
        }
        thread::sleep(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        );
        remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "GPU memory still above baseline + 64 MiB after 10s: {before} bytes before restore, {used} bytes after exit"
            ));
        }
    }
}

/// Sum of `VmHWM` over `root` and its descendants, in bytes.
fn tree_peak_rss_bytes(root: u32) -> Option<f64> {
    tree_sum(root, "status", "VmHWM:").map(|kib| kib * 1024.0)
}

/// Sum of `Pss` over `root` and its descendants, in bytes: a page two of them map counts once.
fn tree_pss_bytes(root: u32) -> Option<f64> {
    tree_sum(root, "smaps_rollup", "Pss:").map(|kib| kib * 1024.0)
}

fn spawn_logged(mut cmd: Command) -> Result<(ChildGuard, StampedLog), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard::new(cmd.spawn().map_err(|e| format!("spawn probe: {e}"))?);
    let stdout = child
        .inner_mut()
        .stdout
        .take()
        .ok_or("missing probe stdout")?;
    let log = StampedLog::default();
    let sink = Arc::clone(&log);
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(mut g) = sink.lock() {
                g.push((realtime_ns(), line));
            }
        }
    });
    Ok((child, log))
}

fn timed(mut cmd: Command, what: &str) -> Result<f64, String> {
    let t0 = Instant::now();
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{what}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{what} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(t0.elapsed().as_secs_f64() * 1000.0)
}

const NO_NATIVE_SNAPSHOT: &str = "no process snapshot natively";
const UNEXPLAINED: &str = "MISSING: no value and no reason";

fn run_native(
    ckpt: &Path,
    ptx: &Path,
    cuda_checkpoint: &Path,
    mib: u64,
    row: &mut RunRow,
) -> Result<(), String> {
    row.lacks(
        &[
            "stop_to_durable_ms",
            "restore_to_ready_ms",
            "restore_to_verified_ms",
        ],
        NO_NATIVE_SNAPSHOT,
    );
    let mut cmd = Command::new(ckpt);
    cmd.args(["serve", &mib.to_string()]).env("CKPT_PTX", ptx);
    let (mut child, log) = spawn_logged(cmd)?;
    row.set("device_bytes", wait_serving(&log)? as f64);
    let pid = child.inner_mut().id().to_string();
    let from_line = log_len(&log);
    let request = realtime_ns();
    for (action, key) in [
        ("lock", "driver_lock_ms"),
        ("checkpoint", "driver_checkpoint_ms"),
        ("restore", "driver_restore_ms"),
        ("unlock", "driver_unlock_ms"),
    ] {
        let mut cmd = Command::new(cuda_checkpoint);
        cmd.args(["--action", action, "--pid", &pid]);
        if action == "lock" {
            cmd.args(["--timeout", "15000"]);
        }
        let ms = timed(cmd, &format!("cuda-checkpoint --action {action}"))?;
        row.set(key, ms);
    }
    let ack = realtime_ns();
    row.set("live_request_to_ack_ms", ms_between(request, ack));
    wait_served_after(&log, from_line, ack)?;
    let lines = log_snapshot(&log);
    row.set(
        "live_interruption_ms",
        live_interruption_ms(&ops_of(&lines), request, ack)?,
    );
    set_clock_offsets(row, &lines);
    set_first_full_check(row, "source_full_check_ms", &lines);
    if let Some(b) = tree_peak_rss_bytes(child.inner_mut().id()) {
        row.set("source_peak_rss_bytes", b);
    }
    child.kill_and_wait();
    Ok(())
}

struct WardenCtx<'a> {
    warden: &'a Path,
    broker: &'a Path,
    image: &'a AssembledGuestImage,
    driver: &'a str,
    gpu_spec: &'a str,
    gpu_uuid: &'a str,
    /// The store as the image import left it: what a restore's cache drop leaves alone.
    image_files: &'a Listing,
    config: &'a GpuParityConfig,
}

/// A checkpoint: the wall-clock times of its request, its acknowledgement and the end of this
/// harness's `fsync` of the files it wrote, and the warden tree's peak RSS read at the
/// acknowledgement.
struct Taken {
    request: u64,
    ack: u64,
    durable: u64,
    files: Vec<PathBuf>,
    bytes: u64,
    listing_ms: f64,
    peak_rss: Option<f64>,
    pss: Option<f64>,
}

fn snapshot(
    session: &mut ControlWardenSession,
    store: &LocalDirStore,
    ctx: &WardenCtx<'_>,
    mode: SnapshotMode,
    seq: u64,
) -> Result<(WardenSnapshotCommitted, Taken), String> {
    let blob_dir = &ctx.image.blob_dir;
    let before = list_files(blob_dir)?;
    let request = realtime_ns();
    session.send(
        &WardenControlMessage::Snapshot(WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode,
            parts: SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
        }),
        seq,
    )?;
    let committed = match session.recv()? {
        WardenControlMessage::SnapshotCommitted(c) => c,
        WardenControlMessage::Error { code, message } => {
            return Err(format!(
                "{mode:?} snapshot refused ({code}): {message} (stderr: {})",
                session.stderr_summary()
            ));
        }
        other => return Err(format!("unexpected {mode:?} snapshot reply: {other:?}")),
    };
    let ack = realtime_ns();
    let pid = session.pid();
    // The walk for Pss holds up the guest's mappings, so only a stopped guest gets one.
    let stopped = mode == SnapshotMode::Stop;
    let ((peak_rss, pss), synced) = thread::scope(|s| {
        let mem = s.spawn(move || {
            (
                tree_peak_rss_bytes(pid),
                stopped.then(|| tree_pss_bytes(pid)).flatten(),
            )
        });
        let synced = fsync_new_files(blob_dir, &before);
        (mem.join().unwrap_or((None, None)), synced)
    });
    let (files, bytes, listing_ms) = synced?;
    let durable = realtime_ns();
    verify_committed_gpu_manifest(store, &committed, ctx.gpu_spec)?;
    let taken = Taken {
        request,
        ack,
        durable,
        files,
        bytes,
        listing_ms,
        peak_rss,
        pss,
    };
    Ok((committed, taken))
}

fn set_live_scores(row: &mut RunRow, lines: &[(u64, String)], live: &Taken) -> Result<(), String> {
    let ops = ops_of(lines);
    row.set(
        "live_interruption_ms",
        live_interruption_ms(&ops, live.request, live.ack)?,
    );
    row.set("live_request_to_ack_ms", ms_between(live.request, live.ack));
    row.set(
        "live_request_to_durable_ms",
        ms_between(live.request, live.durable),
    );
    row.set(
        "live_ops_before_durable",
        ops_completed_between(&ops, live.request, live.durable) as f64,
    );
    row.set("live_snapshot_bytes", live.bytes as f64);
    Ok(())
}

fn set_stop_scores(row: &mut RunRow, stop: &Taken) {
    row.set("stop_request_to_ack_ms", ms_between(stop.request, stop.ack));
    row.set("stop_to_durable_ms", ms_between(stop.request, stop.durable));
    row.set("stop_snapshot_bytes", stop.bytes as f64);
    row.set("stop_snapshot_files", stop.files.len() as f64);
    row.set("stop_durable_listing_ms", stop.listing_ms);
}

/// The last launch completed at or before `real_ns`.
fn last_seq_before(lines: &[(u64, String)], real_ns: u64) -> Result<u64, String> {
    ops_of(lines)
        .iter()
        .rev()
        .find(|op| op.2 <= real_ns)
        .map(|op| op.0)
        .ok_or_else(|| "no launch completed before the checkpoint request".to_owned())
}

fn last_seq(lines: &[(u64, String)]) -> Result<u64, String> {
    ops_of(lines)
        .last()
        .map(|op| op.0)
        .ok_or_else(|| "the source logged no launch".to_owned())
}

/// Waits for the destination's first launch and the full check after it. Returns the wall-clock
/// completion of each and the log position following the check.
fn wait_destination(
    log: &StampedLog,
    last_source_seq: u64,
    timeout: Duration,
) -> Result<(u64, u64, usize), String> {
    wait_log(
        log,
        timeout,
        "a launch and a full check on the destination",
        |lines| {
            let mut first_op = None;
            for (i, (_, l)) in lines.iter().enumerate() {
                match parse_probe_line(l) {
                    ProbeLine::Op {
                        seq, real_done_ns, ..
                    } if first_op.is_none() => {
                        if seq <= last_source_seq {
                            return Some(Err(format!(
                                "the destination's first launch is seq {seq}, not after the source's last ({last_source_seq}): an older state came back"
                            )));
                        }
                        first_op = Some(real_done_ns);
                    }
                    ProbeLine::Full {
                        ok,
                        mismatches,
                        real_done_ns,
                        ..
                    } => {
                        return Some(match (first_op, ok && mismatches == 0) {
                            (Some(op), true) => Ok((op, real_done_ns, i + 1)),
                            _ => Err(format!("full check on the destination failed: `{l}`")),
                        });
                    }
                    _ => {}
                }
            }
            None
        },
    )
}

fn launch_after(lines: &[(u64, String)], real_ns: u64) -> bool {
    lines.iter().any(|(_, line)| {
        matches!(parse_probe_line(line), ProbeLine::Op { real_done_ns, .. } if real_done_ns > real_ns)
    })
}

fn wait_clone_launch(
    log: &StampedLog,
    from_line: usize,
    after: u64,
    what: &str,
    timeout: Duration,
) -> Result<(), String> {
    wait_log(log, timeout, what, |lines| {
        launch_after(&lines[from_line..], after).then_some(Ok(()))
    })
}

fn check_clone_exit(exit: ExitRecord, job_id: JobId) -> Result<(), String> {
    if exit.job_id != job_id || exit.reason != ExitReason::Killed {
        return Err(format!(
            "clone termination expected Killed for {job_id:?}, got {:?} for {:?}",
            exit.reason, exit.job_id
        ));
    }
    Ok(())
}

/// The clone phase orders the source's launches, the clone's and the harness's own readings by
/// the wall clock, as the rest of the scoreboard does. The row fails when the host's wall clock
/// may have moved by more than this against its monotonic clock between two samples of a
/// `ClockWatch` that runs from before the source's broker is spawned until after the row's last
/// restore has been verified, when a probe's realtime moves by more than this against its
/// monotonic clock between two of its stamps in the clone phase, or when the harness reads a
/// line of that phase at a wall-clock time further than this from the line's own. A step whose
/// samples allow no more than this, one that comes and goes between two samples (the sampler
/// sleeps 10 ms after each and may be kept from running), and a probe clock that is wrong by the
/// time its line spent on the way are not seen. A step that is not seen can move the window of
/// the source's gap across a whole stall.
const CLOCK_STEP_LIMIT: Duration = Duration::from_millis(100);

/// The lowest and highest wall-clock minus monotonic reading of the host that its samples allow,
/// the first before the watch is returned and then one attempt after every 10 ms of sleep until
/// it is dropped.
struct ClockWatch {
    stop: Arc<AtomicBool>,
    range: Arc<Mutex<Option<(i128, i128)>>>,
    t0: Instant,
    first_sample: Instant,
}

impl ClockWatch {
    fn start() -> Result<Self, String> {
        let t0 = Instant::now();
        let range = Arc::default();
        let first_sample = (0..100)
            .find_map(|_| sample_clock(t0, &range))
            .ok_or("the host's clocks could not be sampled before the row")?;
        let watch = Self {
            stop: Arc::default(),
            range: Arc::clone(&range),
            t0,
            first_sample,
        };
        let stop = Arc::clone(&watch.stop);
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let _ = sample_clock(t0, &range);
                thread::sleep(Duration::from_millis(10));
            }
        });
        Ok(watch)
    }

    /// Fails when the watch had no sample by `source_start`, when no closing sample can be taken
    /// now, or when the samples allow a step. A first sample read at the same instant as
    /// `source_start` passes: `start_watched` takes it first.
    fn check(&self, source_start: Instant) -> Result<(), String> {
        if self.first_sample > source_start {
            return Err("the clock watch started after the source".into());
        }
        if !(0..100).any(|_| sample_clock(self.t0, &self.range).is_some()) {
            return Err("could not take a closing sample of the host's clocks".into());
        }
        check_clock_range(*self.range.lock().map_err(|_| "clock watch lock poisoned")?)
    }
}

impl Drop for ClockWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Starts the clock watch, when the row has one, and then the source, in that order. The
/// instant returned is read between the two, for `ClockWatch::check`.
fn start_watched<T>(
    watch: bool,
    source: impl FnOnce() -> Result<T, String>,
) -> Result<(Option<ClockWatch>, Instant, T), String> {
    let clock = watch
        .then(ClockWatch::start)
        .transpose()
        .map_err(|e| format!("live snapshot clone: {e}"))?;
    let source_start = Instant::now();
    Ok((clock, source_start, source()?))
}

fn sample_clock(t0: Instant, range: &Mutex<Option<(i128, i128)>>) -> Option<Instant> {
    let before = t0.elapsed();
    let real_ns = realtime_ns();
    let after = Instant::now();
    let offsets = clock_offsets(before, real_ns, after - t0)?;
    let mut range = range.lock().ok()?;
    *range = Some(widen(*range, offsets));
    Some(after)
}

/// The least and greatest wall-clock minus monotonic offset a wall-clock reading taken between
/// two monotonic ones can have had. Readings more than a millisecond apart give no sample.
fn clock_offsets(before: Duration, real_ns: u64, after: Duration) -> Option<(i128, i128)> {
    let real_ns = i128::from(real_ns);
    (after - before <= Duration::from_millis(1)).then(|| {
        (
            real_ns - after.as_nanos() as i128,
            real_ns - before.as_nanos() as i128,
        )
    })
}

fn widen(range: Option<(i128, i128)>, (low, high): (i128, i128)) -> (i128, i128) {
    range.map_or((low, high), |(lo, hi)| (lo.min(low), hi.max(high)))
}

fn check_clock_range(range: Option<(i128, i128)>) -> Result<(), String> {
    match range {
        None => Err("the host's clocks were not sampled during the row".to_owned()),
        Some((lo, hi)) if (hi - lo).unsigned_abs() > CLOCK_STEP_LIMIT.as_nanos() => Err(format!(
            "the host's wall clock may have moved by {} ns against its monotonic clock during the row",
            hi - lo
        )),
        Some(_) => Ok(()),
    }
}

fn check_steady_clock(
    what: &str,
    stamps: impl IntoIterator<Item = (u64, u64)>,
) -> Result<(), String> {
    let mut first = None;
    for (mono_ns, real_ns) in stamps {
        let offset = i128::from(real_ns) - i128::from(mono_ns);
        let step = offset - *first.get_or_insert(offset);
        if step.unsigned_abs() > CLOCK_STEP_LIMIT.as_nanos() {
            return Err(format!(
                "realtime less monotonic changed by {step} ns on {what} during the clone"
            ));
        }
    }
    Ok(())
}

/// A probe's lines: steady stamps, each read by the harness at the wall-clock time it carries.
fn check_clocks(what: &str, lines: &[(u64, String)]) -> Result<(), String> {
    check_steady_clock(what, line_stamps(lines))?;
    for (read_ns, line) in lines {
        if let Some(real_ns) = kv_u64(line, "real_done_ns")
            && u128::from(read_ns.abs_diff(real_ns)) > CLOCK_STEP_LIMIT.as_nanos()
        {
            return Err(format!(
                "a line of {what} is stamped {real_ns} ns and was read at {read_ns} ns during the clone"
            ));
        }
    }
    Ok(())
}

/// `(mono_done_ns, real_done_ns)` of every probe line that carries both.
fn line_stamps(lines: &[(u64, String)]) -> impl Iterator<Item = (u64, u64)> + '_ {
    lines.iter().filter_map(|(_, line)| {
        Some((kv_u64(line, "mono_done_ns")?, kv_u64(line, "real_done_ns")?))
    })
}

fn spawn_warden(
    ctx: &WardenCtx<'_>,
    tmp: &Path,
    n: u32,
) -> Result<(ChildGuard, ControlWardenSession), String> {
    let broker_sock = tmp.join(format!("gpuio-{n}.sock"));
    let broker = spawn_gpuio_broker(ctx.broker, &broker_sock)?;
    let mut session = ControlWardenSession::spawn(
        ctx.warden,
        &tmp.join(format!("control-{n}.sock")),
        &ctx.image.blob_dir,
        &tmp.join(format!("exit-{n}.journal")),
        &broker_sock,
        ctx.driver,
        ctx.gpu_spec,
    )?;
    // Longer than the warden's own limits, so that a refusal arrives as the warden's message.
    session.set_read_timeout(STEP_TIMEOUT);
    Ok((broker, session))
}

/// One restore: the wall-clock request, the runtime's ready, the destination's first launch
/// and its first full check, and the destination's log.
struct Restored {
    request: u64,
    ready_ms: f64,
    first_op: u64,
    verified: u64,
    lines: Vec<(u64, String)>,
    disk_read_bytes: Option<f64>,
}

/// Metrics taken from the warden's line about its lazy backings, and the field of each.
const BACKING_COUNTERS: &[(&str, &str)] = &[
    ("backing_page_in_calls", "page_in_calls"),
    ("backing_pages_faulted", "pages_faulted"),
    ("backing_blob_reads", "blob_reads"),
    ("backing_read_bytes", "bytes_read"),
    ("resume_longest_gap_ms", "longest_gap_ms"),
];

fn backing_counter(line: &str, key: &str) -> Option<f64> {
    line.split_whitespace()
        .find_map(|field| field.strip_prefix(key)?.strip_prefix('='))
        .and_then(|v| v.parse().ok())
}

fn set_backing_counters(row: &mut RunRow, line: &str) {
    for &(metric, key) in BACKING_COUNTERS {
        if let Some(v) = backing_counter(line, key) {
            row.set(metric, v);
        }
    }
}

fn send_restore(
    session: &mut ControlWardenSession,
    n: u32,
    job_id: JobId,
    manifest: BlobId,
    mode: SpawnMode,
) -> Result<(), String> {
    session.send(
        &WardenControlMessage::StartFromManifest(WardenStartFromManifest {
            job_id,
            worker_id: u64::from(n),
            attempt: Attempt(n),
            epoch: PlacementEpoch(u64::from(n)),
            manifest,
            spec_blob: BlobId::ZERO,
            mode,
            lease_deadline_ms: LEASE_MS,
        }),
        RESTORE_START_ID,
    )
}

enum RestoreTarget<'a> {
    Stop(&'a mut RunRow),
    Live,
    Clone {
        row: &'a mut RunRow,
        source: &'a StampedLog,
        clock: &'a ClockWatch,
        source_start: Instant,
    },
}

/// Starts warden `n` from `manifest` and ends it after the destination checks. The
/// request is taken before the broker and the warden are started, as a `runsc restore` cannot
/// leave its own start out. The destination's first launch has to be after `floor_seq`.
fn restore_warden(
    ctx: &WardenCtx<'_>,
    tmp: &Path,
    n: u32,
    job_id: JobId,
    manifest: BlobId,
    floor_seq: u64,
    target: RestoreTarget<'_>,
) -> Result<Restored, String> {
    let (mode, source_line, request) = match &target {
        RestoreTarget::Clone { source, .. } => {
            let lines = source.lock().map_err(|_| "probe log lock poisoned")?;
            (SpawnMode::Clone, lines.len(), realtime_ns())
        }
        _ => (SpawnMode::Resume, 0, realtime_ns()),
    };
    let t0 = Instant::now();
    let (mut broker, mut session) = spawn_warden(ctx, tmp, n)?;
    let log = session.stdout_log();
    let sent = Instant::now();
    send_restore(&mut session, n, job_id, manifest, mode)?;
    match session.recv()? {
        WardenControlMessage::Ready => {}
        WardenControlMessage::Error { code, message } => {
            let reply_ms = sent.elapsed().as_millis();
            session.wait_resume_failure_lines();
            return Err(format!(
                "StartFromManifest failed ({code}): {message}, {reply_ms} ms after the request (stderr: {})",
                session.stderr_summary()
            ));
        }
        other => return Err(format!("StartFromManifest expected Ready, got {other:?}")),
    }
    let ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let message_to_ready_ms = sent.elapsed().as_secs_f64() * 1000.0;
    let helper_ms = session.wait_helper_resume_ms(Duration::from_secs(2))?;
    let backing = if mode == SpawnMode::Resume {
        session.resume_read_line(Duration::from_millis(500))
    } else {
        String::new()
    };
    let (first_op, verified, disk_read_bytes) = verify_restore(
        &log,
        RestoreReady {
            floor_seq,
            source_line,
            request,
            ready_ms,
            message_to_ready_ms,
            helper_ms,
            backing: &backing,
        },
        target,
        || {
            let dest = session.pid();
            (dest, tree_sum(dest, "io", "read_bytes:"))
        },
        set_restore_tree_scores,
        || device_used_bytes(ctx.gpu_uuid, Duration::from_secs(10)),
        STEP_TIMEOUT,
    )?;
    session.send(
        &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        2,
    )?;
    let exit = session.wait_exited()?;
    if mode == SpawnMode::Clone {
        check_clone_exit(exit, job_id)?;
    }
    drop(session);
    broker.kill_and_wait();
    Ok(Restored {
        request,
        ready_ms,
        first_op,
        verified,
        lines: log_snapshot(&log),
        disk_read_bytes,
    })
}

struct RestoreReady<'a> {
    floor_seq: u64,
    source_line: usize,
    request: u64,
    ready_ms: f64,
    message_to_ready_ms: f64,
    helper_ms: f64,
    backing: &'a str,
}

fn verify_restore(
    log: &StampedLog,
    ready: RestoreReady<'_>,
    target: RestoreTarget<'_>,
    read_disk_bytes: impl FnOnce() -> (u32, Option<f64>),
    set_tree_scores: impl FnOnce(&mut RunRow, u32, Option<f64>),
    device_used: impl FnOnce() -> Result<u64, String>,
    timeout: Duration,
) -> Result<(u64, u64, Option<f64>), String> {
    let (first_op, verified, after_full) = wait_destination(log, ready.floor_seq, timeout)?;
    let (dest, disk_read_bytes) = read_disk_bytes();
    match target {
        RestoreTarget::Clone {
            row,
            source,
            clock,
            source_start,
        } => {
            clock.check(source_start)?;
            row.set("clone_to_ready_ms", ready.ready_ms);
            row.set("clone_to_verified_ms", ms_between(ready.request, verified));
            row.set("clone_helper_resume_ms", ready.helper_ms);
            if let Some(b) = disk_read_bytes {
                row.set("clone_disk_read_bytes", b);
            } else {
                row.lacks(
                    &["clone_disk_read_bytes"],
                    "no readable /proc/<pid>/io in the clone's process tree",
                );
            }
            wait_clone_launch(
                log,
                after_full,
                verified,
                "the clone's own launch after its first full check",
                timeout,
            )?;
            let gap = wait_log(
                source,
                timeout,
                "a source launch after clone verification",
                |lines| clone_source_gap(lines, ready.source_line, ready.request, verified),
            )?;
            row.set("clone_source_longest_gap_ms", gap);
            row.set("clone_device_used_bytes", device_used()? as f64);
            wait_clone_launch(
                log,
                log_len(log),
                realtime_ns(),
                "a clone launch after the device memory sample",
                timeout,
            )?;
            clock.check(source_start)?;
            let lines = log.lock().map_err(|_| "probe log lock poisoned")?;
            check_clocks("the clone", &lines)?;
        }
        RestoreTarget::Live => {}
        RestoreTarget::Stop(row) => {
            row.set("restore_message_to_ready_ms", ready.message_to_ready_ms);
            row.set("helper_resume_ms", ready.helper_ms);
            set_backing_counters(row, ready.backing);
            set_tree_scores(row, dest, disk_read_bytes);
        }
    }
    Ok((first_op, verified, disk_read_bytes))
}

fn set_restore_tree_scores(row: &mut RunRow, dest: u32, disk_read_bytes: Option<f64>) {
    if let Some(b) = tree_peak_rss_bytes(dest) {
        row.set("restore_peak_rss_bytes", b);
    }
    if let Some(b) = tree_pss_bytes(dest) {
        row.set("restore_pss_bytes", b);
    }
    if let Some(b) = disk_read_bytes {
        row.set("restore_disk_read_bytes", b);
    }
    if let Some(n) = tree_sum(dest, "io", "syscr:") {
        row.set("restore_read_calls", n);
    }
    if let Some(b) = tree_sum(dest, "io", "rchar:") {
        row.set("restore_read_call_bytes", b);
    }
}

fn set_restore_scores(row: &mut RunRow, stop: &Restored, live: &Restored) {
    row.set("restore_to_ready_ms", stop.ready_ms);
    if let Some(b) = live.disk_read_bytes {
        row.set("live_restore_disk_read_bytes", b);
    }
    set_first_full_check(row, "restore_full_check_ms", &stop.lines);
    row.set(
        "restore_to_first_op_ms",
        ms_between(stop.request, stop.first_op),
    );
    row.set(
        "restore_to_verified_ms",
        ms_between(stop.request, stop.verified),
    );
    row.set("live_restore_to_ready_ms", live.ready_ms);
    row.set(
        "live_restore_to_verified_ms",
        ms_between(live.request, live.verified),
    );
}

fn fault_verdict(
    fault: RestoreFault,
    job_id: JobId,
    reply: &Result<(u64, WardenControlMessage), String>,
    elapsed: Option<Duration>,
    limit: Option<Duration>,
) -> Result<(), String> {
    let (id, message) = reply.as_ref().map_err(Clone::clone)?;
    let Some(elapsed) = elapsed else {
        return Err(format!(
            "StartFromManifest answered before the fault was injected: id {id}, {message:?}"
        ));
    };
    match message {
        WardenControlMessage::Error { .. } if *id == RESTORE_START_ID => {}
        WardenControlMessage::Exited(record)
            if fault == RestoreFault::Terminate && record.job_id == job_id => {}
        _ => {
            return Err(format!(
                "unexpected StartFromManifest answer after {fault:?}: id {id}, {message:?}"
            ));
        }
    }
    if let Some(limit) = limit
        && elapsed > limit
    {
        return Err(format!(
            "answered {} ms after the fault, limit {} ms",
            elapsed.as_nanos() as f64 / 1e6,
            limit.as_millis()
        ));
    }
    Ok(())
}

fn fault_restore_warden(
    ctx: &WardenCtx<'_>,
    tmp: &Path,
    job_id: JobId,
    manifest: BlobId,
    fault: RestoreFault,
    row: &mut RunRow,
) -> Result<(), String> {
    row.lacks(
        &["restore_to_ready_ms", "restore_to_verified_ms"],
        "the normal restores are skipped in fault mode",
    );
    let before = device_used_bytes(ctx.gpu_uuid, Duration::from_secs(10))?;
    row.set("fault_device_used_before_bytes", before as f64);
    let (mut broker, mut session) = spawn_warden(ctx, tmp, 2)?;
    let dest = session.pid();
    let broker_pid = broker.inner_mut().id();
    let mut writer = session.control_writer()?;
    let sent = Instant::now();
    send_restore(&mut session, 2, job_id, manifest, SpawnMode::Resume)?;
    let after = ctx.config.restore_fault_after;
    let mut tree = FaultTree::new();
    let (reply, replied, (injection, recorded, read_bytes)) = thread::scope(|scope| {
        let injector = scope.spawn(|| {
            thread::sleep(after);
            let recorded = record_tree(dest, &mut tree);
            let read_bytes = tree_sum(dest, "io", "read_bytes:");
            let recorded = recorded.and_then(|()| check_running(dest, &tree));
            let injected = Instant::now();
            let injection = match fault {
                RestoreFault::StallBroker => signal(broker_pid, "-STOP"),
                RestoreFault::Terminate => ControlWardenSession::send_on(
                    &mut writer,
                    &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
                    2,
                ),
            };
            (injection.map(|()| injected), recorded, read_bytes)
        });
        let reply = session.recv_frame();
        let replied = Instant::now();
        (
            reply,
            replied,
            injector.join().expect("restore fault injector panicked"),
        )
    });
    eprintln!("gpu-parity {fault:?} StartFromManifest reply: {reply:?}");
    let answer = match injection {
        Ok(injected) => {
            row.set("fault_after_ms", (injected - sent).as_secs_f64() * 1000.0);
            let elapsed = replied.checked_duration_since(injected);
            if reply.is_ok()
                && let Some(elapsed) = elapsed
            {
                row.set("fault_to_reply_ms", elapsed.as_secs_f64() * 1000.0);
            }
            if let Some(bytes) = read_bytes {
                row.set("fault_read_bytes", bytes);
            }
            fault_verdict(
                fault,
                job_id,
                &reply,
                elapsed,
                ctx.config.restore_fault_reply_within,
            )
        }
        Err(ref e) => Err(e.clone()),
    };
    if fault == RestoreFault::StallBroker {
        let _ = session.send(
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
            3,
        );
    }
    let exit = session.wait_for_exit().and_then(|status| {
        if let Ok(injected) = injection {
            row.set(
                "fault_to_exit_ms",
                injected.elapsed().as_secs_f64() * 1000.0,
            );
        }
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "warden exited with {status}: {}",
                session.stderr_summary()
            ))
        }
    });
    let survivors = check_survivors(tree);
    let reaped = broker
        .kill_and_wait_for(REAP_TIMEOUT)
        .map_err(|e| format!("broker {e}"));
    let memory = check_device_memory(row, ctx.gpu_uuid, before);
    if let Some(ms) = session.helper_failed_ms() {
        row.set("fault_helper_failed_ms", ms);
    }
    set_backing_counters(row, &session.resume_read_line(Duration::from_millis(500)));
    let errors: Vec<_> = [answer, exit, recorded, survivors, reaped, memory]
        .into_iter()
        .filter_map(Result::err)
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn run_warden(ctx: &WardenCtx<'_>, mib: u64, run: usize, row: &mut RunRow) -> Result<(), String> {
    let tmp = TempDirGuard::new("rvisor-gpu-parity")?;
    let blob_dir = &ctx.image.blob_dir;
    let store = LocalDirStore::open(blob_dir).map_err(|e| format!("open blob dir: {e}"))?;
    let job_id = JobId::new(22, 100 + run as u64);
    let (spec_blob, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: parse_blob_id_hex(&ctx.image.image_id)?,
            argv: vec!["/bench/ckpt".into(), "serve".into(), mib.to_string()],
            env: vec![
                "PATH=/bench:/usr/local/bin:/usr/bin:/bin".to_owned(),
                "CKPT_PTX=/bench/ckpt_kernel.ptx".to_owned(),
            ],
            tty: false,
            options: Default::default(),
        })
        .map_err(|e| format!("put cold boot spec: {e}"))?;

    let (clock, source_start, (mut broker1, mut s1)) =
        start_watched(ctx.config.clone_live, || spawn_warden(ctx, tmp.path(), 1))?;
    s1.send(
        &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
            job_id,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: LEASE_MS,
        }),
        1,
    )?;
    match s1.recv()? {
        WardenControlMessage::Ready => {}
        other => {
            return Err(format!(
                "StartColdBoot expected Ready, got {other:?} (stderr: {})",
                s1.stderr_summary()
            ));
        }
    }
    let log1 = s1.stdout_log();
    let device_bytes = wait_serving(&log1)?;
    row.set("device_bytes", device_bytes as f64);

    let from_line = log_len(&log1);
    let (live_committed, live) = snapshot(&mut s1, &store, ctx, SnapshotMode::Fork, 2)?;
    wait_served_after(&log1, from_line, live.durable)?;
    set_live_scores(row, &log_snapshot(&log1), &live)?;

    let drop_caches = || {
        if ctx.config.drop_cache {
            drop_caches_since(&[(blob_dir, ctx.image_files)], false)
        } else {
            Ok(0.0)
        }
    };
    if let Some(clock) = &clock {
        let (used, total) = device_used_and_total_bytes(ctx.gpu_uuid)?;
        if clone_fits(row, used, device_bytes, total) {
            drop_caches()?;
            restore_warden(
                ctx,
                tmp.path(),
                5,
                JobId::new(22, 200 + run as u64),
                live_committed.manifest,
                last_seq_before(&log_snapshot(&log1), live.request)?,
                RestoreTarget::Clone {
                    row,
                    source: &log1,
                    clock,
                    source_start,
                },
            )
            .map_err(|e| format!("live snapshot clone: {e}"))?;
        } else {
            clock
                .check(source_start)
                .map_err(|e| format!("live snapshot clone: {e}"))?;
        }
    }

    let (stop_committed, stop) = snapshot(&mut s1, &store, ctx, SnapshotMode::Stop, 3)?;
    set_stop_scores(row, &stop);
    if let Some(b) = stop.peak_rss {
        row.set("source_peak_rss_bytes", b);
    }
    if let Some(b) = stop.pss {
        row.set("source_pss_bytes", b);
    }
    // The warden ends by itself 5 s after the reply, so a large fsync leaves nobody to terminate.
    let _ = s1.send(
        &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        4,
    );
    let exit = s1.wait_exited()?;
    if exit.reason != ExitReason::Moved {
        return Err(format!(
            "source after a stop snapshot expected Moved, got {:?}",
            exit.reason
        ));
    }
    s1.finish()?;
    broker1.kill_and_wait();
    let mut lines = log_snapshot(&log1);

    row.set("cache_dropped_bytes", drop_caches()?);
    if let Some(fault) = ctx.config.restore_fault {
        return fault_restore_warden(ctx, tmp.path(), job_id, stop_committed.manifest, fault, row);
    }
    let from_stop = restore_warden(
        ctx,
        tmp.path(),
        2,
        job_id,
        stop_committed.manifest,
        last_seq(&lines)?,
        RestoreTarget::Stop(row),
    )?;
    drop_caches()?;
    let from_live = restore_warden(
        ctx,
        tmp.path(),
        3,
        job_id,
        live_committed.manifest,
        last_seq_before(&lines, live.request)?,
        RestoreTarget::Live,
    )?;
    set_restore_scores(row, &from_stop, &from_live);
    set_first_full_check(row, "source_full_check_ms", &lines);
    lines.extend(from_stop.lines);
    lines.extend(from_live.lines);
    set_clock_offsets(row, &lines);
    if let Some(clock) = &clock {
        clock
            .check(source_start)
            .map_err(|e| format!("live snapshot clone: {e}"))?;
    }
    Ok(())
}

/// The files under `dir`, written out with `sync FILE...` (an `fsync` each) and with privilege
/// when another user wrote them, their total length, and the milliseconds the listing took.
fn sync_dir(dir: &Path, use_sudo: bool) -> Result<(Vec<PathBuf>, u64, f64), String> {
    let t0 = Instant::now();
    let mut files = Vec::new();
    let mut bytes = 0u64;
    let mut dirs = vec![dir.to_path_buf()];
    let mut i = 0;
    while i < dirs.len() {
        let d = dirs[i].clone();
        for entry in fs::read_dir(&d).map_err(|e| format!("read {}: {e}", d.display()))? {
            let entry = entry.map_err(|e| format!("read {}: {e}", d.display()))?;
            let meta = entry
                .metadata()
                .map_err(|e| format!("stat {}: {e}", entry.path().display()))?;
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if meta.is_file() {
                bytes += meta.len();
                files.push(entry.path());
            }
        }
        i += 1;
    }
    let listing_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut cmd = privileged_cmd(use_sudo, "sync");
    cmd.arg("--").args(&files).args(&dirs);
    timed(cmd, "sync")?;
    Ok((files, bytes, listing_ms))
}

fn wait_exit(child: &mut ChildGuard, timeout: Duration, what: &str) -> Result<bool, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.inner_mut().try_wait() {
            Ok(Some(status)) => {
                child.mark_reaped();
                return Ok(status.success());
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
            Ok(None) => {
                return Err(format!("{what} did not exit within {}s", timeout.as_secs()));
            }
            Err(e) => return Err(format!("{what}: {e}")),
        }
    }
}

/// What every `runsc` invocation of a scoreboard run shares. `runsc` is the comparison point
/// only: nothing but this benchmark starts it.
struct RunscCtx {
    bin: PathBuf,
    timeout_bin: PathBuf,
    cuda_checkpoint: PathBuf,
    use_sudo: bool,
    allow_unsupported: bool,
    devices: Vec<OciCharDevice>,
    canon_base: PathBuf,
    work: PathBuf,
    root: PathBuf,
    _root_guard: RunscRootGuard,
}

impl RunscCtx {
    fn new(
        tmp: &Path,
        bin: PathBuf,
        cuda_checkpoint: PathBuf,
        driver: &str,
    ) -> Result<Self, String> {
        let (canon_base, work) = validate_confined_dir(&std::env::temp_dir(), tmp)
            .map_err(|e| format!("unsafe temp dir for privileged runsc cleanup: {e}"))?;
        let use_sudo = !is_effective_root();
        if use_sudo && !sudo_noninteractive_ok() {
            return Err(
                "runsc requires root or passwordless sudo (sudo -n true failed)".to_owned(),
            );
        }
        let timeout_bin = find_in_path("timeout").ok_or("runsc requires `timeout` in PATH")?;
        let root = work.join("runsc-root");
        fs::create_dir(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
        set_dir_mode_0755(&root)?;
        Ok(Self {
            allow_unsupported: !runsc_supports_driver(&bin, driver),
            devices: discover_nvidia_oci_devices(discover_host_gpu0()?.minor),
            bin: fs::canonicalize(&bin).unwrap_or(bin),
            timeout_bin,
            cuda_checkpoint,
            use_sudo,
            _root_guard: RunscRootGuard {
                canon_base: canon_base.clone(),
                root: root.clone(),
                use_sudo,
            },
            canon_base,
            work,
            root,
        })
    }

    /// `runsc` with its global flags, under `timeout` so that a dead harness leaves no sandbox.
    fn wrapper(&self) -> Command {
        let mut cmd = privileged_cmd(self.use_sudo, &self.timeout_bin);
        cmd.args(["-k", "5", "1800"]);
        cmd
    }

    fn cmd(&self) -> Command {
        let mut cmd = self.wrapper();
        cmd.arg(&self.bin).arg(runsc_root_arg(&self.root)).args([
            "--platform=systrap",
            "--network=none",
            "--ignore-cgroups",
            "--nvproxy",
        ]);
        if self.allow_unsupported {
            cmd.arg("--nvproxy-allow-unsupported-driver");
        }
        cmd
    }

    /// A directory for one checkpoint image, removed with privilege when the guard drops.
    fn image_dir(&self, name: &str) -> Result<(PathBuf, RunscRootGuard), String> {
        let dir = self.work.join(name);
        fs::create_dir(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        set_dir_mode_0755(&dir)?;
        let guard = RunscRootGuard {
            canon_base: self.canon_base.clone(),
            root: dir.clone(),
            use_sudo: self.use_sudo,
        };
        Ok((dir, guard))
    }

    fn container(&self, id: &str) -> RunscContainerGuard {
        RunscContainerGuard::new(
            self.bin.clone(),
            self.root.clone(),
            id.to_owned(),
            self.use_sudo,
        )
    }

    /// Restores `image` into a new container `id` and deletes it once its first full check
    /// has passed.
    fn restore(
        &self,
        id: &str,
        bundle: &Path,
        image: &Path,
        floor_seq: u64,
    ) -> Result<Restored, String> {
        let mut cmd = self.cmd();
        cmd.args(["restore", "--detach", "--bundle"])
            .arg(bundle)
            .arg(format!("--image-path={}", image.display()))
            .arg(id);
        let request = realtime_ns();
        let t0 = Instant::now();
        // The container guard is declared after the child that started it, so it drops first.
        let (mut restoring, log) = spawn_logged(cmd)?;
        let mut guard = self.container(id);
        if !wait_exit(&mut restoring, STEP_TIMEOUT, "runsc restore")? {
            return Err("runsc restore failed".to_owned());
        }
        let ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (first_op, verified, _) = wait_destination(&log, floor_seq, STEP_TIMEOUT)?;
        guard.cleanup();
        Ok(Restored {
            request,
            ready_ms,
            first_op,
            verified,
            lines: log_snapshot(&log),
            disk_read_bytes: None,
        })
    }

    fn checkpoint(&self, id: &str, image: &Path, leave_running: bool) -> Result<Taken, String> {
        let mut cmd = self.cmd();
        cmd.arg("checkpoint")
            .arg(format!("--image-path={}", image.display()))
            .arg(format!(
                "--cuda-checkpoint-path={}",
                self.cuda_checkpoint.display()
            ));
        if leave_running {
            cmd.arg("--leave-running");
        }
        cmd.arg(id);
        let request = realtime_ns();
        timed(cmd, "runsc checkpoint")?;
        let ack = realtime_ns();
        let (files, bytes, listing_ms) = sync_dir(image, self.use_sudo)?;
        Ok(Taken {
            request,
            ack,
            durable: realtime_ns(),
            files,
            bytes,
            listing_ms,
            peak_rss: None,
            pss: None,
        })
    }
}

fn run_runsc(
    ctx: &RunscCtx,
    ckpt: &Path,
    ptx: &Path,
    mib: u64,
    drop_cache: bool,
    row: &mut RunRow,
) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let bundle = ctx.work.join(format!("bundle-{seq}"));
    let ptx = ptx.display().to_string();
    write_gpu_oci_bundle(
        &bundle,
        Path::new("/"),
        &[
            ckpt.display().to_string(),
            "serve".to_owned(),
            mib.to_string(),
        ],
        &[("PATH", "/usr/bin:/bin"), ("CKPT_PTX", &ptx)],
        &ctx.devices,
    )?;
    let (live_dir, _live_guard) = ctx.image_dir(&format!("live-{seq}"))?;
    let (stop_dir, _stop_guard) = ctx.image_dir(&format!("stop-{seq}"))?;
    let id = |role: &str| format!("rvisor-parity-{}-{seq}-{role}", std::process::id());

    // The container guard is declared after the child that started it, so it drops first.
    let source = id("src");
    let mut run = ctx.cmd();
    run.args(["run", "--bundle"]).arg(&bundle).arg(&source);
    let (mut child, log) = spawn_logged(run)?;
    let mut source_guard = ctx.container(&source);
    row.set("device_bytes", wait_serving(&log)? as f64);

    let mut empty = ctx.wrapper();
    empty.arg("true");
    row.set("runsc_wrapper_ms", timed(empty, "the runsc wrapper")?);

    let from_line = log_len(&log);
    let live = ctx.checkpoint(&source, &live_dir, true)?;
    wait_served_after(&log, from_line, live.durable)?;
    set_live_scores(row, &log_snapshot(&log), &live)?;

    let stop = ctx.checkpoint(&source, &stop_dir, false)?;
    set_stop_scores(row, &stop);
    source_guard.cleanup();
    wait_exit(&mut child, Duration::from_secs(60), "runsc run")?;
    let mut lines = log_snapshot(&log);

    let empty = Listing::new();
    let drop_caches = || {
        if drop_cache {
            drop_caches_since(&[(&stop_dir, &empty), (&live_dir, &empty)], ctx.use_sudo)
        } else {
            Ok(0.0)
        }
    };
    row.set("cache_dropped_bytes", drop_caches()?);
    let from_stop = ctx.restore(&id("dst"), &bundle, &stop_dir, last_seq(&lines)?)?;
    drop_caches()?;
    let from_live = ctx.restore(
        &id("dst-live"),
        &bundle,
        &live_dir,
        last_seq_before(&lines, live.request)?,
    )?;
    set_restore_scores(row, &from_stop, &from_live);
    set_first_full_check(row, "source_full_check_ms", &lines);
    lines.extend(from_stop.lines);
    lines.extend(from_live.lines);
    set_clock_offsets(row, &lines);
    Ok(())
}

fn sha256_hex(path: &Path) -> Option<String> {
    let out = Command::new("sha256sum").arg(path).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    text.split_whitespace().next().map(str::to_owned)
}

fn gpu_name() -> Option<String> {
    let out = Command::new("nvidia-smi")
        .args(["--query-gpu=name", "--format=csv,noheader"])
        .output()
        .ok()?;
    String::from_utf8(out.stdout)
        .ok()?
        .lines()
        .next()
        .map(|l| l.trim().to_owned())
}

pub fn run_gpu_parity_scoreboard(config: &GpuParityConfig) -> Result<GpuParityReport, String> {
    config.validate()?;
    let wants = |c: &str| config.columns.iter().any(|x| x == c);
    let driver_version = read_nvidia_driver_version();
    let mut report = GpuParityReport {
        kernel: read_kernel_release(),
        driver_version: driver_version.clone(),
        gpu_name: gpu_name(),
        probe_sha256: None,
        runsc_version: None,
        restore_fault: config.fault_description(),
        clone_live: config.clone_live,
        cache: if config.drop_cache { "dropped" } else { "kept" },
        columns: COLUMNS
            .iter()
            .filter(|c| wants(c))
            .map(|c| (*c).to_owned())
            .collect(),
        column_unavailable: BTreeMap::new(),
        rows: Vec::new(),
    };

    let tmp = TempDirGuard::new("rvisor-gpu-parity-img")?;
    let stop = AtomicBool::new(false);
    let src = resolve_probe_src_dir();
    let built = build_ckpt_probe(&src, &tmp.path().join("ckpt"), &stop).and_then(|ckpt| {
        let ptx = build_ckpt_ptx(&src, &tmp.path().join("ckpt_kernel.ptx"), &stop)?;
        Ok((ckpt, ptx))
    });
    let (ckpt, ptx) = match built {
        Ok(built) => built,
        Err(e) => return Ok(report.without_probe(&e)),
    };
    report.probe_sha256 = sha256_hex(&ckpt);

    let cuda_checkpoint = config
        .cuda_checkpoint
        .clone()
        .or_else(|| find_in_path("cuda-checkpoint"));
    if wants("native") && cuda_checkpoint.is_none() {
        report.column_unavailable.insert(
            "native".to_owned(),
            "cuda-checkpoint not found (pass --cuda-checkpoint)".to_owned(),
        );
    }
    let runsc_ctx = if !wants("runsc") {
        None
    } else {
        let ctx = (|| {
            let bin = resolve_runsc_bin(config.runsc.as_deref())
                .ok_or("runsc not found (pass --runsc)")?;
            report.runsc_version = probe_runsc_version(&bin);
            let cuda_checkpoint = cuda_checkpoint
                .clone()
                .ok_or("cuda-checkpoint not found (pass --cuda-checkpoint)")?;
            let driver = driver_version
                .clone()
                .ok_or("NVIDIA driver version not detected")?;
            RunscCtx::new(tmp.path(), bin, cuda_checkpoint, &driver)
        })();
        match ctx {
            Ok(ctx) => Some(ctx),
            Err(e) => {
                report.column_unavailable.insert("runsc".to_owned(), e);
                None
            }
        }
    };

    let warden_bin = resolve_sibling_bin(config.warden.as_deref(), "rvisor-warden");
    let broker_bin = resolve_sibling_bin(config.gpuio_broker.as_deref(), "rvisor-warden-gpuio");
    let helper_bin = resolve_sibling_bin(None, "rvisor-gpu-checkpoint");
    let warden_parts = if !wants("warden") {
        None
    } else {
        let parts = (|| {
            let warden = warden_bin.ok_or("rvisor-warden not found (pass --warden)")?;
            let broker = broker_bin.ok_or("rvisor-warden-gpuio not found (pass --gpuio-broker)")?;
            let helper = helper_bin.ok_or("rvisor-gpu-checkpoint not found beside rvisor-bench")?;
            let driver = driver_version
                .clone()
                .ok_or("NVIDIA driver version not detected")?;
            let gpus = discover_host_gpus()?;
            let gpu = select_host_gpu(&gpus, None)?;
            let image =
                assemble_ckpt_guest_image(tmp.path(), &driver, &ckpt, &helper, Some(&ptx), &stop)?;
            let image_files = list_files(&image.blob_dir)?;
            Ok::<_, String>((
                warden,
                broker,
                driver,
                gpu.to_warden_gpu_spec(),
                gpu.host_uuid.clone(),
                image,
                image_files,
            ))
        })();
        match parts {
            Ok(p) => Some(p),
            Err(e) => {
                report.column_unavailable.insert("warden".to_owned(), e);
                None
            }
        }
    };

    for &vram_bytes in &config.vram_sizes {
        let mib = vram_bytes >> 20;
        for run in 0..config.runs {
            // The order of the columns alternates from one repeat to the next.
            let mut order: Vec<&str> = report.columns.iter().map(String::as_str).collect();
            if run % 2 == 1 {
                order.reverse();
            }
            for column in order {
                if report.column_unavailable.contains_key(column) {
                    continue;
                }
                let mut row = RunRow::new(column, vram_bytes, run);
                let res = match column {
                    "native" => run_native(
                        &ckpt,
                        &ptx,
                        cuda_checkpoint.as_deref().expect("checked above"),
                        mib,
                        &mut row,
                    ),
                    "runsc" => run_runsc(
                        runsc_ctx.as_ref().expect("checked above"),
                        &ckpt,
                        &ptx,
                        mib,
                        config.drop_cache,
                        &mut row,
                    ),
                    "warden" => {
                        let (warden, broker, driver, gpu_spec, gpu_uuid, image, image_files) =
                            warden_parts.as_ref().expect("checked above");
                        let ctx = WardenCtx {
                            warden,
                            broker,
                            image,
                            driver,
                            gpu_spec,
                            gpu_uuid,
                            image_files,
                            config,
                        };
                        run_warden(&ctx, mib, run, &mut row)
                    }
                    _ => unreachable!("column filtered above"),
                };
                row.error = res.err();
                let scores: Vec<String> = METRICS
                    .iter()
                    .filter(|m| m.1)
                    .filter_map(|m| row.values.get(m.0).map(|v| format!("{}={v:.1}", m.0)))
                    .collect();
                eprintln!(
                    "gpu-parity [{column} {mib}MiB run={run}]: {}{}",
                    scores.join(" "),
                    row.error
                        .as_ref()
                        .map(|e| format!(" ERROR: {e}"))
                        .unwrap_or_default()
                );
                report.rows.push(row);
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_time_follows_the_last_parenthesis_in_proc_stat() {
        let stat = "42 (cuda ) (helper) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 56789 23";
        assert_eq!(parse_proc_stat(stat), Some((4, 56789)));
        assert_eq!(parse_proc_stat("42 (cuda ) (helper) S 4"), None);
    }

    #[test]
    fn device_used_bytes_requires_one_card_in_mib() {
        assert_eq!(parse_device_memory_bytes(" 12 \n"), Some(12 << 20));
        assert_eq!(parse_device_memory_bytes("0\n"), Some(0));
        for invalid in ["", "[N/A]", "12\n3\n", "18446744073709551615"] {
            assert_eq!(parse_device_memory_bytes(invalid), None);
        }
    }

    #[test]
    fn a_child_not_reaped_in_time_stays_with_its_guard() {
        let mut child = ChildGuard::new(
            Command::new("sleep")
                .arg("60")
                .spawn()
                .expect("spawn sleep"),
        );
        let pid = child.inner_mut().id();
        // The kill can win against a zero wait; then there is nothing to keep.
        if let Err(error) = child.kill_and_wait_for(Duration::ZERO) {
            assert!(
                error.contains(&format!("pid {pid} still running")),
                "{error}"
            );
            assert_eq!(child.inner_mut().id(), pid);
        }
        assert_eq!(child.kill_and_wait_for(Duration::from_secs(5)), Ok(()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_warden_that_exited_before_the_fault_fails_the_recording() {
        let mut child = ChildGuard::new(
            Command::new("sleep")
                .arg("60")
                .spawn()
                .expect("spawn sleep"),
        );
        let pid = child.inner_mut().id();
        let mut tree = FaultTree::new();
        assert_eq!(record_tree(pid, &mut tree), Ok(()));
        assert_eq!(check_running(pid, &tree), Ok(()));
        child.inner_mut().kill().expect("kill sleep");
        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(pidfd_exited(&tree[&pid].1, deadline), Ok(true));
        let error = check_running(pid, &tree).unwrap_err();
        assert!(error.contains("was not seen running"), "{error}");
        assert!(check_running(pid, &FaultTree::new()).is_err());
        assert_eq!(child.kill_and_wait_for(Duration::from_secs(5)), Ok(()));
        assert_eq!(child.kill_and_wait_for(Duration::from_secs(5)), Ok(()));
    }

    #[test]
    fn used_and_total_memory_are_one_cards_mib_in_query_order() {
        assert_eq!(
            parse_device_used_and_total_bytes(" 12, 81920\n"),
            Some((12 << 20, 81920 << 20))
        );
        for invalid in [
            "12",
            "12,",
            "12, [N/A]",
            "12, 18446744073709551615",
            "12, 24\n2, 8",
            "12,\n24",
        ] {
            assert_eq!(parse_device_used_and_total_bytes(invalid), None);
        }
    }

    #[test]
    fn insufficient_room_marks_each_clone_metric_and_preserves_the_row() {
        let mut row = RunRow::new("warden", 1 << 30, 0);
        let total = (2 << 30) + (512 << 20);
        assert!(clone_fits(&mut row, 1 << 30, 1 << 30, total));
        assert!(row.unavailable.is_empty());
        assert!(!clone_fits(&mut row, 1 << 30, 1 << 30, total - 1));
        let keys = [
            "clone_to_ready_ms",
            "clone_to_verified_ms",
            "clone_helper_resume_ms",
            "clone_disk_read_bytes",
            "clone_source_longest_gap_ms",
            "clone_device_used_bytes",
        ];
        assert_eq!(row.unavailable.len(), keys.len());
        for key in keys {
            let mut entries = METRICS.iter().filter(|m| m.0 == key);
            assert!(!entries.next().unwrap().1);
            assert!(entries.next().is_none(), "{key}");
            assert_eq!(
                row.unavailable[key],
                "1073741824 bytes used + 1073741824 probe bytes + 512 MiB exceeds 2684354559 bytes total"
            );
        }
        assert!(row.error.is_none());
    }

    #[test]
    fn clone_requires_only_warden_and_excludes_restore_faults() {
        let mut cfg = GpuParityConfig {
            clone_live: true,
            ..GpuParityConfig::default()
        };
        for columns in [
            cfg.columns.clone(),
            vec!["native".into()],
            vec!["runsc".into(), "warden".into()],
        ] {
            cfg.columns = columns;
            assert_eq!(
                cfg.validate().unwrap_err(),
                "--clone requires --columns to be exactly warden"
            );
        }
        cfg.columns = vec!["warden".into()];
        assert_eq!(cfg.validate(), Ok(()));
        cfg.restore_fault = Some(RestoreFault::Terminate);
        assert_eq!(
            cfg.validate().unwrap_err(),
            "--clone cannot be used with --restore-fault"
        );
    }

    #[test]
    fn clone_gap_ends_at_the_first_source_launch_strictly_after_verification() {
        let lines: Vec<_> = [
            (10, 1010),
            (210, 1210),
            (220, 1220),
            (230, 1230),
            (275, 1280),
            (500, 1500),
        ]
        .into_iter()
        .enumerate()
        .map(|(seq, (mono, real))| (real * 1_000_000, op(seq as u64, mono, real)))
        .collect();
        let request = 1_215_000_000;
        let verified = 1_230_000_000;
        assert_eq!(clone_source_gap(&lines[..4], 2, request, verified), None);
        assert_eq!(
            clone_source_gap(&lines, 2, request, verified),
            Some(Ok(45.0))
        );
    }

    #[test]
    fn clone_gap_rejects_backwards_realtime_in_the_request_window() {
        let lines: Vec<_> = [100, 101, 10, 11, 12, 21]
            .into_iter()
            .enumerate()
            .map(|(i, real)| (real * 1_000_000, op(i as u64, i as u64 + 1, real)))
            .collect();
        let request = 12_000_000;
        let verified = 20_000_000;
        assert!(matches!(
            clone_source_gap(&lines, 2, request, verified),
            Some(Err(_))
        ));
        assert!(matches!(
            clone_source_gap(&lines, 1, 100_000_000, 101_000_000),
            Some(Err(_))
        ));
        assert_eq!(clone_source_gap(&lines[..5], 5, request, verified), None);
        assert_eq!(
            clone_source_gap(&lines, 5, request, verified),
            Some(Ok(1.0))
        );
        assert!(matches!(
            clone_source_gap(&lines, 5, request, request - 1),
            Some(Err(_))
        ));
    }

    #[test]
    fn clone_launch_must_succeed_and_complete_strictly_after_the_cutoff() {
        let lines = [
            (99_000_000, op(1, 1, 10)),
            (99_000_001, "OP seq=2 launch=failed FAIL".into()),
            (99_000_002, op(3, 3, 11)),
        ];
        assert!(!launch_after(&lines[..2], 10_000_000));
        assert!(launch_after(&lines, 10_000_000));
    }

    #[test]
    fn clone_exit_requires_its_job_id_and_the_zero_grace_kill() {
        let job_id = JobId::new(22, 200);
        let exit = ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id,
            reason: ExitReason::Killed,
            worker_id: 5,
            epoch: PlacementEpoch(5),
            attempt: Attempt(5),
            exit_code: 9,
            exited_at_unix_ms: 0,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        assert_eq!(check_clone_exit(exit, job_id), Ok(()));
        assert!(check_clone_exit(exit, JobId::new(22, 100)).is_err());
        assert!(
            check_clone_exit(
                ExitRecord {
                    reason: ExitReason::Exited,
                    ..exit
                },
                job_id
            )
            .is_err()
        );
    }

    #[test]
    fn a_wall_clock_step_seen_by_any_stream_fails_the_clone() {
        let limit = CLOCK_STEP_LIMIT.as_nanos() as u64;
        assert_eq!(check_steady_clock("x", []), Ok(()));
        assert_eq!(
            check_steady_clock("x", [(5, 1_000), (9, 1_004 + limit), (20, 1_015)]),
            Ok(())
        );
        assert!(check_steady_clock("x", [(5, 1_000), (9, 1_005 + limit)]).is_err());
        assert!(check_steady_clock("x", [(5, 1_000 + limit), (9, 1_003)]).is_err());

        // The host's own samples: the spread between any two, in either order.
        let range = [7, 7 + i128::from(limit), 9]
            .into_iter()
            .fold(None, |range, offset| Some(widen(range, (offset, offset))));
        assert_eq!(check_clock_range(range), Ok(()));
        let error = check_clock_range(Some(widen(range, (6, 6)))).unwrap_err();
        assert!(
            error.contains("the host's wall clock may have moved by"),
            "{error}"
        );
        let above = 8 + i128::from(limit);
        assert!(check_clock_range(Some(widen(range, (above, above)))).is_err());
        assert!(check_clock_range(None).is_err());
        // A sample is the interval its two monotonic readings leave for the offset, so a step
        // just over the limit is not hidden by where the wall-clock reading fell between them.
        let ns = Duration::from_nanos;
        const T0: u64 = 1_000_000_000_000;
        let spread = |step: u64| {
            let steady = clock_offsets(ns(1_000_000_000), T0 + 1_000_010_000, ns(1_000_020_000));
            let stepped = clock_offsets(
                ns(2_000_000_000),
                T0 + 2_000_750_000 - step,
                ns(2_000_800_000),
            );
            check_clock_range(Some(widen(steady, stepped.unwrap())))
        };
        assert_eq!(spread(99_000_000), Ok(()));
        assert!(spread(100_500_000).is_err());
        assert_eq!(clock_offsets(ns(5), 9, ns(1_000_006)), None);
        assert_eq!(clock_offsets(ns(5), 9, ns(1_000_005)), Some((-999_996, 4)));
        let watch = ClockWatch::start().unwrap();
        let sampled = watch.first_sample;
        assert_eq!(
            watch.check(sampled - Duration::from_nanos(1)),
            Err("the clock watch started after the source".into())
        );
        assert_eq!(watch.check(sampled), Ok(()));
        assert_eq!(watch.check(sampled + Duration::from_nanos(1)), Ok(()));

        let (watch, source_start, source) = start_watched(true, || Ok(Instant::now())).unwrap();
        assert!(source_start <= source);
        assert_eq!(watch.unwrap().check(source_start), Ok(()));
        let (watch, _, ()) = start_watched(false, || Ok(())).unwrap();
        assert!(watch.is_none());
        let failed = start_watched(true, || Err::<(), _>("no source".to_owned()));
        assert_eq!(failed.err(), Some("no source".to_owned()));

        // The clone's check is stamped 12 s back; its next launch is not.
        let clone = [
            (0, op(7, 139_000, 127_000)),
            (0, "FULL seq=7 launches=8 mismatches=0 mono_done_ns=140000000000 real_done_ns=128000000000 ok".to_owned()),
            (0, "READY pid=1 mib=64".to_owned()),
            (0, op(8, 140_300, 140_300)),
        ];
        assert_eq!(
            check_steady_clock("the clone", line_stamps(&clone[..3])),
            Ok(())
        );
        let error = check_steady_clock("the clone", line_stamps(&clone)).unwrap_err();
        assert!(error.contains("on the clone"), "{error}");

        // A source launch stamped 12 s ahead of the one before it fails the gap.
        let source = [
            (0, op(0, 10, 1_010)),
            (0, op(1, 20, 13_020)),
            (0, op(2, 30, 13_030)),
        ];
        assert!(matches!(
            clone_source_gap(&source, 1, 1_015_000_000, 1_016_000_000),
            Some(Err(e)) if e.contains("on the source")
        ));

        // So does one with steady stamps that the harness read on a clock 12 s away: the clock
        // stepped while the line was on its way.
        const MS: u64 = 1_000_000;
        let read = |at_ms: u64| {
            [
                (1_010 * MS, op(0, 10, 1_010)),
                (at_ms * MS, op(1, 20, 1_020)),
            ]
        };
        assert_eq!(check_clocks("the source", &read(1_021)), Ok(()));
        assert_eq!(check_clocks("the source", &read(1_120)), Ok(()));
        assert_eq!(check_clocks("the source", &read(920)), Ok(()));
        assert!(check_clocks("the source", &read(1_121)).is_err());
        assert!(check_clocks("the source", &read(919)).is_err());
        assert!(matches!(
            clone_source_gap(&read(13_021), 1, 1_015 * MS, 1_016 * MS),
            Some(Err(e)) if e.contains("was read at")
        ));
    }

    #[test]
    fn clone_checks_after_ready() {
        use std::sync::mpsc::{self, RecvTimeoutError};

        const MS: u64 = 1_000_000;
        let base = (realtime_ns() / 1_000_000_000 - 1) * 1000;
        let launch = |seq, offset: u64| op(seq, base + offset, base + offset);
        let src = [launch(7, 0), launch(8, 10), launch(9, 35)];
        let dst = [launch(8, 12), full(8, base + 20, 0), launch(9, 22)];
        let early_start = Instant::now();
        let clock = ClockWatch::start().unwrap();
        let source_start = Instant::now();

        let verify = |src: &[String], dst: &[String], floor_seq, start, timeout| {
            let source = Arc::new(Mutex::new(stamped_lines(src)));
            let log = Arc::new(Mutex::new(stamped_lines(dst)));
            let mut row = RunRow::new("warden", 1 << 30, 0);
            let result = thread::scope(|scope| {
                let (stop, stopped) = mpsc::channel::<()>();
                let result = verify_restore(
                    &log,
                    RestoreReady {
                        floor_seq,
                        source_line: 1,
                        request: (base + 4) * MS,
                        ready_ms: 2.0,
                        message_to_ready_ms: 1.0,
                        helper_ms: 1.0,
                        backing: "",
                    },
                    RestoreTarget::Clone {
                        row: &mut row,
                        source: &source,
                        clock: &clock,
                        source_start: start,
                    },
                    || (0, Some(0.0)),
                    |_, _, _| unreachable!("only a stop restore reads these counters"),
                    || {
                        // The post-sample wait takes its log position after this call returns.
                        let log = Arc::clone(&log);
                        scope.spawn(move || {
                            let mut seq = 10;
                            while stopped.recv_timeout(Duration::from_millis(2))
                                == Err(RecvTimeoutError::Timeout)
                            {
                                let now = realtime_ns();
                                log.lock().unwrap().push((now, op(seq, now / MS, now / MS)));
                                seq += 1;
                            }
                        });
                        Ok(64)
                    },
                    timeout,
                );
                drop(stop);
                result
            });
            (row, result)
        };

        let (long, short) = (Duration::from_secs(30), Duration::from_millis(50));
        let (row, result) = verify(&src, &dst, 7, source_start, long);
        result.unwrap();
        assert_eq!(row.values["clone_to_verified_ms"], 16.0);
        assert_eq!(row.values["clone_source_longest_gap_ms"], 25.0);

        let missing = [dst[0].clone(), dst[2].clone()];
        let failed = [dst[0].clone(), full(8, base + 20, 1), dst[2].clone()];
        for (source, clone, floor, timeout, expected) in [
            (
                &src[..],
                &missing[..],
                7,
                short,
                "waiting for a launch and a full check on the destination",
            ),
            (
                &src[..],
                &failed[..],
                7,
                long,
                "full check on the destination failed",
            ),
            (
                &src[..],
                &dst[..],
                8,
                long,
                "first launch is seq 8, not after the source's last (8)",
            ),
            (
                &src[..2],
                &dst[..],
                7,
                short,
                "waiting for a source launch after clone verification",
            ),
        ] {
            let error = verify(source, clone, floor, source_start, timeout)
                .1
                .unwrap_err();
            assert!(error.contains(expected), "{error}");
        }

        let (row, result) = verify(&src, &dst, 7, early_start, long);
        assert_eq!(
            result.unwrap_err(),
            "the clock watch started after the source"
        );
        assert!(row.values.is_empty());
    }

    #[test]
    fn restore_fault_requires_a_reply_after_injection() {
        use RestoreFault::{StallBroker, Terminate};
        let job_id = JobId::new(22, 100);
        let error = |id| {
            Ok((
                id,
                WardenControlMessage::Error {
                    code: -1,
                    message: "resume failed".into(),
                },
            ))
        };
        let exited = Ok((
            2,
            WardenControlMessage::Exited(rvisor_protocol::ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id,
                reason: ExitReason::Killed,
                worker_id: 2,
                epoch: PlacementEpoch(2),
                attempt: Attempt(2),
                exit_code: 9,
                exited_at_unix_ms: 0,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            }),
        ));
        let elapsed = Some(Duration::from_secs(2));
        for fault in [StallBroker, Terminate] {
            let verdict = |reply, time, limit| fault_verdict(fault, job_id, &reply, time, limit);
            assert_eq!(verdict(error(RESTORE_START_ID), elapsed, None), Ok(()));
            assert_eq!(
                verdict(
                    error(RESTORE_START_ID),
                    elapsed,
                    Some(Duration::from_secs(3))
                ),
                Ok(())
            );
            assert_eq!(verdict(error(RESTORE_START_ID), elapsed, elapsed), Ok(()));
            assert_eq!(
                verdict(
                    error(RESTORE_START_ID),
                    elapsed,
                    Some(Duration::from_secs(1))
                ),
                Err("answered 2000 ms after the fault, limit 1000 ms".into())
            );
            let wrong = verdict(error(2), elapsed, None).unwrap_err();
            assert!(
                wrong.contains("id 2") && wrong.contains("resume failed"),
                "{wrong}"
            );
            assert_eq!(
                verdict(Err("read timed out".into()), elapsed, None),
                Err("read timed out".into())
            );
            let early = verdict(error(RESTORE_START_ID), None, None).unwrap_err();
            assert!(
                early.contains("before the fault") && early.contains("resume failed"),
                "{early}"
            );
            for message in [
                WardenControlMessage::Ready,
                WardenControlMessage::GuestReady,
            ] {
                let name = format!("{message:?}");
                assert!(
                    verdict(Ok((RESTORE_START_ID, message)), elapsed, None)
                        .unwrap_err()
                        .contains(&name)
                );
            }
        }
        assert_eq!(
            fault_verdict(Terminate, job_id, &exited, elapsed, None),
            Ok(())
        );
        for (fault, expected_job) in [(StallBroker, job_id), (Terminate, JobId::new(22, 101))] {
            let wrong = fault_verdict(fault, expected_job, &exited, elapsed, None).unwrap_err();
            assert!(
                wrong.contains("id 2") && wrong.contains("Exited"),
                "{wrong}"
            );
        }
    }

    #[test]
    fn the_live_restore_row_has_the_live_restores_own_reads() {
        let restored = |bytes| Restored {
            request: 0,
            ready_ms: 1.0,
            first_op: 1,
            verified: 2,
            lines: Vec::new(),
            disk_read_bytes: Some(bytes),
        };
        let mut row = RunRow::new("warden", 1 << 30, 0);
        set_restore_scores(&mut row, &restored(1.0), &restored(2.0));
        assert_eq!(row.values.get("live_restore_disk_read_bytes"), Some(&2.0));
    }

    fn op(seq: u64, mono_ms: u64, real_ms: u64) -> String {
        format!(
            "OP seq={seq} launches={} mono_start_ns={} mono_done_ns={} real_done_ns={} digest=00000000deadbeef ok",
            (seq + 1) % 256,
            mono_ms * 1_000_000 - 500_000,
            mono_ms * 1_000_000,
            real_ms * 1_000_000
        )
    }

    fn full(seq: u64, done_ms: u64, mismatches: u64) -> String {
        let done_ns = done_ms * 1_000_000;
        let status = if mismatches == 0 { "ok" } else { "FAIL" };
        format!(
            "FULL seq={seq} launches={} mismatches={mismatches} mono_done_ns={done_ns} real_done_ns={done_ns} {status}",
            (seq + 1) % 256
        )
    }

    fn stamped_lines(lines: &[String]) -> Vec<(u64, String)> {
        lines
            .iter()
            .map(|line| {
                (
                    kv_u64(line, "real_done_ns").unwrap_or_default(),
                    line.clone(),
                )
            })
            .collect()
    }

    #[test]
    fn probe_lines_parse_and_a_failed_or_torn_line_is_a_failure() {
        assert_eq!(
            parse_probe_line("READY pid=7 mib=64 dev_bytes=67108864 cuda_driver=13040"),
            ProbeLine::Ready {
                pid: 7,
                dev_bytes: 67108864
            }
        );
        assert_eq!(
            parse_probe_line(&op(3, 40, 1040)),
            ProbeLine::Op {
                seq: 3,
                mono_done_ns: 40_000_000,
                real_done_ns: 1_040_000_000
            }
        );
        assert_eq!(
            parse_probe_line(
                "FULL seq=3 launches=4 mismatches=0 mono_done_ns=41000000 real_done_ns=1041000000 ok"
            ),
            ProbeLine::Full {
                seq: 3,
                mismatches: 0,
                real_done_ns: 1_041_000_000,
                ok: true
            }
        );
        assert!(matches!(
            parse_probe_line(
                "FULL seq=3 launches=4 mismatches=9 mono_done_ns=1 real_done_ns=2 FAIL"
            ),
            ProbeLine::Full {
                ok: false,
                mismatches: 9,
                ..
            }
        ));
        assert!(matches!(
            parse_probe_line(
                "OP seq=4 launches=5 launch=CUDA_ERROR_UNKNOWN (999) mismatches=0 FAIL"
            ),
            ProbeLine::Failed(_)
        ));
        assert!(matches!(
            parse_probe_line("OP seq=4 launches=5 mono_start_ns=1 real_done_ns=2 ok"),
            ProbeLine::Failed(_)
        ));
        assert_eq!(parse_probe_line("  child alloc: x"), ProbeLine::Other);
    }

    #[test]
    fn live_interruption_is_the_longest_gap_across_the_checkpoint_on_the_probe_clock() {
        // Launches every 10 ms; the checkpoint is requested at 1025 and acknowledged at 1500.
        // One launch slips in after the request (1030), then nothing until 1530.
        let lines: Vec<(u64, String)> = [
            (0, 10, 1010),
            (1, 20, 1020),
            (2, 30, 1030),
            (3, 530, 1530),
            (4, 540, 1540),
        ]
        .iter()
        .map(|&(s, m, r)| (0, op(s, m, r)))
        .collect();
        let ops = ops_of(&lines);
        let ms = live_interruption_ms(&ops, 1_025_000_000, 1_500_000_000).unwrap();
        assert!((ms - 500.0).abs() < 1e-9, "{ms}");
        assert_eq!(ops_completed_between(&ops, 1_025_000_000, 1_500_000_000), 1);

        // Nothing completed after the acknowledgement: not a zero, an error.
        assert!(live_interruption_ms(&ops[..3], 1_025_000_000, 1_500_000_000).is_err());
        // Nothing completed before the request.
        assert!(live_interruption_ms(&ops, 1_000_000_000, 1_500_000_000).is_err());
        // A sequence jump means the log lost launches or the state went back.
        let mut jumped = ops.clone();
        jumped[3].0 = 7;
        assert!(live_interruption_ms(&jumped, 1_025_000_000, 1_500_000_000).is_err());
    }

    #[test]
    fn live_interruption_rejects_reversed_checkpoint_endpoints() {
        let ops = [(0, 1, 998), (1, 2, 999), (2, 3, 1000), (3, 4, 511)];
        let backwards = Err("the wall clock went backwards across the checkpoint".into());
        assert_eq!(live_interruption_ms(&ops, 1000, 500), backwards);
        // The last launch before the request is recorded after the first one past the reply.
        assert_eq!(live_interruption_ms(&ops, 600, 600), backwards);
        // Request and acknowledgment select the same launch.
        let ops = [(0, 1, 998), (1, 2, 1000), (2, 3, 1001)];
        assert_eq!(live_interruption_ms(&ops, 1000, 999), backwards);
        assert_eq!(live_interruption_ms(&ops, 1000, 1000), Ok(0.000001));
    }

    #[test]
    fn live_interruption_rejects_a_sequence_that_wraps() {
        let ops = [(u64::MAX, 1, 10), (0, 2, 30)];
        assert_eq!(
            live_interruption_ms(&ops, 10, 20),
            Err(format!(
                "launch sequence jumps from {} to 0 across the checkpoint",
                u64::MAX
            ))
        );
    }

    fn sample_report() -> GpuParityReport {
        let mut ok = RunRow::new("warden", 1 << 30, 0);
        ok.set("live_interruption_ms", 4000.0);
        ok.set("stop_snapshot_bytes", (1u64 << 30) as f64);
        let mut ok2 = RunRow::new("warden", 1 << 30, 1);
        ok2.set("live_interruption_ms", 5000.0);
        let mut failed = RunRow::new("warden", 1 << 30, 2);
        failed.set("live_interruption_ms", 1.0);
        failed.set("fault_after_ms", 30042.0);
        failed.error = Some("restore \"timed out\"".to_owned());
        let mut native = RunRow::new("native", 1 << 30, 0);
        native.set("live_interruption_ms", 900.0);
        native.lacks(&["stop_to_durable_ms"], NO_NATIVE_SNAPSHOT);
        GpuParityReport {
            kernel: "7.0.0".to_owned(),
            driver_version: Some("615.71.09".to_owned()),
            gpu_name: None,
            probe_sha256: Some("ab".to_owned()),
            runsc_version: None,
            clone_live: false,
            restore_fault: None,
            cache: "dropped",
            columns: COLUMNS.iter().map(|c| (*c).to_owned()).collect(),
            column_unavailable: BTreeMap::from([("runsc".to_owned(), "not installed".to_owned())]),
            rows: vec![native, ok, ok2, failed],
        }
    }

    #[test]
    fn a_cell_is_a_median_with_its_range_and_never_counts_a_failed_or_missing_repeat() {
        let mut report = sample_report();
        assert_eq!(
            report.cell("warden", 1 << 30, "live_interruption_ms"),
            "5000.0 [4000.0 .. 5000.0] (n=2)"
        );
        assert_eq!(
            report.cell("native", 1 << 30, "stop_to_durable_ms"),
            format!("unavailable: {NO_NATIVE_SNAPSHOT}")
        );
        assert_eq!(
            report.cell("runsc", 1 << 30, "live_interruption_ms"),
            "unavailable: not installed"
        );
        assert_eq!(
            report.cell("native", 1 << 30, "restore_to_ready_ms"),
            UNEXPLAINED
        );
        assert_eq!(
            report.unexplained_scores(),
            [
                ("native".to_owned(), 1 << 30, "restore_to_ready_ms"),
                ("native".to_owned(), 1 << 30, "restore_to_verified_ms")
            ]
        );
        assert_eq!(
            report.cell("runsc", 2 << 30, "live_interruption_ms"),
            "unavailable: not installed"
        );
        assert_eq!(report.cell("warden", 2 << 30, "live_interruption_ms"), "");
        assert_eq!(
            report.cell("warden", 1 << 30, "restore_to_ready_ms"),
            "failed (see raw rows)"
        );
        assert_eq!(report.cell("warden", 1 << 30, "driver_lock_ms"), "");
        assert!(!report.passed());

        let table = report.render_table();
        assert!(table.contains("| **score** live_interruption_ms | 900.0 [900.0 .. 900.0] (n=1) | unavailable: not installed | 5000.0 [4000.0 .. 5000.0] (n=2) |"));
        assert!(table.contains("column runsc unavailable: not installed\n"));
        assert!(table.contains(
            "| **score** restore_to_ready_ms | MISSING: no value and no reason | unavailable: not installed | failed (see raw rows) |"
        ));
        assert!(!table.contains("driver_lock_ms"));
        assert!(!table.contains("fault_after_ms"));
        assert!(table.contains("| stop_snapshot_bytes |  | unavailable: not installed | 1024.0 MiB [1024.0 MiB .. 1024.0 MiB] (n=1) |"));
        assert!(table.contains("- warden 1 GiB run 2: restore \"timed out\""));

        assert!(!table.contains("restore fault:"));
        assert!(report.to_json().contains("\"restore_fault\":null"));
        let mut config = GpuParityConfig {
            restore_fault: Some(RestoreFault::StallBroker),
            restore_fault_after: Duration::from_secs(10),
            ..GpuParityConfig::default()
        };
        assert_eq!(
            config.fault_description().as_deref(),
            Some("stall-broker after 10 s")
        );
        config.restore_fault_reply_within = Some(Duration::from_secs(3));
        report.restore_fault = config.fault_description();
        assert!(
            report
                .render_table()
                .lines()
                .any(|line| line == "restore fault: stall-broker after 10 s, reply within 3 s")
        );
        let json = report.to_json();
        assert!(json.contains("\"restore_fault\":\"stall-broker after 10 s, reply within 3 s\""));
        assert!(json.contains("\"fault_after_ms\":30042"));
        assert!(json.contains("\"error\":\"restore \\\"timed out\\\"\""));
        assert!(json.contains("\"column_unavailable\":{\"runsc\":\"not installed\"}"));
    }

    #[test]
    fn the_first_full_check_is_timed_from_the_launch_it_follows() {
        let log = stamped_lines(&[
            "READY pid=1 mib=64 dev_bytes=67108864 cuda_driver=13040".to_owned(),
            op(6, 90, 900),
            op(7, 100, 1_000),
            full(7, 1_250, 0),
            op(8, 110, 1_260),
            op(9, 120, 1_270),
            full(9, 9_000, 0),
        ]);
        assert_eq!(first_full_check_ms(&log), Some(250.0));
        assert_eq!(first_full_check_ms(&stamped_lines(&[op(0, 1, 1)])), None);
        assert_eq!(first_full_check_ms(&stamped_lines(&[full(0, 5, 0)])), None);
        assert_eq!(
            first_full_check_ms(&stamped_lines(&[op(0, 1, 1), full(1, 5, 0)])),
            None
        );
    }

    #[test]
    fn a_probe_that_cannot_be_built_is_the_reason_of_every_requested_column() {
        let mut report = sample_report();
        report.rows.clear();
        report.column_unavailable.clear();
        report.columns.retain(|c| c != "runsc");
        let report = report.without_probe("CUDA headers not found");
        let reason = "unavailable: the probe was not built: CUDA headers not found";
        assert_eq!(
            report.cell("native", 1 << 30, "live_interruption_ms"),
            reason
        );
        assert_eq!(
            report.cell("warden", 1 << 30, "restore_to_ready_ms"),
            reason
        );
        assert!(!report.column_unavailable.contains_key("runsc"));
        assert!(!report.passed());
        let table = report.render_table();
        assert!(
            table.contains(&format!("column native {reason}\n")),
            "{table}"
        );
        assert!(
            table.contains(&format!("column warden {reason}\n")),
            "{table}"
        );
    }

    #[test]
    fn a_report_passes_only_with_every_requested_column_and_no_failed_repeat() {
        let mut report = sample_report();
        report.rows.retain(|r| r.error.is_none());
        assert!(!report.passed(), "an unavailable column is not a pass");
        report.column_unavailable.clear();
        assert!(
            !report.passed(),
            "a score with neither a value nor a reason is not a pass"
        );
        for row in &mut report.rows {
            row.lacks(
                &[
                    "stop_to_durable_ms",
                    "restore_to_ready_ms",
                    "restore_to_verified_ms",
                ],
                "not run in this test",
            );
        }
        assert!(report.unexplained_scores().is_empty());
        assert!(report.passed());
        report.rows.clear();
        assert!(!report.passed(), "no rows is not a pass");
    }

    #[test]
    fn config_rejects_unknown_columns_zero_runs_and_tiny_sizes() {
        assert!(GpuParityConfig::default().validate().is_ok());
        let bad = |f: fn(&mut GpuParityConfig)| {
            let mut c = GpuParityConfig::default();
            f(&mut c);
            c.validate().is_err()
        };
        assert!(bad(|c| c.runs = 0));
        assert!(bad(|c| c.columns = vec!["kvm".to_owned()]));
        assert!(bad(|c| c.columns.clear()));
        assert!(bad(|c| c.vram_sizes = vec![4096]));
    }

    #[test]
    fn fsync_new_files_takes_what_is_new_or_changed_since_the_listing() {
        let tmp = TempDirGuard::new("rvisor-gpu-parity-test").unwrap();
        fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        fs::write(tmp.path().join("a/old"), [0u8; 10]).unwrap();
        fs::write(tmp.path().join("a/grows"), [0u8; 3]).unwrap();
        let before = list_files(tmp.path()).unwrap();
        // No sleep: a file written right after the listing still counts.
        fs::write(tmp.path().join("a/b/new"), [0u8; 7]).unwrap();
        fs::write(tmp.path().join("top"), [0u8; 5]).unwrap();
        fs::write(tmp.path().join("a/grows"), [0u8; 4]).unwrap();
        let (files, bytes, _) = fsync_new_files(tmp.path(), &before).unwrap();
        assert_eq!(
            files,
            [
                tmp.path().join("a/b/new"),
                tmp.path().join("a/grows"),
                tmp.path().join("top")
            ]
        );
        assert_eq!(bytes, 16);
        let (again, _, _) = fsync_new_files(tmp.path(), &list_files(tmp.path()).unwrap()).unwrap();
        assert!(again.is_empty());
    }

    #[test]
    fn backing_counters_come_from_the_wardens_line_by_exact_field_name() {
        let line = "backend=Auto page_in_calls=342059 pages_faulted=14513055 blob_reads=231014 bytes_read=59445473280 zero_faults=111045 warm_cache_hits=0";
        let got: Vec<Option<f64>> = BACKING_COUNTERS
            .iter()
            .map(|(_, key)| backing_counter(line, key))
            .collect();
        assert_eq!(
            got,
            [
                Some(342059.0),
                Some(14513055.0),
                Some(231014.0),
                Some(59445473280.0),
                None
            ]
        );
        assert_eq!(
            backing_counter(&format!("{line} longest_gap_ms=412"), "longest_gap_ms"),
            Some(412.0)
        );
        assert_eq!(backing_counter(line, "reads"), None);
        assert_eq!(backing_counter("", "blob_reads"), None);
    }

    #[test]
    fn a_cache_drop_covers_everything_gained_since_the_listing_whoever_wrote_it() {
        let tmp = TempDirGuard::new("rvisor-gpu-parity-test").unwrap();
        fs::write(tmp.path().join("image"), [0u8; 10]).unwrap();
        let image = list_files(tmp.path()).unwrap();
        fs::create_dir(tmp.path().join("d")).unwrap();
        fs::write(tmp.path().join("first-snapshot"), [0u8; 20]).unwrap();
        fs::write(tmp.path().join("d/second-snapshot"), [0u8; 30]).unwrap();
        let dropped = drop_caches_since(&[(tmp.path(), &image)], false).unwrap();
        assert_eq!(dropped, 50.0);
        let all = drop_caches_since(&[(tmp.path(), &Listing::new())], false).unwrap();
        assert_eq!(all, 60.0);
    }
}
