//! Multi-thread groups (Package F7) and process tree / `fork` / `wait4` /
//! reparenting lifecycle (Package F10 task half).
//!
//! # Locking Rules
//! - Process-tree mutations (`fork_process`, reparenting, `wait_for_child`,
//!   `set_pgid`/`set_sid`, subreaper updates) acquire [`LockLevel::ProcessTree`]
//!   (70) first.
//! - Thread-group signal/task-list mutations acquire
//!   [`LockLevel::ThreadGroupSignal`] (80) strictly inside or without
//!   [`LockLevel::ProcessTree`], and NEVER hold two `ThreadGroupSignal` locks
//!   simultaneously.
//! - Waking parent `child_wait_queue` acquires [`LockLevel::WaitQueue`] (150),
//!   which is strictly above `ProcessTree` (70).
//! - Delivering `SIGCHLD` to the parent acquires `ThreadGroupSignal` (80) ONLY
//!   after releasing `ProcessTree` (70) and the exiting child's
//!   `ThreadGroupSignal` (80), preventing any lock-order inversion.

mod exit;
mod fork;
mod group_stop;
mod ptrace;
mod tree;
mod wait;

use core::fmt;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGCHLD, SigInfo, SigSet, SignalStack};
use rvisor_kernel_core::kind::{Task, ThreadGroup, WaitQueue};
use rvisor_kernel_table::{Handle, Plain, define_plain};

use crate::cputime::CpuTimes;
use crate::regs::{TaskFpState, TaskGeneralRegs};
use crate::tables::TaskHandleSet;

// ============================================================================
// Linux wait4 / waitpid ABI constants & wstatus helpers
// ============================================================================

/// Return immediately if no child has exited (`WNOHANG`).
pub const WNOHANG: u32 = 0x0000_0001;
/// Also return if a child has stopped (`WUNTRACED`).
pub const WUNTRACED: u32 = 0x0000_0002;
/// Alias for [`WUNTRACED`] (`WSTOPPED`).
pub const WSTOPPED: u32 = WUNTRACED;
/// Wait for exited children (`WEXITED`, implicit in `wait4`).
pub const WEXITED: u32 = 0x0000_0004;
/// Also return if a stopped child has been resumed by `SIGCONT` (`WCONTINUED`).
pub const WCONTINUED: u32 = 0x0000_0008;
/// Leave the child in a waitable state without reaping (`WNOWAIT`).
pub const WNOWAIT: u32 = 0x0100_0000;

/// Only wait for children the calling thread forked (`__WNOTHREAD`).
pub const WNOTHREAD: u32 = 0x2000_0000;
/// Wait for every child, whatever its exit signal (`__WALL`).
pub const WALL: u32 = 0x4000_0000;
/// Wait only for children whose exit signal is not `SIGCHLD` (`__WCLONE`).
pub const WCLONE: u32 = 0x8000_0000;
/// Do not report exited children (rvisor's own bit: `waitid` without `WEXITED`).
pub const WSKIP_EXITED: u32 = 0x0200_0000;

/// Encoded `wstatus` reported for a continued child (`WCONTINUED`).
pub const WSTATUS_CONTINUED: i32 = 0xffff;

/// `si_code` values for `SIGCHLD`.
pub const CLD_EXITED: i32 = 1;
pub const CLD_KILLED: i32 = 2;
pub const CLD_DUMPED: i32 = 3;
pub const CLD_STOPPED: i32 = 5;
pub const CLD_CONTINUED: i32 = 6;

/// Encode a normal exit code (`0..=255`) as Linux `wstatus`: `(code & 0xff) << 8`.
#[inline]
pub const fn wstatus_exited(code: i32) -> i32 {
    (code & 0xff) << 8
}

/// Encode signal termination as Linux `wstatus`: `(signo & 0x7f) | (core ? 0x80 : 0)`.
#[inline]
pub const fn wstatus_signaled(signo: i32, core_dumped: bool) -> i32 {
    (signo & 0x7f) | if core_dumped { 0x80 } else { 0 }
}

const GROUP_EXIT_SIGNALED: i32 = 1 << 16;
const GROUP_EXIT_CORE_DUMPED: i32 = 1 << 17;

