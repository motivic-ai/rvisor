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
//! - `4` ([`EXIT_NOT_SUPPORTED`]): unsupported (managed memory cannot be ruled out,
//!   `libcuda.so.1` unavailable, missing symbols, driver unsupported, or non-Linux
//!   host).
//!
//! Managed-memory guard and operational limits:
//! - `quiesce` checks `/proc/<pid>/maps` once before locking (refusing obvious
//!   cases with zero locks) and again after every target is locked and before
//!   the first `checkpoint`. Because a locked process cannot make CUDA calls,
//!   the second check catches any managed allocation made before the lock; this
//!   rests on `cuCheckpointProcessLock` blocking new CUDA allocations and on
//!   existing `/dev/nvidia-uvm` mappings staying visible while locked.
//! - A process with more than one CUDA context is refused like one with managed
//!   memory, because the two cannot be told apart from `/proc/<pid>/maps`.
//! - `SIGTERM` and `SIGINT` cannot interrupt a `lock` or `checkpoint` call in
//!   progress, so `quiesce` may take up to `--timeout-ms`, or the length of the
//!   active checkpoint, before undoing and exiting.
//! - Discovery (omitting `--pid`) needs permission to read other processes'
//!   `/proc/<pid>/fd` and `/proc/<pid>/maps`; unreadable entries are skipped.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::panic::{self, UnwindSafe};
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
  4  not supported (managed memory not ruled out, or checkpoint API unavailable)

Notes:
  Output (quiesce/resume): one single-line summary on stdout (<= 256 bytes).
  A process with >1 CUDA context is refused like managed memory (same UVM maps).
  Signals cannot interrupt an in-flight lock or checkpoint (wait up to timeout
  or checkpoint duration). Discovery without --pid needs permission to read
  other processes' /proc/<pid>/fd and maps.";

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
pub enum ServeArgs {
    SelfTest,
    Socket {
        socket: PathBuf,
        scripted: bool,
        once: bool,
        timeout_pid: Option<i32>,
        exit_on_op: Option<CheckpointOp>,
        record_file: Option<PathBuf>,
    },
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
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = clean.trim();
    let max_body = MAX_STDOUT_LINE_BYTES - 1;
    if trimmed.len() <= max_body {
        return trimmed.to_owned();
    }
    let mut end = max_body.saturating_sub(3);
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
    Ok((
        parse_gpu_uuid_bytes(old_str)?,
        parse_gpu_uuid_bytes(new_str)?,
    ))
}

fn next_val(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    iter.next()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_pid_val(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<i32, String> {
    let val = next_val(iter, flag)?;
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
    S: AsRef<OsStr>,
{
    let strings: Vec<String> =
        args.into_iter()
            .map(|raw| {
                raw.as_ref().to_str().map(str::to_owned).ok_or_else(|| {
                    format!("non-UTF-8 argument `{}`", raw.as_ref().to_string_lossy())
                })
            })
            .collect::<Result<_, _>>()?;
    let mut iter = strings.into_iter();
    let Some(sub) = iter.next() else {
        return Err("missing subcommand (expected quiesce, resume, or serve)".into());
    };
    match sub.as_str() {
        "-h" | "--help" => Ok(Command::Help),
        "quiesce" => {
            let (mut timeout_ms, mut pids) = (None, Vec::new());
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "-h" | "--help" => return Ok(Command::Help),
                    "--timeout-ms" => {
                        let val = next_val(&mut iter, "--timeout-ms")?;
                        timeout_ms = Some(
                            val.parse()
                                .map_err(|_| format!("invalid --timeout-ms `{val}`"))?,
                        );
                    }
                    "--pid" => pids.push(parse_pid_val(&mut iter, "--pid")?),
                    other => return Err(format!("unknown quiesce argument `{other}`")),
                }
            }
            let timeout_ms = timeout_ms.ok_or("quiesce requires --timeout-ms <ms>")?;
            pids.sort_unstable();
            pids.dedup();
            Ok(Command::Quiesce { timeout_ms, pids })
        }
        "resume" => {
            let (mut uuid_pairs, mut pids) = (Vec::new(), Vec::new());
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "-h" | "--help" => return Ok(Command::Help),
                    "--map" => {
                        let val = next_val(&mut iter, "--map")?;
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
                    "--pid" => pids.push(parse_pid_val(&mut iter, "--pid")?),
                    other => return Err(format!("unknown resume argument `{other}`")),
                }
            }
            pids.sort_unstable();
            pids.dedup();
            Ok(Command::Resume { uuid_pairs, pids })
        }
        "serve" => {
            let (mut self_test, mut scripted, mut once) = (false, false, false);
            let (mut socket, mut timeout_pid, mut exit_on_op, mut record_file) =
                (None, None, None, None);
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "-h" | "--help" => return Ok(Command::Help),
                    "--self-test" => self_test = true,
                    "--scripted" => scripted = true,
                    "--once" => once = true,
                    "--socket" => socket = Some(PathBuf::from(next_val(&mut iter, "--socket")?)),
                    "--timeout-pid" => {
                        timeout_pid = Some(parse_pid_val(&mut iter, "--timeout-pid")?)
                    }
                    "--exit-on-op" => {
                        exit_on_op = Some(parse_op(&next_val(&mut iter, "--exit-on-op")?)?);
                    }
                    "--record-file" => {
                        record_file = Some(PathBuf::from(next_val(&mut iter, "--record-file")?));
                    }
                    other => return Err(format!("unknown serve argument `{other}`")),
                }
            }
            if self_test {
                Ok(Command::Serve(ServeArgs::SelfTest))
            } else if let Some(socket) = socket {
                Ok(Command::Serve(ServeArgs::Socket {
                    socket,
                    scripted,
                    once,
                    timeout_pid,
                    exit_on_op,
                    record_file,
                }))
            } else {
                Err("serve requires --socket <path> or --self-test".into())
            }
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
    let (mut mappings, mut total_bytes) = (0usize, 0u64);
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
    matches!(
        clean,
        "/dev/nvidiactl" | "/dev/nvidia-uvm" | "/dev/nvidia-uvm-tools"
    ) || clean.starts_with("/dev/nvidia-caps/")
        || clean
            .strip_prefix("/dev/nvidia")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn maps_mentions_cuda_lib(maps_text: &str) -> bool {
    maps_text.lines().any(|line| {
        maps_pathname(line)
            .and_then(|(_, path)| {
                Path::new(path.strip_suffix(" (deleted)").unwrap_or(path))
                    .file_name()
                    .and_then(|n| n.to_str())
            })
            .is_some_and(|n| n.starts_with("libcuda.so") || n.starts_with("libnvidia-ml.so"))
    })
}

fn maps_has_no_pathnames(maps_text: &str) -> bool {
    let mut saw_entry = false;
    for line in maps_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_entry = true;
        if maps_pathname(trimmed).is_some_and(|(_, path)| !path.is_empty()) {
            return false;
        }
    }
    saw_entry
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
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        if pid <= 0 || pid == self_pid {
            continue;
        }
        let pid_dir = entry.path();
        let has_fd = fs::read_dir(pid_dir.join("fd")).is_ok_and(|fds| {
            fds.flatten().any(|fd| {
                fs::read_link(fd.path())
                    .ok()
                    .and_then(|t| t.to_str().map(is_nvidia_device_path))
                    .unwrap_or(false)
            })
        });
        let matched = has_fd
            || (include_libcuda_maps
                && fs::read_to_string(pid_dir.join("maps"))
                    .is_ok_and(|m| maps_mentions_cuda_lib(&m) || maps_has_no_pathnames(&m)));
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
    let saved_loc = PANIC_LOC.with(|c| c.borrow().clone());
    let mut errors = Vec::new();
    let mut failed_restore = Vec::new();
    for &pid in checkpointed.iter().rev() {
        match panic::catch_unwind(panic::AssertUnwindSafe(|| callee.restore(pid, &[]))) {
            Ok(Ok(())) => continue,
            Ok(Err(err)) => errors.push(format!("pid {pid} restore: {err}")),
            Err(_) => errors.push(format!("pid {pid} restore: panic during undo")),
        }
        failed_restore.push(pid);
    }
    for &pid in locked.iter().rev() {
        if failed_restore.contains(&pid) {
            continue;
        }
        match panic::catch_unwind(panic::AssertUnwindSafe(|| callee.unlock(pid))) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => errors.push(format!("pid {pid} unlock: {err}")),
            Err(_) => errors.push(format!("pid {pid} unlock: panic during undo")),
        }
    }
    PANIC_LOC.with(|c| *c.borrow_mut() = saved_loc);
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

