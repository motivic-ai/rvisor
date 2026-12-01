#![forbid(unsafe_code)]

//! Guest-side GPU checkpoint helper (`rvisor-gpu-checkpoint`).
//!
//! Runs two short-lived subcommands (`quiesce` and `resume`) that report status
//! by exit code and emit one bounded line on stdout (at most
//! [`MAX_STDOUT_LINE_BYTES`] bytes including the trailing newline), plus a
//! `serve` subcommand for single-operation `RVGC` v1 streaming.
//!
//! Exit codes:
//! - `0` ([`EXIT_OK`]): success (all CUDA processes handled, or none found).
//! - `1` ([`EXIT_FAILED`]): operation failed, undo failed, or interrupted by signal.
//! - `2` ([`EXIT_USAGE`]): invalid CLI arguments or malformed `--map`.
//! - `3` ([`EXIT_LOCK_TIMEOUT`]): lock timed out (and prior work was undone).
//! - `4` ([`EXIT_NOT_SUPPORTED`]): unsupported (managed memory present or cannot be
//!   ruled out, `libcuda.so.1` unavailable, missing symbols, driver unsupported, or
//!   non-Linux host).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::checkpoint_caller::{CheckpointOp, CudaCheckpointCallee};
use crate::cuda_checkpoint::{
    CUDA_ERROR_NOT_INITIALIZED, CuCheckpointState, CudaCheckpointError, LibcudaCheckpoint,
    validate_pid,
};

#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::sync::atomic::AtomicU64;
#[cfg(unix)]
use std::thread;

#[cfg(unix)]
use crate::checkpoint_caller::{
    FRAME_HEADER_LEN, FrameHeader, Request, RequestKind, Response, ResponseBody, serve,
};
#[cfg(unix)]
use crate::cuda_checkpoint::CUDA_ERROR_ILLEGAL_STATE;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_LOCK_TIMEOUT: i32 = 3;
pub const EXIT_NOT_SUPPORTED: i32 = 4;

pub const MAX_STDOUT_LINE_BYTES: usize = 256;
pub const EXPECTED_PLAIN_UVM_MAP_BYTES: u64 = 2048 * 1024;

pub const USAGE: &str = "\
Usage:
  rvisor-gpu-checkpoint quiesce --timeout-ms <ms> [--pid <pid> ...]
  rvisor-gpu-checkpoint resume [--map <old-uuid>=<new-uuid> ...] [--pid <pid> ...]
  rvisor-gpu-checkpoint serve --self-test
  rvisor-gpu-checkpoint serve --socket <path> [--scripted] [--once]
                              [--timeout-pid <pid>] [--exit-on-op <op>]
                              [--record-file <path>]

Exit codes:
  0  success (all CUDA processes handled, or none found)
  1  failed (driver error, unexpected state, undo failure, or signal)
  2  usage error (bad arguments or malformed --map)
  3  lock timeout (prior work undone cleanly)
  4  not supported (managed memory or checkpoint API unavailable)

Output (quiesce/resume): one single-line summary on stdout (<= 256 bytes).";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Help,
    Quiesce {
        timeout_ms: u32,
        pids: Vec<i32>,
    },
    Resume {
        uuid_pairs: Vec<([u8; 16], [u8; 16])>,
        pids: Vec<i32>,
    },
    Serve(ServeArgs),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServeArgs {
    pub self_test: bool,
    pub socket: Option<PathBuf>,
    pub scripted: bool,
    pub once: bool,
    pub timeout_pid: Option<i32>,
    pub exit_on_op: Option<CheckpointOp>,
    pub record_file: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Outcome {
    pub exit_code: i32,
    pub line: String,
}

impl Outcome {
    fn new(exit_code: i32, msg: impl AsRef<str>) -> Self {
        Self {
            exit_code,
            line: format_bounded_line(msg.as_ref()),
        }
    }
}

pub fn format_bounded_line(msg: &str) -> String {
    let clean: String = msg
        .chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\0') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = clean.trim();
    let max_body = MAX_STDOUT_LINE_BYTES - 1;
    if trimmed.len() <= max_body {
        return trimmed.to_owned();
    }
    let keep = max_body.saturating_sub(3);
    let mut end = keep;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &trimmed[..end])
}

pub fn parse_gpu_uuid_bytes(text: &str) -> Result<[u8; 16], String> {
    let body = text.strip_prefix("GPU-").unwrap_or(text);
    let parts: Vec<&str> = body.split('-').collect();
    if parts.len() != 5
        || parts[0].len() != 8
        || parts[1].len() != 4
        || parts[2].len() != 4
        || parts[3].len() != 4
        || parts[4].len() != 12
    {
        return Err(format!("invalid GPU UUID `{text}`"));
    }
    let mut bytes = [0u8; 16];
    let mut idx = 0usize;
    for part in parts {
        if !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid GPU UUID `{text}`"));
        }
        for pair in part.as_bytes().as_chunks::<2>().0 {
            let s = std::str::from_utf8(pair).map_err(|_| format!("invalid GPU UUID `{text}`"))?;
            bytes[idx] =
                u8::from_str_radix(s, 16).map_err(|_| format!("invalid GPU UUID `{text}`"))?;
            idx += 1;
        }
    }
    Ok(bytes)
}

pub fn parse_uuid_map_arg(text: &str) -> Result<([u8; 16], [u8; 16]), String> {
    let (old_str, new_str) = text
        .split_once('=')
        .ok_or_else(|| format!("invalid --map `{text}`: expected <old-uuid>=<new-uuid>"))?;
    if new_str.contains('=') {
        return Err(format!("invalid --map `{text}`: unexpected `=`"));
    }
    let old = parse_gpu_uuid_bytes(old_str)?;
    let new = parse_gpu_uuid_bytes(new_str)?;
    Ok((old, new))
}

fn parse_positive_pid(flag: &str, val: &str) -> Result<i32, String> {
    let pid: i32 = val.parse().map_err(|_| format!("invalid {flag} `{val}`"))?;
    if pid <= 0 {
        return Err(format!("invalid {flag} `{val}`: must be > 0"));
    }
    Ok(pid)
}

fn parse_op(s: &str) -> Result<CheckpointOp, String> {
    match s {
        "get-state" => Ok(CheckpointOp::GetState),
        "get-restore-tid" => Ok(CheckpointOp::GetRestoreThreadId),
        "lock" => Ok(CheckpointOp::Lock),
        "checkpoint" => Ok(CheckpointOp::Checkpoint),
        "restore" => Ok(CheckpointOp::Restore),
        "unlock" => Ok(CheckpointOp::Unlock),
        other => Err(format!("unknown --exit-on-op value `{other}`")),
    }
}