/// The status `TaskTables::initiate_group_exit` takes for a group killed by a signal.
/// An `exit_group` passes its code (`0..=255`).
#[inline]
pub const fn group_exit_signaled(signo: i32, core_dumped: bool) -> i32 {
    GROUP_EXIT_SIGNALED
        | (signo & 0x7f)
        | if core_dumped {
            GROUP_EXIT_CORE_DUMPED
        } else {
            0
        }
}

/// The Linux `wstatus` of a group whose exit was initiated with `status`.
#[inline]
pub const fn group_exit_wstatus(status: i32) -> i32 {
    if status & GROUP_EXIT_SIGNALED != 0 {
        wstatus_signaled(status, status & GROUP_EXIT_CORE_DUMPED != 0)
    } else {
        wstatus_exited(status)
    }
}

/// Encode job-control stop as Linux `wstatus`: `((signo & 0xff) << 8) | 0x7f`.
#[inline]
pub const fn wstatus_stopped(signo: i32) -> i32 {
    ((signo & 0xff) << 8) | 0x7f
}

/// Returns `true` if `wstatus` indicates normal termination (`WIFEXITED`).
#[inline]
pub const fn wifexited(wstatus: i32) -> bool {
    (wstatus & 0x7f) == 0
}

/// Extract exit status code from a normal-exit `wstatus` (`WEXITSTATUS`).
#[inline]
pub const fn wexitstatus(wstatus: i32) -> i32 {
    (wstatus >> 8) & 0xff
}

/// Returns `true` if `wstatus` indicates termination by signal (`WIFSIGNALED`).
#[inline]
pub const fn wifsignaled(wstatus: i32) -> bool {
    let lo = wstatus & 0x7f;
    lo != 0 && lo != 0x7f
}

/// Extract terminating signal number from `wstatus` (`WTERMSIG`).
#[inline]
pub const fn wtermsig(wstatus: i32) -> i32 {
    wstatus & 0x7f
}

/// Returns `true` if `wstatus` indicates a core dump (`WCOREDUMP`).
#[inline]
pub const fn wcoredump(wstatus: i32) -> bool {
    (wstatus & 0x80) != 0
}

/// Returns `true` if `wstatus` indicates job-control stop (`WIFSTOPPED`).
#[inline]
pub const fn wifstopped(wstatus: i32) -> bool {
    (wstatus & 0xff) == 0x7f
}

/// Extract stopping signal number from `wstatus` (`WSTOPSIG`).
#[inline]
pub const fn wstopsig(wstatus: i32) -> i32 {
    (wstatus >> 8) & 0xff
}

/// Returns `true` if `wstatus` indicates continuation via `SIGCONT` (`WIFCONTINUED`).
#[inline]
pub const fn wifcontinued(wstatus: i32) -> bool {
    wstatus == WSTATUS_CONTINUED
}

/// Structured process exit status encoded into Linux `wstatus`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ExitStatus {
    /// Normal exit (`exit`/`exit_group(code)`), encoded as `(code & 0xff) << 8`.
    Normal(i32),
    /// Killed by signal, encoded as `(signo & 0x7f) | (core_dumped ? 0x80 : 0)`.
    Signaled { signo: i32, core_dumped: bool },
    /// Pre-encoded raw Linux `wstatus`.
    RawWstatus(i32),
}

impl ExitStatus {
    /// Encode as a Linux `wait4` `wstatus` integer.
    #[inline]
    pub const fn to_wstatus(self) -> i32 {
        match self {
            Self::Normal(code) => wstatus_exited(code),
            Self::Signaled { signo, core_dumped } => wstatus_signaled(signo, core_dumped),
            Self::RawWstatus(raw) => raw,
        }
    }

    /// Derive the `SIGCHLD` `(si_code, si_status)` pair.
    #[inline]
    pub const fn sigchld_code_and_status(self) -> (i32, i32) {
        let ws = self.to_wstatus();
        if wifexited(ws) {
            (CLD_EXITED, wexitstatus(ws))
        } else if wcoredump(ws) {
            (CLD_DUMPED, wtermsig(ws))
        } else {
            (CLD_KILLED, wtermsig(ws))
        }
    }
}

