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

mod report;
mod runsc;
mod system;
mod warden;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::gpu::{
    assemble_ckpt_guest_image, build_ckpt_probe, build_ckpt_ptx, discover_host_gpus,
    resolve_probe_src_dir,
};
use crate::gpu_snapshot::{
    find_in_path, new_temp_dir, read_kernel_release, read_nvidia_driver_version,
    resolve_sibling_bin, select_host_gpu,
};
use crate::runtime::{probe_runsc_version, resolve_runsc_bin};

pub use report::{GpuParityReport, RunRow};

use runsc::{RunscCtx, run_runsc};
use system::list_files;
use warden::{WardenCtx, check_clocks, run_native, run_warden};

pub const COLUMNS: [&str; 3] = ["native", "runsc", "warden"];

pub(super) const LEASE_MS: u64 = 900_000;
pub(super) const STEP_TIMEOUT: Duration = Duration::from_secs(600);
pub(super) const RESTORE_START_ID: u64 = 1;
pub(super) const SETTLE_OPS: usize = 20;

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

pub(super) fn kv_u64(line: &str, key: &str) -> Option<u64> {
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

pub(super) fn ops_of(lines: &[(u64, String)]) -> Vec<Op> {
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

pub(super) fn ops_completed_between(ops: &[Op], from_real_ns: u64, to_real_ns: u64) -> usize {
    ops.iter()
        .filter(|&&(_, _, real)| real > from_real_ns && real <= to_real_ns)
        .count()
}

pub(super) fn clone_source_gap(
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

fn sha256_hex(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;

    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(rvisor_common::hex::encode_lower(&hasher.finalize()))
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

    let tmp = new_temp_dir("rvisor-gpu-parity-img")?;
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
