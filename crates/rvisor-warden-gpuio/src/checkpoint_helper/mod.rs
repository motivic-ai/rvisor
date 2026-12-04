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

mod cli;
mod procfs;
mod serve;
#[cfg(any(test, feature = "test-hooks"))]
mod test_hooks;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
#[cfg(target_os = "linux")]
use std::fs;
use std::io::{self, Write};
use std::panic::{self, UnwindSafe};
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rvisor_protocol::BINARY_VERSION_TAG;

use crate::checkpoint_caller::CudaCheckpointCallee;
#[cfg(target_os = "linux")]
use crate::cuda_checkpoint::LibcudaCheckpoint;
use crate::cuda_checkpoint::{CUDA_ERROR_NOT_INITIALIZED, CuCheckpointState, CudaCheckpointError};

pub use cli::{Command, ServeArgs, parse_args, parse_gpu_uuid_bytes, parse_uuid_map_arg};
pub use procfs::{UvmCheck, check_uvm_maps, discover_nvidia_pids, is_nvidia_device_path};
#[cfg(unix)]
pub use serve::run_serve_self_test;
#[cfg(feature = "test-hooks")]
pub use test_hooks::ScriptedCallee;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_LOCK_TIMEOUT: i32 = 3;
pub const EXIT_NOT_SUPPORTED: i32 = 4;

pub const MAX_STDOUT_LINE_BYTES: usize = 256;
pub const EXPECTED_PLAIN_UVM_MAP_BYTES: u64 = 2048 * 1024;

#[cfg(not(feature = "test-hooks"))]
pub const USAGE: &str = "\
Usage:
  rvisor-gpu-checkpoint quiesce --timeout-ms <ms> [--pid <pid> ...]
  rvisor-gpu-checkpoint resume [--map <old-uuid>=<new-uuid> ...] [--pid <pid> ...]
  rvisor-gpu-checkpoint serve --self-test
  rvisor-gpu-checkpoint serve --socket <path>

Options:
  -V, --version  Show version and exit
  -h, --help     Show this help message and exit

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

#[cfg(feature = "test-hooks")]
pub const USAGE: &str = "\
Usage:
  rvisor-gpu-checkpoint quiesce --timeout-ms <ms> [--pid <pid> ...]
  rvisor-gpu-checkpoint resume [--map <old-uuid>=<new-uuid> ...] [--pid <pid> ...]
  rvisor-gpu-checkpoint serve --self-test
  rvisor-gpu-checkpoint serve --socket <path> [--scripted] [--once]
                              [--timeout-pid <pid>] [--exit-on-op <op>]
                              [--record-file <path>]

Options:
  -V, --version  Show version and exit
  -h, --help     Show this help message and exit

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
        Ok(Command::Version) => {
            println!(
                "{}",
                rvisor_common::cli::format_version("rvisor-gpu-checkpoint", BINARY_VERSION_TAG)
            );
            EXIT_OK
        }
        Ok(Command::Quiesce { timeout_ms, pids }) => {
            run_quiesce_live(timeout_ms, pids, keep_signals)
        }
        Ok(Command::Resume { uuid_pairs, pids }) => {
            emit_outcome(&run_resume_live(uuid_pairs, pids))
        }
        Ok(Command::Serve(serve_args)) => serve::run_serve(serve_args),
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