/// Build a Linux `SIGCHLD` `SigInfo` with `si_pid` and `si_status` populated.
#[inline]
pub fn make_sigchld_info(signo: i32, child_pid: u32, si_code: i32, si_status: i32) -> SigInfo {
    let mut info = SigInfo {
        signo,
        errno: 0,
        code: si_code,
        _pad: 0,
        fields: [0u8; 112],
    };
    // `_sifields._sigchld`: pid (i32 at 0..4), uid (u32 at 4..8), status (i32 at 8..12)
    info.fields[0..4].copy_from_slice(&(child_pid as i32).to_le_bytes());
    info.fields[8..12].copy_from_slice(&si_status.to_le_bytes());
    info
}

// ============================================================================
// ProcessLifecycleState column (guarded by LockLevel::ProcessTree)
// ============================================================================

/// Process is alive (at least one live task).
pub const PROC_STATE_ALIVE: u32 = 0;
/// Last thread exited; process is a zombie awaiting `wait4` / `reap_thread_group`.
pub const PROC_STATE_ZOMBIE: u32 = 1;
/// Process has been reaped and is being freed.
pub const PROC_STATE_REAPED: u32 = 2;

/// What [`TaskTables::enter_group_stop`](crate::TaskTables::enter_group_stop) did.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GroupStop {
    /// This thread stopped the group; the parent was told.
    Started,
    /// The group was already stopped.
    Joined,
    /// A `SIGCONT` cancelled the stop before it began.
    Cancelled,
}

/// Reportable job-control stop event pending for `wait4(..., WUNTRACED)`.
pub const WAIT_EVENT_STOPPED: u32 = 1 << 0;
/// Reportable continuation event pending for `wait4(..., WCONTINUED)`.
pub const WAIT_EVENT_CONTINUED: u32 = 1 << 1;

define_plain! {
    /// Per-[`ThreadGroup`] lifecycle, zombie status, wait queue, and subreaper
    /// state guarded by [`LockLevel::ProcessTree`](rvisor_kernel_core::LockLevel::ProcessTree)
    /// (56 bytes, zero padding).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct ProcessLifecycleState {
        /// Lazily allocated wait queue woken when any child exits, stops, or continues.
        pub child_wait_queue: Handle<WaitQueue>,
        /// Lazily allocated wait queue woken when a non-last sibling exits during `exit_group`.
        pub group_exit_wait_queue: Handle<WaitQueue>,
        /// Thread that forked this process (`__WNOTHREAD`); invalid once reparented.
        pub parent_task: Handle<Task>,
        /// Signal sent to parent when this process exits (`SIGCHLD` by default; `0` = none).
        pub exit_signal: i32,
        /// Encoded Linux `wstatus` once `state == PROC_STATE_ZOMBIE` (or set by `initiate_group_exit_status`).
        pub wait_status: i32,
        /// Lifecycle state (`PROC_STATE_ALIVE`, `PROC_STATE_ZOMBIE`, `PROC_STATE_REAPED`).
        pub state: u32,
        /// Bitmask of `WAIT_EVENT_STOPPED` / `WAIT_EVENT_CONTINUED`.
        pub wait_event_flags: u32,
        /// Signal that stopped this process (reported to `WUNTRACED`).
        pub stop_signal: i32,
        /// Non-zero if `PR_SET_CHILD_SUBREAPER` is enabled on this thread group.
        pub is_child_subreaper: u32,
        /// Cached process ID (`tgid`) for fast matching under `ProcessTree` lock.
        pub tgid: u32,
        /// Non-zero if `wait_status` was explicitly encoded before the last thread exited.
        pub wait_status_explicit: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<ProcessLifecycleState>() == 56);
};

// ============================================================================
// Options & Result Types
// ============================================================================