pub fn parse_args<I, S>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter().map(|s| s.as_ref().to_owned());
    let Some(sub) = iter.next() else {
        return Err("missing subcommand (expected quiesce, resume, or serve)".into());
    };
    match sub.as_str() {
        "-h" | "--help" => Ok(Command::Help),
        "quiesce" => {
            let mut timeout_ms: Option<u32> = None;
            let mut pids: Vec<i32> = Vec::new();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "-h" | "--help" => return Ok(Command::Help),
                    "--timeout-ms" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--timeout-ms requires a value".to_owned())?;
                        let ms: u32 = val
                            .parse()
                            .map_err(|_| format!("invalid --timeout-ms `{val}`"))?;
                        timeout_ms = Some(ms);
                    }
                    "--pid" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--pid requires a value".to_owned())?;
                        pids.push(parse_positive_pid("--pid", &val)?);
                    }
                    other => return Err(format!("unknown quiesce argument `{other}`")),
                }
            }
            let timeout_ms =
                timeout_ms.ok_or_else(|| "quiesce requires --timeout-ms <ms>".to_owned())?;
            pids.sort_unstable();
            pids.dedup();
            Ok(Command::Quiesce { timeout_ms, pids })
        }
        "resume" => {
            let mut uuid_pairs: Vec<([u8; 16], [u8; 16])> = Vec::new();
            let mut pids: Vec<i32> = Vec::new();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "-h" | "--help" => return Ok(Command::Help),
                    "--map" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--map requires <old-uuid>=<new-uuid>".to_owned())?;
                        let pair = parse_uuid_map_arg(&val)?;
                        if uuid_pairs.iter().any(|(old, _)| *old == pair.0) {
                            return Err(format!("duplicate --map source UUID in `{val}`"));
                        }
                        if uuid_pairs.len() >= crate::checkpoint_caller::MAX_UUID_PAIRS {
                            return Err(format!(
                                "too many --map entries (max {})",
                                crate::checkpoint_caller::MAX_UUID_PAIRS
                            ));
                        }
                        uuid_pairs.push(pair);
                    }
                    "--pid" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--pid requires a value".to_owned())?;
                        pids.push(parse_positive_pid("--pid", &val)?);
                    }
                    other => return Err(format!("unknown resume argument `{other}`")),
                }
            }
            pids.sort_unstable();
            pids.dedup();
            Ok(Command::Resume { uuid_pairs, pids })
        }
        "serve" => {
            let mut out = ServeArgs {
                self_test: false,
                socket: None,
                scripted: false,
                once: false,
                timeout_pid: None,
                exit_on_op: None,
                record_file: None,
            };
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "-h" | "--help" => return Ok(Command::Help),
                    "--self-test" => out.self_test = true,
                    "--scripted" => out.scripted = true,
                    "--once" => out.once = true,
                    "--socket" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--socket requires a path".to_owned())?;
                        out.socket = Some(PathBuf::from(val));
                    }
                    "--timeout-pid" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--timeout-pid requires a PID".to_owned())?;
                        out.timeout_pid = Some(parse_positive_pid("--timeout-pid", &val)?);
                    }
                    "--exit-on-op" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--exit-on-op requires an op name".to_owned())?;
                        out.exit_on_op = Some(parse_op(&val)?);
                    }
                    "--record-file" => {
                        let val = iter
                            .next()
                            .ok_or_else(|| "--record-file requires a path".to_owned())?;
                        out.record_file = Some(PathBuf::from(val));
                    }
                    other => return Err(format!("unknown serve argument `{other}`")),
                }
            }
            if !out.self_test && out.socket.is_none() {
                return Err("serve requires --socket <path> or --self-test".into());
            }
            Ok(Command::Serve(out))
        }
        other => Err(format!("unknown subcommand `{other}`")),
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum UvmCheck {
    Allowed { mappings: usize, total_bytes: u64 },
    Rejected { mappings: usize, total_bytes: u64 },
    Malformed,
}

fn maps_pathname(line: &str) -> Option<(&str, &str)> {
    let mut rest = line.trim_start();
    let mut first = "";
    for i in 0..5 {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        if i == 0 {
            first = &rest[..end];
        }
        rest = rest[end..].trim_start();
    }
    Some((first, rest.trim_end()))
}

fn is_uvm_path(path: &str) -> bool {
    path == "/dev/nvidia-uvm" || path.starts_with("/dev/nvidia-uvm ")
}

pub fn check_uvm_maps(maps_text: &str) -> UvmCheck {
    let mut mappings = 0usize;
    let mut total_bytes = 0u64;

    for raw in maps_text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Some((addr, path)) = maps_pathname(line) else {
            if line.contains("/dev/nvidia-uvm") && !line.contains("/dev/nvidia-uvm-tools") {
                return UvmCheck::Malformed;
            }
            continue;
        };
        if !is_uvm_path(path) {
            continue;
        }
        let Some((start_s, end_s)) = addr.split_once('-') else {
            return UvmCheck::Malformed;
        };
        let (Ok(start), Ok(end)) = (
            u64::from_str_radix(start_s, 16),
            u64::from_str_radix(end_s, 16),
        ) else {
            return UvmCheck::Malformed;
        };
        if end <= start {
            return UvmCheck::Malformed;
        }
        let Some(next_total) = total_bytes.checked_add(end - start) else {
            return UvmCheck::Malformed;
        };
        mappings += 1;
        total_bytes = next_total;
    }

    if mappings == 0 || (mappings == 1 && total_bytes == EXPECTED_PLAIN_UVM_MAP_BYTES) {
        UvmCheck::Allowed {
            mappings,
            total_bytes,
        }
    } else {
        UvmCheck::Rejected {
            mappings,
            total_bytes,
        }
    }
}