fn finish_op_err<C: CudaCheckpointCallee + ?Sized>(
    callee: &mut C,
    locked: &[i32],
    checkpointed: &[i32],
    pid: i32,
    op: &str,
    err: CudaCheckpointError,
) -> Outcome {
    let (code, tag, reason) = match err {
        CudaCheckpointError::Timeout if op == "lock" => (
            EXIT_LOCK_TIMEOUT,
            "lock_timeout",
            format!("pid {pid} lock timed out"),
        ),
        err if is_not_supported_err(&err) => (
            EXIT_NOT_SUPPORTED,
            "not_supported",
            format!("pid {pid} {op}: {err}"),
        ),
        err => (EXIT_FAILED, "failed", format!("pid {pid} {op}: {err}")),
    };
    finish_quiesce_failure(callee, locked, checkpointed, code, tag, &reason)
}

fn verify_target_maps<M, E>(
    pid: i32,
    explicit_pids: bool,
    read_maps: &mut M,
    pid_exists: &E,
) -> Result<bool, (i32, &'static str, String)>
where
    M: FnMut(i32) -> io::Result<String>,
    E: Fn(i32) -> bool,
{
    let maps = match read_maps(pid) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound && !pid_exists(pid) => {
            return if explicit_pids {
                Err((
                    EXIT_FAILED,
                    "failed",
                    format!("pid {pid} cannot read maps: {err}"),
                ))
            } else {
                Ok(false)
            };
        }
        Err(err) => {
            return Err((
                EXIT_NOT_SUPPORTED,
                "not_supported",
                format!("pid {pid} cannot read maps to rule out managed memory: {err}"),
            ));
        }
    };
    match check_uvm_maps(&maps) {
        UvmCheck::Allowed { .. } => Ok(true),
        UvmCheck::Rejected {
            mappings,
            total_bytes,
        } => Err((
            EXIT_NOT_SUPPORTED,
            "not_supported",
            format!(
                "pid {pid} cannot rule out managed memory (uvm_maps={mappings}, uvm_kib={})",
                total_bytes / 1024
            ),
        )),
        UvmCheck::Malformed => Err((
            EXIT_NOT_SUPPORTED,
            "not_supported",
            format!("pid {pid} malformed /dev/nvidia-uvm entry in maps"),
        )),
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

    struct UndoGuard<'a, C: CudaCheckpointCallee + ?Sized> {
        callee: &'a mut C,
        locked: Vec<i32>,
        checkpointed: Vec<i32>,
        armed: bool,
    }
    impl<C: CudaCheckpointCallee + ?Sized> UndoGuard<'_, C> {
        fn fail(&mut self, code: i32, tag: &str, reason: &str) -> Outcome {
            self.armed = false;
            finish_quiesce_failure(
                self.callee,
                &self.locked,
                &self.checkpointed,
                code,
                tag,
                reason,
            )
        }
        fn op_err(&mut self, pid: i32, op: &str, err: CudaCheckpointError) -> Outcome {
            self.armed = false;
            finish_op_err(self.callee, &self.locked, &self.checkpointed, pid, op, err)
        }
        fn check_interrupted(&mut self, interrupted: &AtomicBool) -> Option<Outcome> {
            interrupted
                .load(Ordering::Acquire)
                .then(|| self.fail(EXIT_FAILED, "failed", "interrupted by signal"))
        }
    }
    impl<C: CudaCheckpointCallee + ?Sized> Drop for UndoGuard<'_, C> {
        fn drop(&mut self) {
            if self.armed && (!self.locked.is_empty() || !self.checkpointed.is_empty()) {
                record_panic_undo(undo_quiesce(self.callee, &self.locked, &self.checkpointed));
            }
        }
    }

    let mut guard = UndoGuard {
        callee,
        locked: Vec::new(),
        checkpointed: Vec::new(),
        armed: true,
    };

    let mut targets = Vec::new();
    for pid in pids {
        if let Some(out) = guard.check_interrupted(interrupted) {
            return out;
        }
        match guard.callee.get_state(pid) {
            Ok(CuCheckpointState::Running) => targets.push(pid),
            Ok(state) => {
                return guard.fail(
                    EXIT_FAILED,
                    "failed",
                    &format!("pid {pid} unexpected state {state}"),
                );
            }
            Err(err) if is_not_supported_err(&err) => {
                return guard.fail(EXIT_NOT_SUPPORTED, "not_supported", &err.to_string());
            }
            Err(err) if !explicit_pids && (is_not_cuda_process_err(&err) || !pid_exists(pid)) => {}
            Err(err) => return guard.op_err(pid, "get_state", err),
        }
    }

    let mut active = Vec::with_capacity(targets.len());
    for pid in targets {
        if let Some(out) = guard.check_interrupted(interrupted) {
            return out;
        }
        match verify_target_maps(pid, explicit_pids, &mut read_maps, &pid_exists) {
            Ok(true) => active.push(pid),
            Ok(false) => {}
            Err((code, tag, reason)) => return guard.fail(code, tag, &reason),
        }
    }
    if active.is_empty() {
        return Outcome::new(EXIT_OK, "ok: quiesce 0 processes");
    }

    guard.locked.reserve(active.len());
    guard.checkpointed.reserve(active.len());

    for &pid in &active {
        if let Some(out) = guard.check_interrupted(interrupted) {
            return out;
        }
        match guard.callee.lock(pid, timeout_ms) {
            Ok(()) => guard.locked.push(pid),
            Err(err) => return guard.op_err(pid, "lock", err),
        }
        if let Some(out) = guard.check_interrupted(interrupted) {
            return out;
        }
    }

    for &pid in &active {
        if let Some(out) = guard.check_interrupted(interrupted) {
            return out;
        }
        if let Err((code, tag, reason)) = verify_target_maps(pid, true, &mut read_maps, &pid_exists)
        {
            return guard.fail(code, tag, &reason);
        }
    }

    for &pid in &active {
        if let Some(out) = guard.check_interrupted(interrupted) {
            return out;
        }
        match guard.callee.checkpoint(pid) {
            Ok(()) => guard.checkpointed.push(pid),
            Err(err) => return guard.op_err(pid, "checkpoint", err),
        }
        if let Some(out) = guard.check_interrupted(interrupted) {
            return out;
        }
    }

    guard.armed = false;
    let pid_list: Vec<String> = guard.checkpointed.iter().map(i32::to_string).collect();
    Outcome::new(
        EXIT_OK,
        format!(
            "ok: quiesce {} processes (pids={})",
            guard.checkpointed.len(),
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

    #[derive(Default)]
    struct ResumeErrors {
        msgs: Vec<String>,
        any_other: bool,
        any_ns: bool,
    }
    impl ResumeErrors {
        fn push(&mut self, pid: i32, op: &str, err: CudaCheckpointError) {
            if is_not_supported_err(&err) {
                self.any_ns = true;
            } else {
                self.any_other = true;
            }
            self.msgs.push(format!("pid {pid} {op}: {err}"));
        }
    }

    let (mut to_restore, mut to_unlock) = (Vec::new(), Vec::new());
    let mut errs = ResumeErrors::default();

    for pid in pids {
        match callee.get_state(pid) {
            Ok(CuCheckpointState::Checkpointed) => to_restore.push(pid),
            Ok(CuCheckpointState::Locked) => to_unlock.push(pid),
            Ok(CuCheckpointState::Running) => {}
            Ok(CuCheckpointState::Failed) => {
                errs.any_other = true;
                errs.msgs.push(format!("pid {pid} in failed state"));
            }
            Err(err) if is_not_supported_err(&err) => {
                errs.push(pid, "get_state", err);
                break;
            }
            Err(err) if !explicit_pids && (is_not_cuda_process_err(&err) || !pid_exists(pid)) => {}
            Err(err) => errs.push(pid, "get_state", err),
        }
    }

    if errs.any_ns && !errs.any_other && to_restore.is_empty() && to_unlock.is_empty() {
        return Outcome::new(
            EXIT_NOT_SUPPORTED,
            format!("not_supported: {}", errs.msgs.join("; ")),
        );
    }

    let mut restored_count = 0usize;
    for pid in to_restore {
        match callee.restore(pid, uuid_pairs) {
            Ok(()) => {
                restored_count += 1;
                to_unlock.push(pid);
            }
            Err(err) => errs.push(pid, "restore", err),
        }
    }

    to_unlock.sort_unstable();
    to_unlock.dedup();
    let mut unlocked_count = 0usize;
    for pid in to_unlock {
        match callee.unlock(pid) {
            Ok(()) => unlocked_count += 1,
            Err(err) => errs.push(pid, "unlock", err),
        }
    }

    if !errs.msgs.is_empty() {
        return if errs.any_ns && !errs.any_other {
            Outcome::new(
                EXIT_NOT_SUPPORTED,
                format!("not_supported: {}", errs.msgs.join("; ")),
            )
        } else {
            Outcome::new(EXIT_FAILED, format!("failed: {}", errs.msgs.join("; ")))
        };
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

#[cfg(target_os = "linux")]
struct SignalGuard {
    ids: Vec<signal_hook::SigId>,
}

#[cfg(target_os = "linux")]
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

    fn keep_until_exit(&mut self) {
        self.ids.clear();
    }
}

#[cfg(target_os = "linux")]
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
    record_remaps: bool,
    recorded_remaps: Vec<RecordedRemap>,
    #[cfg(test)]
    hooks: tests::TestHooks,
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
            record_remaps: false,
            recorded_remaps: Vec::new(),
            #[cfg(test)]
            hooks: tests::TestHooks::default(),
        }
    }

    fn on_op(&mut self, op: CheckpointOp, pid: i32) {
        #[cfg(test)]
        self.hooks.on_op(op, pid);
        if self.exit_on_op == Some(op) {
            std::process::exit(2);
        }
        let _ = pid;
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
        self.on_op(CheckpointOp::GetState, pid);
        #[cfg(test)]
        if let Some(err) = self.hooks.get_state_errors.get(&pid) {
            return Err(err.clone());
        }
        Ok(self.current_state(pid))
    }

    fn get_restore_tid(&mut self, pid: i32) -> Result<Option<u32>, CudaCheckpointError> {
        validate_pid(pid)?;
        self.on_op(CheckpointOp::GetRestoreThreadId, pid);
        Ok(Some((pid as u32).saturating_add(10_000).max(1)))
    }

    fn lock(&mut self, pid: i32, _timeout_ms: u32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.on_op(CheckpointOp::Lock, pid);
        if self.timeout_pid == Some(pid) {
            return Err(CudaCheckpointError::Timeout);
        }
        #[cfg(test)]
        if let Some(err) = self.hooks.lock_errors.get(&pid) {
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
        self.on_op(CheckpointOp::Checkpoint, pid);
        #[cfg(test)]
        if let Some(err) = self.hooks.checkpoint_errors.get(&pid) {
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
        self.on_op(CheckpointOp::Restore, pid);
        #[cfg(test)]
        if let Some(err) = self.hooks.restore_errors.get(&pid) {
            return Err(err.clone());
        }
        if self.current_state(pid) != CuCheckpointState::Checkpointed {
            return Err(CudaCheckpointError::InvalidState);
        }
        if self.record_remaps {
            self.recorded_remaps.push((pid, uuid_pairs.to_vec()));
        }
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
        self.on_op(CheckpointOp::Unlock, pid);
        #[cfg(test)]
        if let Some(err) = self.hooks.unlock_errors.get(&pid) {
            return Err(err.clone());
        }
        if self.current_state(pid) != CuCheckpointState::Locked {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.remove(&pid);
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
    let (mut client, mut server_reader) =
        UnixStream::pair().map_err(|e| format!("socketpair: {e}"))?;
    let mut server_writer = server_reader
        .try_clone()
        .map_err(|e| format!("clone: {e}"))?;

    let server = thread::spawn(move || -> Result<Vec<RecordedRemap>, String> {
        let mut callee = ScriptedCallee::new(None, None, None);
        callee.record_remaps = true;
        serve(&mut server_reader, &mut server_writer, &mut callee)
            .map_err(|e| format!("serve: {e}"))?;
        Ok(callee.recorded_remaps)
    });

    let (pid, old_uuid, new_uuid) = (4242, [0x11u8; 16], [0x22u8; 16]);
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

    for (seq, kind, expected) in [
        (
            1,
            RequestKind::GetState,
            ResponseBody::State(CuCheckpointState::Running),
        ),
        (
            2,
            RequestKind::GetRestoreThreadId,
            ResponseBody::RestoreThreadId(Some(14242)),
        ),
    ] {
        check(&mut client, seq, kind, expected)?;
    }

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

    for (seq, kind, expected) in [
        (4, RequestKind::Lock { timeout_ms: 5000 }, ResponseBody::Ack),
        (
            5,
            RequestKind::GetState,
            ResponseBody::State(CuCheckpointState::Locked),
        ),
        (6, RequestKind::Checkpoint, ResponseBody::Ack),
        (
            7,
            RequestKind::GetState,
            ResponseBody::State(CuCheckpointState::Checkpointed),
        ),
        (
            8,
            RequestKind::Restore {
                uuid_pairs: vec![(old_uuid, new_uuid)],
            },
            ResponseBody::Ack,
        ),
        (
            9,
            RequestKind::GetState,
            ResponseBody::State(CuCheckpointState::Locked),
        ),
        (10, RequestKind::Unlock, ResponseBody::Ack),
        (
            11,
            RequestKind::GetState,
            ResponseBody::State(CuCheckpointState::Running),
        ),
    ] {
        check(&mut client, seq, kind, expected)?;
    }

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
    match args {
        ServeArgs::SelfTest => match run_serve_self_test() {
            Ok(()) => {
                println!("rvisor-gpu-checkpoint serve --self-test: PASS");
                EXIT_OK
            }
            Err(err) => {
                eprintln!("rvisor-gpu-checkpoint serve --self-test failed: {err}");
                EXIT_FAILED
            }
        },
        ServeArgs::Socket {
            socket,
            scripted,
            once,
            timeout_pid,
            exit_on_op,
            record_file,
        } => {
            let result = if scripted {
                let mut callee = ScriptedCallee::new(timeout_pid, exit_on_op, record_file);
                serve_socket(&socket, once, &mut callee)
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
                serve_socket(&socket, once, &mut lib)
            };
            match result {
                Ok(()) => EXIT_OK,
                Err(err) => {
                    eprintln!("rvisor-gpu-checkpoint serve error: {err}");
                    EXIT_FAILED
                }
            }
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
fn open_libcuda(suffix: &str) -> Result<LibcudaCheckpoint, Outcome> {
    LibcudaCheckpoint::open().map_err(|err| {
        if is_not_supported_err(&err) {
            Outcome::new(EXIT_NOT_SUPPORTED, format!("not_supported: {err}{suffix}"))
        } else {
            Outcome::new(EXIT_FAILED, format!("failed: open libcuda: {err}{suffix}"))
        }
    })
}

#[cfg(target_os = "linux")]
fn run_quiesce_live(timeout_ms: u32, explicit_pids: Vec<i32>, keep_signals: bool) -> i32 {
    let interrupted = Arc::new(AtomicBool::new(false));
    let mut guard = match SignalGuard::install(&interrupted) {
        Ok(g) => g,
        Err(err) => {
            return emit_outcome(&Outcome::new(
                EXIT_FAILED,
                format!("failed: install signal handler: {err}"),
            ));
        }
    };
    if keep_signals {
        guard.keep_until_exit();
    }
    let outcome = (|| {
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
        let mut lib = match open_libcuda("; locked 0") {
            Ok(lib) => lib,
            Err(outcome) => return outcome,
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
    })();
    emit_outcome(&outcome)
}

#[cfg(not(target_os = "linux"))]
fn run_quiesce_live(_timeout_ms: u32, _explicit_pids: Vec<i32>, _keep_signals: bool) -> i32 {
    emit_outcome(&Outcome::new(
        EXIT_NOT_SUPPORTED,
        "not_supported: rvisor-gpu-checkpoint quiesce requires Linux",
    ))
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
    let mut lib = match open_libcuda("") {
        Ok(lib) => lib,
        Err(outcome) => return outcome,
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

thread_local! {
    static PANIC_LOC: RefCell<Option<String>> = const { RefCell::new(None) };
    static PANIC_UNDO: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn record_panic_undo(errs: Vec<String>) {
    let status = if errs.is_empty() {
        "undo ok".to_owned()
    } else {
        format!("undo failed: {}", errs.join("; "))
    };
    PANIC_UNDO.with(|c| *c.borrow_mut() = Some(status));
}

fn install_quiet_panic_hook() {
    panic::set_hook(Box::new(|info| {
        let loc = info.location().map(|l| {
            let file = Path::new(l.file())
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or(l.file());
            format!("{file}:{}", l.line())
        });
        PANIC_LOC.with(|c| *c.borrow_mut() = loc);
    }));
}

fn run_catching_panics<F, E>(f: F, on_panic: E) -> i32
where
    F: FnOnce() -> i32 + UnwindSafe,
    E: FnOnce(&Outcome) -> i32,
{
    PANIC_LOC.with(|c| *c.borrow_mut() = None);
    PANIC_UNDO.with(|c| *c.borrow_mut() = None);
    let result = panic::catch_unwind(f);
    let loc = PANIC_LOC.with(|c| c.borrow_mut().take());
    let undo = PANIC_UNDO.with(|c| c.borrow_mut().take());
    match result {
        Ok(code) => code,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unexpected panic");
            let mut detail = String::from("failed: internal panic");
            if let Some(undo) = undo {
                detail.push_str("; ");
                detail.push_str(&undo);
            }
            if let Some(loc) = loc {
                detail.push_str(": ");
                detail.push_str(&loc);
            }
            detail.push_str(": ");
            detail.push_str(msg);
            on_panic(&Outcome::new(EXIT_FAILED, detail))
        }
    }
}

fn run_cli_inner<I, S>(args: I, keep_signals: bool) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    match parse_args(args) {
        Ok(Command::Help) => {
            println!("{USAGE}");
            EXIT_OK
        }
        Ok(Command::Quiesce { timeout_ms, pids }) => {
            run_quiesce_live(timeout_ms, pids, keep_signals)
        }
        Ok(Command::Resume { uuid_pairs, pids }) => {
            emit_outcome(&run_resume_live(uuid_pairs, pids))
        }
        Ok(Command::Serve(serve_args)) => run_serve(serve_args),
        Err(msg) => emit_outcome(&Outcome::new(EXIT_USAGE, format!("usage: {msg}"))),
    }
}

pub fn run_cli<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_cli_inner(args, false)
}

/// Entry point for the `rvisor-gpu-checkpoint` binary only.
///
/// Installs a process-wide panic hook (for non-`serve` subcommands) and
/// permanent `SIGTERM`/`SIGINT` handlers until process exit. Library callers
/// should use [`run_cli`] instead.
pub fn run_main<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<OsString> = args
        .into_iter()
        .map(|s| s.as_ref().to_os_string())
        .collect();
    if args.first().map(OsString::as_os_str) == Some(OsStr::new("serve")) {
        return run_cli_inner(args, true);
    }
    install_quiet_panic_hook();
    run_catching_panics(move || run_cli_inner(args, true), emit_outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint_caller::MAX_UUID_PAIRS;
    use crate::cuda_checkpoint::CUDA_ERROR_UNKNOWN;
    use std::sync::atomic::AtomicU64;

    static PANIC_NEXT_OP: AtomicBool = AtomicBool::new(false);

    #[derive(Default)]
    pub(super) struct TestHooks {
        pub record_ops: bool,
        pub ops: Vec<(CheckpointOp, i32)>,
        pub get_state_errors: BTreeMap<i32, CudaCheckpointError>,
        pub lock_errors: BTreeMap<i32, CudaCheckpointError>,
        pub checkpoint_errors: BTreeMap<i32, CudaCheckpointError>,
        pub restore_errors: BTreeMap<i32, CudaCheckpointError>,
        pub unlock_errors: BTreeMap<i32, CudaCheckpointError>,
        pub interrupt_on: Option<(CheckpointOp, i32, Arc<AtomicBool>)>,
        pub panic_on: Vec<(CheckpointOp, i32, String)>,
    }

    impl TestHooks {
        pub(super) fn on_op(&mut self, op: CheckpointOp, pid: i32) {
            if self.record_ops {
                self.ops.push((op, pid));
            }
            if let Some((target_op, target_pid, flag)) = &self.interrupt_on
                && *target_op == op
                && *target_pid == pid
            {
                flag.store(true, Ordering::Release);
            }
            if PANIC_NEXT_OP.swap(false, Ordering::AcqRel) {
                panic!("serve-scripted-panic");
            }
            if let Some((_, _, msg)) = self
                .panic_on
                .iter()
                .find(|(target_op, target_pid, _)| *target_op == op && *target_pid == pid)
            {
                panic!("{msg}");
            }
        }
    }

    impl ScriptedCallee {
        fn for_test(timeout_pid: Option<i32>) -> Self {
            let mut s = Self::new(timeout_pid, None, None);
            s.record_remaps = true;
            s.hooks.record_ops = true;
            s
        }
    }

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
        assert!(
            !line.chars().any(char::is_control),
            "line contained control character: {line:?}"
        );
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
        let mut callee = ScriptedCallee::for_test(None);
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
        assert!(callee.hooks.ops.is_empty());

        callee.hooks.get_state_errors.insert(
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
        assert_eq!(callee.hooks.ops, vec![(CheckpointOp::GetState, 50)]);
    }

    #[test]
    fn quiesce_succeeds_in_stable_order_and_resume_restores_and_unlocks() {
        let mut callee = ScriptedCallee::for_test(None);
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
            callee.hooks.ops,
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

        callee.hooks.ops.clear();
        let pair = ([0x11u8; 16], [0x22u8; 16]);
        let r = resume_with(&[300, 100, 200], true, &[pair], &mut callee, |_| true);
        assert_eq!(r.exit_code, EXIT_OK);
        assert_bounded_single_line(&r.line);
        assert_eq!(
            callee.hooks.ops,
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
        let mut callee = ScriptedCallee::for_test(None);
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
        assert!(
            out.line.contains("cannot rule out managed memory"),
            "line: {}",
            out.line
        );
        assert_bounded_single_line(&out.line);
        assert!(
            !callee
                .hooks
                .ops
                .iter()
                .any(|(op, _)| *op == CheckpointOp::Lock)
        );
        assert_eq!(
            callee.hooks.ops,
            vec![
                (CheckpointOp::GetState, 100),
                (CheckpointOp::GetState, 200),
                (CheckpointOp::GetState, 300),
            ]
        );

        callee.hooks.ops.clear();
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
        assert!(
            !callee
                .hooks
                .ops
                .iter()
                .any(|(op, _)| *op == CheckpointOp::Lock)
        );
    }

    #[test]
    fn quiesce_post_lock_maps_check_catches_late_managed_memory_and_unlocks() {
        let mut callee = ScriptedCallee::for_test(None);
        let flag = AtomicBool::new(false);
        let mut reads: BTreeMap<i32, usize> = BTreeMap::new();
        let out = quiesce_with(
            &[100, 200],
            true,
            5000,
            &mut callee,
            |pid| {
                let n = reads.entry(pid).or_insert(0);
                *n += 1;
                if pid == 200 && *n >= 2 {
                    Ok(MANAGED_MAPS.into())
                } else {
                    Ok(PLAIN_MAPS.into())
                }
            },
            |_| true,
            &flag,
        );
        assert_eq!(out.exit_code, EXIT_NOT_SUPPORTED);
        assert!(
            out.line.contains("cannot rule out managed memory"),
            "line: {}",
            out.line
        );
        assert_bounded_single_line(&out.line);
        assert!(
            !callee
                .hooks
                .ops
                .iter()
                .any(|(op, _)| *op == CheckpointOp::Checkpoint)
        );
        assert_eq!(
            callee.hooks.ops,
            vec![
                (CheckpointOp::GetState, 100),
                (CheckpointOp::GetState, 200),
                (CheckpointOp::Lock, 100),
                (CheckpointOp::Lock, 200),
                (CheckpointOp::Unlock, 200),
                (CheckpointOp::Unlock, 100),
            ]
        );
        assert_eq!(callee.current_state(100), CuCheckpointState::Running);
        assert_eq!(callee.current_state(200), CuCheckpointState::Running);
    }

    #[test]
    fn quiesce_vanished_process_between_state_and_maps_discovery_vs_explicit() {
        let flag = AtomicBool::new(false);

        let mut disc = ScriptedCallee::for_test(None);
        let out_disc = quiesce_with(
            &[100, 200],
            false,
            5000,
            &mut disc,
            |pid| {
                if pid == 100 {
                    Err(io::Error::new(io::ErrorKind::NotFound, "no such process"))
                } else {
                    Ok(PLAIN_MAPS.into())
                }
            },
            |pid| pid != 100,
            &flag,
        );
        assert_eq!(out_disc.exit_code, EXIT_OK);
        assert_bounded_single_line(&out_disc.line);
        assert_eq!(disc.current_state(100), CuCheckpointState::Running);
        assert_eq!(disc.current_state(200), CuCheckpointState::Checkpointed);
        assert_eq!(
            disc.hooks.ops,
            vec![
                (CheckpointOp::GetState, 100),
                (CheckpointOp::GetState, 200),
                (CheckpointOp::Lock, 200),
                (CheckpointOp::Checkpoint, 200),
            ]
        );

        let mut disc_all = ScriptedCallee::for_test(None);
        let out_empty = quiesce_with(
            &[100],
            false,
            5000,
            &mut disc_all,
            |_| Err(io::Error::new(io::ErrorKind::NotFound, "no such process")),
            |_| false,
            &flag,
        );
        assert_eq!(out_empty.exit_code, EXIT_OK);
        assert_eq!(out_empty.line, "ok: quiesce 0 processes");
        assert_eq!(disc_all.hooks.ops, vec![(CheckpointOp::GetState, 100)]);

        let mut explicit = ScriptedCallee::for_test(None);
        let out_explicit = quiesce_with(
            &[100, 200],
            true,
            5000,
            &mut explicit,
            |pid| {
                if pid == 200 {
                    Err(io::Error::new(io::ErrorKind::NotFound, "no such process"))
                } else {
                    Ok(PLAIN_MAPS.into())
                }
            },
            |pid| pid != 200,
            &flag,
        );
        assert_eq!(out_explicit.exit_code, EXIT_FAILED);
        assert_bounded_single_line(&out_explicit.line);
        assert!(
            !explicit
                .hooks
                .ops
                .iter()
                .any(|(op, _)| *op == CheckpointOp::Lock)
        );
    }

    #[test]
    fn quiesce_undo_when_second_of_three_fails_at_lock() {
        let mut callee = ScriptedCallee::for_test(Some(200));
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
            callee.hooks.ops,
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

        let mut callee2 = ScriptedCallee::for_test(None);
        callee2.hooks.lock_errors.insert(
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
        let mut callee = ScriptedCallee::for_test(None);
        callee.hooks.checkpoint_errors.insert(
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
            callee.hooks.ops,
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
    fn quiesce_undo_restores_in_reverse_order_when_third_of_three_fails_at_checkpoint() {
        let mut callee = ScriptedCallee::for_test(None);
        callee.hooks.checkpoint_errors.insert(
            300,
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
            callee.hooks.ops,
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
                (CheckpointOp::Restore, 200),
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
        let mut callee = ScriptedCallee::for_test(None);
        callee
            .hooks
            .checkpoint_errors
            .insert(200, CudaCheckpointError::NotSupported);
        callee.hooks.unlock_errors.insert(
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

        let mut callee2 = ScriptedCallee::for_test(None);
        callee2
            .hooks
            .checkpoint_errors
            .insert(200, CudaCheckpointError::NotSupported);
        callee2.hooks.restore_errors.insert(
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
        let mut callee = ScriptedCallee::for_test(None);
        callee.hooks.interrupt_on = Some((CheckpointOp::Checkpoint, 100, Arc::clone(&flag)));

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
            callee.hooks.ops,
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

        let mut locked = ScriptedCallee::for_test(None);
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
        assert!(
            !locked
                .hooks
                .ops
                .iter()
                .any(|(op, _)| *op == CheckpointOp::Lock)
        );

        let mut ns = ScriptedCallee::for_test(None);
        ns.hooks.get_state_errors.insert(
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

        let mut ckpt_ns = ScriptedCallee::for_test(None);
        ckpt_ns
            .hooks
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
        let mut callee = ScriptedCallee::for_test(None);
        callee.states.insert(100, CuCheckpointState::Checkpointed);
        callee.states.insert(200, CuCheckpointState::Locked);
        callee.states.insert(300, CuCheckpointState::Running);

        let out = resume_with(&[300, 200, 100], true, &[], &mut callee, |_| true);
        assert_eq!(out.exit_code, EXIT_OK);
        assert_bounded_single_line(&out.line);
        assert_eq!(
            callee.hooks.ops,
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
        let mut callee = ScriptedCallee::for_test(None);
        assert_eq!(
            resume_with(&[], false, &[], &mut callee, |_| true).exit_code,
            EXIT_OK
        );

        callee.states.insert(100, CuCheckpointState::Checkpointed);
        callee.states.insert(200, CuCheckpointState::Locked);
        callee.hooks.restore_errors.insert(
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

        let mut ns = ScriptedCallee::for_test(None);
        ns.hooks
            .get_state_errors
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

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bad = OsStr::from_bytes(b"bad\xff.sock");
            let err = parse_args([OsStr::new("serve"), OsStr::new("--socket"), bad]).unwrap_err();
            assert!(err.contains("non-UTF-8"), "unexpected err: {err}");
        }

        assert_eq!(run_cli(["bogus"]), EXIT_USAGE);
        assert_eq!(run_cli(["--help"]), EXIT_OK);
    }

    #[test]
    fn stdout_line_strips_all_control_characters_and_bounds_length() {
        let dirty = "line1\nline2\r\n\x1b[31m\x07\x08\t\x7f\u{0085}end";
        let formatted = format_bounded_line(dirty);
        assert_bounded_single_line(&formatted);
        assert_eq!(formatted, "line1 line2   [31m     end");

        let huge = "é".repeat(500);
        let truncated = format_bounded_line(&huge);
        assert_bounded_single_line(&truncated);
        assert!(truncated.ends_with("..."));
    }

    #[test]
    fn panic_boundary_emits_bounded_single_line_and_exits_failed() {
        let mut out_str = None;
        let code1 = run_catching_panics(
            || panic!("boom\nline2\x1b[31m"),
            |o| {
                out_str = Some(o.clone());
                o.exit_code
            },
        );
        assert_eq!(code1, EXIT_FAILED);
        let o1 = out_str.unwrap();
        assert_bounded_single_line(&o1.line);
        assert!(o1.line.starts_with("failed: internal panic: "));
        assert!(o1.line.contains("boom line2"));

        let mut out_fmt = None;
        let code2 = run_catching_panics(
            || panic!("code={}", 99),
            |o| {
                out_fmt = Some(o.clone());
                o.exit_code
            },
        );
        assert_eq!(code2, EXIT_FAILED);
        assert_bounded_single_line(&out_fmt.unwrap().line);

        let mut out_any = None;
        let code3 = run_catching_panics(
            || panic::panic_any(42usize),
            |o| {
                out_any = Some(o.clone());
                o.exit_code
            },
        );
        assert_eq!(code3, EXIT_FAILED);
        assert_bounded_single_line(&out_any.unwrap().line);
    }

    fn driver_err(op: &'static str) -> CudaCheckpointError {
        CudaCheckpointError::DriverError {
            code: CUDA_ERROR_UNKNOWN,
            op,
        }
    }

    fn run_quiesce_panic(callee: &mut ScriptedCallee, pids: &[i32], flag: &AtomicBool) -> String {
        let mut out = None;
        let code = run_catching_panics(
            panic::AssertUnwindSafe(|| {
                quiesce_with(
                    pids,
                    true,
                    1000,
                    callee,
                    |_| Ok(PLAIN_MAPS.into()),
                    |_| true,
                    flag,
                )
                .exit_code
            }),
            |o| {
                out = Some(o.clone());
                o.exit_code
            },
        );
        assert_eq!(code, EXIT_FAILED);
        let o = out.expect("expected panic outcome");
        assert_bounded_single_line(&o.line);
        o.line
    }

    fn run_test_subprocess(test_name: &str, env_var: &str) -> std::process::Output {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--nocapture"])
            .env(env_var, "1")
            .output()
            .expect("spawn test subprocess")
    }

    #[cfg(unix)]
    struct TestDir(PathBuf);

    #[cfg(unix)]
    impl TestDir {
        fn new(prefix: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    #[cfg(unix)]
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn quiesce_panic_during_checkpoint_undoes_and_reports_status() {
        let flag = AtomicBool::new(false);

        let mut callee = ScriptedCallee::for_test(None);
        callee
            .hooks
            .panic_on
            .push((CheckpointOp::Checkpoint, 200, "ckpt-boom".into()));
        let line = run_quiesce_panic(&mut callee, &[100, 200, 300], &flag);
        assert!(
            line.starts_with("failed: internal panic; undo ok: "),
            "{line}"
        );
        assert_eq!(
            callee.hooks.ops,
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

        let mut callee2 = ScriptedCallee::for_test(None);
        callee2
            .hooks
            .panic_on
            .push((CheckpointOp::Checkpoint, 200, "ckpt-boom".into()));
        callee2
            .hooks
            .unlock_errors
            .insert(300, driver_err("cuCheckpointProcessUnlock"));
        let line2 = run_quiesce_panic(&mut callee2, &[100, 200, 300], &flag);
        assert!(
            line2.starts_with("failed: internal panic; undo failed: "),
            "{line2}"
        );
        assert_eq!(callee2.current_state(100), CuCheckpointState::Running);
        assert_eq!(callee2.current_state(200), CuCheckpointState::Running);
        assert_eq!(callee2.current_state(300), CuCheckpointState::Locked);
    }

    #[test]
    fn quiesce_panic_undo_status_survives_long_message_and_error_list() {
        let flag = AtomicBool::new(false);
        let long_msg = "x".repeat(300);

        for (fail_unlock, expected_status) in [(false, "undo ok"), (true, "undo failed")] {
            let mut callee = ScriptedCallee::for_test(None);
            callee
                .hooks
                .panic_on
                .push((CheckpointOp::Checkpoint, 200, long_msg.clone()));
            if fail_unlock {
                callee
                    .hooks
                    .unlock_errors
                    .insert(300, driver_err("cuCheckpointProcessUnlock"));
            }
            let line = run_quiesce_panic(&mut callee, &[100, 200, 300], &flag);
            assert!(
                line.contains(expected_status) && line.ends_with("..."),
                "{line}"
            );
        }

        let pids: Vec<i32> = (100..110).collect();
        let mut callee_many = ScriptedCallee::for_test(None);
        callee_many
            .hooks
            .panic_on
            .push((CheckpointOp::Checkpoint, 109, "boom".into()));
        for &pid in &pids {
            callee_many
                .hooks
                .unlock_errors
                .insert(pid, driver_err("cuCheckpointProcessUnlock"));
        }
        let line_many = run_quiesce_panic(&mut callee_many, &pids, &flag);
        assert!(
            line_many.starts_with("failed: internal panic; undo failed: ")
                && line_many.ends_with("..."),
            "{line_many}"
        );
    }

    #[test]
    fn quiesce_panic_during_undo_reports_undo_failed_without_abort() {
        let pids = [100, 200, 300];
        let flag = AtomicBool::new(false);

        for (undo_op, undo_pid, fail_pid, interrupt_pid, expected_undo, stuck_state) in [
            (
                CheckpointOp::Unlock,
                300,
                200,
                100,
                "pid 300 unlock: panic during undo",
                CuCheckpointState::Locked,
            ),
            (
                CheckpointOp::Restore,
                200,
                300,
                200,
                "pid 200 restore: panic during undo",
                CuCheckpointState::Checkpointed,
            ),
        ] {
            let check_states = |callee: &ScriptedCallee| {
                for pid in pids {
                    let expected = if pid == undo_pid {
                        stuck_state
                    } else {
                        CuCheckpointState::Running
                    };
                    assert_eq!(callee.current_state(pid), expected, "pid {pid}");
                }
                if undo_op == CheckpointOp::Restore {
                    assert!(callee.hooks.ops.contains(&(CheckpointOp::Restore, 100)));
                    assert!(!callee.hooks.ops.contains(&(CheckpointOp::Unlock, undo_pid)));
                }
            };

            let mut callee_drop = ScriptedCallee::for_test(None);
            callee_drop.hooks.panic_on = vec![
                (CheckpointOp::Checkpoint, fail_pid, "ckpt-boom".into()),
                (undo_op, undo_pid, "undo-boom".into()),
            ];
            let line_drop = run_quiesce_panic(&mut callee_drop, &pids, &flag);
            assert_eq!(
                line_drop,
                format!("failed: internal panic; undo failed: {expected_undo}: ckpt-boom")
            );
            check_states(&callee_drop);

            let err = driver_err("cuCheckpointProcessCheckpoint");
            let mut callee_op = ScriptedCallee::for_test(None);
            callee_op
                .hooks
                .checkpoint_errors
                .insert(fail_pid, err.clone());
            callee_op
                .hooks
                .panic_on
                .push((undo_op, undo_pid, "undo-boom".into()));
            let out_op = quiesce_with(
                &pids,
                true,
                1000,
                &mut callee_op,
                |_| Ok(PLAIN_MAPS.into()),
                |_| true,
                &flag,
            );
            assert_eq!(out_op.exit_code, EXIT_FAILED);
            assert_bounded_single_line(&out_op.line);
            assert_eq!(
                out_op.line,
                format!("failed: pid {fail_pid} checkpoint: {err}; undo failed: {expected_undo}")
            );
            check_states(&callee_op);

            let sig_flag = Arc::new(AtomicBool::new(false));
            let mut callee_fail = ScriptedCallee::for_test(None);
            callee_fail.hooks.interrupt_on = Some((
                CheckpointOp::Checkpoint,
                interrupt_pid,
                Arc::clone(&sig_flag),
            ));
            callee_fail
                .hooks
                .panic_on
                .push((undo_op, undo_pid, "undo-boom".into()));
            let out_fail = quiesce_with(
                &pids,
                true,
                1000,
                &mut callee_fail,
                |_| Ok(PLAIN_MAPS.into()),
                |_| true,
                &sig_flag,
            );
            assert_eq!(out_fail.exit_code, EXIT_FAILED);
            assert_bounded_single_line(&out_fail.line);
            assert_eq!(
                out_fail.line,
                format!("failed: interrupted by signal; undo failed: {expected_undo}")
            );
            check_states(&callee_fail);
        }
    }

    #[test]
    fn panic_hook_preserves_original_location_when_undo_panics() {
        const CHILD_ENV: &str = "RVISOR_TEST_PANIC_UNDO_LOC_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            use std::sync::atomic::AtomicU32;
            install_quiet_panic_hook();
            let flag = AtomicBool::new(false);
            let mut callee = ScriptedCallee::for_test(None);
            callee
                .hooks
                .panic_on
                .push((CheckpointOp::Unlock, 200, "undo-boom".into()));
            let panic_line = AtomicU32::new(0);
            let mut reads = 0usize;
            let code = run_catching_panics(
                panic::AssertUnwindSafe(|| {
                    quiesce_with(
                        &[100, 200],
                        true,
                        1000,
                        &mut callee,
                        |_| {
                            reads += 1;
                            if reads == 3 {
                                panic_line.store(line!() + 1, Ordering::Relaxed);
                                panic!("orig-boom");
                            }
                            Ok(PLAIN_MAPS.into())
                        },
                        |_| true,
                        &flag,
                    )
                    .exit_code
                }),
                |o| {
                    let expected = format!(
                        "failed: internal panic; undo failed: pid 200 unlock: panic during undo: checkpoint_helper.rs:{}: orig-boom",
                        panic_line.load(Ordering::Relaxed)
                    );
                    assert_eq!(o.line, expected);
                    emit_outcome(o)
                },
            );
            assert_eq!(callee.current_state(100), CuCheckpointState::Running);
            assert_eq!(callee.current_state(200), CuCheckpointState::Locked);
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            std::process::exit(code);
        }

        let out = run_test_subprocess(
            "checkpoint_helper::tests::panic_hook_preserves_original_location_when_undo_panics",
            CHILD_ENV,
        );
        assert_eq!(out.status.code(), Some(EXIT_FAILED));
        assert!(
            out.stderr.is_empty(),
            "expected empty stderr, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
        let line = stdout
            .lines()
            .find(|l| {
                l.starts_with(
                    "failed: internal panic; undo failed: pid 200 unlock: panic during undo: checkpoint_helper.rs:",
                )
            })
            .unwrap_or_else(|| panic!("missing panic outcome line in stdout:\n{stdout}"));
        assert_bounded_single_line(line);
        assert!(line.ends_with(": orig-boom"), "unexpected line {line:?}");
    }

    #[test]
    fn panic_hook_records_location_and_silences_stderr() {
        const CHILD_ENV: &str = "RVISOR_TEST_PANIC_LOC_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            use std::sync::atomic::AtomicU32;
            let init = run_main(["quiesce", "--timeout-ms", "1000", "--pid", "2147483647"]);
            assert!(
                init == EXIT_FAILED || init == EXIT_NOT_SUPPORTED,
                "unexpected quiesce exit code {init}"
            );
            let panic_line = AtomicU32::new(0);
            let code = run_catching_panics(
                || {
                    panic_line.store(line!() + 1, Ordering::Relaxed);
                    panic!("loc-boom");
                },
                |o| {
                    let expected = format!(
                        "failed: internal panic: checkpoint_helper.rs:{}: loc-boom",
                        panic_line.load(Ordering::Relaxed)
                    );
                    assert_eq!(o.line, expected);
                    emit_outcome(o)
                },
            );
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            std::process::exit(code);
        }

        let out = run_test_subprocess(
            "checkpoint_helper::tests::panic_hook_records_location_and_silences_stderr",
            CHILD_ENV,
        );
        assert_eq!(out.status.code(), Some(EXIT_FAILED));
        assert!(
            out.stderr.is_empty(),
            "expected empty stderr, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
        let line = stdout
            .lines()
            .find(|l| l.starts_with("failed: internal panic: "))
            .unwrap_or_else(|| panic!("missing panic outcome line in stdout:\n{stdout}"));
        assert_bounded_single_line(line);
        assert!(!line.contains('/'), "path leaked in {line:?}");
        assert!(line.ends_with(": loc-boom"), "unexpected line {line:?}");
    }

    #[cfg(unix)]
    #[test]
    fn serve_keeps_stderr_on_panic() {
        const CHILD_ENV: &str = "RVISOR_TEST_SERVE_PANIC_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let dir = TestDir::new("rvisor-gpu-ckpt-serve-panic");
            let sock = dir.0.join("serve.sock");
            let client_sock = sock.clone();
            let client = thread::spawn(move || {
                for _ in 0..200 {
                    if let Ok(mut s) = UnixStream::connect(&client_sock) {
                        let bytes = Request {
                            seq: 1,
                            pid: 77,
                            kind: RequestKind::GetState,
                        }
                        .encode()
                        .unwrap();
                        let _ = s.write_all(&bytes);
                        return;
                    }
                    thread::sleep(std::time::Duration::from_millis(5));
                }
            });
            PANIC_NEXT_OP.store(true, Ordering::Release);
            let panicked = panic::catch_unwind(|| {
                run_main([
                    OsStr::new("serve"),
                    OsStr::new("--socket"),
                    sock.as_os_str(),
                    OsStr::new("--scripted"),
                    OsStr::new("--once"),
                ])
            })
            .is_err();
            let _ = client.join();
            drop(dir);
            assert!(panicked, "expected run_serve to unwind on panic");
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            std::process::exit(0);
        }

        let out = run_test_subprocess(
            "checkpoint_helper::tests::serve_keeps_stderr_on_panic",
            CHILD_ENV,
        );
        assert!(
            out.status.success(),
            "child failed: status={:?}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stdout.contains("READY"),
            "missing READY on stdout: {stdout:?}"
        );
        assert!(!stdout.contains("failed: internal panic"));
        assert!(
            stderr.contains("serve-scripted-panic"),
            "missing panic on stderr: {stderr:?}"
        );
        assert!(
            stderr.contains("checkpoint_helper.rs:"),
            "missing file:line on stderr: {stderr:?}"
        );
    }

    #[test]
    fn scripted_callee_serve_mode_does_not_accumulate_history() {
        let mut callee = ScriptedCallee::new(None, None, None);
        callee.get_state(77).unwrap();
        callee.lock(77, 1000).unwrap();
        callee.checkpoint(77).unwrap();
        callee.restore(77, &[([1u8; 16], [2u8; 16])]).unwrap();
        callee.unlock(77).unwrap();
        assert!(callee.hooks.ops.is_empty());
        assert!(callee.recorded_remaps.is_empty());
        assert!(callee.states.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn proc_discovery_and_serve_self_test() {
        use std::os::unix::fs::symlink;

        let dir = TestDir::new("rvisor-gpu-ckpt-proc");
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

        fs::create_dir_all(proc.join("50/fd")).unwrap();
        symlink("/dev/null", proc.join("50/fd/0")).unwrap();
        fs::write(
            proc.join("50/maps"),
            "00400000-00401000 r--p 00000000 00:00 0\n",
        )
        .unwrap();

        assert_eq!(discover_nvidia_pids(proc, 30, false), vec![10]);
        assert_eq!(discover_nvidia_pids(proc, 999, false), vec![10, 30]);
        assert_eq!(discover_nvidia_pids(proc, 999, true), vec![10, 20, 30, 50]);

        run_serve_self_test().unwrap();
    }
}