/// Configuration for [`TaskTables::clone_thread_with_options`](crate::TaskTables::clone_thread_with_options) (`CLONE_THREAD`).
#[derive(Copy, Clone, Debug, Default)]
pub struct ThreadCloneOptions {
    /// Optional explicit blocked signal mask; `None` inherits the parent task's mask.
    pub blocked_mask: Option<SigSet>,
    /// Thread-local storage pointer (`tpidr_el0` on arm64).
    pub tls: u64,
    /// Optional child stack pointer (`sp`); `None` inherits parent's `sp`.
    pub stack_sp: Option<u64>,
    /// Optional alternate signal stack; `None` initializes to `SS_DISABLE`.
    pub sigaltstack: Option<SignalStack>,
    /// Guest address cleared + futex-woken on thread exit (`CLONE_CHILD_CLEARTID`).
    pub clear_child_tid: u64,
    /// Guest address where caller writes new `tid` (`CLONE_CHILD_SETTID`).
    pub set_child_tid: u64,
    /// Optional explicit general registers; `None` clones parent's registers (with `x[0] = 0`).
    pub general_regs: Option<TaskGeneralRegs>,
    /// Optional explicit FP/SIMD state; `None` clones parent's FP state.
    pub fp_state: Option<TaskFpState>,
    /// Optional higher-kind handles; `None` shares the parent task's handles
    /// (`AddressSpace`, `FdTable`, `FsContext`, `Credentials`, `Namespace`).
    pub handles: Option<TaskHandleSet>,
}

/// `ptrace(PTRACE_SETOPTIONS)` flag constants (Linux `include/uapi/linux/ptrace.h`).
pub const PTRACE_O_TRACESYSGOOD: u32 = 0x0000_0001;
pub const PTRACE_O_TRACEFORK: u32 = 0x0000_0002;
pub const PTRACE_O_TRACEVFORK: u32 = 0x0000_0004;
pub const PTRACE_O_TRACECLONE: u32 = 0x0000_0008;
pub const PTRACE_O_TRACEEXEC: u32 = 0x0000_0010;
pub const PTRACE_O_TRACEVFORKDONE: u32 = 0x0000_0020;
pub const PTRACE_O_TRACEEXIT: u32 = 0x0000_0040;
pub const PTRACE_O_TRACESECCOMP: u32 = 0x0000_0080;
pub const PTRACE_O_EXITKILL: u32 = 0x0010_0000;
pub const PTRACE_O_SUSPEND_SECCOMP: u32 = 0x0020_0000;
pub const PTRACE_O_MASK: u32 = 0x0030_00ff;

/// `PTRACE_EVENT_EXEC` stop-event code shifted into `wstatus >> 16`.
pub const PTRACE_EVENT_EXEC: u32 = 4;

/// Per-tracee ptrace attachment state stored in [`TaskTables::ptrace`](crate::TaskTables).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PtraceState {
    pub tracer: Handle<ThreadGroup>,
    pub options: u32,
    pub stop_event: u32,
}

/// Configuration for [`TaskTables::fork_process`](crate::TaskTables::fork_process) (`fork` / `clone` without `CLONE_THREAD`).
#[derive(Copy, Clone, Debug)]
pub struct ForkOptions {
    /// Share `SignalHandlers` with parent (`CLONE_SIGHAND`) instead of copying.
    pub share_sighand: bool,
    /// Reset all caught signal handlers to `SIG_DFL` while preserving `SIG_IGN` (`CLONE_CLEAR_SIGHAND`).
    pub clear_sighand: bool,
    /// Attach child to the caller's own parent (`CLONE_PARENT`); fails with `EINVAL` for PID 1.
    pub clone_parent: bool,
    /// Signal delivered to parent upon child exit (default `SIGCHLD`; `0` disables).
    pub exit_signal: i32,
    /// Optional override for child's blocked signal mask; `None` clones parent's mask.
    pub blocked_mask: Option<SigSet>,
    /// Optional override for child TLS (`tpidr_el0`); `None` clones parent's `tpidr_el0`.
    pub tls: Option<u64>,
    /// Optional override for child stack pointer (`sp`); `None` clones parent's `sp`.
    pub child_sp: Option<u64>,
    /// Guest address cleared + futex-woken on child exit (`CLONE_CHILD_CLEARTID`).
    pub clear_child_tid: u64,
    /// Guest address where caller writes new child `tid` (`CLONE_CHILD_SETTID`).
    pub set_child_tid: u64,
    /// Higher-kind handles for the child process (e.g., COW-cloned `AddressSpace`,
    /// cloned or shared `FdTable`, `FsContext`, `Credentials`, `Namespace`).
    pub handles: TaskHandleSet,
}