pub fn is_nvidia_device_path(path: &str) -> bool {
    let clean = path.strip_suffix(" (deleted)").unwrap_or(path);
    if matches!(
        clean,
        "/dev/nvidiactl" | "/dev/nvidia-uvm" | "/dev/nvidia-uvm-tools"
    ) || clean.starts_with("/dev/nvidia-caps/")
    {
        return true;
    }
    clean
        .strip_prefix("/dev/nvidia")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn maps_mentions_cuda_lib(maps_text: &str) -> bool {
    for line in maps_text.lines() {
        let Some((_, path)) = maps_pathname(line) else {
            continue;
        };
        let clean = path.strip_suffix(" (deleted)").unwrap_or(path);
        let Some(name) = Path::new(clean).file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("libcuda.so") || name.starts_with("libnvidia-ml.so") {
            return true;
        }
    }
    false
}

pub fn discover_nvidia_pids(
    proc_root: &Path,
    self_pid: i32,
    include_libcuda_maps: bool,
) -> Vec<i32> {
    let Ok(entries) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        if pid <= 0 || pid == self_pid {
            continue;
        }
        let pid_dir = entry.path();
        let mut matched = false;
        if let Ok(fds) = fs::read_dir(pid_dir.join("fd")) {
            for fd in fds.flatten() {
                if let Ok(target) = fs::read_link(fd.path())
                    && target.to_str().is_some_and(is_nvidia_device_path)
                {
                    matched = true;
                    break;
                }
            }
        }
        if !matched
            && include_libcuda_maps
            && let Ok(maps) = fs::read_to_string(pid_dir.join("maps"))
            && maps_mentions_cuda_lib(&maps)
        {
            matched = true;
        }
        if matched {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn is_not_supported_err(err: &CudaCheckpointError) -> bool {
    matches!(
        err,
        CudaCheckpointError::NotSupported
            | CudaCheckpointError::LibraryUnavailable(_)
            | CudaCheckpointError::SymbolMissing(_)
    )
}

fn is_not_cuda_process_err(err: &CudaCheckpointError) -> bool {
    matches!(
        err,
        CudaCheckpointError::DriverError {
            code: CUDA_ERROR_NOT_INITIALIZED,
            ..
        }
    )
}

fn undo_quiesce<C: CudaCheckpointCallee + ?Sized>(
    callee: &mut C,
    locked: &[i32],
    checkpointed: &[i32],
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut failed_restore: Vec<i32> = Vec::new();

    for &pid in checkpointed.iter().rev() {
        if let Err(err) = callee.restore(pid, &[]) {
            failed_restore.push(pid);
            errors.push(format!("pid {pid} restore: {err}"));
        }
    }
    for &pid in locked.iter().rev() {
        if failed_restore.contains(&pid) {
            continue;
        }
        if let Err(err) = callee.unlock(pid) {
            errors.push(format!("pid {pid} unlock: {err}"));
        }
    }
    errors
}

fn finish_quiesce_failure<C: CudaCheckpointCallee + ?Sized>(
    callee: &mut C,
    locked: &[i32],
    checkpointed: &[i32],
    base_code: i32,
    tag: &str,
    reason: &str,
) -> Outcome {
    if locked.is_empty() && checkpointed.is_empty() {
        return Outcome::new(base_code, format!("{tag}: {reason}; locked 0"));
    }
    let undo_errors = undo_quiesce(callee, locked, checkpointed);
    if undo_errors.is_empty() {
        Outcome::new(base_code, format!("{tag}: {reason}; undo ok"))
    } else {
        Outcome::new(
            EXIT_FAILED,
            format!("failed: {reason}; undo failed: {}", undo_errors.join("; ")),
        )
    }
}

pub fn quiesce_with<C, M, E>(
    candidate_pids: &[i32],
    explicit_pids: bool,
    timeout_ms: u32,
    callee: &mut C,
    mut read_maps: M,
    pid_exists: E,
    interrupted: &AtomicBool,
) -> Outcome
where
    C: CudaCheckpointCallee + ?Sized,
    M: FnMut(i32) -> io::Result<String>,
    E: Fn(i32) -> bool,
{
    let mut pids: Vec<i32> = candidate_pids.to_vec();
    pids.sort_unstable();
    pids.dedup();

    if pids.is_empty() {
        return Outcome::new(EXIT_OK, "ok: quiesce 0 processes");
    }

    let mut targets = Vec::new();
    for pid in pids {
        if interrupted.load(Ordering::Acquire) {
            return Outcome::new(EXIT_FAILED, "failed: interrupted by signal; locked 0");
        }
        match callee.get_state(pid) {
            Ok(CuCheckpointState::Running) => targets.push(pid),
            Ok(state) => {
                return Outcome::new(
                    EXIT_FAILED,
                    format!("failed: pid {pid} unexpected state {state}; locked 0"),
                );
            }
            Err(err) if is_not_supported_err(&err) => {
                return Outcome::new(
                    EXIT_NOT_SUPPORTED,
                    format!("not_supported: {err}; locked 0"),
                );
            }
            Err(err) if !explicit_pids && (is_not_cuda_process_err(&err) || !pid_exists(pid)) => {}
            Err(err) => {
                return Outcome::new(
                    EXIT_FAILED,
                    format!("failed: pid {pid} get_state: {err}; locked 0"),
                );
            }
        }
    }

    if targets.is_empty() {
        return Outcome::new(EXIT_OK, "ok: quiesce 0 processes");
    }

    for &pid in &targets {
        if interrupted.load(Ordering::Acquire) {
            return Outcome::new(EXIT_FAILED, "failed: interrupted by signal; locked 0");
        }
        let maps = match read_maps(pid) {
            Ok(m) => m,
            Err(err) => {
                return Outcome::new(
                    EXIT_NOT_SUPPORTED,
                    format!(
                        "not_supported: pid {pid} cannot read maps to rule out managed memory: {err}; locked 0"
                    ),
                );
            }
        };
        match check_uvm_maps(&maps) {
            UvmCheck::Allowed { .. } => {}
            UvmCheck::Rejected {
                mappings,
                total_bytes,
            } => {
                return Outcome::new(
                    EXIT_NOT_SUPPORTED,
                    format!(
                        "not_supported: pid {pid} managed memory detected (uvm_maps={mappings}, uvm_kib={}); locked 0",
                        total_bytes / 1024
                    ),
                );
            }
            UvmCheck::Malformed => {
                return Outcome::new(
                    EXIT_NOT_SUPPORTED,
                    format!(
                        "not_supported: pid {pid} malformed /dev/nvidia-uvm entry in maps; locked 0"
                    ),
                );
            }
        }
    }

    let mut locked = Vec::with_capacity(targets.len());
    let mut checkpointed = Vec::with_capacity(targets.len());

    for &pid in &targets {
        if interrupted.load(Ordering::Acquire) {
            return finish_quiesce_failure(
                callee,
                &locked,
                &checkpointed,
                EXIT_FAILED,
                "failed",
                "interrupted by signal",
            );
        }
        match callee.lock(pid, timeout_ms) {
            Ok(()) => locked.push(pid),
            Err(CudaCheckpointError::Timeout) => {
                return finish_quiesce_failure(
                    callee,
                    &locked,
                    &checkpointed,
                    EXIT_LOCK_TIMEOUT,
                    "lock_timeout",
                    &format!("pid {pid} lock timed out"),
                );
            }
            Err(err) if is_not_supported_err(&err) => {
                return finish_quiesce_failure(
                    callee,
                    &locked,
                    &checkpointed,
                    EXIT_NOT_SUPPORTED,
                    "not_supported",
                    &format!("pid {pid} lock: {err}"),
                );
            }
            Err(err) => {
                return finish_quiesce_failure(
                    callee,
                    &locked,
                    &checkpointed,
                    EXIT_FAILED,
                    "failed",
                    &format!("pid {pid} lock: {err}"),
                );
            }
        }
        if interrupted.load(Ordering::Acquire) {
            return finish_quiesce_failure(
                callee,
                &locked,
                &checkpointed,
                EXIT_FAILED,
                "failed",
                "interrupted by signal",
            );
        }
    }

    for &pid in &targets {
        if interrupted.load(Ordering::Acquire) {
            return finish_quiesce_failure(
                callee,
                &locked,
                &checkpointed,
                EXIT_FAILED,
                "failed",
                "interrupted by signal",
            );
        }
        match callee.checkpoint(pid) {
            Ok(()) => checkpointed.push(pid),
            Err(err) if is_not_supported_err(&err) => {
                return finish_quiesce_failure(
                    callee,
                    &locked,
                    &checkpointed,
                    EXIT_NOT_SUPPORTED,
                    "not_supported",
                    &format!("pid {pid} checkpoint: {err}"),
                );
            }
            Err(err) => {
                return finish_quiesce_failure(
                    callee,
                    &locked,
                    &checkpointed,
                    EXIT_FAILED,
                    "failed",
                    &format!("pid {pid} checkpoint: {err}"),
                );
            }
        }
        if interrupted.load(Ordering::Acquire) {
            return finish_quiesce_failure(
                callee,
                &locked,
                &checkpointed,
                EXIT_FAILED,
                "failed",
                "interrupted by signal",
            );
        }
    }

    let pid_list: Vec<String> = checkpointed.iter().map(i32::to_string).collect();
    Outcome::new(
        EXIT_OK,
        format!(
            "ok: quiesce {} processes (pids={})",
            checkpointed.len(),
            pid_list.join(",")
        ),
    )
}

pub fn resume_with<C, E>(
    candidate_pids: &[i32],
    explicit_pids: bool,
    uuid_pairs: &[([u8; 16], [u8; 16])],
    callee: &mut C,
    pid_exists: E,
) -> Outcome
where
    C: CudaCheckpointCallee + ?Sized,
    E: Fn(i32) -> bool,
{
    let mut pids: Vec<i32> = candidate_pids.to_vec();
    pids.sort_unstable();
    pids.dedup();

    if pids.is_empty() {
        return Outcome::new(EXIT_OK, "ok: resume 0 processes");
    }

    let mut to_restore = Vec::new();
    let mut to_unlock = Vec::new();
    let mut errors = Vec::new();
    let mut any_other_error = false;
    let mut any_not_supported = false;

    for pid in pids {
        match callee.get_state(pid) {
            Ok(CuCheckpointState::Checkpointed) => to_restore.push(pid),
            Ok(CuCheckpointState::Locked) => to_unlock.push(pid),
            Ok(CuCheckpointState::Running) => {}
            Ok(CuCheckpointState::Failed) => {
                any_other_error = true;
                errors.push(format!("pid {pid} in failed state"));
            }
            Err(err) if is_not_supported_err(&err) => {
                any_not_supported = true;
                errors.push(format!("pid {pid} get_state: {err}"));
                break;
            }
            Err(err) if !explicit_pids && (is_not_cuda_process_err(&err) || !pid_exists(pid)) => {}
            Err(err) => {
                any_other_error = true;
                errors.push(format!("pid {pid} get_state: {err}"));
            }
        }
    }

    if any_not_supported && !any_other_error && to_restore.is_empty() && to_unlock.is_empty() {
        return Outcome::new(
            EXIT_NOT_SUPPORTED,
            format!("not_supported: {}", errors.join("; ")),
        );
    }

    let mut restored_count = 0usize;
    for pid in to_restore {
        match callee.restore(pid, uuid_pairs) {
            Ok(()) => {
                restored_count += 1;
                to_unlock.push(pid);
            }
            Err(err) if is_not_supported_err(&err) => {
                any_not_supported = true;
                errors.push(format!("pid {pid} restore: {err}"));
            }
            Err(err) => {
                any_other_error = true;
                errors.push(format!("pid {pid} restore: {err}"));
            }
        }
    }

    to_unlock.sort_unstable();
    to_unlock.dedup();
    let mut unlocked_count = 0usize;
    for pid in to_unlock {
        match callee.unlock(pid) {
            Ok(()) => unlocked_count += 1,
            Err(err) if is_not_supported_err(&err) => {
                any_not_supported = true;
                errors.push(format!("pid {pid} unlock: {err}"));
            }
            Err(err) => {
                any_other_error = true;
                errors.push(format!("pid {pid} unlock: {err}"));
            }
        }
    }

    if !errors.is_empty() {
        if any_not_supported && !any_other_error {
            return Outcome::new(
                EXIT_NOT_SUPPORTED,
                format!("not_supported: {}", errors.join("; ")),
            );
        }
        return Outcome::new(EXIT_FAILED, format!("failed: {}", errors.join("; ")));
    }

    if restored_count == 0 && unlocked_count == 0 {
        return Outcome::new(EXIT_OK, "ok: resume 0 processes");
    }

    Outcome::new(
        EXIT_OK,
        format!(
            "ok: resume {unlocked_count} processes (restored={restored_count} unlocked={unlocked_count})"
        ),
    )
}

#[cfg(unix)]
struct SignalGuard {
    ids: Vec<signal_hook::SigId>,
}

#[cfg(unix)]
impl SignalGuard {
    fn install(flag: &Arc<AtomicBool>) -> io::Result<Self> {
        let mut ids = Vec::with_capacity(2);
        for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            match signal_hook::flag::register(sig, Arc::clone(flag)) {
                Ok(id) => ids.push(id),
                Err(err) => {
                    for prev in ids {
                        signal_hook::low_level::unregister(prev);
                    }
                    return Err(err);
                }
            }
        }
        Ok(Self { ids })
    }
}

#[cfg(unix)]
impl Drop for SignalGuard {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

type UuidPair = ([u8; 16], [u8; 16]);
type RecordedRemap = (i32, Vec<UuidPair>);

pub struct ScriptedCallee {
    pub states: BTreeMap<i32, CuCheckpointState>,
    pub timeout_pid: Option<i32>,
    pub exit_on_op: Option<CheckpointOp>,
    pub record_file: Option<PathBuf>,
    pub recorded_remaps: Vec<RecordedRemap>,
    pub ops: Vec<(CheckpointOp, i32)>,
    pub get_state_errors: BTreeMap<i32, CudaCheckpointError>,
    pub lock_errors: BTreeMap<i32, CudaCheckpointError>,
    pub checkpoint_errors: BTreeMap<i32, CudaCheckpointError>,
    pub restore_errors: BTreeMap<i32, CudaCheckpointError>,
    pub unlock_errors: BTreeMap<i32, CudaCheckpointError>,
    pub interrupt_on: Option<(CheckpointOp, i32, Arc<AtomicBool>)>,
}

impl ScriptedCallee {
    pub fn new(
        timeout_pid: Option<i32>,
        exit_on_op: Option<CheckpointOp>,
        record_file: Option<PathBuf>,
    ) -> Self {
        Self {
            states: BTreeMap::new(),
            timeout_pid,
            exit_on_op,
            record_file,
            recorded_remaps: Vec::new(),
            ops: Vec::new(),
            get_state_errors: BTreeMap::new(),
            lock_errors: BTreeMap::new(),
            checkpoint_errors: BTreeMap::new(),
            restore_errors: BTreeMap::new(),
            unlock_errors: BTreeMap::new(),
            interrupt_on: None,
        }
    }

    fn maybe_exit(&self, op: CheckpointOp) {
        if self.exit_on_op == Some(op) {
            std::process::exit(2);
        }
    }

    fn maybe_interrupt(&self, op: CheckpointOp, pid: i32) {
        if let Some((target_op, target_pid, flag)) = &self.interrupt_on
            && *target_op == op
            && *target_pid == pid
        {
            flag.store(true, Ordering::Release);
        }
    }

    pub fn current_state(&self, pid: i32) -> CuCheckpointState {
        self.states
            .get(&pid)
            .copied()
            .unwrap_or(CuCheckpointState::Running)
    }
}

impl CudaCheckpointCallee for ScriptedCallee {
    fn get_state(&mut self, pid: i32) -> Result<CuCheckpointState, CudaCheckpointError> {
        validate_pid(pid)?;
        self.ops.push((CheckpointOp::GetState, pid));
        self.maybe_exit(CheckpointOp::GetState);
        self.maybe_interrupt(CheckpointOp::GetState, pid);
        if let Some(err) = self.get_state_errors.get(&pid) {
            return Err(err.clone());
        }
        Ok(self.current_state(pid))
    }

    fn get_restore_tid(&mut self, pid: i32) -> Result<Option<u32>, CudaCheckpointError> {
        validate_pid(pid)?;
        self.ops.push((CheckpointOp::GetRestoreThreadId, pid));
        self.maybe_exit(CheckpointOp::GetRestoreThreadId);
        let tid = (pid as u32).saturating_add(10_000).max(1);
        Ok(Some(tid))
    }

    fn lock(&mut self, pid: i32, _timeout_ms: u32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.ops.push((CheckpointOp::Lock, pid));
        self.maybe_exit(CheckpointOp::Lock);
        self.maybe_interrupt(CheckpointOp::Lock, pid);
        if self.timeout_pid == Some(pid) {
            return Err(CudaCheckpointError::Timeout);
        }
        if let Some(err) = self.lock_errors.get(&pid) {
            return Err(err.clone());
        }
        if self.current_state(pid) != CuCheckpointState::Running {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.insert(pid, CuCheckpointState::Locked);
        Ok(())
    }

    fn checkpoint(&mut self, pid: i32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.ops.push((CheckpointOp::Checkpoint, pid));
        self.maybe_exit(CheckpointOp::Checkpoint);
        self.maybe_interrupt(CheckpointOp::Checkpoint, pid);
        if let Some(err) = self.checkpoint_errors.get(&pid) {
            return Err(err.clone());
        }
        if self.current_state(pid) != CuCheckpointState::Locked {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.insert(pid, CuCheckpointState::Checkpointed);
        Ok(())
    }

    fn restore(
        &mut self,
        pid: i32,
        uuid_pairs: &[([u8; 16], [u8; 16])],
    ) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.ops.push((CheckpointOp::Restore, pid));
        self.maybe_exit(CheckpointOp::Restore);
        if let Some(err) = self.restore_errors.get(&pid) {
            return Err(err.clone());
        }
        if self.current_state(pid) != CuCheckpointState::Checkpointed {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.recorded_remaps.push((pid, uuid_pairs.to_vec()));
        if let Some(path) = &self.record_file
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
        {
            let pairs: Vec<String> = uuid_pairs
                .iter()
                .map(|(old, new)| format!("{}={}", hex_bytes(old), hex_bytes(new)))
                .collect();
            let _ = writeln!(f, "restore {pid} {}", pairs.join(","));
        }
        self.states.insert(pid, CuCheckpointState::Locked);
        Ok(())
    }

    fn unlock(&mut self, pid: i32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.ops.push((CheckpointOp::Unlock, pid));
        self.maybe_exit(CheckpointOp::Unlock);
        if let Some(err) = self.unlock_errors.get(&pid) {
            return Err(err.clone());
        }
        if self.current_state(pid) != CuCheckpointState::Locked {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.insert(pid, CuCheckpointState::Running);
        Ok(())
    }
}

fn hex_bytes(bytes: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

#[cfg(unix)]
fn serve_socket<C: CudaCheckpointCallee>(
    socket_path: &Path,
    once: bool,
    callee: &mut C,
) -> io::Result<()> {
    let listener = UnixListener::bind(socket_path)?;
    println!("READY");
    io::stdout().flush()?;

    for conn in listener.incoming() {
        let mut reader = conn?;
        let mut writer = reader.try_clone()?;
        let _ = serve(&mut reader, &mut writer, callee);
        if once {
            break;
        }
    }
    Ok(())
}

#[cfg(unix)]
static SELF_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
struct TempDir(PathBuf);

#[cfg(unix)]
impl TempDir {
    fn new() -> io::Result<Self> {
        let seq = SELF_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-gpu-ckpt-selftest-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

#[cfg(unix)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn send_and_recv(stream: &mut UnixStream, req: &Request) -> Result<Response, String> {
    let bytes = req.encode().map_err(|e| e.to_string())?;
    stream.write_all(&bytes).map_err(|e| e.to_string())?;
    let mut hdr_buf = [0u8; FRAME_HEADER_LEN];
    stream.read_exact(&mut hdr_buf).map_err(|e| e.to_string())?;
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| e.to_string())?;
    let mut frame = vec![0u8; FRAME_HEADER_LEN + hdr.payload_len as usize];
    frame[..FRAME_HEADER_LEN].copy_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        stream
            .read_exact(&mut frame[FRAME_HEADER_LEN..])
            .map_err(|e| e.to_string())?;
    }
    Response::decode(&frame).map_err(|e| e.to_string())
}

#[cfg(unix)]
pub fn run_serve_self_test() -> Result<(), String> {
    let dir = TempDir::new().map_err(|e| format!("temp dir: {e}"))?;
    let sock_path = dir.0.join("callee.sock");
    let listener = UnixListener::bind(&sock_path).map_err(|e| format!("bind: {e}"))?;

    let server = thread::spawn(move || -> Result<Vec<RecordedRemap>, String> {
        let (mut reader, _) = listener.accept().map_err(|e| format!("accept: {e}"))?;
        let mut writer = reader.try_clone().map_err(|e| format!("clone: {e}"))?;
        let mut callee = ScriptedCallee::new(None, None, None);
        serve(&mut reader, &mut writer, &mut callee).map_err(|e| format!("serve: {e}"))?;
        Ok(callee.recorded_remaps)
    });

    let mut client = UnixStream::connect(&sock_path).map_err(|e| format!("connect: {e}"))?;
    let pid = 4242;
    let old_uuid = [0x11u8; 16];
    let new_uuid = [0x22u8; 16];

    let check = |stream: &mut UnixStream, seq: u64, kind: RequestKind, expected: ResponseBody| {
        let resp = send_and_recv(stream, &Request { seq, pid, kind })?;
        if resp.seq != seq {
            return Err(format!("seq mismatch: expected {seq}, got {}", resp.seq));
        }
        if resp.body != expected {
            return Err(format!("expected {expected:?}, got {:?}", resp.body));
        }
        Ok(())
    };

    check(
        &mut client,
        1,
        RequestKind::GetState,
        ResponseBody::State(CuCheckpointState::Running),
    )?;
    check(
        &mut client,
        2,
        RequestKind::GetRestoreThreadId,
        ResponseBody::RestoreThreadId(Some(14242)),
    )?;
    let ooo = send_and_recv(
        &mut client,
        &Request {
            seq: 3,
            pid,
            kind: RequestKind::Checkpoint,
        },
    )?;
    if !matches!(
        ooo.body,
        ResponseBody::CudaError {
            code: CUDA_ERROR_ILLEGAL_STATE,
            ..
        }
    ) {
        return Err(format!("expected illegal state error, got {:?}", ooo.body));
    }

    check(
        &mut client,
        4,
        RequestKind::Lock { timeout_ms: 5000 },
        ResponseBody::Ack,
    )?;
    check(
        &mut client,
        5,
        RequestKind::GetState,
        ResponseBody::State(CuCheckpointState::Locked),
    )?;
    check(&mut client, 6, RequestKind::Checkpoint, ResponseBody::Ack)?;
    check(
        &mut client,
        7,
        RequestKind::GetState,
        ResponseBody::State(CuCheckpointState::Checkpointed),
    )?;
    check(
        &mut client,
        8,
        RequestKind::Restore {
            uuid_pairs: vec![(old_uuid, new_uuid)],
        },
        ResponseBody::Ack,
    )?;
    check(
        &mut client,
        9,
        RequestKind::GetState,
        ResponseBody::State(CuCheckpointState::Locked),
    )?;
    check(&mut client, 10, RequestKind::Unlock, ResponseBody::Ack)?;
    check(
        &mut client,
        11,
        RequestKind::GetState,
        ResponseBody::State(CuCheckpointState::Running),
    )?;

    drop(client);
    let remaps = server
        .join()
        .map_err(|_| "server thread panicked".to_owned())??;
    if remaps != vec![(pid, vec![(old_uuid, new_uuid)])] {
        return Err(format!("unexpected recorded remaps: {remaps:?}"));
    }

    Ok(())
}

#[cfg(unix)]
fn run_serve(args: ServeArgs) -> i32 {
    if args.self_test {
        return match run_serve_self_test() {
            Ok(()) => {
                println!("rvisor-gpu-checkpoint serve --self-test: PASS");
                EXIT_OK
            }
            Err(err) => {
                eprintln!("rvisor-gpu-checkpoint serve --self-test failed: {err}");
                EXIT_FAILED
            }
        };
    }

    let Some(socket_path) = args.socket else {
        eprintln!("serve requires --socket <path> or --self-test");
        return EXIT_USAGE;
    };

    let result = if args.scripted {
        let mut callee = ScriptedCallee::new(args.timeout_pid, args.exit_on_op, args.record_file);
        serve_socket(&socket_path, args.once, &mut callee)
    } else {
        let mut lib = match LibcudaCheckpoint::open() {
            Ok(lib) => lib,
            Err(err) => {
                eprintln!("failed to open libcuda.so.1: {err}");
                return if is_not_supported_err(&err) {
                    EXIT_NOT_SUPPORTED
                } else {
                    EXIT_FAILED
                };
            }
        };
        serve_socket(&socket_path, args.once, &mut lib)
    };

    match result {
        Ok(()) => EXIT_OK,
        Err(err) => {
            eprintln!("rvisor-gpu-checkpoint serve error: {err}");
            EXIT_FAILED
        }
    }
}

#[cfg(not(unix))]
fn run_serve(_args: ServeArgs) -> i32 {
    eprintln!("rvisor-gpu-checkpoint serve is only supported on Unix");
    EXIT_NOT_SUPPORTED
}

fn emit_outcome(outcome: &Outcome) -> i32 {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{}", outcome.line);
    let _ = out.flush();
    outcome.exit_code
}

#[cfg(target_os = "linux")]
fn run_quiesce_live(timeout_ms: u32, explicit_pids: Vec<i32>) -> Outcome {
    let interrupted = Arc::new(AtomicBool::new(false));
    let _guard = match SignalGuard::install(&interrupted) {
        Ok(g) => g,
        Err(err) => {
            return Outcome::new(
                EXIT_FAILED,
                format!("failed: install signal handler: {err}"),
            );
        }
    };

    let proc_root = Path::new("/proc");
    let has_explicit = !explicit_pids.is_empty();
    let candidates = if has_explicit {
        explicit_pids
    } else {
        discover_nvidia_pids(proc_root, std::process::id() as i32, false)
    };
    if candidates.is_empty() {
        return Outcome::new(EXIT_OK, "ok: quiesce 0 processes");
    }

    if interrupted.load(Ordering::Acquire) {
        return Outcome::new(EXIT_FAILED, "failed: interrupted by signal; locked 0");
    }

    let mut lib = match LibcudaCheckpoint::open() {
        Ok(lib) => lib,
        Err(err) if is_not_supported_err(&err) => {
            return Outcome::new(
                EXIT_NOT_SUPPORTED,
                format!("not_supported: {err}; locked 0"),
            );
        }
        Err(err) => {
            return Outcome::new(
                EXIT_FAILED,
                format!("failed: open libcuda: {err}; locked 0"),
            );
        }
    };

    quiesce_with(
        &candidates,
        has_explicit,
        timeout_ms,
        &mut lib,
        |pid| fs::read_to_string(proc_root.join(pid.to_string()).join("maps")),
        |pid| proc_root.join(pid.to_string()).exists(),
        &interrupted,
    )
}

#[cfg(not(target_os = "linux"))]
fn run_quiesce_live(_timeout_ms: u32, _explicit_pids: Vec<i32>) -> Outcome {
    Outcome::new(
        EXIT_NOT_SUPPORTED,
        "not_supported: rvisor-gpu-checkpoint quiesce requires Linux",
    )
}

#[cfg(target_os = "linux")]
fn run_resume_live(uuid_pairs: Vec<([u8; 16], [u8; 16])>, explicit_pids: Vec<i32>) -> Outcome {
    let proc_root = Path::new("/proc");
    let has_explicit = !explicit_pids.is_empty();
    let candidates = if has_explicit {
        explicit_pids
    } else {
        discover_nvidia_pids(proc_root, std::process::id() as i32, true)
    };
    if candidates.is_empty() {
        return Outcome::new(EXIT_OK, "ok: resume 0 processes");
    }

    let mut lib = match LibcudaCheckpoint::open() {
        Ok(lib) => lib,
        Err(err) if is_not_supported_err(&err) => {
            return Outcome::new(EXIT_NOT_SUPPORTED, format!("not_supported: {err}"));
        }
        Err(err) => {
            return Outcome::new(EXIT_FAILED, format!("failed: open libcuda: {err}"));
        }
    };

    resume_with(&candidates, has_explicit, &uuid_pairs, &mut lib, |pid| {
        proc_root.join(pid.to_string()).exists()
    })
}

#[cfg(not(target_os = "linux"))]
fn run_resume_live(_uuid_pairs: Vec<([u8; 16], [u8; 16])>, _explicit_pids: Vec<i32>) -> Outcome {
    Outcome::new(
        EXIT_NOT_SUPPORTED,
        "not_supported: rvisor-gpu-checkpoint resume requires Linux",
    )
}

pub fn run_cli<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    match parse_args(args) {
        Ok(Command::Help) => {
            println!("{USAGE}");
            EXIT_OK
        }
        Ok(Command::Quiesce { timeout_ms, pids }) => {
            emit_outcome(&run_quiesce_live(timeout_ms, pids))
        }
        Ok(Command::Resume { uuid_pairs, pids }) => {
            emit_outcome(&run_resume_live(uuid_pairs, pids))
        }
        Ok(Command::Serve(serve_args)) => run_serve(serve_args),
        Err(msg) => emit_outcome(&Outcome::new(EXIT_USAGE, format!("usage: {msg}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint_caller::MAX_UUID_PAIRS;
    use crate::cuda_checkpoint::CUDA_ERROR_UNKNOWN;

    const PLAIN_MAPS: &str = "\
200400000-200600000 rw-s 00000000 00:07 567                              /dev/nvidia0
200600000-203600000 rw-s 00000000 00:07 566                              /dev/nvidiactl
206800000-206a00000 rw-s 206800000 00:07 568                             /dev/nvidia-uvm
7f18f0000000-7f18f01b1000 r--p 00000000 103:03 52396                     /usr/lib/x86_64-linux-gnu/libcuda.so.615.71.09
";

    const MANAGED_MAPS: &str = "\
206800000-206a00000 rw-s 206800000 00:07 568                             /dev/nvidia-uvm
757760000000-757764000000 rw-s 757760000000 00:07 568                    /dev/nvidia-uvm
";

    const NO_UVM_MAPS: &str = "\
7485509ce000-7485509cf000 r--s 00000000 00:07 566                        /dev/nvidiactl
";

    fn assert_bounded_single_line(line: &str) {
        assert!(!line.is_empty());
        assert!(!line.contains('\n'), "line contained newline: {line:?}");
        assert!(!line.contains('\r'), "line contained CR: {line:?}");
        assert!(
            line.len() < MAX_STDOUT_LINE_BYTES,
            "line + LF length {} exceeds {MAX_STDOUT_LINE_BYTES}: {line:?}",
            line.len() + 1
        );
    }

    #[test]
    fn uvm_maps_rule_accepts_known_plain_and_rejects_managed_or_malformed() {
        assert_eq!(
            check_uvm_maps(PLAIN_MAPS),
            UvmCheck::Allowed {
                mappings: 1,
                total_bytes: 2048 * 1024,
            }
        );
        assert_eq!(
            check_uvm_maps(NO_UVM_MAPS),
            UvmCheck::Allowed {
                mappings: 0,
                total_bytes: 0,
            }
        );
        assert_eq!(
            check_uvm_maps(MANAGED_MAPS),
            UvmCheck::Rejected {
                mappings: 2,
                total_bytes: 67584 * 1024,
            }
        );
        let small_managed = "\
206800000-206a00000 rw-s 206800000 00:07 568                             /dev/nvidia-uvm
7f80a0000000-7f80a0200000 rw-s 7f80a0000000 00:07 568                    /dev/nvidia-uvm
";
        assert_eq!(
            check_uvm_maps(small_managed),
            UvmCheck::Rejected {
                mappings: 2,
                total_bytes: 4096 * 1024,
            }
        );
        let oversized_single = "206800000-206c00000 rw-s 206800000 00:07 568 /dev/nvidia-uvm\n";
        assert_eq!(
            check_uvm_maps(oversized_single),
            UvmCheck::Rejected {
                mappings: 1,
                total_bytes: 4096 * 1024,
            }
        );
        let tools_only = "206800000-206c00000 rw-s 0 00:07 569 /dev/nvidia-uvm-tools\n";
        assert_eq!(
            check_uvm_maps(tools_only),
            UvmCheck::Allowed {
                mappings: 0,
                total_bytes: 0,
            }
        );
        let deleted_extra = "\
206800000-206a00000 rw-s 206800000 00:07 568 /dev/nvidia-uvm
7f0000000000-7f0000200000 rw-s 0 00:07 568 /dev/nvidia-uvm (deleted)
";
        assert_eq!(
            check_uvm_maps(deleted_extra),
            UvmCheck::Rejected {
                mappings: 2,
                total_bytes: 4096 * 1024,
            }
        );
        assert_eq!(
            check_uvm_maps("not-hex rw-s 0 00:07 568 /dev/nvidia-uvm\n"),
            UvmCheck::Malformed
        );
        assert_eq!(
            check_uvm_maps("206a00000-206800000 rw-s 0 00:07 568 /dev/nvidia-uvm\n"),
            UvmCheck::Malformed
        );
        assert_eq!(
            check_uvm_maps("broken /dev/nvidia-uvm\n"),
            UvmCheck::Malformed
        );
    }

    #[test]
    fn quiesce_zero_processes_and_non_cuda_discovery_exit_ok() {
        let mut callee = ScriptedCallee::new(None, None, None);
        let flag = AtomicBool::new(false);
        let out = quiesce_with(
            &[],
            false,
            5000,
            &mut callee,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out.exit_code, EXIT_OK);
        assert_bounded_single_line(&out.line);
        assert!(callee.ops.is_empty());

        callee.get_state_errors.insert(
            50,
            CudaCheckpointError::DriverError {
                code: CUDA_ERROR_NOT_INITIALIZED,
                op: "cuCheckpointProcessGetState",
            },
        );
        let out2 = quiesce_with(
            &[50],
            false,
            5000,
            &mut callee,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out2.exit_code, EXIT_OK);
        assert_bounded_single_line(&out2.line);
        assert_eq!(callee.ops, vec![(CheckpointOp::GetState, 50)]);
    }

    #[test]
    fn quiesce_succeeds_in_stable_order_and_resume_restores_and_unlocks() {
        let mut callee = ScriptedCallee::new(None, None, None);
        let flag = AtomicBool::new(false);

        let q = quiesce_with(
            &[300, 100, 200, 100],
            true,
            5000,
            &mut callee,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(q.exit_code, EXIT_OK);
        assert_bounded_single_line(&q.line);
        assert_eq!(
            callee.ops,
            vec![
                (CheckpointOp::GetState, 100),
                (CheckpointOp::GetState, 200),
                (CheckpointOp::GetState, 300),
                (CheckpointOp::Lock, 100),
                (CheckpointOp::Lock, 200),
                (CheckpointOp::Lock, 300),
                (CheckpointOp::Checkpoint, 100),
                (CheckpointOp::Checkpoint, 200),
                (CheckpointOp::Checkpoint, 300),
            ]
        );
        for pid in [100, 200, 300] {
            assert_eq!(callee.current_state(pid), CuCheckpointState::Checkpointed);
        }

        callee.ops.clear();
        let pair = ([0x11u8; 16], [0x22u8; 16]);
        let r = resume_with(&[300, 100, 200], true, &[pair], &mut callee, |_| true);
        assert_eq!(r.exit_code, EXIT_OK);
        assert_bounded_single_line(&r.line);
        assert_eq!(
            callee.ops,
            vec![
                (CheckpointOp::GetState, 100),
                (CheckpointOp::GetState, 200),
                (CheckpointOp::GetState, 300),
                (CheckpointOp::Restore, 100),
                (CheckpointOp::Restore, 200),
                (CheckpointOp::Restore, 300),
                (CheckpointOp::Unlock, 100),
                (CheckpointOp::Unlock, 200),
                (CheckpointOp::Unlock, 300),
            ]
        );
        for pid in [100, 200, 300] {
            assert_eq!(callee.current_state(pid), CuCheckpointState::Running);
        }
        assert_eq!(callee.recorded_remaps.len(), 3);
        assert!(callee.recorded_remaps.iter().all(|(_, p)| p == &[pair]));
    }

    #[test]
    fn quiesce_managed_memory_refuses_not_supported_with_zero_locks() {
        let mut callee = ScriptedCallee::new(None, None, None);
        let flag = AtomicBool::new(false);
        let out = quiesce_with(
            &[100, 200, 300],
            true,
            5000,
            &mut callee,
            |pid| {
                if pid == 200 {
                    Ok(MANAGED_MAPS.into())
                } else {
                    Ok(PLAIN_MAPS.into())
                }
            },
            |_| true,
            &flag,
        );
        assert_eq!(out.exit_code, EXIT_NOT_SUPPORTED);
        assert_bounded_single_line(&out.line);
        assert!(!callee.ops.iter().any(|(op, _)| *op == CheckpointOp::Lock));
        assert_eq!(
            callee.ops,
            vec![
                (CheckpointOp::GetState, 100),
                (CheckpointOp::GetState, 200),
                (CheckpointOp::GetState, 300),
            ]
        );

        callee.ops.clear();
        let unreadable = quiesce_with(
            &[100, 200],
            true,
            5000,
            &mut callee,
            |pid| {
                if pid == 200 {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
                } else {
                    Ok(PLAIN_MAPS.into())
                }
            },
            |_| true,
            &flag,
        );
        assert_eq!(unreadable.exit_code, EXIT_NOT_SUPPORTED);
        assert_bounded_single_line(&unreadable.line);
        assert!(!callee.ops.iter().any(|(op, _)| *op == CheckpointOp::Lock));
    }

    #[test]
    fn quiesce_undo_when_second_of_three_fails_at_lock() {
        let mut callee = ScriptedCallee::new(Some(200), None, None);
        let flag = AtomicBool::new(false);
        let out = quiesce_with(
            &[100, 200, 300],
            true,
            1000,
            &mut callee,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out.exit_code, EXIT_LOCK_TIMEOUT);
        assert_bounded_single_line(&out.line);
        assert_eq!(
            callee.ops,
            vec![
                (CheckpointOp::GetState, 100),
                (CheckpointOp::GetState, 200),
                (CheckpointOp::GetState, 300),
                (CheckpointOp::Lock, 100),
                (CheckpointOp::Lock, 200),
                (CheckpointOp::Unlock, 100),
            ]
        );
        for pid in [100, 200, 300] {
            assert_eq!(callee.current_state(pid), CuCheckpointState::Running);
        }

        let mut callee2 = ScriptedCallee::new(None, None, None);
        callee2.lock_errors.insert(
            200,
            CudaCheckpointError::DriverError {
                code: CUDA_ERROR_UNKNOWN,
                op: "cuCheckpointProcessLock",
            },
        );
        let out2 = quiesce_with(
            &[100, 200, 300],
            true,
            1000,
            &mut callee2,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out2.exit_code, EXIT_FAILED);
        assert_bounded_single_line(&out2.line);
        assert_eq!(callee2.current_state(100), CuCheckpointState::Running);
        assert_eq!(callee2.current_state(200), CuCheckpointState::Running);
        assert_eq!(callee2.current_state(300), CuCheckpointState::Running);
    }

    #[test]
    fn quiesce_undo_order_and_completeness_when_second_of_three_fails_at_checkpoint() {
        let mut callee = ScriptedCallee::new(None, None, None);
        callee.checkpoint_errors.insert(
            200,
            CudaCheckpointError::DriverError {
                code: CUDA_ERROR_UNKNOWN,
                op: "cuCheckpointProcessCheckpoint",
            },
        );
        let flag = AtomicBool::new(false);
        let out = quiesce_with(
            &[100, 200, 300],
            true,
            1000,
            &mut callee,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out.exit_code, EXIT_FAILED);
        assert_bounded_single_line(&out.line);
        assert_eq!(
            callee.ops,
            vec![
                (CheckpointOp::GetState, 100),
                (CheckpointOp::GetState, 200),
                (CheckpointOp::GetState, 300),
                (CheckpointOp::Lock, 100),
                (CheckpointOp::Lock, 200),
                (CheckpointOp::Lock, 300),
                (CheckpointOp::Checkpoint, 100),
                (CheckpointOp::Checkpoint, 200),
                (CheckpointOp::Restore, 100),
                (CheckpointOp::Unlock, 300),
                (CheckpointOp::Unlock, 200),
                (CheckpointOp::Unlock, 100),
            ]
        );
        for pid in [100, 200, 300] {
            assert_eq!(callee.current_state(pid), CuCheckpointState::Running);
        }
    }

    #[test]
    fn quiesce_undo_failure_tries_remaining_processes_and_escalates_exit_code() {
        let mut callee = ScriptedCallee::new(None, None, None);
        callee
            .checkpoint_errors
            .insert(200, CudaCheckpointError::NotSupported);
        callee.unlock_errors.insert(
            300,
            CudaCheckpointError::DriverError {
                code: CUDA_ERROR_UNKNOWN,
                op: "cuCheckpointProcessUnlock",
            },
        );
        let flag = AtomicBool::new(false);
        let out = quiesce_with(
            &[100, 200, 300],
            true,
            1000,
            &mut callee,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out.exit_code, EXIT_FAILED);
        assert!(out.line.contains("undo failed"), "line: {}", out.line);
        assert_bounded_single_line(&out.line);
        assert_eq!(callee.current_state(100), CuCheckpointState::Running);
        assert_eq!(callee.current_state(200), CuCheckpointState::Running);
        assert_eq!(callee.current_state(300), CuCheckpointState::Locked);

        let mut callee2 = ScriptedCallee::new(None, None, None);
        callee2
            .checkpoint_errors
            .insert(200, CudaCheckpointError::NotSupported);
        callee2.restore_errors.insert(
            100,
            CudaCheckpointError::DriverError {
                code: CUDA_ERROR_UNKNOWN,
                op: "cuCheckpointProcessRestore",
            },
        );
        let out2 = quiesce_with(
            &[100, 200, 300],
            true,
            1000,
            &mut callee2,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out2.exit_code, EXIT_FAILED);
        assert!(out2.line.contains("undo failed"), "line: {}", out2.line);
        assert_eq!(callee2.current_state(100), CuCheckpointState::Checkpointed);
        assert_eq!(callee2.current_state(200), CuCheckpointState::Running);
        assert_eq!(callee2.current_state(300), CuCheckpointState::Running);
    }

    #[test]
    fn quiesce_signal_interrupt_undoes_and_exits_failed() {
        let flag = Arc::new(AtomicBool::new(false));
        let mut callee = ScriptedCallee::new(None, None, None);
        callee.interrupt_on = Some((CheckpointOp::Checkpoint, 100, Arc::clone(&flag)));

        let out = quiesce_with(
            &[100, 200],
            true,
            1000,
            &mut callee,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out.exit_code, EXIT_FAILED);
        assert!(out.line.contains("interrupted"), "line: {}", out.line);
        assert_bounded_single_line(&out.line);
        assert_eq!(callee.current_state(100), CuCheckpointState::Running);
        assert_eq!(callee.current_state(200), CuCheckpointState::Running);
        assert_eq!(
            callee.ops,
            vec![
                (CheckpointOp::GetState, 100),
                (CheckpointOp::GetState, 200),
                (CheckpointOp::Lock, 100),
                (CheckpointOp::Lock, 200),
                (CheckpointOp::Checkpoint, 100),
                (CheckpointOp::Restore, 100),
                (CheckpointOp::Unlock, 200),
                (CheckpointOp::Unlock, 100),
            ]
        );
    }

    #[test]
    fn quiesce_covers_unexpected_state_and_api_not_supported() {
        let flag = AtomicBool::new(false);

        let mut locked = ScriptedCallee::new(None, None, None);
        locked.states.insert(100, CuCheckpointState::Locked);
        let out_locked = quiesce_with(
            &[100],
            true,
            1000,
            &mut locked,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out_locked.exit_code, EXIT_FAILED);
        assert_bounded_single_line(&out_locked.line);
        assert!(!locked.ops.iter().any(|(op, _)| *op == CheckpointOp::Lock));

        let mut ns = ScriptedCallee::new(None, None, None);
        ns.get_state_errors.insert(
            100,
            CudaCheckpointError::LibraryUnavailable("no libcuda".into()),
        );
        let out_ns = quiesce_with(
            &[100],
            true,
            1000,
            &mut ns,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out_ns.exit_code, EXIT_NOT_SUPPORTED);
        assert_bounded_single_line(&out_ns.line);

        let mut ckpt_ns = ScriptedCallee::new(None, None, None);
        ckpt_ns
            .checkpoint_errors
            .insert(200, CudaCheckpointError::NotSupported);
        let out_ckpt_ns = quiesce_with(
            &[100, 200],
            true,
            1000,
            &mut ckpt_ns,
            |_| Ok(PLAIN_MAPS.into()),
            |_| true,
            &flag,
        );
        assert_eq!(out_ckpt_ns.exit_code, EXIT_NOT_SUPPORTED);
        assert_bounded_single_line(&out_ckpt_ns.line);
        assert_eq!(ckpt_ns.current_state(100), CuCheckpointState::Running);
        assert_eq!(ckpt_ns.current_state(200), CuCheckpointState::Running);
    }

    #[test]
    fn resume_restores_only_checkpointed_and_unlocks_locked_and_skips_running() {
        let mut callee = ScriptedCallee::new(None, None, None);
        callee.states.insert(100, CuCheckpointState::Checkpointed);
        callee.states.insert(200, CuCheckpointState::Locked);
        callee.states.insert(300, CuCheckpointState::Running);

        let out = resume_with(&[300, 200, 100], true, &[], &mut callee, |_| true);
        assert_eq!(out.exit_code, EXIT_OK);
        assert_bounded_single_line(&out.line);
        assert_eq!(
            callee.ops,
            vec![
                (CheckpointOp::GetState, 100),
                (CheckpointOp::GetState, 200),
                (CheckpointOp::GetState, 300),
                (CheckpointOp::Restore, 100),
                (CheckpointOp::Unlock, 100),
                (CheckpointOp::Unlock, 200),
            ]
        );
        for pid in [100, 200, 300] {
            assert_eq!(callee.current_state(pid), CuCheckpointState::Running);
        }
    }

    #[test]
    fn resume_covers_zero_failed_and_not_supported_exit_codes() {
        let mut callee = ScriptedCallee::new(None, None, None);
        assert_eq!(
            resume_with(&[], false, &[], &mut callee, |_| true).exit_code,
            EXIT_OK
        );

        callee.states.insert(100, CuCheckpointState::Checkpointed);
        callee.states.insert(200, CuCheckpointState::Locked);
        callee.restore_errors.insert(
            100,
            CudaCheckpointError::DriverError {
                code: CUDA_ERROR_UNKNOWN,
                op: "cuCheckpointProcessRestore",
            },
        );
        let failed = resume_with(&[100, 200], true, &[], &mut callee, |_| true);
        assert_eq!(failed.exit_code, EXIT_FAILED);
        assert_bounded_single_line(&failed.line);
        assert_eq!(callee.current_state(200), CuCheckpointState::Running);

        let mut ns = ScriptedCallee::new(None, None, None);
        ns.get_state_errors
            .insert(100, CudaCheckpointError::NotSupported);
        let out_ns = resume_with(&[100], true, &[], &mut ns, |_| true);
        assert_eq!(out_ns.exit_code, EXIT_NOT_SUPPORTED);
        assert_bounded_single_line(&out_ns.line);
    }

    #[test]
    fn cli_and_map_parsing_valid_and_malformed_inputs() {
        assert_eq!(parse_args(["--help"]).unwrap(), Command::Help);
        assert_eq!(parse_args(["quiesce", "--help"]).unwrap(), Command::Help);
        assert_eq!(
            parse_args([
                "quiesce",
                "--timeout-ms",
                "2500",
                "--pid",
                "20",
                "--pid",
                "10",
                "--pid",
                "20"
            ])
            .unwrap(),
            Command::Quiesce {
                timeout_ms: 2500,
                pids: vec![10, 20],
            }
        );

        let u1 = "GPU-00112233-4455-6677-8899-aabbccddeeff";
        let u2 = "GPU-ffeeddcc-bbaa-9988-7766-554433221100";
        let u3 = "11111111-2222-3333-4444-555555555555";
        let u4 = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";
        let parsed = parse_args([
            "resume",
            "--map",
            &format!("{u1}={u2}"),
            "--map",
            &format!("{u3}={u4}"),
            "--pid",
            "42",
        ])
        .unwrap();
        assert_eq!(
            parsed,
            Command::Resume {
                uuid_pairs: vec![
                    (
                        [
                            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb,
                            0xcc, 0xdd, 0xee, 0xff
                        ],
                        [
                            0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44,
                            0x33, 0x22, 0x11, 0x00
                        ],
                    ),
                    (
                        [
                            0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x33, 0x33, 0x44, 0x44, 0x55, 0x55,
                            0x55, 0x55, 0x55, 0x55
                        ],
                        [
                            0xaa, 0xaa, 0xaa, 0xaa, 0xbb, 0xbb, 0xcc, 0xcc, 0xdd, 0xdd, 0xee, 0xee,
                            0xee, 0xee, 0xee, 0xee
                        ],
                    ),
                ],
                pids: vec![42],
            }
        );

        for bad in [
            vec![],
            vec!["bogus"],
            vec!["quiesce"],
            vec!["quiesce", "--timeout-ms"],
            vec!["quiesce", "--timeout-ms", "-1"],
            vec!["quiesce", "--timeout-ms", "10", "--pid", "0"],
            vec!["quiesce", "--timeout-ms", "10", "--pid", "-5"],
            vec!["quiesce", "--timeout-ms", "10", "--unknown"],
            vec!["resume", "--map"],
            vec!["resume", "--map", u1],
            vec!["resume", "--map", &format!("{u1}={u2}={u3}")],
            vec!["resume", "--map", &format!("={u2}")],
            vec!["resume", "--map", &format!("{u1}=")],
            vec![
                "resume",
                "--map",
                "MIG-00112233-4455-6677-8899-aabbccddeeff=GPU-00112233-4455-6677-8899-aabbccddeeff",
            ],
            vec![
                "resume",
                "--map",
                "GPU-zzzzzzzz-4455-6677-8899-aabbccddeeff=GPU-00112233-4455-6677-8899-aabbccddeeff",
            ],
            vec![
                "resume",
                "--map",
                "GPU-00112233445566778899aabbccddeeff=GPU-00112233-4455-6677-8899-aabbccddeeff",
            ],
            vec![
                "resume",
                "--map",
                &format!("{u1}={u2}"),
                "--map",
                &format!("{u1}={u3}"),
            ],
            vec!["serve"],
            vec!["serve", "--exit-on-op", "bogus", "--self-test"],
        ] {
            assert!(parse_args(&bad).is_err(), "expected error for {bad:?}");
        }

        let mut too_many = vec!["resume".to_owned()];
        for i in 0..=MAX_UUID_PAIRS {
            too_many.push("--map".to_owned());
            too_many.push(format!(
                "GPU-{i:08x}-0000-0000-0000-000000000000=GPU-{i:08x}-1111-1111-1111-111111111111"
            ));
        }
        assert!(parse_args(&too_many).is_err());

        assert_eq!(run_cli(["bogus"]), EXIT_USAGE);
        assert_eq!(run_cli(["--help"]), EXIT_OK);
    }

    #[test]
    fn stdout_line_is_single_line_within_bound() {
        let multiline = "line1\nline2\r\nline3";
        let formatted = format_bounded_line(multiline);
        assert_bounded_single_line(&formatted);
        assert_eq!(formatted, "line1 line2  line3");

        let huge = "é".repeat(500);
        let truncated = format_bounded_line(&huge);
        assert_bounded_single_line(&truncated);
        assert!(truncated.ends_with("..."));
    }

    #[cfg(unix)]
    #[test]
    fn proc_discovery_and_serve_self_test() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let proc = &dir.0;

        fs::create_dir_all(proc.join("10/fd")).unwrap();
        symlink("/dev/nvidiactl", proc.join("10/fd/3")).unwrap();

        fs::create_dir_all(proc.join("20/fd")).unwrap();
        symlink("/dev/null", proc.join("20/fd/3")).unwrap();
        fs::write(proc.join("20/maps"), PLAIN_MAPS).unwrap();

        fs::create_dir_all(proc.join("30/fd")).unwrap();
        symlink("/dev/nvidia0", proc.join("30/fd/4")).unwrap();

        fs::create_dir_all(proc.join("40/fd")).unwrap();
        symlink("/dev/null", proc.join("40/fd/0")).unwrap();
        fs::write(
            proc.join("40/maps"),
            "00400000-00401000 r--p 0 00:01 1 /bin/sh\n",
        )
        .unwrap();

        assert_eq!(discover_nvidia_pids(proc, 30, false), vec![10]);
        assert_eq!(discover_nvidia_pids(proc, 999, false), vec![10, 30]);
        assert_eq!(discover_nvidia_pids(proc, 999, true), vec![10, 20, 30]);

        run_serve_self_test().unwrap();
    }
}