impl Default for ForkOptions {
    fn default() -> Self {
        Self {
            share_sighand: false,
            clear_sighand: false,
            clone_parent: false,
            exit_signal: SIGCHLD,
            blocked_mask: None,
            tls: None,
            child_sp: None,
            clear_child_tid: 0,
            set_child_tid: 0,
            handles: TaskHandleSet::default(),
        }
    }
}

/// Summary returned by [`TaskTables::exit_task_with_status`](crate::TaskTables::exit_task_with_status).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExitTaskResult {
    pub task: Handle<Task>,
    pub thread_group: Handle<ThreadGroup>,
    pub tid: u32,
    pub tgid: u32,
    /// Previous `clear_child_tid` pointer (cleared in the exiting task); if
    /// non-zero, the caller writes `0u32` to guest memory and calls `futex_wake(1)`.
    pub clear_child_tid: u64,
    /// Task's registered `robust_list_head` (for `exit_robust_list` cleanup).
    pub robust_list_head: u64,
    /// Task's registered `robust_list_len`.
    pub robust_list_len: u64,
    /// `true` if this was the last live thread in `thread_group` (group is now a zombie).
    pub was_last_in_group: bool,
    /// Encoded Linux `wstatus` recorded on the zombie `ThreadGroup` when `was_last_in_group == true`.
    pub wait_status: i32,
    /// `true` if `wait_status` is a group exit's, recorded before the last thread left.
    pub group_exited: bool,
    /// `true` if this exit newly orphaned a process group containing stopped members
    /// and sent `SIGHUP` + `SIGCONT` to it (`kill_orphaned_pgrp`).
    pub orphaned_pgrp_signaled: bool,
    /// Tracee thread groups queued `SIGKILL` because this exiting tracer had
    /// `PTRACE_O_EXITKILL` set on them (caller should kick their vCPUs).
    pub exitkill_signaled: Vec<Handle<ThreadGroup>>,
    /// Child thread groups queued their configured `PR_SET_PDEATHSIG` signal
    /// because this exiting task was their parent (caller should kick their vCPUs).
    pub pdeathsig_signaled: Vec<Handle<ThreadGroup>>,
}

/// Child status returned by [`TaskTables::wait_for_child`](crate::TaskTables::wait_for_child).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WaitChildResult {
    pub pid: u32,
    pub wstatus: i32,
    /// CPU time of a reaped child and its reaped descendants (zero for other events).
    pub cpu: CpuTimes,
}

/// Error or early-interrupt outcome returned by [`TaskTables::wait_for_child`](crate::TaskTables::wait_for_child).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WaitChildError {
    /// Standard Linux errno (`ECHILD`, `EINVAL`, `ESRCH`, `ENOMEM`).
    Errno(Errno),
    /// Blocking wait interrupted by an unblocked deliverable signal (`EINTR` / `ERESTARTSYS`).
    InterruptedBySignal,
    /// Blocking wait interrupted by a stop-the-world request (unwind & restart cleanly).
    InterruptedForStop,
}

impl WaitChildError {
    /// Convert into a Linux [`Errno`] (`EINTR` for signal interruption,
    /// `ERESTARTSYS` for transparent stop interruption).
    #[inline]
    pub const fn to_errno(self) -> Errno {
        match self {
            Self::Errno(e) => e,
            Self::InterruptedBySignal => Errno::EINTR,
            Self::InterruptedForStop => Errno::ERESTARTSYS,
        }
    }
}

impl fmt::Display for WaitChildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Errno(e) => write!(f, "wait_for_child failed: errno {}", e.raw()),
            Self::InterruptedBySignal => write!(f, "wait_for_child interrupted by signal"),
            Self::InterruptedForStop => write!(f, "wait_for_child interrupted for stop-the-world"),
        }
    }
}

impl std::error::Error for WaitChildError {}
